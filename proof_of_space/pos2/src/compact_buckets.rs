//! CPU-only K28 strength-2 plotting. Partition by the high bits as rows
//! are produced. Each partition builds its own dense, exact-match index.
//! The only globally ordered result the writer needs is the final fragments.
use super::{CompactPlot, Context, HashBatch, MAX_WORKERS};
use crate::compute::{allocate, check_cancelled};
use crate::device::{self, Record};
use crate::params::ProofParams;
use rayon::prelude::*;
use std::io::Error;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

// Strength 2 always has four targets per row. A 9-bit prefix keeps
// each K28 offset array at about 2 MiB and includes both section bits.
const PREFIX: u32 = 9;
const PARTS: usize = 1 << PREFIX;
const PAGE: usize = 1024;
const KEYS: usize = 4;
// Limit the distance between cache hints and the consuming pass.
const BATCH: usize = 512;

#[inline]
fn prefetch<T>(_address: *const T) {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::{_MM_HINT_T0, _mm_prefetch};
        // SAFETY: x86-64 includes SSE. This is only a cache hint for
        // the following lookup and never dereferences the pointer.
        unsafe { _mm_prefetch::<_MM_HINT_T0>(_address.cast()) }
    }
}

// Per live row, at most 16 bytes of tagged pages + 12 bytes of indexed
// payload + 4 bytes of offsets. The preflight already budgets 32 bytes
// per entry and capacity >= 2^k. Allow one partial page per worker and
// partition plus space for page descriptors, batch buffers and sentinels.
// Smaller budgets keep the existing variable-width radix path.
pub(super) const EXTRA_BYTES: u64 = (MAX_WORKERS * PARTS * PAGE * 16) as u64 + 64 * 1024 * 1024;

// The first stage needs only x, the second needs the two-word metadata,
// and the last also needs the retained x bits. No alignment gaps.
type Payload<const N: usize> = [u32; N];

#[derive(Clone, Copy)]
struct Tagged<const N: usize> {
    info: u32,
    data: Payload<N>,
}

fn record<const N: usize>(data: Payload<N>) -> Record {
    Record {
        meta: u64::from(data[0]) | (u64::from(data.get(1).copied().unwrap_or(0)) << 32),
        x_bits: data.get(2).copied().unwrap_or(0),
        ..Record::default()
    }
}

// Each producer owns all its tails. Paging bounds wasted capacity even
// when many rows share one key, without imposing a per-bucket entry limit.
struct Pages<T> {
    full: Vec<Vec<T>>,
    tail: Vec<T>,
}

impl<T> Pages<T> {
    fn push(&mut self, row: T) -> Result<(), Error> {
        if self.tail.len() == self.tail.capacity() {
            if !self.tail.is_empty() {
                self.full
                    .try_reserve(1)
                    .map_err(|_| Error::other("PoS2 page allocation failed"))?;
                self.full.push(std::mem::take(&mut self.tail));
            }
            self.tail = allocate(PAGE)?;
        }
        self.tail.push(row);
        Ok(())
    }

    fn iter(&self) -> impl Iterator<Item = &[T]> + Clone {
        self.full.iter().chain([&self.tail]).map(Vec::as_slice)
    }
}

type Output<T> = Vec<Pages<T>>;

fn output<T>() -> Result<Output<T>, Error> {
    let mut parts = allocate(PARTS)?;
    parts.resize_with(PARTS, || Pages {
        full: Vec::new(),
        tail: Vec::new(),
    });
    Ok(parts)
}

struct Partition<const N: usize> {
    offsets: Vec<u32>,
    rows: Vec<Payload<N>>,
}

fn index<const N: usize>(
    producers: &[Output<Tagged<N>>],
    shift: u32,
    cancelled: &AtomicBool,
) -> Result<Vec<Partition<N>>, Error> {
    let width = 1usize << shift;
    (0..PARTS)
        .into_par_iter()
        .map(|part| {
            check_cancelled(cancelled)?;
            let pages = producers.iter().flat_map(|producer| producer[part].iter());
            let mut offsets = allocate(width + 1)?;
            offsets.resize(width + 1, 0u32);
            for page in pages.clone() {
                check_cancelled(cancelled)?;
                for row in page {
                    offsets[(row.info as usize & (width - 1)) + 1] += 1;
                }
            }
            // Before scattering, offsets[i + 1] holds the next slot for key i.
            // Advancing those cursors leaves [offsets[i], offsets[i + 1]) as
            // the exact range for i, including missing keys and duplicates.
            let mut count = 0;
            for offset in &mut offsets {
                let hits = *offset;
                *offset = count;
                count += hits;
            }
            let mut rows = allocate(count as usize)?;
            rows.resize(count as usize, [0; N]);
            for page in pages {
                check_cancelled(cancelled)?;
                for row in page {
                    let cursor = &mut offsets[(row.info as usize & (width - 1)) + 1];
                    rows[*cursor as usize] = row.data;
                    *cursor += 1;
                }
            }
            Ok(Partition { offsets, rows })
        })
        .collect()
}

