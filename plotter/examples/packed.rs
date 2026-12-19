use clap::Parser;
use dg_xch_plotter::{PlotInfo, packed, reader::PlotReader};
use dg_xch_pos2::{chainer::SearchLimits, params::Range};
use rand::{Rng, RngExt, SeedableRng, rngs::StdRng};
use std::fmt::Debug;
use std::io::Error;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

const SEED: u64 = 42;
const BATCH: usize = 256;
const MEMORY_BYTES: u64 = 256 << 20;
static CANCELLED: AtomicBool = AtomicBool::new(false);

#[derive(Parser)]
#[command(name = "packed")]
enum Command {
    /// Convert a standard .gplot group to DGXP v1 (.dgplot) or restore it to .gplot.
    ///
    /// DGXP encoding uses up to 12 GiB of managed memory. For multiple members,
    /// allow temporary space beside the output roughly equal to the input size.
    /// Restoring large groups may also need temporary space.
    Convert { input: PathBuf, output: PathBuf },
    /// Compare two encodings of the same group using identical member and range queries.
    Compare {
        standard: PathBuf,
        packed: PathBuf,
        /// Number of random member and 2^(k+6) range pairs per pass.
        #[arg(long, default_value_t = 4096, value_parser = clap::value_parser!(u32).range(1..))]
        lookups: u32,
        /// Alternate which file is read first on successive passes.
        #[arg(long, default_value_t = 6, value_parser = clap::value_parser!(u32).range(2..))]
        passes: u32,
        /// Compare every fragment in a single-member group in order.
        #[arg(long)]
        exhaustive: bool,
    },
}

fn main() -> Result<(), Error> {
    match Command::parse() {
        Command::Convert { input, output } => {
            if packed::destination(&output) {
                eprintln!(
                    "DGXP v1 encoding uses up to 12 GiB of managed memory. For multiple members, allow temporary space beside the output roughly equal to the input size."
                );
            }
            let start = Instant::now();
            let info = packed::transcode(&input, &output, &CANCELLED)?;
            println!(
                "convert plot_id={} output_bytes={} elapsed_ms={} layout={} members={}",
                hex::encode(info.plot_id),
                info.file_bytes,
                start.elapsed().as_millis(),
                if info.is_packed() { "dgxp-v1" } else { "gplot" },
                info.group_size
            );
            Ok(())
        }
        Command::Compare {
            standard,
            packed,
            lookups,
            passes,
            exhaustive,
        } => compare(&standard, &packed, lookups, passes, exhaustive),
    }
}

fn open(path: &Path) -> Result<(PlotReader, Duration), Error> {
    let start = Instant::now();
    let reader = PlotReader::open(path, false, MEMORY_BYTES)?;
    Ok((reader, start.elapsed()))
}

// Keep query generation, equality checks and destruction of results outside the timers.
fn compare_batch<Q: Copy + Debug, T: PartialEq>(
    readers: &mut [PlotReader; 2],
    first: usize,
    queries: &[Q],
    times: &mut [Duration; 2],
    read: impl Fn(&mut PlotReader, Q) -> Result<Vec<T>, Error>,
) -> Result<u64, Error> {
    let mut timed = |slot: usize| -> Result<Vec<Vec<T>>, Error> {
        let reader = &mut readers[slot];
        let start = Instant::now();
        let results = queries
            .iter()
            .map(|&query| read(reader, query))
            .collect::<Result<Vec<_>, _>>()?;
        times[slot] += start.elapsed();
        Ok(results)
    };
    let a = timed(first)?;
    let b = timed(1 - first)?;
    let mut count = 0;
    for ((left, right), query) in a.iter().zip(&b).zip(queries) {
        if left != right {
            return Err(Error::other(format!("results differ for {query:?}")));
        }
        count += left.len() as u64;
    }
    Ok(count)
}

fn report(label: &str, unit: &str, times: [Duration; 2], count: u64) {
    let [standard, packed] = times.map(|t| t.as_nanos() as f64 / count as f64);
    println!(
        "{label} count={count} standard_ns_per_{unit}={standard:.1} packed_ns_per_{unit}={packed:.1} speedup={:.4} equal=true",
        standard / packed
    );
}

