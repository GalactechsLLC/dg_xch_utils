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

// A target currently costs one random offset lookup and a dependent
// payload lookup. Fit the local offsets and most payloads in one line.
// The first table groups eight keys. The later tables group four.
#[repr(C, align(64))]
struct Line {
    ends: u32,
    words: [u32; 15],
}

impl Line {
    // The end for key zero cannot exceed the end for key one.
    const EXTERNAL: u32 = 0x0f;

    const fn width<const N: usize>() -> usize {
        if N == 1 { 8 } else { 4 }
    }

    fn pack<const N: usize>(offsets: &[u32], rows: &[Payload<N>]) -> Self {
        let mut line = Self {
            ends: 0,
            words: [0; 15],
        };
        let first = offsets[0] as usize;
        let end = offsets[Self::width::<N>()] as usize;
        if end - first > 15 / N {
            // Keep full-width offsets into the original rows. No hit
            // limit and no separate allocation for overfull lines.
            line.ends = Self::EXTERNAL;
            line.words[..offsets.len()].copy_from_slice(offsets);
        } else {
            for (key, &offset) in offsets[1..].iter().enumerate() {
                line.ends |= (offset - offsets[0]) << (4 * key);
            }
            let data = rows[first..end].as_flattened();
            line.words[..data.len()].copy_from_slice(data);
        }
        line
    }

    #[inline]
    fn lookup<'a, const N: usize>(
        &'a self,
        key: usize,
        rows: impl FnOnce() -> &'a [Payload<N>],
    ) -> &'a [Payload<N>] {
        let slot = key % Self::width::<N>();
        if self.ends == Self::EXTERNAL {
            let hits = &rows()[self.words[slot] as usize..self.words[slot + 1] as usize];
            prefetch(hits.as_ptr());
            hits
        } else {
            // A leading zero nibble supplies the first start offset.
            let pair = (u64::from(self.ends) << 4) >> (4 * slot);
            let first = (pair & 15) as usize;
            let end = ((pair >> 4) & 15) as usize;
            &self.words.as_chunks::<N>().0[first..end]
        }
    }
}

struct Partition<const N: usize> {
    offsets: Vec<u32>,
    rows: Vec<Payload<N>>,
}

// A contiguous directory avoids a second address lookup per prefetch.
// Linux can optionally coalesce its pages without changing the host policy.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn hint_lines(lines: &mut [std::mem::MaybeUninit<Line>]) {
    use std::ffi::{c_int, c_void};
    unsafe extern "C" {
        fn madvise(addr: *mut c_void, length: usize, advice: c_int) -> c_int;
    }
    const MADV_HUGEPAGE: c_int = 14;
    const CHUNK: usize = 2 << 20;
    let start = lines.as_mut_ptr().cast::<u8>();
    let skip = start.align_offset(CHUNK);
    let length = std::mem::size_of_val(lines).saturating_sub(skip) / CHUNK * CHUNK;
    if length > 0 {
        // SAFETY: the range contains only complete 2 MiB chunks owned
        // by this Vec. MADV_HUGEPAGE is advisory and never discards data.
        unsafe {
            madvise(start.add(skip).cast(), length, MADV_HUGEPAGE);
        }
    }
}

