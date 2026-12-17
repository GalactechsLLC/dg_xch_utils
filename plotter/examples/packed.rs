use clap::Parser;
use dg_xch_plotter::{packed, reader::PlotReader};
use dg_xch_pos2::{chainer::SearchLimits, params::Range};
use rand::{Rng, SeedableRng, rngs::StdRng};
use std::fmt::Debug;
use std::io::Error;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

const SEED: u64 = 42;
const BATCH: usize = 256;
static CANCELLED: AtomicBool = AtomicBool::new(false);

#[derive(Parser)]
#[command(name = "packed")]
enum Command {
    /// Convert a single-member group between .gplot and .dgplot.
    Convert {
        input: PathBuf,
        output: PathBuf,
        /// Encode a single-member .gplot or repack a V1 .dgplot using dense storage.
        #[arg(long)]
        dense: bool,
    },
    /// Compare two encodings of the same single-member group using standard-sized ranges.
    Compare {
        standard: PathBuf,
        packed: PathBuf,
        /// Number of random 2^(k+6) ranges per pass.
        #[arg(long, default_value_t = 4096, value_parser = clap::value_parser!(u32).range(1..))]
        lookups: u32,
        /// Alternate which file is read first on successive passes.
        #[arg(long, default_value_t = 6, value_parser = clap::value_parser!(u32).range(2..))]
        passes: u32,
        /// Compare every fragment in order, reading each packed region once.
        #[arg(long)]
        exhaustive: bool,
    },
}

fn main() -> Result<(), Error> {
    match Command::parse() {
        Command::Convert {
            input,
            output,
            dense,
        } => {
            let start = Instant::now();
            let info = if dense {
                packed::transcode_dense(&input, &output, &CANCELLED)?
            } else {
                packed::transcode(&input, &output, &CANCELLED)?
            };
            println!(
                "convert plot_id={} output_bytes={} elapsed_ms={} dense={}",
                hex::encode(info.plot_id),
                info.file_bytes,
                start.elapsed().as_millis(),
                info.is_dense()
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
    let reader = PlotReader::open(path, false, 1 << 30)?;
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

fn compare(
    standard: &Path,
    packed: &Path,
    lookups: u32,
    passes: u32,
    exhaustive: bool,
) -> Result<(), Error> {
    let (standard, standard_open) = open(standard)?;
    let (packed, packed_open) = open(packed)?;
    if standard.is_packed() || !packed.is_packed() {
        return Err(Error::other(
            "expected a standard plot followed by a packed plot",
        ));
    }
    let info = &standard.info;
    if info.group_size != 1
        || packed.info.group_size != 1
        || info.group_id.is_none()
        || info.plot_id != packed.info.plot_id
        || info.signature_profile != packed.info.signature_profile
        || info.meta_group != packed.info.meta_group
        || info.portable != packed.info.portable
        || standard.params() != packed.params()
    {
        return Err(Error::other("expected the same single-member group"));
    }
    // Keep random queries aligned to the standard 2^(k+6) span.
    let dense = packed.info.is_dense();
    let packed_bits = if dense {
        packed::DENSE_BITS
    } else {
        packed::REGION_BITS
    };
    let regions = 1u64 << (info.k - 6);
    let span = 1u64 << (info.k + 6);
    if info.chunks != regions || packed.info.chunks != 1u64 << (info.k - packed_bits) {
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
        "layout standard_chunks={} packed_chunks={} lookup_span={span} dense={dense}",
        info.chunks, packed.info.chunks
    );
    let mut readers = [standard, packed];
    let read_region = |reader: &mut PlotReader, index: u64| {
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
                .map(|_| rng.next_u64() & (regions - 1))
                .collect();
            compare_batch(&mut readers, first, &queries, &mut times, read_region)?;
        }
        let order = ["standard", "packed"][first];
        let label = format!("random pass={} first={order}", pass + 1);
        report(&label, "lookup", times, u64::from(lookups));
        total[0] += times[0];
        total[1] += times[1];
    }
    report(
        "random_total",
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
    let mut times = [Duration::ZERO; 2];
    let mut chains = 0;
    for (batch, queries) in challenges.chunks(4).enumerate() {
        chains += compare_batch(&mut readers, batch % 2, queries, &mut times, |reader, q| {
            reader.qualities(q.into(), limits, &CANCELLED)
        })?;
    }
    report(
        &format!("qualities chains={chains}"),
        "challenge",
        times,
        challenges.len() as u64,
    );

    if exhaustive {
        let mut times = [Duration::ZERO; 2];
        let mut fragments = 0;
        // Use the same large range on both sides to avoid decoding each
        // 2,048-fragment region 32 times during a full equality check.
        let regions = readers[1].info.chunks;
        let span = 1u64 << (readers[1].info.k + packed_bits);
        let read_block = |reader: &mut PlotReader, index: u64| {
            let start = index * span;
            reader.fragments_in_range(
                Range {
                    start,
                    end: start + span - 1,
                },
                &CANCELLED,
            )
        };
        for (batch, start) in (0..regions).step_by(BATCH).enumerate() {
            let queries: Vec<_> = (start..(start + BATCH as u64).min(regions)).collect();
            fragments += compare_batch(&mut readers, batch % 2, &queries, &mut times, read_block)?;
        }
        report(
            &format!("exhaustive fragments={fragments} span={span}"),
            "region",
            times,
            regions,
        );
    }
    Ok(())
}