fn packed_ranges(info: &PlotInfo) -> Result<(u64, u64), Error> {
    // Each DGXP v1 table row addresses 512 regions of 2^(k+7) values.
    let bits = packed::RANKED_BITS;
    if !info.is_packed() || info.chunks != 1u64 << (info.k - packed::LAYERED_BITS) {
        return Err(Error::other("unexpected packed plot chunk count"));
    }
    Ok((1u64 << (info.k - bits), 1u64 << (info.k + bits)))
}

fn compare(
    standard: &Path,
    packed: &Path,
    lookups: u32,
    passes: u32,
    exhaustive: bool,
) -> Result<(), Error> {
    let paths = [standard, packed];
    let (standard, standard_open) = open(standard)?;
    let (packed, packed_open) = open(packed)?;
    if standard.is_packed() || !packed.is_packed() {
        return Err(Error::other(
            "expected a standard plot followed by a packed plot",
        ));
    }
    let info = &standard.info;
    let members = info.group_size;
    if members != packed.info.group_size
        || info.group_id.is_none()
        || info.group_id != packed.info.group_id
        || info.plot_id != packed.info.plot_id
        || info.signature_profile != packed.info.signature_profile
        || info.meta_group != packed.info.meta_group
        || info.portable != packed.info.portable
        || standard.params() != packed.params()
    {
        return Err(Error::other("expected the same plot group"));
    }
    if exhaustive && members > 1 {
        return Err(Error::other(
            "for exhaustive group checks, restore the .dgplot with 'packed convert' and compare the two .gplot files byte for byte",
        ));
    }
    // Keep random queries aligned to the standard 2^(k+6) span.
    let (packed_regions, packed_span) = packed_ranges(&packed.info)?;
    let regions = 1u64 << (info.k - 6);
    let span = 1u64 << (info.k + 6);
    if info.chunks != regions {
        return Err(Error::other("unexpected plot chunk counts"));
    }
    let standard_bytes = info.file_bytes;
    let packed_bytes = packed.info.file_bytes;
    println!(
        "plot plot_id={} k={} strength={} standard_bytes={standard_bytes} packed_bytes={packed_bytes} saved_bytes={} standard_open_ns={} packed_open_ns={}",
        hex::encode(info.plot_id),
        info.k,
        info.strength,
        i128::from(standard_bytes) - i128::from(packed_bytes),
        standard_open.as_nanos(),
        packed_open.as_nanos()
    );

    println!(
        "layout standard_chunks={} packed_chunks={} packed_regions={packed_regions} lookup_span={span} packed_layout=dgxp-v1 members={members} memory_bytes_per_reader={MEMORY_BYTES}",
        info.chunks, packed.info.chunks
    );
    let mut readers = [standard, packed];
    let read_region = |reader: &mut PlotReader, (member, index): (u16, u64)| {
        if members > 1 {
            reader.select_group_member(member)?;
        }
        let start = index * span;
        let end = start | (span - 1);
        reader.fragments_in_range(Range { start, end }, &CANCELLED)
    };
    let mut rng = StdRng::seed_from_u64(SEED);
    let mut total = [Duration::ZERO; 2];
    println!("random seed={SEED} regions={regions} passes={passes} lookups_per_pass={lookups}");
    for pass in 0..passes {
        let first = (pass % 2) as usize;
        let mut times = [Duration::ZERO; 2];
        for offset in (0..lookups).step_by(BATCH) {
            let queries: Vec<_> = (0..(lookups - offset).min(BATCH as u32))
                .map(|_| {
                    let member = if members == 1 {
                        0
                    } else {
                        rng.random_range(0..members)
                    };
                    (member, rng.next_u64() & (regions - 1))
                })
                .collect();
            compare_batch(&mut readers, first, &queries, &mut times, read_region)?;
        }
        let order = ["standard", "packed"][first];
        let label = format!("random pass={} first={order} mode=reused", pass + 1);
        report(&label, "lookup", times, u64::from(lookups));
        total[0] += times[0];
        total[1] += times[1];
    }
    report(
        "random_total mode=reused",
        "lookup",
        total,
        u64::from(lookups) * u64::from(passes),
    );

    // Keep the challenge sequence independent of the benchmark configuration.
    let mut rng = StdRng::seed_from_u64(SEED + 1);
    let mut challenges = [[0u8; 32]; 32];
    for challenge in &mut challenges {
        rng.fill_bytes(challenge);
    }
    let limits = SearchLimits {
        max_hashes: 10_000_000,
        max_results: 1024,
    };
    let indices: Vec<_> = (0..members).collect();
    // Reopening mirrors the farmer's reader lifetime. No OS page cache eviction is requested.
    for mode in ["reused", "reopen"] {
        let mut times = [Duration::ZERO; 2];
        let mut chains = 0;
        for (i, challenge) in challenges.iter().copied().enumerate() {
            let first = i % 2;
            let mut fresh;
            let pair = if mode == "reopen" {
                let mut timed = |slot: usize| -> Result<PlotReader, Error> {
                    let start = Instant::now();
                    let reader = PlotReader::open_for_challenge(paths[slot], false, MEMORY_BYTES)?;
                    times[slot] += start.elapsed();
                    Ok(reader)
                };
                fresh = [timed(first)?, timed(1 - first)?];
                fresh.swap(0, first);
                &mut fresh
            } else {
                &mut readers
            };
            let challenge = challenge.into();
            // Keep one prepared scan across batches while bounding retained chains.
            for batch in indices.chunks(BATCH) {
                chains += compare_batch(pair, first, batch, &mut times, |reader, member| {
                    if member == 0 {
                        reader.prepare_group_challenge(challenge, &CANCELLED)?;
                    }
                    reader.select_group_member(member)?;
                    reader.qualities(challenge, limits, &CANCELLED)
                })?;
            }
        }
        report(
            &format!("qualities chains={chains} members_per_challenge={members} mode={mode}"),
            "challenge",
            times,
            challenges.len() as u64,
        );
    }

    if exhaustive {
        let mut times = [Duration::ZERO; 2];
        let mut fragments = 0;
        // Give both readers the same full packed region on each lookup.
        let regions = packed_regions;
        let region_span = span;
        let span = packed_span;
        let read_block = |reader: &mut PlotReader, index: u64| {
            let start = index * span;
            let result = reader.fragments_in_range(
                Range {
                    start,
                    end: start + span - 1,
                },
                &CANCELLED,
            );
            // A packed region may exceed the 4096-value challenge limit.
            // Verify the standard regions individually in that case.
            if result
                .as_ref()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::InvalidData)
            {
                let mut all = Vec::new();
                for i in start / region_span..(start + span) / region_span {
                    all.extend(read_region(reader, (0, i))?);
                }
                return Ok(all);
            }
            result
        };
        for (batch, start) in (0..regions).step_by(BATCH).enumerate() {
            let queries: Vec<_> = (start..(start + BATCH as u64).min(regions)).collect();
            fragments += compare_batch(&mut readers, batch % 2, &queries, &mut times, read_block)?;
        }
        report(
            &format!("exhaustive fragments={fragments} span={span} mode=reused"),
            "region",
            times,
            regions,
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dgxp_runs_cover_all_regions() {
        for k in [18, 28] {
            let mut info = PlotInfo {
                signature_profile: dg_xch_plotter::SignatureProfile::Bls12381Aug,
                group_id: Some([7; 32]),
                plot_id: [0; 32],
                group_size: 1,
                k,
                strength: 2,
                index: 0,
                meta_group: 0,
                portable: true,
                chunks: 1 << (k - packed::LAYERED_BITS),
                file_bytes: 0,
            };
            let (regions, span) = packed_ranges(&info).unwrap();
            assert_eq!(regions, info.chunks * 512);
            assert_eq!(span, 1 << (k + 7));
            assert_eq!(regions * span, 1 << (2 * k));
            info.chunks = regions;
            assert!(packed_ranges(&info).is_err());
        }
    }
}
