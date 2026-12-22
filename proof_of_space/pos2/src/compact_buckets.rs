//! CPU-only K28 strength-2 plotting. Partition by the high bits as rows
//! are produced. Each partition builds its own dense, exact-match index.
//! The only globally ordered result the writer needs is the final fragments.
use super::{CompactPlot, Context, HashBatch, MAX_WORKERS};
use crate::compute::{allocate, check_cancelled};
use crate::device::{self, Record};
use crate::params::ProofParams;
use rayon::prelude::*;
use std::io::Error;
use std::mem::MaybeUninit;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Instant;

// Strength 2 always has four targets per row. An 11-bit prefix keeps
// each K28 offset array at 512 KiB and includes both section bits.
const PREFIX: u32 = 11;
const PARTS: usize = 1 << PREFIX;
// Keep each slab at 2^18 rows and the total allowance for tails fixed.
const PAGE: usize = (1 << 18) / PARTS;
const KEYS: usize = 4;
// K28 and the smaller equivalence fixtures have two section bits.
const PARTS_PER_SECTION: usize = PARTS / 4;
const BATCH: usize = 256;
// Keep independent directory probes and their input/output lanes close
// enough to stay in L1 while still filling the larger pair batches.
const TARGET_BATCH: usize = 128;
const QUERY_BINS: usize = 512;

#[inline]
fn prefetch<T>(_address: *const T) {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::{_MM_HINT_NTA, _mm_prefetch};
        // Directory entries are random, single-use reads. Avoid evicting
        // the shared occupancy bitmap from the last-level cache.
        // SAFETY: x86-64 includes SSE. This is only a cache hint for
        // the following lookup and never dereferences the pointer.
        unsafe { _mm_prefetch::<_MM_HINT_NTA>(_address.cast()) }
    }
}

// Per live row, at most 16 bytes of tagged pages + 12 bytes of indexed
// payload + 4 bytes of offsets. The preflight already budgets 32 bytes
// per entry and capacity >= 2^k. Allow one partial page per partition
// and one partial slab per worker, plus descriptors and batch buffers.
// Smaller budgets keep the existing variable-width radix path.
const EXTRA_BYTES: u64 = (MAX_WORKERS * (PARTS + SLAB_PAGES) * PAGE * 16) as u64 + 64 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(super) enum Layout {
    Radix,
    Partitioned,
    Cached,
}

// At the T2 peak, input payloads plus tagged output cost 24 bytes per
// capacity row. Lines take 16 bytes per key and the bitmap one bit.
// The base already covers 32 bytes per capacity row, capacity >= keys.
fn cached_headroom(keys: usize) -> u64 {
    EXTRA_BYTES + 8 * keys as u64 + keys as u64 / 8
}

pub(super) fn layout(initial: usize, headroom: u64, accelerated: bool) -> Layout {
    if accelerated || headroom < EXTRA_BYTES {
        Layout::Radix
    } else if headroom < cached_headroom(initial) {
        Layout::Partitioned
    } else {
        Layout::Cached
    }
}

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

// The table shares one contiguous allocation. A worker takes exclusive
// ownership of a fresh slab only when its last slab has no pages left.
const SLAB_PAGES: usize = PARTS;
const SLAB_ROWS: usize = SLAB_PAGES * PAGE;
type Slab<T> = [MaybeUninit<T>; SLAB_ROWS];
type Slabs<'a, T> = Mutex<std::iter::Enumerate<std::slice::IterMut<'a, Slab<T>>>>;

#[derive(Default)]
struct Pages {
    ids: Vec<u32>,
    tail_len: usize,
}

struct Output<T> {
    rows: Vec<MaybeUninit<T>>,
    producers: Vec<Vec<Pages>>,
}

struct Writer<'pool, 'arena, T> {
    slabs: &'pool Slabs<'arena, T>,
    slab: &'arena mut [MaybeUninit<T>],
    tails: Vec<&'arena mut [MaybeUninit<T>]>,
    parts: Vec<Pages>,
    next_page: usize,
}

fn produce<T: Copy + Send>(
    workers: usize,
    capacity: usize,
    fill: impl Fn(usize, &mut Writer<'_, '_, T>) -> Result<(), Error> + Sync,
) -> Result<Output<T>, Error> {
    with_writers(workers, capacity, |writers| {
        writers
            .par_iter_mut()
            .enumerate()
            .try_for_each(|(i, writer)| fill(i, writer))
    })
}

fn with_writers<T: Copy + Send>(
    workers: usize,
    capacity: usize,
    fill: impl FnOnce(&mut [Writer<'_, '_, T>]) -> Result<(), Error>,
) -> Result<Output<T>, Error> {
    // At most one short page per worker and partition and one short
    // slab per worker. Round down to whole slabs, since every allocation
    // is a whole slab. No worker is limited to an equal share of the rows.
    let slots = capacity
        .checked_add(workers * (PARTS * PAGE + SLAB_ROWS))
        .ok_or_else(|| Error::other("PoS2 arena size overflow"))?;
    let slots = slots / SLAB_ROWS * SLAB_ROWS;
    let mut rows = allocate(slots)?;
    rows.resize_with(slots, MaybeUninit::uninit);
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    hint_pages(&mut rows);
    let (whole, tail) = rows.as_chunks_mut::<SLAB_ROWS>();
    debug_assert!(tail.is_empty());
    let slabs = Mutex::new(whole.iter_mut().enumerate());
    // A writer owns the same disjoint page tails across parallel passes.
    let mut writers = allocate(workers)?;
    for _ in 0..workers {
        let mut parts = allocate(PARTS)?;
        parts.resize_with(PARTS, Pages::default);
        let mut tails = allocate::<&mut [MaybeUninit<T>]>(PARTS)?;
        tails.resize_with(PARTS, || &mut []);
        writers.push(Writer {
            slabs: &slabs,
            slab: &mut [],
            tails,
            parts,
            next_page: 0,
        });
    }
    fill(&mut writers)?;
    let producers = writers
        .into_iter()
        .map(|mut writer| {
            for (pages, tail) in writer.parts.iter_mut().zip(writer.tails) {
                if !pages.ids.is_empty() {
                    pages.tail_len = PAGE - tail.len();
                }
            }
            writer.parts
        })
        .collect();
    Ok(Output { rows, producers })
}