fn generate(
    context: &Context<'_, '_>,
    workers: usize,
    initial: usize,
    testnet: bool,
) -> Result<Vec<Output<Tagged<1>>>, Error> {
    let chunk = initial.div_ceil(workers);
    (0..workers)
        .into_par_iter()
        .map(|worker| {
            let mut parts = output()?;
            let mut hashes = HashBatch::new(BATCH)?;
            let end = ((worker + 1) * chunk).min(initial);
            for start in (worker * chunk..end).step_by(BATCH) {
                hashes.inputs.clear();
                for x in start..(start + BATCH).min(end) {
                    hashes
                        .inputs
                        .push([x as u32 ^ if testnet { 0xA3B1C4D7 } else { 0 }, 0, 0, 0]);
                }
                hashes.hash(context, 16)?;
                for (offset, lanes) in hashes.output[..hashes.inputs.len()].iter().enumerate() {
                    let x = (start + offset) as u32;
                    let info = device::generate_from_hash(context.configuration, x, *lanes).info;
                    parts[(info >> (context.configuration.k - PREFIX)) as usize]
                        .push(Tagged { info, data: [x] })?;
                }
            }
            Ok(parts)
        })
        .collect()
}

struct Pairs<const N: usize, T> {
    valid: Vec<(usize, T)>,
    data: Vec<(Payload<N>, Payload<N>)>,
    hashes: HashBatch,
}

impl<const N: usize, T> Pairs<N, T> {
    fn flush(
        &mut self,
        context: &Context<'_, '_>,
        remaining: &AtomicUsize,
        output: &mut Output<T>,
        pack: &impl Fn(Record) -> (usize, T),
    ) -> Result<(), Error> {
        if self.data.is_empty() {
            return Ok(());
        }
        context.charge(self.data.len() as u64)?;
        self.hashes.hash(context, 16)?;
        for ((left, right), lanes) in self.data.iter().zip(&self.hashes.output) {
            let result = device::pair_fields_from_hash(
                context.configuration,
                N as u32,
                record(*left),
                record(*right),
                *lanes,
            );
            if result.valid != 0 {
                self.valid.push(pack(result));
            }
        }
        remaining
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                n.checked_sub(self.valid.len())
            })
            .map_err(|_| Error::other("compact table exceeds entry budget"))?;
        for (part, row) in self.valid.drain(..) {
            output[part].push(row)?;
        }
        self.data.clear();
        self.hashes.inputs.clear();
        Ok(())
    }
}

