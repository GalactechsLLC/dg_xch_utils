//! Replay the grouped PoS2 farmer's quality-search workload, including fresh
//! opens for passing groups. Optional CUDA recovery stresses actual chains
//! without assuming difficulty or eligibility. File cache eviction is opt-in.
#[path = "farm/disk.rs"]
mod disk;
use clap::Parser;
use dg_xch_core::{
    blockchain::{
        proof_of_space::{calculate_pos_challenge, passes_plot_filter_v2, plot_filter_bits_v2},
        sized_bytes::Bytes32,
    },
    consensus::constants::{ConsensusConstants, MAINNET, TESTNET_11},
};
use dg_xch_plotter::{PlotInfo, inspect, reader::PlotReader};
use dg_xch_pos2::{
    chainer::{Chain, SearchLimits},
    quality::quality_hash,
    validator::ProofValidator,
};
use rand::{Rng, SeedableRng, rngs::StdRng};
use std::collections::HashSet;
use std::io::{Error, Read, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

// Match Pos2HarvesterConfig defaults. Its semaphore admits one entire
// signage point at a time. Groups within each point are always sequential.
const SEARCH: SearchLimits = SearchLimits {
    max_hashes: 100_000_000,
    max_results: 32,
};
static CANCELLED: AtomicBool = AtomicBool::new(false);

#[derive(Parser)]
#[command(about = "Replay fresh-reader quality scans for a grouped PoS2 farm")]
struct Args {
    /// Supply one or more distinct group files.
    #[arg(required = true)]
    files: Vec<PathBuf>,
    /// Simulate this many independent group IDs, cycling through the supplied
    /// files for actual reads. Omit to use only the real IDs in those files.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=100_000))]
    groups: Option<u32>,
    /// Consecutive signage points to replay, including points with no passes.
    #[arg(long, default_value_t = 64, value_parser = clap::value_parser!(u32).range(1..=1_000_000))]
    points: u32,
    #[arg(long, default_value_t = 42)]
    seed: u64,
    /// Use testnet11 filter settings instead of the mainnet schedule.
    #[arg(long)]
    testnet11: bool,
    /// Pre-signage transaction height to model. Defaults to activation.
    #[arg(long)]
    height: Option<u32>,
    #[arg(long, default_value_t = 1024, value_parser = clap::value_parser!(u32).range(1..))]
    memory_mib: u32,
    #[arg(long, default_value_t = 20_000, value_parser = clap::value_parser!(u32).range(1..=120_000))]
    deadline_ms: u32,
    /// Linux only. Request file-specific cache eviction before each group scan.
    #[arg(long)]
    cold: bool,
    /// Model each HDD with this sustained transfer rate, in MiB/s.
    #[arg(long, conflicts_with = "read_ms_per_member", value_parser = clap::value_parser!(u32).range(1..))]
    hdd_mib_per_sec: Option<u32>,
    /// Assign simulated single-member DGXP files round-robin to separate
    /// drives. Only the queue estimate overlaps disk reads.
    #[arg(long, requires_all = ["hdd_mib_per_sec", "groups"], default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=16))]
    hdd_drives: u8,
    /// Average seek plus rotational delay per new read span.
    #[arg(long, requires = "hdd_mib_per_sec", default_value_t = 12, value_parser = clap::value_parser!(u32).range(0..=1000))]
    seek_ms: u32,
    /// Extra serial read time per scanned member in the queue estimate.
    /// Use zero when running directly against the intended storage.
    #[arg(long, default_value_t = 0)]
    read_ms_per_member: u32,
    /// Add this total serial recovery cost to each point with any chains.
    /// Only affects the queue estimate. No eligibility or difficulty assumed.
    #[arg(long, default_value_t = 0)]
    proof_ms: u32,
    /// Absolute path to a trusted CUDA helper. Recover and validate real
    /// chains on device 0 as a stress test, without block or pool filtering.
    #[arg(long, conflicts_with = "proof_ms")]
    cuda_helper: Option<PathBuf>,
    /// Work limit per CUDA proof request. Does not affect the quality scan.
    #[arg(long, requires = "cuda_helper", default_value_t = 2_000_000_000, value_parser = clap::value_parser!(u64).range(1..))]
    max_work: u64,
    /// Recover the first N chains across all passing groups in each point.
    #[arg(long, requires = "cuda_helper", default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=1024))]
    proofs_per_point: u32,
    /// Print up to N candidate challenges and qualities for helper replay.
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u32).range(..=1024))]
    vectors: u32,
}