impl<T: Copy> Writer<'_, '_, T> {
    #[cold]
    #[inline(never)]
    fn refill(&mut self, part: usize) -> Result<(), Error> {
        let tail = &mut self.tails[part];
        if self.slab.is_empty() {
            let (index, slab) = self
                .slabs
                .lock()
                .map_err(|_| Error::other("PoS2 arena lock poisoned"))?
                .next()
                .ok_or_else(|| Error::other("PoS2 arena exhausted"))?;
            self.slab = slab;
            self.next_page = index * SLAB_PAGES;
        }
        let ids = &mut self.parts[part].ids;
        ids.try_reserve(1)
            .map_err(|_| Error::other("PoS2 page allocation failed"))?;
        ids.push(u32::try_from(self.next_page).map_err(|_| Error::other("too many PoS2 pages"))?);
        *tail = self
            .slab
            .split_off_mut(..PAGE)
            .expect("whole pages per slab");
        self.next_page += 1;
        Ok(())
    }

    #[inline(always)]
    fn push(&mut self, part: usize, row: T) -> Result<(), Error> {
        if self.tails[part].is_empty() {
            self.refill(part)?;
        }
        self.tails[part]
            .split_off_first_mut()
            .expect("nonempty page")
            .write(row);
        Ok(())
    }
}

impl<T> Output<T> {
    fn part_len(&self, part: usize) -> usize {
        self.producers
            .iter()
            .map(|producer| {
                let pages = &producer[part];
                pages.ids.len().saturating_sub(1) * PAGE + pages.tail_len
            })
            .sum()
    }

    fn pages(&self, part: usize) -> impl Iterator<Item = &[T]> + Clone {
        self.producers.iter().flat_map(move |producer| {
            let pages = &producer[part];
            pages.ids.iter().enumerate().map(move |(i, &page)| {
                let len = if i + 1 == pages.ids.len() {
                    pages.tail_len
                } else {
                    PAGE
                };
                let first = page as usize * PAGE;
                // SAFETY: Writers own disjoint slabs and consume each page in
                // order. All but the final page are full. After the join,
                // tail_len excludes exactly the final uninitialized suffix.
                unsafe { self.rows[first..first + len].assume_init_ref() }
            })
        })
    }
}

// Store offsets and common payloads in one cache line for eight T1 keys
// or four T2/T3 keys.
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

    fn pack<const N: usize>(offsets: &[u32], rows: &[Payload<N>], base: u32) -> Self {
        let mut line = Self {
            ends: 0,
            words: [0; 15],
        };
        let first = (offsets[0] - base) as usize;
        let end = (offsets[Self::width::<N>()] - base) as usize;
        if N > 1 && end - first > 15 / N {
            // T2 and T3 have four keys. The low nibbles give the inline
            // ends. A nonzero high nibble points at two full-width offsets
            // in the tail of words. Spill whole keys so each lookup can
            // still return a single contiguous slice.
            let mut inline = 0;
            let mut tail = line.words.len();
            for key in 0..4 {
                let start = (offsets[key] - base) as usize;
                let stop = (offsets[key + 1] - base) as usize;
                let next = inline + (stop - start);
                // Reserve two words for every remaining key. At most
                // four spills can occur, so the tail never reaches zero.
                if next * N + 2 * (3 - key) <= tail {
                    line.words[inline * N..next * N]
                        .copy_from_slice(rows[start..stop].as_flattened());
                    inline = next;
                } else {
                    tail -= 2;
                    line.words[tail] = offsets[key];
                    line.words[tail + 1] = offsets[key + 1];
                    line.ends |= (tail as u32) << (16 + 4 * key);
                }
                line.ends |= (inline as u32) << (4 * key);
            }
        } else if end - first > 15 / N {
            // Keep full-width offsets into the original rows. No hit
            // limit and no separate allocation for overfull lines.
            line.ends = Self::EXTERNAL;
            line.words[..offsets.len()].copy_from_slice(offsets);
        } else {
            for (key, &offset) in offsets[1..].iter().enumerate() {
                line.ends |= (offset - offsets[0]) << (4 * key);
            }
            // A fixed-size copy avoids a variable-length memcpy for every
            // short run. Only copy padding from initialized rows. The last
            // few lines may have less than 15 words left.
            let data = &rows.as_flattened()[first * N..];
            if let Some(words) = data.first_chunk::<15>() {
                line.words = *words;
            } else {
                line.words[..data.len()].copy_from_slice(data);
            }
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
        // A leading zero nibble supplies the first start offset. The
        // same shift selects the spill pointer in bits 20..24.
        let pair = (u64::from(self.ends) << 4) >> (4 * slot);
        let spill = ((pair >> 20) & 15) as usize;
        let external = if N > 1 {
            spill != 0
        } else {
            self.ends == Self::EXTERNAL
        };
        if external {
            let offset = if N > 1 { spill } else { slot };
            let hits = &rows()[self.words[offset] as usize..self.words[offset + 1] as usize];
            prefetch(hits.as_ptr());
            hits
        } else {
            let first = (pair & 15) as usize;
            let end = ((pair >> 4) & 15) as usize;
            &self.words.as_chunks::<N>().0[first..end]
        }
    }
}

struct Index<const N: usize> {
    starts: Vec<usize>,
    offsets: Vec<u32>,
    rows: Vec<Payload<N>>,
    lines: Vec<Line>,
    occupied: Vec<u64>,
}

// Linux can coalesce complete 2 MiB spans of the arena, index and directory
// without changing the host policy.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn hint_pages<T>(lines: &mut [std::mem::MaybeUninit<T>]) {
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

// One bit per key lets both layouts skip empty targets before reading the index.
fn occupancy(keys: usize) -> Result<Vec<u64>, Error> {
    let mut words = allocate(keys / 64)?;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    hint_pages(words.spare_capacity_mut());
    words.resize(keys / 64, 0);
    Ok(words)
}