fn stage<const N: usize, T: Send>(
    context: &Context<'_, '_>,
    input: Vec<Output<Tagged<N>>>,
    counts: &mut [usize; 4],
    pack: impl Fn(Record) -> (usize, T) + Sync,
) -> Result<Vec<Output<T>>, Error> {
    let workers = input.len();
    let shift = context.configuration.k - PREFIX;
    let mask = (1usize << shift) - 1;
    let profile = std::env::var_os("DGX_POS2_PROFILE").is_some();
    context.charge(counts[N - 1] as u64 * KEYS as u64)?;
    let start = Instant::now();
    let parts = index(&input, shift, context.cancelled)?;
    drop(input);
    if profile {
        eprintln!(
            "pos2_cpu index_{N} seconds={:.3}",
            start.elapsed().as_secs_f64()
        );
    }
    let start = Instant::now();
    let remaining = AtomicUsize::new(context.capacity);
    let result = (0..workers)
        .into_par_iter()
        .map(|worker| {
            let mut out = output()?;
            let mut targets = HashBatch::new(BATCH)?;
            let mut ranges = allocate(BATCH)?;
            let mut lookups = allocate(BATCH)?;
            let mut pairs = Pairs {
                data: allocate(BATCH)?,
                hashes: HashBatch::new(BATCH)?,
                valid: allocate(BATCH)?,
            };
            // Visit the same section concurrently so workers can share
            // the cache footprint of its partner section.
            for part in (worker..PARTS).step_by(workers) {
                // target_from_hash only needs the section from the left info.
                // The partition prefix retains every section bit.
                let section = Record {
                    info: (part as u32) << shift,
                    ..Record::default()
                };
                for rows in parts[part].rows.chunks(BATCH / KEYS) {
                    targets.inputs.clear();
                    for &row in rows {
                        let meta = record(row).meta;
                        for key in 0..KEYS {
                            targets.inputs.push([
                                N as u32,
                                key as u32,
                                meta as u32,
                                (meta >> 32) as u32,
                            ]);
                        }
                    }
                    targets.hash(context, 16)?;
                    // Gather offsets before visiting payloads so independent
                    // random index reads can be in flight together.
                    ranges.clear();
                    lookups.clear();
                    for (i, lanes) in targets.output[..targets.inputs.len()].iter().enumerate() {
                        let target = device::target_from_hash(
                            context.configuration,
                            N as u32,
                            section,
                            (i % KEYS) as u32,
                            lanes[0],
                        );
                        let bucket = (target >> shift) as usize;
                        let slot = target as usize & mask;
                        let offsets = &parts[bucket].offsets;
                        prefetch(&offsets[slot]);
                        lookups.push((bucket, slot));
                    }
                    for &(bucket, slot) in &lookups {
                        let part = &parts[bucket];
                        let first = part.offsets[slot] as usize;
                        let end = part.offsets[slot + 1] as usize;
                        let hits = &part.rows[first..end];
                        prefetch(hits.as_ptr());
                        ranges.push(hits);
                    }
                    for (i, &hits) in ranges.iter().enumerate() {
                        let left = rows[i / KEYS];
                        let a = record(left).meta;
                        for &right in hits {
                            let b = record(right).meta;
                            pairs.data.push((left, right));
                            pairs.hashes.inputs.push([
                                a as u32,
                                (a >> 32) as u32,
                                b as u32,
                                (b >> 32) as u32,
                            ]);
                            if pairs.data.len() == BATCH {
                                pairs.flush(context, &remaining, &mut out, &pack)?;
                            }
                        }
                    }
                }
            }
            pairs.flush(context, &remaining, &mut out, &pack)?;
            Ok::<_, Error>(out)
        })
        .collect::<Result<Vec<_>, _>>()?;
    counts[N] = context.capacity - remaining.load(Ordering::Relaxed);
    if profile {
        eprintln!(
            "pos2_cpu matching_{N} seconds={:.3} entries={}",
            start.elapsed().as_secs_f64(),
            counts[N]
        );
    }
    Ok(result)
}

fn finish(parts: &[Output<u64>], count: usize, cancelled: &AtomicBool) -> Result<Vec<u64>, Error> {
    let mut fragments = allocate(count)?;
    let mut sizes = allocate(PARTS)?;
    for part in 0..PARTS {
        let start = fragments.len();
        for producer in parts {
            for page in producer[part].iter() {
                check_cancelled(cancelled)?;
                fragments.extend_from_slice(page);
            }
        }
        sizes.push(fragments.len() - start);
    }
    // Only the suffixes within each disjoint fragment range need sorting.
    let mut slices = allocate(PARTS)?;
    let mut rest = fragments.as_mut_slice();
    for size in sizes {
        let (slice, tail) = rest.split_at_mut(size);
        rest = tail;
        slices.push(slice);
    }
    slices.into_par_iter().try_for_each(|slice| {
        check_cancelled(cancelled)?;
        slice.sort_unstable();
        check_cancelled(cancelled)
    })?;
    Ok(fragments)
}

