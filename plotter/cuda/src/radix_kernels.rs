use cuda_device::atomic::{AtomicOrdering, BlockAtomicU32, DeviceAtomicU32};
use cuda_device::{SharedArray, cuda_module, kernel, thread, warp};

// T0 carries a 28-bit position and ten key bits. The 1 MiB counter
// array averages 1024 entries per bucket. Leave 256 spare slots.
pub(super) const T0_BUCKETS: usize = 1 << 18;
pub(super) const T0_SLOTS: usize = 5 * BINS;
const _: () = assert!(T0_BUCKETS * 4 * BINS == 1 << 28);
const _: () = assert!(T0_BUCKETS * T0_SLOTS <= 2 << 28);
// T1 carries two 28-bit positions and eight bits of the next key.
// T2 also carries the 28-bit fragment inputs and one more key bit.
pub(super) const T1_BUCKETS: usize = 1 << 20;
pub(super) const T1_SLOTS: usize = 512;
pub(super) const T2_BUCKETS: usize = 1 << 19;
pub(super) const T2_SLOTS: usize = 680;
pub(super) const T2_WORDS: usize = 2048;
pub(super) const T2_ROTATION: usize = 1 << 14;
const _: () = assert!(T1_SLOTS * 4 == T2_WORDS);
const _: () = assert!((T2_SLOTS - T1_SLOTS) * 3 <= T1_SLOTS);
const _: () = assert!(T2_SLOTS % 2 == 0 && T2_SLOTS * 3 <= T2_WORDS);

#[inline(always)]
pub(super) fn t2_bucket_slot(bucket: usize) -> usize {
    (bucket + T2_ROTATION) % T2_BUCKETS
}

// Lay out adjacent rows as [low0, x0, x1, low1] in six u32 words.
// Both u64 stores stay aligned. Six out of eight rows need just one
// 32-byte sector for their two stores, with no padding between pairs.
#[inline(always)]
pub(super) fn t2_row_offsets(slot: usize) -> (usize, usize) {
    let pair = (slot >> 1) * 6;
    let odd = slot & 1;
    (pair + 4 * odd, pair + 2 + odd)
}

#[test]
fn packed_t2_rows_are_aligned_and_disjoint() {
    let mut used = [false; T2_WORDS];
    for slot in 0..T2_SLOTS {
        let (lo, x) = t2_row_offsets(slot);
        assert_eq!(lo % 2, 0);
        for i in [lo, lo + 1, x] {
            assert!(!std::mem::replace(&mut used[i], true));
        }
    }
    assert!(used[..3 * T2_SLOTS].iter().all(|&word| word));
}

const THREADS: usize = 256;
const ITEMS: usize = 2048;
const BINS: usize = 256;
const WARPS: usize = 8;
pub(super) const PREFIX_ITEMS: usize = 1024;

// The high digit of a 28-bit info key has only four live bits.
#[inline(always)]
pub(super) fn digit_bins(shift: u32, final_table: u32) -> usize {
    if shift == 24 && final_table == 0 {
        16
    } else {
        BINS
    }
}

#[inline]
fn digit(entry: [u32; 4], shift: u32, final_table: u32) -> usize {
    if final_table == 0 {
        ((entry[2] >> shift) & (digit_bins(shift, 0) as u32 - 1)) as usize
    } else if shift < 32 {
        ((entry[0] >> shift) & 255) as usize
    } else {
        ((entry[1] >> (shift - 32)) & 255) as usize
    }
}

// The first pass reads full rows and the last restores the layout expected
// by the next stage. CUDA allocations and the narrow shared tile are both
// aligned for u64 loads. Each pass reads and writes disjoint regions.
#[inline(always)]
fn load_entry(input: *const [u32; 4], index: usize, final_table: u32, narrow: bool) -> [u32; 4] {
    if !narrow {
        // The full-row base is a CUDA allocation or an aligned shared
        // tile. All subranges begin at a multiple of the 16-byte stride.
        let row = unsafe { input.cast::<u128>().add(index).read() };
        return [
            row as u32,
            (row >> 32) as u32,
            (row >> 64) as u32,
            (row >> 96) as u32,
        ];
    }
    let pair = unsafe { input.cast::<u64>().add(index).read() };
    let low = pair as u32;
    let high = (pair >> 32) as u32;
    if final_table == 0 {
        [low, 0, high, 0]
    } else {
        [low, high, 0, 0]
    }
}

#[inline(always)]
fn store_entry(
    output: *mut [u32; 4],
    index: usize,
    entry: [u32; 4],
    final_table: u32,
    narrow: bool,
) {
    if narrow {
        let high = if final_table == 0 { entry[2] } else { entry[1] };
        let pair = u64::from(entry[0]) | (u64::from(high) << 32);
        unsafe { output.cast::<u64>().add(index).write(pair) };
    } else {
        let row = u128::from(entry[0])
            | (u128::from(entry[1]) << 32)
            | (u128::from(entry[2]) << 64)
            | (u128::from(entry[3]) << 96);
        unsafe { output.cast::<u128>().add(index).write(row) };
    }
}