fn mark_keys(occupied: &mut [u64], offsets: &[u32]) {
    for (i, word) in occupied.iter_mut().enumerate() {
        let i = i * 64;
        let offsets = &offsets[i..=i + 64];
        let mut mask = 0u64;
        for j in 0..64 {
            mask |= u64::from(offsets[j] != offsets[j + 1]) << j;
        }
        *word = mask;
    }
}

fn partition_occupancy(offsets: &[u32], cancelled: &AtomicBool) -> Result<Vec<u64>, Error> {
    let mut occupied = occupancy(offsets.len() - 1)?;
    let words = (occupied.len() / PARTS).max(1);
    occupied.par_chunks_mut(words).enumerate().try_for_each(
        |(part, bits)| -> Result<(), Error> {
            check_cancelled(cancelled)?;
            mark_keys(bits, &offsets[part * words * 64..]);
            Ok(())
        },
    )?;
    Ok(occupied)
}

fn pack_partition<const N: usize>(
    lines: &mut [MaybeUninit<Line>],
    bits: &mut [u64],
    offsets: &[u32],
    rows: &[Payload<N>],
    base: u32,
) {
    let width = Line::width::<N>();
    mark_keys(bits, offsets);
    for (i, destination) in lines.iter_mut().enumerate() {
        let slot = i * width;
        destination.write(Line::pack(&offsets[slot..=slot + width], rows, base));
    }
}

fn pack_lines<const N: usize>(
    index: &Index<N>,
    cancelled: &AtomicBool,
) -> Result<(Vec<Line>, Vec<u64>), Error> {
    let width = Line::width::<N>();
    let per_part = (index.offsets.len() - 1) / (width * PARTS);
    let count = per_part * PARTS;
    let mut occupied = occupancy(count * width)?;
    let mut lines = allocate::<Line>(count)?;
    let spare = &mut lines.spare_capacity_mut()[..count];
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    hint_pages(spare);
    spare
        .par_chunks_exact_mut(per_part)
        .zip_eq(occupied.par_chunks_exact_mut(per_part * width / 64))
        .enumerate()
        .try_for_each(|(part, (chunk, bits))| -> Result<(), Error> {
            check_cancelled(cancelled)?;
            let slot = part * per_part * width;
            pack_partition(
                chunk,
                bits,
                &index.offsets[slot..=slot + per_part * width],
                &index.rows,
                0,
            );
            Ok(())
        })?;
    // SAFETY: count is a multiple of per_part and each slot in every
    // chunk was initialized before successful completion of try_for_each.
    unsafe {
        lines.set_len(count);
    }
    Ok((lines, occupied))
}

fn scatter<const N: usize>(
    input: &Output<Tagged<N>>,
    part: usize,
    base: u32,
    cursors: &mut [MaybeUninit<u32>],
    slots: &mut [MaybeUninit<Payload<N>>],
    cancelled: &AtomicBool,
) -> Result<(), Error> {
    check_cancelled(cancelled)?;
    cursors.fill(MaybeUninit::new(0));
    // SAFETY: fill initialized every cursor.
    let cursors = unsafe { cursors.assume_init_mut() };
    let mask = cursors.len() - 1;
    let pages = input.pages(part);
    for page in pages.clone() {
        check_cancelled(cancelled)?;
        for row in page {
            cursors[row.info as usize & mask] += 1;
        }
    }
    let mut pos = base;
    for cursor in &mut *cursors {
        let hits = *cursor;
        *cursor = pos;
        pos += hits;
    }
    assert_eq!((pos - base) as usize, slots.len());
    for page in pages {
        check_cancelled(cancelled)?;
        for row in page {
            let cursor = &mut cursors[row.info as usize & mask];
            slots[(*cursor - base) as usize].write(row.data);
            *cursor += 1;
        }
    }
    Ok(())
}

fn index<const N: usize>(
    input: &Output<Tagged<N>>,
    shift: u32,
    pack_now: bool,
    cancelled: &AtomicBool,
) -> Result<Index<N>, Error> {
    let width = 1usize << shift;
    let mut starts = allocate(PARTS + 1)?;
    starts.push(0);
    for part in 0..PARTS {
        check_cancelled(cancelled)?;
        starts.push(starts[part] + input.part_len(part));
    }
    // Use global positions so overflow lines can directly address rows.
    // Both large arrays are contiguous and first touched by their owners.
    let count = starts[PARTS];
    let keys = width * PARTS;
    let mut rows = allocate::<Payload<N>>(count)?;
    let mut offsets = Vec::new();
    let mut lines = Vec::new();
    let mut occupied = Vec::new();
    let mut rest = &mut rows.spare_capacity_mut()[..count];
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    hint_pages(rest);
    let mut slices = allocate(PARTS)?;
    for pair in starts.windows(2) {
        let (slice, tail) = rest.split_at_mut(pair[1] - pair[0]);
        slices.push(slice);
        rest = tail;
    }
    assert!(rest.is_empty());
    if pack_now {
        let per_part = width / Line::width::<N>();
        let line_count = per_part * PARTS;
        lines = allocate::<Line>(line_count)?;
        let spare = &mut lines.spare_capacity_mut()[..line_count];
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        hint_pages(spare);
        // At most one cursor array per producer even in a larger Rayon pool.
        let group = PARTS.div_ceil(input.producers.len());
        occupied = occupancy(keys)?;
        let words = width / 64;
        spare
            .par_chunks_mut(group * per_part)
            .zip_eq(slices.par_chunks_mut(group))
            .zip_eq(occupied.par_chunks_mut(group * words))
            .enumerate()
            .try_for_each(
                |(worker, ((dest, partitions), bits))| -> Result<(), Error> {
                    let mut scratch = allocate::<u32>(width + 1)?;
                    let offsets = &mut scratch.spare_capacity_mut()[..=width];
                    for (i, slots) in partitions.iter_mut().enumerate() {
                        let part = worker * group + i;
                        let base = starts[part] as u32;
                        offsets[0].write(base);
                        scatter(input, part, base, &mut offsets[1..], slots, cancelled)?;
                        // SAFETY: scatter filled every slot and cursor from the
                        // same immutable pages. The leading offset was set above.
                        let (offsets, payload) =
                            unsafe { (offsets.assume_init_ref(), slots.assume_init_ref()) };
                        pack_partition(
                            &mut dest[i * per_part..(i + 1) * per_part],
                            &mut bits[i * words..(i + 1) * words],
                            offsets,
                            payload,
                            base,
                        );
                    }
                    Ok(())
                },
            )?;
        // SAFETY: every partition initialized exactly per_part lines.
        unsafe { lines.set_len(line_count) };
    } else {
        offsets = allocate::<u32>(keys + 1)?;
        let spare = &mut offsets.spare_capacity_mut()[..=keys];
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        hint_pages(spare);
        spare[0].write(0);
        spare[1..]
            .par_chunks_exact_mut(width)
            .zip_eq(slices)
            .enumerate()
            .try_for_each(|(part, (cursors, slots))| {
                scatter(input, part, starts[part] as u32, cursors, slots, cancelled)
            })?;
        // SAFETY: scatter initialized all cursors after the leading zero.
        unsafe { offsets.set_len(keys + 1) };
    }
    // SAFETY: Each partition has a disjoint slice of the exact length
    // counted above. Immutable pages supply exactly as many writes to
    // each key's range as counted in the first pass. Each final cursor
    // is the inclusive prefix sum, preceded by the initial zero.
    unsafe { rows.set_len(count) };
    Ok(Index {
        starts,
        rows,
        offsets,
        lines,
        occupied,
    })
}