fn pack_lines<const N: usize>(
    parts: &mut [Partition<N>],
    cancelled: &AtomicBool,
) -> Result<Vec<Line>, Error> {
    let width = Line::width::<N>();
    let per_part = (parts[0].offsets.len() - 1) / width;
    let count = per_part * parts.len();
    let mut lines = allocate::<Line>(count)?;
    let spare = &mut lines.spare_capacity_mut()[..count];
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    hint_lines(spare);
    spare
        .par_chunks_exact_mut(per_part)
        .zip_eq(parts.par_iter_mut())
        .try_for_each(|(chunk, part)| -> Result<(), Error> {
            check_cancelled(cancelled)?;
            for (i, destination) in chunk.iter_mut().enumerate() {
                let slot = i * width;
                destination.write(Line::pack(&part.offsets[slot..=slot + width], &part.rows));
            }
            part.offsets = Vec::new();
            Ok(())
        })?;
    // SAFETY: count is a multiple of per_part and each slot in every
    // chunk was initialized before successful completion of try_for_each.
    unsafe {
        lines.set_len(count);
    }
    Ok(lines)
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
    // The input lanes already carry both metadata values. Only table
    // three needs additional x bits for the surviving pairs.
    x_bits: Vec<(u32, u32)>,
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
        if self.hashes.inputs.is_empty() {
            return Ok(());
        }
        context.charge(self.hashes.inputs.len() as u64)?;
        self.hashes.hash(context, 16)?;
        for (i, (&[a, b, c, d], &lanes)) in self
            .hashes
            .inputs
            .iter()
            .zip(&self.hashes.output)
            .enumerate()
        {
            let (x, y) = if N == 3 { self.x_bits[i] } else { (0, 0) };
            let result = device::pair_fields_from_hash(
                context.configuration,
                N as u32,
                record([a, b, x]),
                record([c, d, y]),
                lanes,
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
        self.x_bits.clear();
        self.hashes.inputs.clear();
        Ok(())
    }
}

fn stage<const CACHED: bool, const N: usize, T: Send>(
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
    let mut parts = index(&input, shift, context.cancelled)?;
    drop(input);
    let lines = if CACHED {
        pack_lines(&mut parts, context.cancelled)?
    } else {
        Vec::new()
    };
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
            let mut pairs = Pairs::<N, _> {
                x_bits: allocate(if N == 3 { BATCH } else { 0 })?,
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
                        let a = meta as u32;
                        let b = (meta >> 32) as u32;
                        targets.inputs.extend_from_slice(&[
                            [N as u32, 0, a, b],
                            [N as u32, 1, a, b],
                            [N as u32, 2, a, b],
                            [N as u32, 3, a, b],
                        ]);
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
                        if CACHED {
                            prefetch(&lines[target as usize / Line::width::<N>()]);
                        } else {
                            prefetch(
                                &parts[(target >> shift) as usize].offsets[target as usize & mask],
                            );
                        }
                        lookups.push(target);
                    }
                    for &target in &lookups {
                        let bucket = (target >> shift) as usize;
                        if CACHED {
                            let line = &lines[target as usize / Line::width::<N>()];
                            ranges.push(line.lookup(target as usize, || &parts[bucket].rows));
                        } else {
                            let slot = target as usize & mask;
                            let part = &parts[bucket];
                            let first = part.offsets[slot] as usize;
                            let end = part.offsets[slot + 1] as usize;
                            let hits = &part.rows[first..end];
                            prefetch(hits.as_ptr());
                            ranges.push(hits);
                        }
                    }
                    for (i, &hits) in ranges.iter().enumerate() {
                        let left = rows[i / KEYS];
                        let a = record(left).meta;
                        for &right in hits {
                            let b = record(right).meta;
                            if N == 3 {
                                pairs.x_bits.push((left[2], right[2]));
                            }
                            pairs.hashes.inputs.push([
                                a as u32,
                                (a >> 32) as u32,
                                b as u32,
                                (b >> 32) as u32,
                            ]);
                            if pairs.hashes.inputs.len() == BATCH {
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

// Lines are built after dropping the incoming tagged pages. At most
// 16 bytes per key coexist with 12 bytes per row and 4-byte offsets
// during conversion. Matching peaks at T2 with 16 bytes per key,
// 8 per input row and 16 per output row. The preflight budgets 32
// bytes per capacity row, so reserve 8 more per key for this variant.
pub(super) fn build(
    params: ProofParams,
    context: &Context<'_, '_>,
    workers: usize,
    initial: usize,
    headroom: u64,
) -> Result<CompactPlot, Error> {
    if headroom >= EXTRA_BYTES + 8 * initial as u64 {
        build_inner::<true>(params, context, workers, initial)
    } else {
        build_inner::<false>(params, context, workers, initial)
    }
}

fn build_inner<const CACHED: bool>(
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
    let first = stage::<CACHED, _, _>(context, generated, &mut counts, |row| {
        (
            (row.info >> shift) as usize,
            Tagged {
                info: row.info,
                data: [row.meta as u32, (row.meta >> 32) as u32],
            },
        )
    })?;
    let second = stage::<CACHED, _, _>(context, first, &mut counts, |row| {
        (
            (row.info >> shift) as usize,
            Tagged {
                info: row.info,
                data: [row.meta as u32, (row.meta >> 32) as u32, row.x_bits],
            },
        )
    })?;
    let fragments = stage::<CACHED, _, _>(context, second, &mut counts, |row| {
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
        let cached = base + EXTRA_BYTES + 8 * (1u64 << params.k());
        // Keep coverage of the lower-memory bucket layout in normal CI.
        // The ignored K28 test compares just the radix and cached outputs.
        if params.k() < 28 {
            for budget in [base + EXTRA_BYTES, cached - 1] {
                limits.memory_bytes = budget;
                let bucketed = super::super::build(params.clone(), limits, &cancelled).unwrap();
                assert_eq!(bucketed.params(), reference.params());
                assert_eq!(bucketed.table_counts, reference.table_counts);
                assert!(bucketed.fragments() == reference.fragments());
            }
        }
        limits.memory_bytes = cached;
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
    fn cache_lines_include_every_payload_and_preserve_overflow() {
        fn check<const N: usize>(offsets: &[u32], external: bool) {
            let rows: Vec<Payload<N>> = (0..*offsets.last().unwrap()).map(|i| [i; N]).collect();
            let line = Line::pack(offsets, &rows);
            assert_eq!(line.ends == Line::EXTERNAL, external);
            for (slot, bounds) in offsets.windows(2).enumerate() {
                let expected = &rows[bounds[0] as usize..bounds[1] as usize];
                assert_eq!(line.lookup(slot + Line::width::<N>(), || &rows), expected);
            }
        }
        assert_eq!(size_of::<Line>(), 64);
        check::<1>(&[2, 17, 17, 17, 17, 17, 17, 17, 17], false);
        check::<1>(&[2, 2, 2, 2, 2, 2, 2, 2, 18], true);
        check::<2>(&[1, 2, 3, 3, 8], false);
        check::<2>(&[1, 2, 3, 3, 9], true);
        check::<3>(&[3, 3, 3, 8, 8], false);
        check::<3>(&[3, 3, 3, 1028, 1028], true);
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
        let err = stage::<true, _, _>(&context, input, &mut counts, |_| (0, ()))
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