fn random_hash(rng: &mut StdRng) -> Bytes32 {
    let mut bytes = [0; 32];
    rng.fill_bytes(&mut bytes);
    bytes.into()
}

struct Point {
    index: u8,
    filter: Bytes32,
    challenge: Bytes32,
    sp: Bytes32,
}

fn points(constants: &ConsensusConstants, seed: u64) -> impl Iterator<Item = Point> {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut older = random_hash(&mut rng);
    let mut previous = random_hash(&mut rng);
    let mut challenge = random_hash(&mut rng);
    let count = constants.num_sps_sub_slot;
    let window = constants.filter_window_size;
    // Mirror SlotState::filter_for_slot. The first window uses the older
    // slot's challenge, hence the previous slot's final pass pattern repeats.
    (0u32..).map(move |i| {
        let index = (i % count) as u8;
        if index == 0 && i != 0 {
            (older, previous, challenge) = (previous, challenge, random_hash(&mut rng));
        }
        Point {
            index,
            filter: if index < window { older } else { previous },
            challenge,
            sp: if index == 0 {
                challenge
            } else {
                random_hash(&mut rng)
            },
        }
    })
}

struct Source {
    path: PathBuf,
    info: PlotInfo,
    id: Bytes32,
    bits: u8,
}

struct Sample {
    file: usize,
    index: u16,
    challenge: Bytes32,
    quality: Bytes32,
}

