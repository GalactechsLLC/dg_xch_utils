use cuda_device::atomic::{AtomicOrdering, BlockAtomicU32, DeviceAtomicU32};
use cuda_device::{SharedArray, cuda_module, kernel, thread, warp};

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
            if valid
                && ((final_table == 0 && entry[2] >= 1 << 28)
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

    #[kernel]
    pub fn radix_section_bounds(input: &[[u32; 4]], count: u32, bounds: *mut u32) {
        let section = thread::index_1d().get() as u32 + 1;
        if section > 3 || count as usize > input.len() {
            return;
        }
        let mut low = 0;
        let mut high = count;
        while low < high {
            let mid = low + (high - low) / 2;
            if input[mid as usize][2] >> 26 < section {
                low = mid + 1;
            } else {
                high = mid;
            }
        }
        unsafe { bounds.add(section as usize - 1).write(low) };
    }

    #[kernel]
    pub fn radix_pack_fragments(input: *const [u32; 4], output: *mut u64, count: u32) {
        let i = thread::index_1d().get();
        if i < count as usize {
            unsafe { output.add(i).write(input.add(i).cast::<u64>().read()) };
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