pub(super) fn build(
    params: ProofParams,
    context: &Context<'_, '_>,
    workers: usize,
    initial: usize,
) -> Result<CompactPlot, Error> {
    debug_assert_eq!(params.strength(), 2);
    debug_assert!((18..=28).contains(&params.k()));
    let mut counts = [initial, 0, 0, 0];
    let profile = std::env::var_os("DGX_POS2_PROFILE").is_some();
    let start = Instant::now();
    let generated = generate(context, workers, initial, params.is_testnet())?;
    if profile {
        eprintln!(
            "pos2_cpu generation seconds={:.3}",
            start.elapsed().as_secs_f64()
        );
    }
    let shift = context.configuration.k - PREFIX;
    let first = stage(context, generated, &mut counts, |row| {
        (
            (row.info >> shift) as usize,
            Tagged {
                info: row.info,
                data: [row.meta as u32, (row.meta >> 32) as u32],
            },
        )
    })?;
    let second = stage(context, first, &mut counts, |row| {
        (
            (row.info >> shift) as usize,
            Tagged {
                info: row.info,
                data: [row.meta as u32, (row.meta >> 32) as u32, row.x_bits],
            },
        )
    })?;
    let fragments = stage(context, second, &mut counts, |row| {
        (
            (row.fragment >> (2 * context.configuration.k - PREFIX)) as usize,
            row.fragment,
        )
    })?;
    let start = Instant::now();
    let fragments = finish(&fragments, counts[3], context.cancelled)?;
    if profile {
        eprintln!(
            "pos2_cpu sort_3 seconds={:.3}",
            start.elapsed().as_secs_f64()
        );
    }
    Ok(CompactPlot {
        params,
        fragments,
        table_counts: counts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plotting::PlotLimits;
    use std::io::ErrorKind;

    fn compare(params: ProofParams) {
        // Exercise the internal s2 builder at smaller sizes in normal CI.
        let cancelled = AtomicBool::new(false);
        let mut limits = PlotLimits {
            memory_bytes: 0,
            max_entries: 310_000_000,
            max_work: 10_000_000_000,
        };
        let base = CompactPlot::memory_required(params.k(), limits.max_entries).unwrap();
        limits.memory_bytes = base + EXTRA_BYTES - 1;
        let reference = super::super::build(params.clone(), limits, &cancelled).unwrap();
        limits.memory_bytes += 1;
        let candidate = super::super::build(params, limits, &cancelled).unwrap();
        assert_eq!(candidate.params(), reference.params());
        assert_eq!(candidate.table_counts, reference.table_counts);
        assert!(candidate.fragments() == reference.fragments());
    }

    #[test]
    fn bucketed_matches_radix_with_uneven_worker_splits() {
        rayon::ThreadPoolBuilder::new()
            .num_threads(3)
            .build()
            .unwrap()
            .install(|| {
                compare(ProofParams::new([19; 32].into(), 18, 2, true).unwrap());
                compare(ProofParams::for_group([41; 32].into(), 3, 1, 18, 2).unwrap());
            });
    }

    #[test]
    #[ignore = "full K28 CPU equivalence check, run in release mode with at least 16 GiB free"]
    fn k28_bucketed_matches_radix() {
        compare(ProofParams::for_group([7; 32].into(), 0, 0, 28, 2).unwrap());
    }

    #[test]
    fn exact_ranges_preserve_duplicate_keys_and_partial_pages() {
        let mut producers = [output().unwrap(), output().unwrap()];
        for x in 0..=PAGE {
            producers[0][0]
                .push(Tagged {
                    info: 0,
                    data: [x as u32],
                })
                .unwrap();
        }
        producers[1][0].push(Tagged { info: 0, data: [7] }).unwrap();
        producers[1][0].push(Tagged { info: 3, data: [9] }).unwrap();
        let cancelled = AtomicBool::new(false);
        let parts = index(&producers, 2, &cancelled).unwrap();
        let count = PAGE as u32 + 2;
        assert_eq!(parts[0].offsets, [0, count, count, count, count + 1]);
        assert_eq!(parts[0].rows[PAGE..], [[PAGE as u32], [7], [9]]);
        assert_eq!(parts[1].offsets, [0; 5]);
        cancelled.store(true, Ordering::Relaxed);
        assert_eq!(
            index(&producers, 2, &cancelled).err().unwrap().kind(),
            ErrorKind::Interrupted
        );
    }

    #[test]
    fn matching_rejects_a_full_destination() {
        use super::super::{Backend, CpuHasher, config};
        use std::sync::atomic::AtomicU64;
        let params = ProofParams::new([17; 32].into(), 18, 2, false).unwrap();
        let cancelled = AtomicBool::new(false);
        let context = Context {
            configuration: config(&params),
            backend: Backend::Cpu(CpuHasher::new(&params)),
            remaining: AtomicU64::new(10_000_000),
            cancelled: &cancelled,
            capacity: 0,
            batch_size: BATCH,
        };
        let initial = 1 << params.k();
        let input = generate(&context, 1, initial, false).unwrap();
        let mut counts = [initial, 0, 0, 0];
        let err = stage(&context, input, &mut counts, |_| (0, ()))
            .err()
            .unwrap();
        assert_eq!(err.to_string(), "compact table exceeds entry budget");
        assert_eq!(counts[1], 0);
    }

    #[test]
    fn matching_enforces_work_budget() {
        let params = ProofParams::new([17; 32].into(), 18, 2, false).unwrap();
        let limits = PlotLimits {
            memory_bytes: 512 << 20,
            max_entries: 400_000,
            max_work: CompactPlot::minimum_work(&params),
        };
        let cancelled = AtomicBool::new(false);
        let err = super::super::build(params, limits, &cancelled)
            .err()
            .unwrap();
        assert_eq!(err.to_string(), "PoS2 work budget exceeded");
    }
}