fn recover_cuda(
    helper: &Path,
    args: &Args,
    path: &Path,
    reader: &mut PlotReader<disk::Metered<'_>>,
    challenge: Bytes32,
    quality: Bytes32,
    chain: &Chain,
) -> Result<()> {
    // The helper reopens the plot, so release the member before launching it.
    reader.release_challenge_buffers();
    let quality = hex::encode(quality);
    let mut child = Command::new(helper)
        .arg("--prove-plot")
        .arg(path)
        .arg("--index")
        .arg(reader.info.index.to_string())
        .arg("--challenge")
        .arg(hex::encode(challenge))
        .arg("--quality")
        .arg(&quality)
        .arg("--memory-mib")
        .arg(args.memory_mib.to_string())
        .args(["--device", "0", "--max-entries", "4194304", "--max-work"])
        .arg(args.max_work.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut output = Vec::new();
    let read = child
        .stdout
        .take()
        .unwrap()
        .take(8193)
        .read_to_end(&mut output);
    let status = child.wait()?;
    if read? > 8192 || !status.success() {
        return Err(Error::other(format!(
            "CUDA helper failed or exceeded the output limit ({status})"
        )));
    }
    let (actual, proof) = std::str::from_utf8(&output)
        .map_err(Error::other)?
        .trim_end_matches(['\r', '\n'])
        .strip_prefix("quality=")
        .and_then(|s| s.split_once(" proof="))
        .ok_or_else(|| Error::other("invalid CUDA proof response"))?;
    if actual.strip_prefix("0x").unwrap_or(actual) != quality
        || proof.len() != usize::from(reader.info.k) * 32
    {
        return Err(Error::other("unexpected CUDA quality or proof length"));
    }
    let proof = hex::decode(proof).map_err(Error::other)?;
    let recovered =
        ProofValidator::new(reader.params().clone())?.validate_packed_proof(&proof, challenge);
    if recovered != Some(chain.fragments) {
        return Err(Error::other(
            "CUDA proof failed to recover the requested chain",
        ));
    }
    Ok(())
}

fn scan(
    args: &Args,
    files: &[Source],
    ids: &[Bytes32],
    window: u8,
    point: Point,
    samples: &mut Vec<Sample>,
    recoveries: &mut Vec<Duration>,
) -> Result<(u64, u64, u64, disk::Trace)> {
    let (mut passed, mut members, mut chains) = (0, 0, 0);
    let mut trace = disk::Trace::default();
    let mut buffers = Default::default();
    for (i, &id) in ids.iter().enumerate() {
        let file = i % files.len();
        let src = &files[file];
        if !passes_plot_filter_v2(
            id,
            src.info.meta_group,
            src.bits,
            point.filter,
            point.index,
            window,
        ) {
            continue;
        }
        passed += 1;
        let previous = (trace.bytes, trace.positions);
        let challenge = calculate_pos_challenge(id, point.challenge, point.sp);
        let mut reader = PlotReader::from_reader_for_challenge(
            disk::Metered::open(&src.path, args.cold, &mut trace)?,
            args.testnet11,
            u64::from(args.memory_mib) << 20,
            buffers,
        )?;
        if reader.info != src.info {
            return Err(Error::other("group changed during replay"));
        }
        reader.prepare_group_challenge(challenge, &CANCELLED)?;
        for index in 0..src.info.group_size {
            reader.select_group_member(index)?;
            members += 1;
            for chain in reader.qualities(challenge, SEARCH, &CANCELLED)? {
                let quality = quality_hash(&chain.fragments, src.info.strength);
                std::hint::black_box(quality);
                chains += 1;
                if let Some(helper) = &args.cuda_helper
                    && chains <= u64::from(args.proofs_per_point)
                {
                    let start = Instant::now();
                    recover_cuda(
                        helper,
                        args,
                        &src.path,
                        &mut reader,
                        challenge,
                        quality,
                        &chain,
                    )?;
                    recoveries.push(start.elapsed());
                }
                if samples.len() < args.vectors as usize {
                    samples.push(Sample {
                        file,
                        index,
                        challenge,
                        quality,
                    });
                }
            }
        }
        buffers = reader.into_challenge_buffers();
        if let Some(rate) = args.hdd_mib_per_sec {
            let group = disk::Trace {
                bytes: trace.bytes - previous.0,
                positions: trace.positions - previous.1,
                ..Default::default()
            };
            let memory = if args.hdd_drives > 1 {
                dg_xch_plotter::packed::layered_reader_bytes(src.info.k, 1)
            } else {
                0
            };
            trace.disks.submit(
                (i % usize::from(args.hdd_drives)) as u8,
                memory,
                u64::from(args.memory_mib) << 20,
                group.spindle_time(rate, args.seek_ms),
            );
        }
    }
    Ok((passed, members, chains, trace))
}

fn queue(times: &[Duration], interval: Duration) -> Vec<Duration> {
    // No cancellation or early exits. Include waiting behind prior points.
    let mut latency = Duration::ZERO;
    times
        .iter()
        .map(|&time| {
            latency = latency.saturating_sub(interval) + time;
            latency
        })
        .collect()
}

fn quantile<T: Copy>(sorted: &[T], percentile: usize) -> T {
    sorted[(sorted.len() * percentile).div_ceil(100) - 1]
}

fn report(label: &str, mut times: Vec<Duration>, interval: Duration, deadline: Duration) {
    if times.is_empty() {
        println!("{label} count=0");
        return;
    }
    times.sort_unstable();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    println!(
        "{label} mean_ms={:.2} p50_ms={:.2} p95_ms={:.2} p99_ms={:.2} max_ms={:.2} over_interval={} over_deadline={} count={}",
        ms(times.iter().sum()) / times.len() as f64,
        ms(quantile(&times, 50)),
        ms(quantile(&times, 95)),
        ms(quantile(&times, 99)),
        ms(quantile(&times, 100)),
        times.iter().filter(|&&d| d > interval).count(),
        times.iter().filter(|&&d| d > deadline).count(),
        times.len(),
    );
}

fn main() -> Result<()> {
    let args = Args::parse();
    if let Some(helper) = &args.cuda_helper {
        if !helper.is_absolute() || !helper.is_file() {
            return Err(Error::other(
                "--cuda-helper requires an absolute path to a file",
            ));
        }
        println!(
            "cuda_stress device=0 max_proofs_per_point={} max_work={} eligibility_checked=false",
            args.proofs_per_point, args.max_work,
        );
    }
    let constants = if args.testnet11 { TESTNET_11 } else { MAINNET };
    let height = args.height.unwrap_or_else(|| constants.chia_hf2_height());
    if !constants.chia_hf2_active(height) {
        return Err(Error::other("choose a height at or after PoS2 activation"));
    }
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    for (file, path) in args.files.iter().enumerate() {
        let info = inspect(path)?;
        if args.hdd_drives > 1 && (!info.is_layered() || info.group_size != 1) {
            return Err(Error::other(
                "multiple modeled disks require single-member DGXP files",
            ));
        }
        let id = info
            .group_id
            .ok_or_else(|| Error::other("expected a group"))?;
        if !seen.insert((id, info.meta_group)) {
            return Err(Error::other("duplicate plot group"));
        }
        let bits = plot_filter_bits_v2(&constants, height, info.strength)
            .ok_or_else(|| Error::other("strength ineligible at selected height"))?;
        if info.k != constants.plot_size_v2 || !info.signature_profile.is_bls() {
            eprintln!(
                "file {file} is a test fixture outside the selected network's plot parameters"
            );
        }
        println!(
            "source file={file} k={} strength={} members={} bytes={} filter_bits={bits}",
            info.k, info.strength, info.group_size, info.file_bytes,
        );
        files.push(Source {
            path: path.clone(),
            info,
            id: id.into(),
            bits,
        });
    }
    let mut rng = StdRng::seed_from_u64(!args.seed);
    let ids: Vec<_> = match args.groups {
        Some(n) if (n as usize) < files.len() => {
            return Err(Error::other("more files than groups"));
        }
        Some(n) => (0..n).map(|_| random_hash(&mut rng)).collect(),
        None => files.iter().map(|src| src.id).collect(),
    };
    let farm = files.iter().cycle().take(ids.len());
    let members: u64 = farm.clone().map(|src| u64::from(src.info.group_size)).sum();
    let bytes: u128 = farm.map(|src| u128::from(src.info.file_bytes)).sum();
    let interval = Duration::from_secs(constants.sub_slot_time_target) / constants.num_sps_sub_slot;
    let deadline = Duration::from_millis(args.deadline_ms.into());
    println!(
        "replay synthetic={} groups={} members={members} bytes={bytes} points={} seed={} testnet11={} height={height} interval_ms={} deadline_ms={} memory_mib={} slots=1 fresh_readers=true cache_eviction_requested={}",
        args.groups.is_some(),
        ids.len(),
        args.points,
        args.seed,
        args.testnet11,
        interval.as_millis(),
        args.deadline_ms,
        args.memory_mib,
        args.cold,
    );
    let mut samples = Vec::new();
    let mut passes = Vec::new();
    let mut times = Vec::new();
    let mut service = Vec::new();
    let mut recoveries = Vec::new();
    let mut reserved = Vec::new();
    let mut total_members = 0;
    let mut total_chains = 0;
    let mut total_bytes = 0;
    let mut total_positions = 0;
    let mut total_batches = 0;
    let mut io_times = Vec::new();
    for point in points(&constants, args.seed).take(args.points as usize) {
        let first = recoveries.len();
        let start = Instant::now();
        let (passing, scanned, chains, trace) = scan(
            &args,
            &files,
            &ids,
            constants.filter_window_size,
            point,
            &mut samples,
            &mut recoveries,
        )?;
        let time = start.elapsed() - trace.eviction;
        total_bytes += trace.bytes;
        total_positions += trace.positions;
        total_batches += trace.disks.batches;
        io_times.push(trace.io);
        total_members += scanned;
        total_chains += chains;
        passes.push(passing);
        service.push(time);
        times.push(time - recoveries[first..].iter().sum::<Duration>());
        let reserve = if chains > 0 { args.proof_ms } else { 0 };
        let projected = if args.hdd_mib_per_sec.is_some() {
            // Replace actual I/O time, retaining CPU and proof service.
            time - trace.io + trace.disks.total()
        } else {
            time + Duration::from_millis(u64::from(args.read_ms_per_member) * scanned)
        };
        reserved.push(projected + Duration::from_millis(u64::from(reserve)));
    }
    passes.sort_unstable();
    if total_members == 0 {
        eprintln!(
            "No groups passed the filter. Increase --points or simulate more --groups to measure reads."
        );
    }
    println!(
        "scans groups={} empty_points={} p95_groups={} max_groups={} members={total_members} chains={total_chains}",
        passes.iter().sum::<u64>(),
        passes.partition_point(|&p| p == 0),
        quantile(&passes, 95),
        quantile(&passes, 100),
    );
    println!(
        "quality_reads bytes={total_bytes} positions={total_positions} mib_per_member={:.3}",
        total_bytes as f64 / 1_048_576. / total_members.max(1) as f64
    );
    report("measured_quality_io", io_times, interval, deadline);
    report("measured_quality", times, interval, deadline);
    if let Some(rate) = args.hdd_mib_per_sec {
        println!(
            "hdd_model drives={} batches={total_batches} mib_per_sec={rate} seek_ms={} read_ahead_kib={} proof_rereads_cached=true",
            args.hdd_drives,
            args.seek_ms,
            disk::READ_AHEAD_KIB
        );
        report(
            "estimated_hdd_service",
            reserved.clone(),
            interval,
            deadline,
        );
    }
    let latency = queue(&reserved, interval);
    if args.cuda_helper.is_some() {
        report("verified_cuda_recovery", recoveries, interval, deadline);
        report("measured_service", service, interval, deadline);
    }
    println!(
        "queue_model proof_ms_per_point_with_chains={} read_ms_per_member={} cancellation=false",
        args.proof_ms, args.read_ms_per_member
    );
    let waits = latency
        .iter()
        .zip(&reserved)
        .map(|(&l, &s)| l - s)
        .collect();
    report("estimated_queue_wait", waits, interval, deadline);
    report("estimated_latency", latency, interval, deadline);
    for sample in samples {
        println!(
            "candidate file={} index={} challenge={} quality={}",
            sample.file,
            sample.index,
            hex::encode(sample.challenge),
            hex::encode(sample.quality),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cuda_budget_requires_helper_and_excludes_simulated_cost() {
        let base = ["farm", "plot.dgplot"];
        let cuda = ["--cuda-helper", "/tmp/helper"];
        let budget = ["--proofs-per-point", "2"];
        let cost = ["--proof-ms", "1500"];
        let args =
            |extras: &[&str]| Args::try_parse_from(base.into_iter().chain(extras.iter().copied()));
        assert!(args(&cost).is_ok());
        assert!(args(&["--read-ms-per-member", "150"]).is_ok());
        assert!(args(&["--seek-ms", "10"]).is_err());
        assert!(args(&["--hdd-drives", "2", "--groups", "7"]).is_err());
        assert!(args(&["--hdd-drives", "2", "--hdd-mib-per-sec", "120"]).is_err());
        assert!(
            args(&[
                "--groups",
                "7",
                "--hdd-drives",
                "2",
                "--hdd-mib-per-sec",
                "120"
            ])
            .is_ok()
        );
        assert!(args(&["--hdd-mib-per-sec", "150", "--seek-ms", "10"]).is_ok());
        assert!(args(&["--hdd-mib-per-sec", "150", "--read-ms-per-member", "1"]).is_err());
        assert!(args(&["--max-work", "500"]).is_err());
        assert!(args(&["--deadline-ms", "120001"]).is_err());
        assert!(args(&[cuda, ["--max-work", "10000000000"]].concat()).is_ok());
        assert!(args(&budget).is_err());
        assert_eq!(args(&cuda).unwrap().proofs_per_point, 1);
        assert_eq!(args(&[cuda, budget].concat()).unwrap().proofs_per_point, 2);
        assert!(args(&[cuda, cost].concat()).is_err());
    }

    #[test]
    fn windows_repeat_until_the_next_filter_challenge() {
        let p: Vec<_> = points(&MAINNET, 42).take(81).collect();
        assert_ne!(p[15].filter, p[16].filter);
        for i in 16..64 {
            assert_eq!(p[i].filter, p[i + 16].filter);
            assert_eq!(p[i].index % 16, p[i + 16].index % 16);
            assert_ne!(p[i].sp, p[i + 16].sp);
        }
        assert_eq!(p[80].filter, p[0].challenge);
    }

    #[test]
    fn backlog_carries_over_and_drains_on_empty_points() {
        let service = [25, 0, 4, 1].map(Duration::from_secs);
        assert_eq!(
            queue(&service, Duration::from_secs(10)),
            [25, 15, 9, 1].map(Duration::from_secs)
        );
    }

    #[test]
    fn nearest_rank_counts_empty_points_and_tail() {
        let mut samples = [0; 20];
        samples[19] = 9;
        assert_eq!(quantile(&samples, 95), 0);
        assert_eq!(quantile(&samples, 99), 9);
        assert_eq!(quantile(&[4], 95), 4);
    }
}