#[test]
fn narrow_rows_preserve_positions_and_every_sort_digit() {
    for (table, entry, expected) in [
        (0, [0, 0, 0, 0], [0, 0, 0, 0]),
        (
            0,
            [u32::MAX, 0, 0x0fff_ffff, 0],
            [u32::MAX, 0, 0x0fff_ffff, 0],
        ),
        (1, [0, 0, 17, 29], [0, 0, 0, 0]),
        (
            1,
            [0x7654_3210, 0x00fe_dcba, 9, 5],
            [0x7654_3210, 0x00fe_dcba, 0, 0],
        ),
        (
            1,
            [u32::MAX, 0x00ff_ffff, 1, 2],
            [u32::MAX, 0x00ff_ffff, 0, 0],
        ),
    ] {
        let mut tile = [u64::MAX; 3];
        store_entry(tile.as_mut_ptr().cast(), 1, entry, table, true);
        let restored = load_entry(tile.as_ptr().cast(), 1, table, true);
        assert_eq!(restored, expected);
        assert_eq!([tile[0], tile[2]], [u64::MAX; 2]);
        let bits = if table == 0 { 28 } else { 56 };
        for shift in (0..bits).step_by(8) {
            assert_eq!(digit(restored, shift, table), digit(entry, shift, table));
        }
    }
}

#[inline]
fn warp_inclusive(mut value: u32) -> u32 {
    let lane = thread::threadIdx_x() & 31;
    let mut distance = 1;
    while distance < 32 {
        let previous = warp::shuffle_up_sync(u32::MAX, value, distance);
        if lane >= distance {
            value = value.wrapping_add(previous);
        }
        distance *= 2;
    }
    value
}

#[inline]
fn block_inclusive(value: u32, totals: *mut u32) -> u32 {
    let local = thread::threadIdx_x() as usize;
    let lane = local & 31;
    let warp_index = local >> 5;
    let inclusive = warp_inclusive(value);
    if lane == 31 {
        unsafe { totals.add(warp_index).write(inclusive) };
    }
    thread::sync_threads();
    if warp_index == 0 {
        let warp_total = if lane < WARPS {
            unsafe { totals.add(lane).read() }
        } else {
            0
        };
        let prefix = warp_inclusive(warp_total);
        if lane < WARPS {
            unsafe { totals.add(lane).write(prefix) };
        }
    }
    thread::sync_threads();
    let preceding = if warp_index == 0 {
        0
    } else {
        unsafe { totals.add(warp_index - 1).read() }
    };
    let result = inclusive.wrapping_add(preceding);
    thread::sync_threads();
    result
}

#[cuda_module]
pub mod kernels {
    use super::*;

    // Five slots per thread cover one T0 bucket. Each thread scans
    // four consecutive keys and writes four aligned index boundaries.
    #[kernel]
    pub fn t0_expand(
        buckets: *const u64,
        offsets: *const u32,
        sums: *const u32,
        long_runs: *mut u32,
        output: *mut u64,
        index: *mut u32,
    ) {
        static mut TOTALS: SharedArray<u32, WARPS> = SharedArray::UNINIT;
        static mut HIST: SharedArray<u32, 1024> = SharedArray::UNINIT;
        static mut ROWS: SharedArray<u64, T0_SLOTS> = SharedArray::UNINIT;
        let shared = unsafe { SharedArray::as_raw_mut_ptr(&raw mut TOTALS) };
        let bins = unsafe { SharedArray::as_raw_mut_ptr(&raw mut HIST) };
        let rows = unsafe { SharedArray::as_raw_mut_ptr(&raw mut ROWS) };
        let local = thread::threadIdx_x() as usize;
        let bucket = thread::blockIdx_x() as usize;
        // Prefix scans reset at each chunk. The first offset is zero,
        // so wrapping the final offset gives the sentinel in sums.
        let position = |i: usize| unsafe {
            sums.add(i / PREFIX_ITEMS).read() + offsets.add(i % T0_BUCKETS).read()
        };
        let start = position(bucket);
        let stop = position(bucket + 1);
        let len = (stop - start) as usize;
        unsafe {
            bins.add(local).write(0);
            bins.add(local + BINS).write(0);
            bins.add(local + 2 * BINS).write(0);
            bins.add(local + 3 * BINS).write(0);
        }
        thread::sync_threads();
        let load = |i: usize| {
            if i >= len {
                return (0, 0);
            }
            let val = unsafe { buckets.add(bucket * T0_SLOTS + i).read() };
            let bin = unsafe { BlockAtomicU32::from_ptr(bins.add((val >> 54) as usize)) };
            let rank = bin.fetch_add(1, AtomicOrdering::Relaxed);
            (val, rank)
        };
        let a = load(local);
        let b = load(local + BINS);
        let c = load(local + 2 * BINS);
        let d = load(local + 3 * BINS);
        let e = load(local + 4 * BINS);
        thread::sync_threads();
        let first = local * 4;
        let n0 = unsafe { bins.add(first).read() };
        let n1 = unsafe { bins.add(first + 1).read() };
        let n2 = unsafe { bins.add(first + 2).read() };
        let n3 = unsafe { bins.add(first + 3).read() };
        if n0 > 16 || n1 > 16 || n2 > 16 || n3 > 16 {
            unsafe { DeviceAtomicU32::from_ptr(long_runs) }.fetch_or(1, AtomicOrdering::Relaxed);
        }
        let sum = n0 + n1 + n2 + n3;
        let p0 = block_inclusive(sum, shared) - sum;
        let p1 = p0 + n0;
        let p2 = p1 + n1;
        let p3 = p2 + n2;
        let key = bucket * 1024 + first;
        unsafe {
            bins.add(first).write(p0);
            bins.add(first + 1).write(p1);
            bins.add(first + 2).write(p2);
            bins.add(first + 3).write(p3);
            let packed = u128::from(start + p0)
                | (u128::from(start + p1) << 32)
                | (u128::from(start + p2) << 64)
                | (u128::from(start + p3) << 96);
            // The device allocation is 16-byte aligned and key is a multiple of four.
            index.add(key).cast::<u128>().write(packed);
            if bucket + 1 == T0_BUCKETS && local + 1 == BINS {
                index.add(T0_BUCKETS * 1024).write(stop);
            }
        }
        thread::sync_threads();
        let scatter = |i: usize, (val, rank): (u64, u32)| {
            if i < len {
                let dst = unsafe { bins.add((val >> 54) as usize).read() } + rank;
                unsafe {
                    rows.add(dst as usize).write(val);
                }
            }
        };
        scatter(local, a);
        scatter(local + BINS, b);
        scatter(local + 2 * BINS, c);
        scatter(local + 3 * BINS, d);
        scatter(local + 4 * BINS, e);
        thread::sync_threads();
        let write = |i: usize| {
            if i < len {
                let row = unsafe { rows.add(i).read() };
                let key = ((bucket as u64) << 10) | (row >> 54);
                let v = u64::from(row as u32) | (key << 32);
                unsafe {
                    output.add(start as usize + i).write(v);
                }
            }
        };
        write(local);
        write(local + BINS);
        write(local + 2 * BINS);
        write(local + 3 * BINS);
        write(local + 4 * BINS);
    }