fn generate(
    context: &Context<'_, '_>,
    workers: usize,
    initial: usize,
    testnet: bool,
) -> Result<Output<Tagged<1>>, Error> {
    let chunk = initial.div_ceil(workers);
    produce(workers, initial, |worker, parts| {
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
                parts.push(
                    (info >> (context.configuration.k - PREFIX)) as usize,
                    Tagged { info, data: [x] },
                )?;
            }
        }
        Ok(())
    })
}

struct Pairs<const N: usize, T> {
    valid: Vec<(usize, T)>,
    // The input lanes already carry both metadata values. Only table
    // three needs additional x bits for the surviving pairs.
    x_bits: Vec<(u32, u32)>,
    hashes: HashBatch,
}

impl<const N: usize, T: Copy> Pairs<N, T> {
    fn new() -> Result<Self, Error> {
        Ok(Self {
            x_bits: allocate(if N == 3 { BATCH } else { 0 })?,
            hashes: HashBatch::new(BATCH)?,
            valid: allocate(BATCH)?,
        })
    }

    #[inline]
    fn extend(
        &mut self,
        left: Payload<N>,
        hits: &[Payload<N>],
        context: &Context<'_, '_>,
        remaining: &AtomicUsize,
        out: &mut Writer<'_, '_, T>,
        pack: &impl Fn(Record) -> (usize, T),
    ) -> Result<(), Error> {
        let a = record(left).meta;
        for &right in hits {
            let b = record(right).meta;
            if N == 3 {
                self.x_bits.push((left[2], right[2]));
            }
            self.hashes
                .inputs
                .push([a as u32, (a >> 32) as u32, b as u32, (b >> 32) as u32]);
            if self.hashes.inputs.len() == BATCH {
                self.flush(context, remaining, out, pack)?;
            }
        }
        Ok(())
    }

    fn flush(
        &mut self,
        context: &Context<'_, '_>,
        remaining: &AtomicUsize,
        output: &mut Writer<'_, '_, T>,
        pack: &impl Fn(Record) -> (usize, T),
    ) -> Result<(), Error> {
        if self.hashes.inputs.is_empty() {
            return Ok(());
        }
        context.charge(self.hashes.inputs.len() as u64)?;
        self.hashes.hash(context, 16)?;
        // All three strength-2 stages select the low two bits of lane 3.
        // Read pair metadata only for survivors, in original input order.
        for (chunk, hashes) in self.hashes.output[..self.hashes.inputs.len()]
            .chunks(16)
            .enumerate()
        {
            let select = |mask, (bit, lanes): (usize, &[u32; 4])| {
                mask | (u32::from(lanes[3] & 3 == 0) << bit)
            };
            let mut mask = if let Some(full) = hashes.first_chunk::<16>() {
                full.iter().enumerate().fold(0u32, select)
            } else {
                hashes.iter().enumerate().fold(0u32, select)
            };
            while mask != 0 {
                let bit = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                let i = chunk * 16 + bit;
                let result = if N == 3 {
                    // The survivor mask already tested validity. Only the fragment
                    // is retained by the last stage, so skip rebuilding metadata.
                    let (x, y) = self.x_bits[i];
                    let config = context.configuration;
                    let input = (u64::from(x) << config.k) | u64::from(y);
                    let fragment = if config.k == 28 {
                        device::fragment(device::Config { k: 28, ..config }, input)
                    } else {
                        device::fragment(config, input)
                    };
                    Record {
                        fragment,
                        ..Record::default()
                    }
                } else {
                    let [a, b, c, d] = self.hashes.inputs[i];
                    device::pair_fields_from_hash(
                        context.configuration,
                        N as u32,
                        record([a, b]),
                        record([c, d]),
                        hashes[bit],
                    )
                };
                self.valid.push(pack(result));
            }
        }
        remaining
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                n.checked_sub(self.valid.len())
            })
            .map_err(|_| Error::other("compact table exceeds entry budget"))?;
        for (part, row) in self.valid.drain(..) {
            output.push(part, row)?;
        }
        self.x_bits.clear();
        self.hashes.inputs.clear();
        Ok(())
    }
}

// Order jobs by section, target key, then left partition. Adjacent
// workers share one sixteenth of the target bitmap (2 MiB at K28).
fn partition_job(job: usize) -> (usize, u32) {
    let group = job / PARTS_PER_SECTION;
    let section = group / KEYS;
    let key = group % KEYS;
    (
        section * PARTS_PER_SECTION + job % PARTS_PER_SECTION,
        key as u32,
    )
}