    // One block orders a bucket by the remaining key byte and writes
    // a boundary for every key, including keys with no matches.
    #[kernel]
    pub fn t1_expand(
        buckets: *const u64,
        offsets: *const u32,
        sums: *const u32,
        starts: *mut u32,
        output: *mut u64,
        index: *mut u32,
    ) {
        static mut TOTALS: SharedArray<u32, WARPS> = SharedArray::UNINIT;
        static mut HIST: SharedArray<u32, BINS> = SharedArray::UNINIT;
        static mut ROWS: SharedArray<u64, T1_SLOTS> = SharedArray::UNINIT;
        let shared = unsafe { SharedArray::as_raw_mut_ptr(&raw mut TOTALS) };
        let bins = unsafe { SharedArray::as_raw_mut_ptr(&raw mut HIST) };
        let rows = unsafe { SharedArray::as_raw_mut_ptr(&raw mut ROWS) };
        let local = thread::threadIdx_x() as usize;
        let block = thread::blockIdx_x() as usize;
        let bucket = block;
        // Prefix scans reset at each chunk. The first offset is zero,
        // so wrapping the final offset gives the sentinel in sums.
        let position = |i: usize| unsafe {
            sums.add(i / PREFIX_ITEMS).read() + offsets.add(i % T1_BUCKETS).read()
        };
        let start = position(bucket);
        let stop = position(bucket + 1);
        let len = (stop - start) as usize;
        unsafe {
            bins.add(local).write(0);
        }
        thread::sync_threads();
        let load = |i: usize| {
            if i >= len {
                return (0, 0);
            }
            let val = unsafe { buckets.add(block * T1_SLOTS + i).read() };
            let bin = unsafe { BlockAtomicU32::from_ptr(bins.add((val >> 56) as usize)) };
            let rank = bin.fetch_add(1, AtomicOrdering::Relaxed);
            (val, rank)
        };
        let a = load(local);
        let b = load(local + BINS);
        thread::sync_threads();
        let n = unsafe { bins.add(local).read() };
        let prefix = block_inclusive(n, shared) - n;
        unsafe {
            bins.add(local).write(prefix);
            index.add(bucket * BINS + local).write(start + prefix);
            if local == 0 {
                starts.add(bucket).write(start);
            }
            if bucket + 1 == T1_BUCKETS && local + 1 == BINS {
                index.add(T1_BUCKETS * BINS).write(stop);
                starts.add(T1_BUCKETS).write(stop);
            }
        }
        thread::sync_threads();
        let scatter = |i: usize, (val, rank): (u64, u32)| {
            if i < len {
                let dst = unsafe { bins.add((val >> 56) as usize).read() } + rank;
                unsafe {
                    rows.add(dst as usize).write(val);
                }
            }
        };
        scatter(local, a);
        scatter(local + BINS, b);
        thread::sync_threads();
        let write = |i: usize| {
            if i < len {
                let v = unsafe { rows.add(i).read() };
                unsafe {
                    output.add(start as usize + i).write(v);
                }
            }
        };
        write(local);
        write(local + BINS);
    }

    #[kernel]
    pub fn t2_expand(
        buckets: *const u32,
        offsets: *const u32,
        sums: *const u32,
        first: u32,
        output: *mut u128,
        index: *mut u32,
        long_runs: *mut u32,
    ) {
        order_t2(
            buckets, offsets, sums, first, output, index, long_runs, None,
        );
    }

    #[kernel]
    #[allow(clippy::too_many_arguments)]
    pub fn t2_expand_wide(
        buckets: *const u32,
        offsets: *const u32,
        sums: *const u32,
        first: u32,
        output: *mut u128,
        index: *mut u32,
        long_runs: *mut u32,
        spill: *const u32,
    ) {
        order_t2(
            buckets,
            offsets,
            sums,
            first,
            output,
            index,
            long_runs,
            Some(spill),
        );
    }

    // The final nine key bits span the metadata and x bits. Each thread
    // scans two consecutive keys and publishes both T3 boundaries.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn order_t2(
        buckets: *const u32,
        offsets: *const u32,
        sums: *const u32,
        first: u32,
        output: *mut u128,
        index: *mut u32,
        long_runs: *mut u32,
        spill: Option<*const u32>,
    ) {
        static mut TOTALS: SharedArray<u32, WARPS> = SharedArray::UNINIT;
        static mut HIST: SharedArray<u32, { 2 * BINS }> = SharedArray::UNINIT;
        static mut META: SharedArray<u64, T2_SLOTS> = SharedArray::UNINIT;
        static mut XS: SharedArray<u32, T2_SLOTS> = SharedArray::UNINIT;
        let shared = unsafe { SharedArray::as_raw_mut_ptr(&raw mut TOTALS) };
        let bins = unsafe { SharedArray::as_raw_mut_ptr(&raw mut HIST) };
        let meta = unsafe { SharedArray::as_raw_mut_ptr(&raw mut META) };
        let xs = unsafe { SharedArray::as_raw_mut_ptr(&raw mut XS) };
        let local = thread::threadIdx_x() as usize;
        let block = thread::blockIdx_x() as usize;
        let bucket = first as usize + block;
        let position = |i: usize| unsafe {
            sums.add(i / PREFIX_ITEMS).read() + offsets.add(i % T2_BUCKETS).read()
        };
        let start = position(bucket);
        let stop = position(bucket + 1);
        let len = (stop - start) as usize;
        let base = unsafe { buckets.add(block * T2_WORDS) };
        let digit = |v: u64, x: u32| (v >> 56) as usize | ((x >> 20) & 256) as usize;
        unsafe {
            bins.add(local).write(0);
            bins.add(local + BINS).write(0);
        }
        thread::sync_threads();
        let load = |i: usize| {
            if i >= len {
                return (0, 0, 0);
            }
            let (v, x) = unsafe {
                if let Some(spill) = spill {
                    if i < T1_SLOTS {
                        let row = base.cast::<u128>().add(i).read();
                        (row as u64, (row >> 64) as u32)
                    } else {
                        let ext = spill.add(bucket * T1_SLOTS);
                        let j = i - T1_SLOTS;
                        (
                            ext.cast::<u64>().add(j).read(),
                            ext.add((T2_SLOTS - T1_SLOTS) * 2 + j).read(),
                        )
                    }
                } else {
                    let (lo, x) = t2_row_offsets(i);
                    (base.add(lo).cast::<u64>().read(), base.add(x).read())
                }
            };
            let bin = unsafe { BlockAtomicU32::from_ptr(bins.add(digit(v, x))) };
            let rank = bin.fetch_add(1, AtomicOrdering::Relaxed);
            (v, x, rank)
        };
        let a = load(local);
        let b = load(local + BINS);
        let c = load(local + 2 * BINS);
        thread::sync_threads();
        let even = 2 * local;
        let n = unsafe { bins.add(even).read() };
        let m = unsafe { bins.add(even + 1).read() };
        if n > 16 || m > 16 {
            unsafe { DeviceAtomicU32::from_ptr(long_runs) }.fetch_or(1, AtomicOrdering::Relaxed);
        }
        let prefix = block_inclusive(n + m, shared) - (n + m);
        let key = bucket * 2 * BINS + even;
        unsafe {
            bins.add(even).write(prefix);
            bins.add(even + 1).write(prefix + n);
            index.add(key).write(start + prefix);
            index.add(key + 1).write(start + prefix + n);
            if bucket + 1 == T2_BUCKETS && local + 1 == BINS {
                index.add(T2_BUCKETS * 2 * BINS).write(stop);
            }
        }
        thread::sync_threads();
        let scatter = |i: usize, (v, x, rank): (u64, u32, u32)| {
            if i < len {
                let dst = unsafe { bins.add(digit(v, x)).read() } + rank;
                unsafe {
                    meta.add(dst as usize).write(v);
                    xs.add(dst as usize).write(x);
                }
            }
        };
        scatter(local, a);
        scatter(local + BINS, b);
        scatter(local + 2 * BINS, c);
        thread::sync_threads();
        let write = |i: usize| {
            if i < len {
                let v = unsafe { meta.add(i).read() };
                let x = unsafe { xs.add(i).read() };
                let info = (bucket as u32) << 9 | digit(v, x) as u32;
                let row = u128::from(v & 0x00ff_ffff_ffff_ffff)
                    | (u128::from(info) << 64)
                    | (u128::from(x & 0x0fff_ffff) << 96);
                unsafe {
                    output.add(start as usize + i).write(row);
                }
            }
        };
        write(local);
        write(local + BINS);
        write(local + 2 * BINS);
    }

    #[kernel]
    #[allow(clippy::too_many_arguments)]
    pub fn radix_histogram(
        input: *const [u32; 4],
        count: u32,
        first_block: u32,
        blocks: u32,
        shift: u32,
        final_table: u32,
        narrow: u32,
        histogram: *mut u32,
        errors: *mut u32,
    ) {
        static mut HISTOGRAM: SharedArray<u32, { WARPS * BINS }> = SharedArray::UNINIT;
        let shared = unsafe { SharedArray::as_raw_mut_ptr(&raw mut HISTOGRAM) };
        let local = thread::threadIdx_x() as usize;
        let warp_index = local >> 5;
        let lane = local & 31;
        let block = thread::blockIdx_x() as usize;
        let global_block = first_block as usize + block;
        for offset in 0..WARPS {
            unsafe { shared.add(offset * BINS + local).write(0) };
        }
        thread::sync_threads();
        for iteration in 0..8 {
            let position = block * ITEMS + warp_index * 256 + iteration * 32 + lane;
            let valid = first_block as usize * ITEMS + position < count as usize;
            let entry = if valid {
                load_entry(input, position, final_table, narrow != 0)
            } else {
                [0; 4]
            };
            let bucket = digit(entry, shift, final_table);
            let active = warp::ballot_sync(u32::MAX, valid);
            let matching = warp::match_any_sync(u32::MAX, bucket as u32) & active;
            if valid && lane as u32 == matching.trailing_zeros() {
                let counter =
                    unsafe { BlockAtomicU32::from_ptr(shared.add(warp_index * BINS + bucket)) };
                counter.fetch_add(matching.count_ones(), AtomicOrdering::Relaxed);
            }
            // On the first digit a narrow non-final row is a packed T0
            // position and key. Both fields must fit in 28 bits.
            if valid
                && ((final_table == 0
                    && (entry[2] >= 1 << 28 || (narrow != 0 && shift == 0 && entry[0] >= 1 << 28)))
                    || (final_table != 0 && entry[1] >= 1 << 24))
            {
                unsafe { DeviceAtomicU32::from_ptr(errors) }.fetch_or(1, AtomicOrdering::Relaxed);
            }
        }
        thread::sync_threads();
        if local >= digit_bins(shift, final_table) {
            return;
        }
        let mut total = 0u32;
        for warp_index in 0..WARPS {
            total = total.wrapping_add(unsafe { shared.add(warp_index * BINS + local).read() });
        }
        unsafe {
            histogram
                .add(local * blocks as usize + global_block)
                .write(total)
        };
    }

    #[kernel]
    pub fn radix_prefix_chunks(histogram: *mut u32, blocks: u32, chunks: u32, sums: *mut u32) {
        static mut TOTALS: SharedArray<u32, WARPS> = SharedArray::UNINIT;
        let shared = unsafe { SharedArray::as_raw_mut_ptr(&raw mut TOTALS) };
        let local = thread::threadIdx_x() as usize;
        let chunk = thread::blockIdx_x() as usize;
        let bucket = thread::blockIdx_y() as usize;
        let first = chunk * PREFIX_ITEMS + local * 4;
        let base = bucket * blocks as usize;
        let mut values = [0u32; 4];
        for (offset, value) in values.iter_mut().enumerate() {
            if first + offset < blocks as usize {
                *value = unsafe { histogram.add(base + first + offset).read() };
            }
        }
        let total = values[0]
            .wrapping_add(values[1])
            .wrapping_add(values[2])
            .wrapping_add(values[3]);
        let inclusive = block_inclusive(total, shared);
        let mut prefix = inclusive.wrapping_sub(total);
        for (offset, value) in values.iter().enumerate() {
            if first + offset < blocks as usize {
                unsafe { histogram.add(base + first + offset).write(prefix) };
            }
            prefix = prefix.wrapping_add(*value);
        }
        if local == THREADS - 1 {
            unsafe { sums.add(bucket * chunks as usize + chunk).write(inclusive) };
        }
    }

    #[kernel]
    pub fn radix_prefix_totals(sums: *mut u32, chunks: u32, bins: *mut u32) {
        static mut TOTALS: SharedArray<u32, WARPS> = SharedArray::UNINIT;
        let shared = unsafe { SharedArray::as_raw_mut_ptr(&raw mut TOTALS) };
        let local = thread::threadIdx_x() as usize;
        let bucket = thread::blockIdx_x() as usize;
        let mut start = 0usize;
        let mut carry = 0u32;
        while start < chunks as usize {
            let position = start + local;
            let value = if position < chunks as usize {
                unsafe { sums.add(bucket * chunks as usize + position).read() }
            } else {
                0
            };
            let inclusive = block_inclusive(value, shared);
            if position < chunks as usize {
                unsafe {
                    sums.add(bucket * chunks as usize + position)
                        .write(carry.wrapping_add(inclusive.wrapping_sub(value)))
                };
            }
            carry = carry.wrapping_add(unsafe { shared.add(WARPS - 1).read() });
            thread::sync_threads();
            start += THREADS;
        }
        if local == 0 {
            unsafe { bins.add(bucket).write(carry) };
        }
    }

    #[kernel]
    pub fn radix_prefix_bins(bins: *mut u32) {
        static mut TOTALS: SharedArray<u32, WARPS> = SharedArray::UNINIT;
        let shared = unsafe { SharedArray::as_raw_mut_ptr(&raw mut TOTALS) };
        let local = thread::threadIdx_x() as usize;
        let value = unsafe { bins.add(local).read() };
        let inclusive = block_inclusive(value, shared);
        unsafe { bins.add(local).write(inclusive.wrapping_sub(value)) };
    }

    #[kernel]
    #[allow(clippy::too_many_arguments)] // Kernel ABI passes buffers and bounds separately.
    pub fn radix_scatter(
        input: *const [u32; 4],
        output: *mut [u32; 4],
        count: u32,
        first_block: u32,
        blocks: u32,
        chunks: u32,
        shift: u32,
        final_table: u32,
        histogram: *const u32,
        sums: *const u32,
        bins: *const u32,
        errors: *mut u32,
    ) {
        static mut HISTOGRAM: SharedArray<u32, { WARPS * BINS }> = SharedArray::UNINIT;
        static mut RANKS: SharedArray<u32, ITEMS> = SharedArray::UNINIT;
        static mut BASES: SharedArray<u32, BINS> = SharedArray::UNINIT;
        let shared = unsafe { SharedArray::as_raw_mut_ptr(&raw mut HISTOGRAM) };
        let ranks = unsafe { SharedArray::as_raw_mut_ptr(&raw mut RANKS) };
        let bases = unsafe { SharedArray::as_raw_mut_ptr(&raw mut BASES) };
        let local = thread::threadIdx_x() as usize;
        let warp_index = local >> 5;
        let lane = local & 31;
        let block = thread::blockIdx_x() as usize;
        let global_block = first_block as usize + block;
        let chunk = global_block / PREFIX_ITEMS;
        for offset in 0..WARPS {
            unsafe { shared.add(offset * BINS + local).write(0) };
        }
        let base = if local < digit_bins(shift, final_table) {
            unsafe {
                histogram
                    .add(local * blocks as usize + global_block)
                    .read()
                    .wrapping_add(sums.add(local * chunks as usize + chunk).read())
                    .wrapping_add(bins.add(local).read())
            }
        } else {
            0
        };
        unsafe { bases.add(local).write(base) };
        thread::sync_threads();
        for iteration in 0..8 {
            let local_position = warp_index * 256 + iteration * 32 + lane;
            let position = block * ITEMS + local_position;
            let valid = first_block as usize * ITEMS + position < count as usize;
            let entry = if valid {
                unsafe { input.add(position).read() }
            } else {
                [0; 4]
            };
            let bucket = digit(entry, shift, final_table);
            let active = warp::ballot_sync(u32::MAX, valid);
            let matching = warp::match_any_sync(u32::MAX, bucket as u32) & active;
            let leader = matching.trailing_zeros().min(31);
            let mut preceding = 0;
            if valid && lane as u32 == leader {
                let counter =
                    unsafe { BlockAtomicU32::from_ptr(shared.add(warp_index * BINS + bucket)) };
                preceding = counter.fetch_add(matching.count_ones(), AtomicOrdering::Relaxed);
            }
            preceding = warp::shuffle_sync(u32::MAX, preceding, leader);
            if valid {
                let rank = preceding.wrapping_add((matching & warp::lanemask_lt()).count_ones());
                unsafe { ranks.add(local_position).write(rank) };
            }
        }
        thread::sync_threads();
        let mut preceding = 0u32;
        for warp_index in 0..WARPS {
            let address = unsafe { shared.add(warp_index * BINS + local) };
            let count = unsafe { address.read() };
            unsafe { address.write(preceding) };
            preceding = preceding.wrapping_add(count);
        }
        thread::sync_threads();
        for iteration in 0..8 {
            let local_position = warp_index * 256 + iteration * 32 + lane;
            let position = block * ITEMS + local_position;
            if first_block as usize * ITEMS + position < count as usize {
                let entry = unsafe { input.add(position).read() };
                let bucket = digit(entry, shift, final_table);
                let destination = unsafe {
                    ranks
                        .add(local_position)
                        .read()
                        .wrapping_add(shared.add(warp_index * BINS + bucket).read())
                        .wrapping_add(bases.add(bucket).read())
                };
                if destination < count {
                    unsafe { output.add(destination as usize).write(entry) };
                } else {
                    unsafe { DeviceAtomicU32::from_ptr(errors) }
                        .fetch_or(2, AtomicOrdering::Relaxed);
                }
            }
        }
    }

    #[kernel]
    #[allow(clippy::too_many_arguments)] // Kernel ABI passes buffers and bounds separately.
    pub fn radix_scatter_coalesced(
        input: *const [u32; 4],
        output: *mut [u32; 4],
        count: u32,
        first_block: u32,
        blocks: u32,
        chunks: u32,
        shift: u32,
        final_table: u32,
        histogram: *const u32,
        sums: *const u32,
        bins: *const u32,
        errors: *mut u32,
    ) {
        static mut SORTED: SharedArray<u128, ITEMS> = SharedArray::UNINIT;
        let sorted = unsafe { SharedArray::as_raw_mut_ptr(&raw mut SORTED) };
        scatter_coalesced::<false, false>(
            input,
            output,
            count,
            first_block,
            blocks,
            chunks,
            shift,
            final_table,
            histogram,
            sums,
            bins,
            errors,
            sorted.cast(),
        );
    }

    #[kernel]
    #[allow(clippy::too_many_arguments)]
    pub fn radix_scatter_narrow(
        input: *const [u32; 4],
        output: *mut [u32; 4],
        count: u32,
        first_block: u32,
        blocks: u32,
        chunks: u32,
        shift: u32,
        final_table: u32,
        histogram: *const u32,
        sums: *const u32,
        bins: *const u32,
        errors: *mut u32,
    ) {
        static mut SORTED: SharedArray<u64, ITEMS> = SharedArray::UNINIT;
        let sorted = unsafe { SharedArray::as_raw_mut_ptr(&raw mut SORTED) };
        scatter_coalesced::<true, false>(
            input,
            output,
            count,
            first_block,
            blocks,
            chunks,
            shift,
            final_table,
            histogram,
            sums,
            bins,
            errors,
            sorted.cast(),
        );
    }

    #[kernel]
    #[allow(clippy::too_many_arguments)]
    pub fn radix_scatter_packed(
        input: *const [u32; 4],
        output: *mut [u32; 4],
        count: u32,
        first_block: u32,
        blocks: u32,
        chunks: u32,
        shift: u32,
        final_table: u32,
        histogram: *const u32,
        sums: *const u32,
        bins: *const u32,
        errors: *mut u32,
    ) {
        static mut SORTED: SharedArray<u64, ITEMS> = SharedArray::UNINIT;
        let sorted = unsafe { SharedArray::as_raw_mut_ptr(&raw mut SORTED) };
        scatter_coalesced::<true, true>(
            input,
            output,
            count,
            first_block,
            blocks,
            chunks,
            shift,
            final_table,
            histogram,
            sums,
            bins,
            errors,
            sorted.cast(),
        );
    }

    // SAFETY: input contains count rows sorted by the requested high bits.
    #[inline(always)]
    unsafe fn info_bound(input: *const [u32; 4], count: u32, shift: u32, bin: u32) -> u32 {
        let mut low = 0;
        let mut high = count;
        while low < high {
            let mid = low + (high - low) / 2;
            let info = unsafe { (*input.add(mid as usize))[2] };
            if info >> shift < bin {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        low
    }

    #[kernel]
    pub fn radix_section_bounds(input: &[[u32; 4]], count: u32, bounds: *mut u32) {
        let section = thread::index_1d().get() as u32 + 1;
        if section > 3 || count as usize > input.len() {
            return;
        }
        let low = unsafe { info_bound(input.as_ptr(), count, 26, section) };
        unsafe { bounds.add(section as usize - 1).write(low) };
    }

    // CUB does not return the histogram needed by the split sort. Find
    // the sixteen bin starts and the end sentinel in the sorted chunk.
    #[kernel]
    pub fn radix_chunk_bounds(input: *const [u32; 4], count: u32, bounds: *mut u32) {
        let bin = thread::index_1d().get() as u32;
        if bin <= 16 {
            let low = unsafe { info_bound(input, count, 24, bin) };
            unsafe { bounds.add(bin as usize).write(low) };
        }
    }

    #[kernel]
    pub fn radix_expand(input: *const u64, output: *mut [u32; 4], count: u32, final_table: u32) {
        let i = thread::index_1d().get();
        if i < count as usize {
            let entry = load_entry(input.cast(), i, final_table, true);
            unsafe { output.add(i).write(entry) };
        }
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn scatter_coalesced<const NARROW: bool, const PACKED: bool>(
        input: *const [u32; 4],
        output: *mut [u32; 4],
        count: u32,
        first_block: u32,
        blocks: u32,
        chunks: u32,
        shift: u32,
        final_table: u32,
        histogram: *const u32,
        sums: *const u32,
        bins: *const u32,
        errors: *mut u32,
        sorted: *mut [u32; 4],
    ) {
        static mut HISTOGRAM: SharedArray<u32, { WARPS * BINS }> = SharedArray::UNINIT;
        static mut RANKS: SharedArray<u16, ITEMS> = SharedArray::UNINIT;
        static mut BASES: SharedArray<u32, BINS> = SharedArray::UNINIT;
        static mut LOCAL_BASES: SharedArray<u32, BINS> = SharedArray::UNINIT;
        static mut TOTALS: SharedArray<u32, WARPS> = SharedArray::UNINIT;
        let shared = unsafe { SharedArray::as_raw_mut_ptr(&raw mut HISTOGRAM) };
        let ranks = unsafe { SharedArray::as_raw_mut_ptr(&raw mut RANKS) };
        let bases = unsafe { SharedArray::as_raw_mut_ptr(&raw mut BASES) };
        let local_bases = unsafe { SharedArray::as_raw_mut_ptr(&raw mut LOCAL_BASES) };
        let totals = unsafe { SharedArray::as_raw_mut_ptr(&raw mut TOTALS) };
        let narrow_input = PACKED || NARROW && shift != 0;
        let narrow_output = PACKED || NARROW && shift < if final_table == 0 { 24 } else { 48 };
        let local = thread::threadIdx_x() as usize;
        let warp_index = local >> 5;
        let lane = local & 31;
        let block = thread::blockIdx_x() as usize;
        let global_block = first_block as usize + block;
        let chunk = global_block / PREFIX_ITEMS;
        let tile_count = (count as usize - global_block * ITEMS).min(ITEMS);
        for offset in 0..WARPS {
            unsafe { shared.add(offset * BINS + local).write(0) };
        }
        let base = if local < digit_bins(shift, final_table) {
            unsafe {
                histogram
                    .add(local * blocks as usize + global_block)
                    .read()
                    .wrapping_add(sums.add(local * chunks as usize + chunk).read())
                    .wrapping_add(bins.add(local).read())
            }
        } else {
            0
        };
        unsafe { bases.add(local).write(base) };
        thread::sync_threads();
        for iteration in 0..8 {
            let local_position = warp_index * 256 + iteration * 32 + lane;
            let position = block * ITEMS + local_position;
            let valid = local_position < tile_count;
            let entry = if valid {
                load_entry(input, position, final_table, narrow_input)
            } else {
                [0; 4]
            };
            let bucket = digit(entry, shift, final_table);
            let active = warp::ballot_sync(u32::MAX, valid);
            let matching = warp::match_any_sync(u32::MAX, bucket as u32) & active;
            let leader = matching.trailing_zeros().min(31);
            let mut preceding = 0;
            if valid && lane as u32 == leader {
                let counter =
                    unsafe { BlockAtomicU32::from_ptr(shared.add(warp_index * BINS + bucket)) };
                preceding = counter.fetch_add(matching.count_ones(), AtomicOrdering::Relaxed);
            }
            preceding = warp::shuffle_sync(u32::MAX, preceding, leader);
            if valid {
                let rank = preceding.wrapping_add((matching & warp::lanemask_lt()).count_ones());
                unsafe { ranks.add(local_position).write(rank as u16) };
            }
        }
        thread::sync_threads();
        let mut preceding = 0u32;
        for warp_index in 0..WARPS {
            let address = unsafe { shared.add(warp_index * BINS + local) };
            let count = unsafe { address.read() };
            unsafe { address.write(preceding) };
            preceding = preceding.wrapping_add(count);
        }
        let inclusive = block_inclusive(preceding, totals);
        unsafe {
            local_bases
                .add(local)
                .write(inclusive.wrapping_sub(preceding))
        };
        thread::sync_threads();
        for iteration in 0..8 {
            let local_position = warp_index * 256 + iteration * 32 + lane;
            if local_position < tile_count {
                let entry = load_entry(
                    input,
                    block * ITEMS + local_position,
                    final_table,
                    narrow_input,
                );
                let bucket = digit(entry, shift, final_table);
                let destination = unsafe {
                    u32::from(ranks.add(local_position).read())
                        .wrapping_add(shared.add(warp_index * BINS + bucket).read())
                        .wrapping_add(local_bases.add(bucket).read())
                };
                if (destination as usize) < tile_count {
                    store_entry(sorted, destination as usize, entry, final_table, NARROW);
                } else {
                    unsafe { DeviceAtomicU32::from_ptr(errors) }
                        .fetch_or(4, AtomicOrdering::Relaxed);
                }
            }
        }
        thread::sync_threads();
        for iteration in 0..8 {
            let position = iteration * THREADS + local;
            if position < tile_count {
                let entry = load_entry(sorted, position, final_table, NARROW);
                let bucket = digit(entry, shift, final_table);
                let destination = unsafe {
                    bases
                        .add(bucket)
                        .read()
                        .wrapping_add(position as u32)
                        .wrapping_sub(local_bases.add(bucket).read())
                };
                if destination < count {
                    store_entry(
                        output,
                        destination as usize,
                        entry,
                        final_table,
                        narrow_output,
                    );
                } else {
                    unsafe { DeviceAtomicU32::from_ptr(errors) }
                        .fetch_or(2, AtomicOrdering::Relaxed);
                }
            }
        }
    }
}