// T3 packs four keys per line. Fusing scatter and packing keeps the
// original arena alive alongside the 12-byte payload, 16-byte directory
// entries and one occupancy bit per key. Budget using the actual T2 count.
fn fused_t3_bytes(arena: usize, rows: usize, keys: usize, workers: usize) -> u64 {
    let cursors = workers * (keys / PARTS + 1) * size_of::<u32>();
    let directory =
        (keys / Line::width::<3>()) as u64 * size_of::<Line>() as u64 + (keys / 8) as u64;
    (arena as u64) * size_of::<Tagged<3>>() as u64
        + (rows as u64) * size_of::<Payload<3>>() as u64
        + directory
        + cursors as u64
        + crate::compute::SCRATCH_BYTES
        + 64 * 1024 * 1024
}

// The tightest stage is T2. Payloads, offsets and output occupy at most
// 28 of the 32 bytes reserved per key. Allow 12 bytes per query, including
// page/slab tails, plus the bitmap. T3 has 8 bytes spare for 16-byte queries.
fn query_bins_fit(keys: usize, workers: usize) -> bool {
    let tail_rows = (PARTS * PAGE + SLAB_ROWS) as u64;
    let unused_tails = (MAX_WORKERS - workers) as u64 * tail_rows * 16;
    let keys = keys as u64;
    let queries = keys / 4 + workers as u64 * tail_rows;
    queries * 12 + keys / 8 <= 4 * keys + unused_tails
}

// A section and key select a band of 2^24 targets at K28. Queue only
// nonempty targets, grouping them into bins of 32,768 consecutive keys.
fn collect_queries<const N: usize>(
    context: &Context<'_, '_>,
    workers: usize,
    rows: &[Payload<N>],
    occupied: &[u64],
    section: Record,
    key: u32,
) -> Result<Output<Tagged<N>>, Error> {
    const JOB: usize = 8192;
    let bits = context.configuration.k - 4;
    let mask = (1u32 << bits) - 1;
    let shift = bits - QUERY_BINS.trailing_zeros();
    let base = device::target_from_hash(context.configuration, N as u32, section, key, 0);
    let next = AtomicUsize::new(0);
    produce(workers, rows.len(), |_, out| {
        let mut targets = HashBatch::new(BATCH)?;
        let mut selected = [(0u32, 0usize); BATCH];
        loop {
            let start = next.fetch_add(JOB, Ordering::Relaxed);
            if start >= rows.len() {
                return Ok(());
            }
            for batch in rows[start..rows.len().min(start + JOB)].chunks(BATCH) {
                targets.inputs.clear();
                for &row in batch {
                    let meta = record(row).meta;
                    targets
                        .inputs
                        .push([N as u32, key, meta as u32, (meta >> 32) as u32]);
                }
                targets.hash(context, 16)?;
                let mut n = 0;
                for (i, lanes) in targets.output[..batch.len()].iter().enumerate() {
                    let target = base | (lanes[0] & mask);
                    selected[n] = (target, i);
                    n += ((occupied[target as usize / 64] >> (target % 64)) & 1) as usize;
                }
                for &(info, i) in &selected[..n] {
                    let bin = ((info & mask) >> shift) as usize;
                    out.push(
                        bin,
                        Tagged {
                            info,
                            data: batch[i],
                        },
                    )?;
                }
            }
        }
    })
}

fn match_bins<const N: usize, T: Send + Copy>(
    context: &Context<'_, '_>,
    index: &Index<N>,
    writers: &mut [Writer<'_, '_, T>],
    remaining: &AtomicUsize,
    pack: &(impl Fn(Record) -> (usize, T) + Sync),
) -> Result<(), Error> {
    // Bound temporary storage even if one section contains most of the rows.
    let section_bits = context.configuration.k - 2;
    for section in 0..4 {
        let first = index.starts[section * PARTS_PER_SECTION];
        let end = index.starts[(section + 1) * PARTS_PER_SECTION];
        let left = Record {
            info: (section as u32) << section_bits,
            ..Record::default()
        };
        for key in 0..KEYS as u32 {
            for rows in index.rows[first..end].chunks(1usize << section_bits) {
                let queries =
                    collect_queries(context, writers.len(), rows, &index.occupied, left, key)?;
                let next = AtomicUsize::new(0);
                writers.par_iter_mut().try_for_each(|out| {
                    let mut pairs = Pairs::<N, T>::new()?;
                    loop {
                        let bin = next.fetch_add(1, Ordering::Relaxed);
                        if bin >= QUERY_BINS {
                            break;
                        }
                        check_cancelled(context.cancelled)?;
                        for page in queries.pages(bin) {
                            for query in page {
                                let i = query.info as usize;
                                let first = index.offsets[i] as usize;
                                let end = index.offsets[i + 1] as usize;
                                pairs.extend(
                                    query.data,
                                    &index.rows[first..end],
                                    context,
                                    remaining,
                                    out,
                                    pack,
                                )?;
                            }
                        }
                    }
                    pairs.flush(context, remaining, out, pack)
                })?;
            }
        }
    }
    Ok(())
}

fn stage<const CACHED: bool, const N: usize, T: Send + Copy>(
    context: &Context<'_, '_>,
    input: Output<Tagged<N>>,
    counts: &mut [usize; 4],
    pack: impl Fn(Record) -> (usize, T) + Sync,
) -> Result<Output<T>, Error> {
    // The input arena belongs to the preceding stage. Query buffers and
    // output writers use the width of this stage's matching pool.
    let workers = context
        .matching_pool
        .map_or_else(
            rayon::current_num_threads,
            rayon::ThreadPool::current_num_threads,
        )
        .min(MAX_WORKERS);
    let shift = context.configuration.k - PREFIX;

    let profile = std::env::var_os("DGX_POS2_PROFILE").is_some();
    context.charge(counts[N - 1] as u64 * KEYS as u64)?;
    let start = Instant::now();
    // T1/T2 fit in the cached layout by construction. When T3 does not,
    // release the original arena before allocating its full directory.
    let fuse = CACHED
        && (N != 3
            || fused_t3_bytes(
                input.rows.capacity(),
                counts[N - 1],
                1 << context.configuration.k,
                input.producers.len(),
            ) <= context.memory_bytes);
    let use_bins = !CACHED
        && cfg!(all(target_os = "macos", target_arch = "aarch64"))
        && query_bins_fit(1 << context.configuration.k, workers);
    let mut parts = index(&input, shift, fuse, context.cancelled)?;
    drop(input);
    if CACHED && parts.lines.is_empty() {
        (parts.lines, parts.occupied) = pack_lines(&parts, context.cancelled)?;
        parts.offsets = Vec::new();
    } else if use_bins {
        // Allocate the bitmap only after releasing the input arena.
        parts.occupied = partition_occupancy(&parts.offsets, context.cancelled)?;
    }
    let lines = &parts.lines;
    let occupied = &parts.occupied;
    if profile {
        eprintln!(
            "pos2_cpu index_{N} seconds={:.3}",
            start.elapsed().as_secs_f64()
        );
    }
    let start = Instant::now();
    let remaining = AtomicUsize::new(context.capacity);
    let next_job = AtomicUsize::new(0);
    let fill = |_: usize, out: &mut Writer<'_, '_, T>| {
        let mut inputs = [[0u32; 4]; TARGET_BATCH];
        let mut hashes = [[0u32; 4]; TARGET_BATCH];
        let mut ranges: [&[Payload<N>]; TARGET_BATCH] = [&[]; TARGET_BATCH];
        let mut lookups = [(0u32, 0u32); TARGET_BATCH];
        let mut pairs = Pairs::<N, _>::new()?;
        // Revisit each contiguous left partition once per key. Each
        // left row still contributes exactly four targets. The order of
        // intermediate entries is immaterial to the final fragment sort.
        loop {
            let job = next_job.fetch_add(1, Ordering::Relaxed);
            if job >= PARTS * KEYS {
                break;
            }
            let (part, key) = partition_job(job);
            // target_from_hash only needs the section from the left info.
            // The partition prefix retains every section bit.
            let section = Record {
                info: (part as u32) << shift,
                ..Record::default()
            };
            // Each (section, key) addresses one contiguous target range.
            // Only the low bits of the hash vary across this whole partition.
            let target = |value| {
                device::target_from_hash(context.configuration, N as u32, section, key, value)
            };
            let prefix = target(0);
            let mask = target(u32::MAX) ^ prefix;
            for rows in parts.rows[parts.starts[part]..parts.starts[part + 1]].chunks(TARGET_BATCH)
            {
                let inputs = &mut inputs[..rows.len()];
                let hashes = &mut hashes[..rows.len()];
                for (input, &row) in inputs.iter_mut().zip(rows) {
                    let meta = record(row).meta;
                    *input = [N as u32, key, meta as u32, (meta >> 32) as u32];
                }
                context
                    .backend
                    .hash(inputs, 16, hashes, context.cancelled)?;
                // Gather offsets before visiting payloads so independent
                // random index reads can be in flight together.
                let mut len = 0;
                for (i, lanes) in hashes.iter().enumerate() {
                    let target = prefix | (lanes[0] & mask);
                    // Compact in place. An empty key leaves the slot for
                    // the next candidate. Save its left index for pairing.
                    lookups[len] = (target, i as u32);
                    if CACHED {
                        let word = occupied[target as usize / 64];
                        len += ((word >> (target % 64)) & 1) as usize;
                    } else {
                        len += 1;
                    }
                }
                let lookups = &lookups[..len];
                for &(target, _) in lookups {
                    if CACHED {
                        prefetch(&lines[target as usize / Line::width::<N>()]);
                    } else {
                        prefetch(&parts.offsets[target as usize]);
                    }
                }
                let ranges = &mut ranges[..len];
                for (range, &(target, _)) in ranges.iter_mut().zip(lookups) {
                    if CACHED {
                        let line = &lines[target as usize / Line::width::<N>()];
                        *range = line.lookup(target as usize, || &parts.rows);
                    } else {
                        let slot = target as usize;
                        let first = parts.offsets[slot] as usize;
                        let end = parts.offsets[slot + 1] as usize;
                        let hits = &parts.rows[first..end];
                        prefetch(hits.as_ptr());
                        *range = hits;
                    }
                }
                for (&(_, left), &hits) in lookups.iter().zip(ranges.iter()) {
                    pairs.extend(rows[left as usize], hits, context, &remaining, out, &pack)?;
                }
            }
        }
        pairs.flush(context, &remaining, out, &pack)
    };
    let run = || {
        if use_bins {
            with_writers(workers, context.capacity, |writers| {
                match_bins(context, &parts, writers, &remaining, &pack)
            })
        } else {
            produce(workers, context.capacity, fill)
        }
    };
    let result = if let Some(pool) = context.matching_pool {
        pool.install(run)
    } else {
        run()
    }?;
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

fn finish(parts: &Output<u64>, count: usize, cancelled: &AtomicBool) -> Result<Vec<u64>, Error> {
    let mut fragments = allocate::<u64>(count)?;
    let mut slices = allocate(PARTS)?;
    let mut rest = &mut fragments.spare_capacity_mut()[..count];
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    hint_pages(rest);
    for part in 0..PARTS {
        let (slice, tail) = rest.split_at_mut(parts.part_len(part));
        slices.push(slice);
        rest = tail;
    }
    assert!(rest.is_empty());
    // A worker gathers and sorts a range while its pages are still hot.
    // Prefix order is already global fragment order, including empty ranges.
    slices
        .into_par_iter()
        .enumerate()
        .try_for_each(|(part, slice)| {
            let mut tail = &mut *slice;
            for page in parts.pages(part) {
                check_cancelled(cancelled)?;
                let (dest, rest) = tail.split_at_mut(page.len());
                dest.write_copy_of_slice(page);
                tail = rest;
            }
            assert!(tail.is_empty());
            // SAFETY: The loop initialized this entire slice, and no other
            // worker has access to its range.
            unsafe { slice.assume_init_mut() }.sort_unstable();
            check_cancelled(cancelled)
        })?;
    // SAFETY: The slices cover all count slots, and every task succeeded.
    unsafe { fragments.set_len(count) };
    Ok(fragments)
}

pub(super) fn build(
    params: ProofParams,
    context: &Context<'_, '_>,
    workers: usize,
    initial: usize,
    layout: Layout,
) -> Result<CompactPlot, Error> {
    if layout == Layout::Cached {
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

    #[test]
    fn query_buffers_fit_the_partitioned_budget() {
        assert!(query_bins_fit(1 << 28, MAX_WORKERS));
        assert!(query_bins_fit(1 << 18, 3));
        assert!(!query_bins_fit(1 << 18, MAX_WORKERS));
    }

    #[test]
    fn query_bins_preserve_every_occupied_target_across_job_boundaries() {
        use super::super::Backend;
        use crate::compute::{CpuHasher, config};

        let params = ProofParams::new([41; 32].into(), 18, 2, false).unwrap();
        let cancelled = AtomicBool::new(false);
        let context = Context {
            configuration: config(&params),
            backend: Backend::Cpu(CpuHasher::new(&params)),
            remaining: u64::MAX.into(),
            cancelled: &cancelled,
            capacity: 1 << 18,
            memory_bytes: 0,
            matching_pool: None,
            batch_size: BATCH,
        };
        let rows: Vec<_> = (0..8195u32).map(|i| [i, i * 3, i * 5]).collect();
        let occupied = vec![0x5555_5555_5555_5555; 1 << 12];
        let section = Record {
            info: 3 << 16,
            ..Record::default()
        };
        let queries = collect_queries(&context, 3, &rows, &occupied, section, 2).unwrap();
        let mut expected = Vec::new();
        for &data in &rows {
            let mut row = record(data);
            row.info = section.info;
            let target = device::target(context.configuration, 3, row, 2);
            if target & 1 == 0 {
                expected.push((target, data));
            }
        }
        let mut actual = Vec::new();
        for bin in 0..QUERY_BINS {
            for query in queries.pages(bin).flatten() {
                assert_eq!((query.info as usize & 0x3fff) / 32, bin);
                actual.push((query.info, query.data));
            }
        }
        actual.sort_unstable();
        expected.sort_unstable();
        assert_eq!(actual, expected);
        cancelled.store(true, Ordering::Relaxed);
        assert_eq!(
            collect_queries(&context, 3, &rows, &occupied, section, 2)
                .err()
                .unwrap()
                .kind(),
            ErrorKind::Interrupted
        );
    }

    #[test]
    fn partition_jobs_visit_every_key_once_per_partition() {
        let mut seen = vec![0u8; PARTS];
        for job in 0..PARTS * KEYS {
            let (part, key) = partition_job(job);
            assert!(key < KEYS as u32);
            assert_eq!(seen[part] & (1 << key), 0);
            seen[part] |= 1 << key;
        }
        assert!(seen.iter().all(|&mask| mask == 15));
    }

    #[test]
    fn occupancy_covers_empty_keys_and_word_boundaries() {
        let mut offsets = vec![0; 129];
        for key in [0, 63, 64, 88, 127] {
            for end in &mut offsets[key + 1..] {
                *end += 17;
            }
        }
        let mut bits = [0; 2];
        mark_keys(&mut bits, &offsets);
        assert_eq!(bits, [1 | (1 << 63), 1 | (1 << 24) | (1 << 63)]);
        let cancelled = AtomicBool::new(false);
        assert_eq!(partition_occupancy(&offsets, &cancelled).unwrap(), bits);
        cancelled.store(true, Ordering::Relaxed);
        assert_eq!(
            partition_occupancy(&offsets, &cancelled)
                .unwrap_err()
                .kind(),
            ErrorKind::Interrupted
        );
    }

    #[test]
    fn layout_thresholds_keep_accelerators_on_radix() {
        let initial = 1 << 28;
        let cache = EXTRA_BYTES + 8 * initial as u64 + (32 << 20);
        assert_eq!(layout(initial, EXTRA_BYTES - 1, false), Layout::Radix);
        assert_eq!(layout(initial, EXTRA_BYTES, false), Layout::Partitioned);
        assert_eq!(layout(initial, cache - 1, false), Layout::Partitioned);
        assert_eq!(layout(initial, cache, false), Layout::Cached);
        assert_eq!(layout(initial, u64::MAX, true), Layout::Radix);
    }

    #[test]
    fn fused_t3_budget_tracks_live_tables() {
        let keys = 1usize << 28;
        let capacity = keys + keys / 8 + 65_536;
        let workers = 16;
        let arena = (capacity / SLAB_ROWS + 2 * workers) * SLAB_ROWS;
        let budget = 12u64 << 30;
        assert!(fused_t3_bytes(arena, keys, keys, workers) <= budget);
        assert!(fused_t3_bytes(arena, capacity, keys, workers) > budget);
    }

    fn compare(params: ProofParams) {
        let cancelled = AtomicBool::new(false);
        let mut limits = PlotLimits {
            memory_bytes: 0,
            max_entries: 310_000_000,
            max_work: 10_000_000_000,
        };
        let base = CompactPlot::memory_required(params.k(), limits.max_entries).unwrap();
        limits.memory_bytes = base + EXTRA_BYTES - 1;
        let reference = super::super::build(params.clone(), limits, &cancelled).unwrap();
        let cached = base + cached_headroom(1 << params.k());
        let matching = rayon::ThreadPoolBuilder::new()
            .num_threads(if params.k() == 28 { 16 } else { 5 })
            .build()
            .unwrap();
        if params.k() < 28 {
            for (budget, pool) in [(base + EXTRA_BYTES, None), (cached - 1, Some(&matching))] {
                limits.memory_bytes = budget;
                let bucketed =
                    super::super::build_with_pool(params.clone(), limits, &cancelled, pool)
                        .unwrap();
                assert_eq!(bucketed.params(), reference.params());
                assert_eq!(bucketed.table_counts, reference.table_counts);
                assert!(bucketed.fragments() == reference.fragments());
            }
        }
        limits.memory_bytes = if params.k() == 28 { 12 << 30 } else { cached };
        let candidate =
            super::super::build_with_pool(params, limits, &cancelled, Some(&matching)).unwrap();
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
            let line = Line::pack(offsets, &rows, 0);
            let has_overflow = if N > 1 {
                line.ends >> 16 != 0
            } else {
                line.ends == Line::EXTERNAL
            };
            assert_eq!(has_overflow, external);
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
        check::<3>(&[3, 7, 11, 15, 19], true);
        check::<3>(&[3, 3, 7, 8, 10], true);
        check::<3>(&[3, 5, 6, 7, 9], true);
    }

    #[test]
    fn t3_spills_only_the_keys_that_do_not_fit() {
        let rows: Vec<_> = (0..1032).map(|i| [i, i + 1, i + 2]).collect();
        let offsets = [2, 3, 1028, 1030, 1031];
        let line = Line::pack(&offsets, &rows, 0);
        for (slot, bounds) in offsets.windows(2).enumerate() {
            let mut spilled = false;
            let hits = line.lookup(slot, || {
                spilled = true;
                &rows
            });
            assert_eq!(spilled, slot == 1);
            assert_eq!(hits, &rows[bounds[0] as usize..bounds[1] as usize]);
        }
    }

    #[test]
    fn fused_and_deferred_directories_agree_across_partition_boundaries() {
        compare_directories::<2>();
        compare_directories::<3>();
    }

    fn compare_directories<const N: usize>() {
        let cancelled = AtomicBool::new(false);
        let shift = 6;
        let producers = produce(3, 96, |worker, out| {
            for part in [0, 1, PARTS / 2, PARTS - 1] {
                for i in (worker..24).step_by(3) {
                    // Force a short run, an external run, then empty slots.
                    let key = (part << shift) | i.min(6);
                    out.push(
                        part,
                        Tagged {
                            info: key as u32,
                            data: std::array::from_fn::<_, N, _>(|lane| {
                                (part * 100 + i + lane) as u32
                            }),
                        },
                    )?;
                }
            }
            Ok(())
        })
        .unwrap();
        let fused = index(&producers, shift, true, &cancelled).unwrap();
        let plain = index(&producers, shift, false, &cancelled).unwrap();
        let (deferred, bits) = pack_lines(&plain, &cancelled).unwrap();
        assert_eq!(fused.occupied, bits);
        assert!(fused.offsets.is_empty());
        assert_eq!(fused.starts, plain.starts);
        assert_eq!(fused.rows, plain.rows);
        assert_eq!(fused.lines.len(), deferred.len());
        for key in 0..PARTS << shift {
            let line = key / Line::width::<N>();
            let hits = fused.lines[line].lookup(key, || &fused.rows);
            let expected =
                &plain.rows[plain.offsets[key] as usize..plain.offsets[key + 1] as usize];
            assert_eq!(hits, expected);
            assert_eq!(
                (fused.occupied[key / 64] >> (key % 64)) & 1,
                u64::from(!expected.is_empty())
            );
            assert_eq!(hits, deferred[line].lookup(key, || &plain.rows));
        }
        cancelled.store(true, Ordering::Relaxed);
        assert_eq!(
            index(&producers, shift, true, &cancelled)
                .err()
                .unwrap()
                .kind(),
            ErrorKind::Interrupted
        );
    }

    #[test]
    fn exact_ranges_preserve_duplicate_keys_and_partial_pages() {
        let producers = produce(2, PAGE + 3, |worker, out| {
            if worker == 0 {
                for x in 0..=PAGE {
                    out.push(
                        0,
                        Tagged {
                            info: 0,
                            data: [x as u32],
                        },
                    )?;
                }
            } else {
                out.push(0, Tagged { info: 0, data: [7] })?;
                out.push(0, Tagged { info: 3, data: [9] })?;
            }
            Ok(())
        })
        .unwrap();
        let cancelled = AtomicBool::new(false);
        let parts = index(&producers, 2, false, &cancelled).unwrap();
        let count = PAGE as u32 + 2;
        assert_eq!(parts.offsets[..5], [0, count, count, count, count + 1]);
        assert_eq!(parts.rows[PAGE..], [[PAGE as u32], [7], [9]]);
        assert_eq!(parts.offsets[4..9], [count + 1; 5]);
        cancelled.store(true, Ordering::Relaxed);
        assert_eq!(
            index(&producers, 2, false, &cancelled)
                .err()
                .unwrap()
                .kind(),
            ErrorKind::Interrupted
        );
    }

    #[test]
    fn arena_shares_spare_slabs_across_uneven_workers() {
        let lengths = [4 * SLAB_ROWS, PAGE, 1];
        let workers = lengths.len();
        let capacity = workers * (PARTS - 1) + lengths.iter().sum::<usize>();
        let output = produce(workers, capacity, |worker, out| {
            for part in 1..PARTS {
                out.push(part, worker as u32)?;
            }
            for i in 0..lengths[worker] {
                out.push(0, (worker * lengths[0] + i) as u32)?;
            }
            Ok(())
        })
        .unwrap();
        assert!(output.rows.len() <= capacity + workers * (PARTS * PAGE + SLAB_ROWS));
        for part in 1..PARTS {
            assert_eq!(output.part_len(part), workers);
            assert!(output.pages(part).flatten().copied().eq(0..workers as u32));
        }
        let expected = lengths
            .into_iter()
            .enumerate()
            .flat_map(|(worker, len)| (0..len).map(move |i| (worker * lengths[0] + i) as u32));
        assert_eq!(output.part_len(0), lengths.iter().sum::<usize>());
        assert!(output.pages(0).flatten().copied().eq(expected));
    }

    #[test]
    fn assembly_handles_slab_boundaries_empty_prefixes_and_cancellation() {
        let count = PAGE * SLAB_PAGES + 1;
        let producers = produce(2, count + 2, |worker, out| {
            if worker == 0 {
                for i in (0..count).rev() {
                    out.push(0, i as u64)?;
                }
            } else {
                out.push(0, 1)?;
                out.push(PARTS - 1, u64::MAX)?;
            }
            Ok(())
        })
        .unwrap();
        let cancelled = AtomicBool::new(false);
        let fragments = finish(&producers, count + 2, &cancelled).unwrap();
        assert!(fragments.is_sorted());
        assert_eq!(fragments[..3], [0, 1, 1]);
        assert_eq!(fragments[count..], [(count - 1) as u64, u64::MAX]);
        cancelled.store(true, Ordering::Relaxed);
        assert_eq!(
            finish(&producers, count + 2, &cancelled)
                .unwrap_err()
                .kind(),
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
            memory_bytes: 0,
            matching_pool: None,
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
