use crate::{
    gpu_error,
    radix_kernels::{
        T0_BUCKETS, T1_BUCKETS, T2_BUCKETS, T2_ROTATION, T2_WORDS, digit_bins, kernels,
        t2_bucket_slot,
    },
};
use cuda_core::simt::{
    LaunchConfig,
    memory::{memcpy_dtod_async, memcpy_dtoh_async, memcpy_htod_async},
};
use cuda_core::{CudaContext, CudaStream, DeviceBuffer, IntoResult, PinnedHostBuffer};
use dg_xch_pos2::compute::check_cancelled;
use std::io::{Error, ErrorKind};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

const ITEMS: usize = 2048;
const BINS: usize = 256;
use crate::radix_kernels::PREFIX_ITEMS;
const PARTITIONS: usize = 16;
const CHUNKS: usize = PARTITIONS / 2;
const ROW_BYTES: usize = size_of::<[u32; 4]>();
const UPLOAD_ROWS: usize = 512 * 1024 * 1024 / ROW_BYTES;
const TIMEOUT: Duration = Duration::from_secs(30);

fn dimensions(max_entries: usize) -> Result<(usize, usize), Error> {
    if max_entries > u32::MAX as usize {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "CUDA radix capacity exceeds the 32-bit entry limit",
        ));
    }
    let blocks = max_entries.div_ceil(ITEMS);
    Ok((blocks, blocks.div_ceil(PREFIX_ITEMS)))
}

pub(super) fn histogram_words(max_entries: usize, tile_rows: usize) -> Result<usize, Error> {
    let blocks = dimensions(max_entries)?.0;
    let tile_blocks = dimensions(tile_rows.min(max_entries))?.0;
    // T1 and T2 only need the high nibble over the full table. All
    // remaining passes cover a single partition that fits in the tile.
    Ok((blocks * PARTITIONS).max(tile_blocks * BINS))
}

pub fn scratch_bytes(max_entries: usize) -> Result<u64, Error> {
    let (blocks, chunks) = dimensions(max_entries)?;
    blocks
        .checked_add(chunks)
        .and_then(|count| count.checked_add(1))
        .and_then(|count| count.checked_mul(BINS))
        .and_then(|count| count.checked_add(1))
        .and_then(|count| count.checked_mul(size_of::<u32>()))
        .and_then(|bytes| u64::try_from(bytes).ok())
        .ok_or_else(|| Error::other("CUDA radix metadata size overflow"))
}

// Keep in sync with Keys in cub_sort.cu.
#[cfg(feature = "cub")]
#[derive(Clone, Copy)]
#[repr(u32)]
enum CubKeys {
    Info,
    Fragments,
    Initial,
    Partition,
    MatchedInfo,
    MatchedFragments,
    MatchedHigh,
    IndexedInitial,
    LocalFragments,
}

#[derive(Clone, Copy)]
enum Layout<'a> {
    Full,
    Runs(&'a [Run]),
    Narrow,
    Packed(&'a DeviceBuffer<u32>),
    Staged {
        host: &'a PinnedHostBuffer<[u32; 4]>,
        capacity: usize,
    },
}

pub(super) fn carry_rows(count: usize) -> usize {
    count % ITEMS
}

fn stage_window(
    start: usize,
    rows: usize,
    capacity: usize,
    scratch: usize,
) -> Result<std::ops::Range<usize>, Error> {
    let base = start - carry_rows(start);
    if start > capacity || rows > capacity - start || start + rows - base > scratch {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "invalid CUDA staged radix range",
        ));
    }
    Ok(base..start + rows)
}

pub(super) fn download_window(
    stream: &CudaStream,
    source: &DeviceBuffer<[u32; 4]>,
    host: &mut PinnedHostBuffer<[u32; 4]>,
    window: std::ops::Range<usize>,
    fragments: bool,
) -> Result<(), Error> {
    if window.start > window.end
        || window.end > host.len()
        || window.len() > source.len()
        || !Arc::ptr_eq(stream.context(), source.context())
        || !Arc::ptr_eq(stream.context(), host.context())
    {
        return Err(Error::other("invalid CUDA staged table download"));
    }
    if window.is_empty() {
        return Ok(());
    }
    let stride = if fragments {
        size_of::<u64>()
    } else {
        ROW_BYTES
    };
    // Only one download is outstanding. The compute stream is writing the
    // other tile and cannot swap these allocations until the copy returns.
    unsafe {
        memcpy_dtoh_async(
            host.as_mut_ptr().cast::<u8>().add(window.start * stride),
            source.cu_deviceptr(),
            window.len() * stride,
            stream.cu_stream(),
        )
    }
    .map_err(gpu_error)?;
    stream.synchronize().map_err(gpu_error)
}

fn upload_rows(count: usize, capacity: usize) -> Result<usize, Error> {
    let limit = capacity.min(UPLOAD_ROWS);
    if count <= limit {
        return Ok(count);
    }
    // Only the last transfer may contain an incomplete radix block.
    let aligned = limit / ITEMS * ITEMS;
    if aligned == 0 {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "CUDA radix staging tile cannot hold one block",
        ));
    }
    Ok(aligned)
}

fn partition_starts(
    bins: &[u32],
    count: usize,
    capacity: usize,
) -> Result<[usize; PARTITIONS + 1], Error> {
    // Info keys use only the first sixteen bins of the high digit.
    let starts: [usize; PARTITIONS + 1] = std::array::from_fn(|i| bins[i] as usize);
    if starts[0] != 0 || !starts.is_sorted() || starts[PARTITIONS] != count {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "CUDA radix partition bounds are invalid",
        ));
    }
    if starts.windows(2).any(|pair| pair[1] - pair[0] > capacity) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "CUDA radix partition exceeds the device scratch tile",
        ));
    }
    Ok(starts)
}

// Partition the first chunk into scratch and slide each remaining chunk
// into the vacated prefix. Tapering the lengths leaves room for variation
// when a later chunk's bin moves into an earlier chunk's spent slot.
fn split_lengths(count: usize) -> [usize; CHUNKS] {
    let width = count / CHUNKS;
    let mut lengths = std::array::from_fn(|i| width - i * (width / 128));
    lengths[0] = count - lengths[1..].iter().sum::<usize>();
    lengths
}

// Logical offsets concatenate input, the optional half-table, and scratch.
// The tile can start inside an already consumed part of the half-table.
struct SplitBin {
    tile: usize,
    copies: Vec<(usize, usize, usize)>,
    gather: usize,
    direct: bool,
    output: std::ops::Range<usize>,
}

struct Run {
    address: u64,
    start: usize,
    len: usize,
}

// Complete logical radix blocks already exist in the old high-digit
// partitions. Only the blocks straddling pieces need a contiguous copy.
fn split_runs(
    pieces: &[(usize, usize, usize)],
    tile: usize,
    count: usize,
    address: impl Fn(usize) -> u64,
    mut copy: impl FnMut(usize, usize, usize) -> Result<(), Error>,
) -> Result<Vec<Run>, Error> {
    let mut runs = Vec::with_capacity(2 * pieces.len());
    let mut done = 0;
    for &(src, dst, rows) in pieces {
        let start = dst - tile;
        let end = start + rows;
        let first = start.next_multiple_of(ITEMS);
        let last = if end == count {
            end
        } else {
            end / ITEMS * ITEMS
        };
        if first >= last {
            copy(src, dst, rows)?;
            continue;
        }
        if first > start {
            copy(src, dst, first - start)?;
        }
        if last < end {
            copy(src + (last - start), tile + last, end - last)?;
        }
        if done < first {
            runs.push(Run {
                address: address(tile + done),
                start: done,
                len: first - done,
            });
        }
        runs.push(Run {
            address: address(src + (first - start)),
            start: first,
            len: last - first,
        });
        done = last;
    }
    if done < count {
        runs.push(Run {
            address: address(tile + done),
            start: done,
            len: count - done,
        });
    }
    Ok(runs)
}

// In packed mode both the half-table and the match index are idle during
// T1/T2 sorting. After the high digit, A is in the half-table and B occupies
// the main table prefix. Working backwards places each result at
// A_lower+B_lower, always beyond B's remaining rows. A's higher bins are
// now available for B[i], preserving order without copying A[i].
fn half_plan(
    count: usize,
    capacity: usize,
    starts: &[[usize; PARTITIONS + 1]; CHUNKS],
    use_cub: bool,
) -> Result<Vec<SplitBin>, Error> {
    let a = &starts[0];
    let b = &starts[1];
    let mut plan = Vec::with_capacity(PARTITIONS);
    for i in (0..PARTITIONS).rev() {
        let left = a[i + 1] - a[i];
        let right = b[i + 1] - b[i];
        let start = a[i] - count + b[i];
        if left + right > capacity {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "CUDA packed radix partition exceeds workspace",
            ));
        }
        // The top bin and any unusually large bin may not fit after A[i].
        // Gather both halves into the index in that case. The Rust-only
        // sorter can also read both runs directly into retired main rows.
        let append = use_cub && left != 0 && right <= a[PARTITIONS] - a[i + 1];
        let tile = if append { a[i] } else { a[PARTITIONS] };
        let mut copies = Vec::with_capacity(2);
        if !append && left != 0 {
            copies.push((a[i], tile, left));
        }
        if right != 0 {
            copies.push((b[i], tile + left, right));
        }
        plan.push(SplitBin {
            tile,
            gather: copies.len(),
            copies,
            direct: !append && start >= b[i + 1],
            output: start..start + left + right,
        });
    }
    Ok(plan)
}

fn split_plan(
    count: usize,
    scratch: usize,
    starts: &[[usize; PARTITIONS + 1]; CHUNKS],
) -> Result<Vec<SplitBin>, Error> {
    let mut plan = Vec::with_capacity(PARTITIONS);
    let mut pieces: [[[_; 2]; PARTITIONS]; CHUNKS] = std::array::from_fn(|j| {
        std::array::from_fn(|i| [(starts[j][i], starts[j][i + 1] - starts[j][i]), (0, 0)])
    });
    let tile = starts[0][PARTITIONS];
    let mut overflow = count + scratch;
    let mut end = count;
    for i in (0..PARTITIONS).rev() {
        let mut copies = Vec::with_capacity(2 * CHUNKS);
        let mut dst = tile;
        for chunk in &pieces {
            // Concatenate in input order, including any overflow tail.
            for (source, rows) in chunk[i] {
                if rows != 0 {
                    copies.push((source, dst, rows));
                    dst += rows;
                }
            }
        }
        // Each pair of bins retires one chunk. Transpose that chunk's
        // lower bins into the slots just vacated in earlier chunks. A bin
        // moves at most once, and its excess stays in scratch until read.
        let gather = copies.len();
        let b = i / 2;
        for j in 0..b {
            let lower = 2 * j + i % 2;
            let (source, rows) = pieces[b][lower][0];
            let (slot, room) = pieces[j][i][0];
            let keep = room.min(rows);
            let extra = rows - keep;
            if keep != 0 {
                copies.push((source, slot, keep));
            }
            if extra != 0 {
                overflow -= extra;
                copies.push((source + keep, overflow, extra));
            }
            pieces[b][lower] = [(slot, keep), (overflow, extra)];
        }
        let start = end - (dst - tile);
        // After an odd bin the current chunk is still live, after an
        // even bin only the earlier chunks survive. Chunk zero is in scratch.
        let live = i.saturating_sub(1) / 2;
        if dst > overflow || (live != 0 && start < starts[live][PARTITIONS]) {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "CUDA split radix partition exceeds the available workspace",
            ));
        }
        plan.push(SplitBin {
            tile,
            copies,
            gather,
            direct: b == 0 || start >= starts[b][PARTITIONS],
            output: start..end,
        });
        end = start;
    }
    Ok(plan)
}

const T2_CHUNKS: usize = T2_BUCKETS / PREFIX_ITEMS;
const T2_GROUP: usize = T2_ROTATION / 2;
const T2_BYTES: usize = T2_WORDS * size_of::<u32>();

// Each group expands into the front of the same allocation. Its last
// output must precede its first live source, even if CUDA schedules the
// blocks out of order. The wrapped tail is read from a separate buffer.
fn t2_groups_fit(starts: &[u32]) -> bool {
    debug_assert_eq!(starts.len(), T2_CHUNKS + 1);
    (0..T2_BUCKETS - T2_ROTATION)
        .step_by(T2_GROUP)
        .all(|first| {
            starts[(first + T2_GROUP) / PREFIX_ITEMS] as usize <= t2_bucket_slot(first) * (2 * BINS)
        })
}

pub struct Sorter {
    context: Arc<CudaContext>,
    stream: Arc<CudaStream>,
    module: kernels::LoadedModule,
    histogram: DeviceBuffer<u32>,
    sums: DeviceBuffer<u32>,
    bins: DeviceBuffer<u32>,
    errors: DeviceBuffer<u32>,
    max_entries: usize,
    coalesced: bool,
    staged: usize,
}

impl Sorter {
    pub fn new(
        context: Arc<CudaContext>,
        stream: Arc<CudaStream>,
        max_entries: usize,
    ) -> Result<Self, Error> {
        Self::with_tile(context, stream, max_entries, max_entries)
    }

    pub(super) fn with_tile(
        context: Arc<CudaContext>,
        stream: Arc<CudaStream>,
        max_entries: usize,
        tile_rows: usize,
    ) -> Result<Self, Error> {
        if !Arc::ptr_eq(&context, stream.context()) {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "CUDA radix stream belongs to a different context",
            ));
        }
        scratch_bytes(max_entries)?;
        let (_, chunks) = dimensions(max_entries)?;
        context.bind_to_thread().map_err(gpu_error)?;
        context.check_err().map_err(gpu_error)?;
        let module = kernels::load(&context).map_err(gpu_error)?;
        let words = histogram_words(max_entries, tile_rows)?;
        let histogram = DeviceBuffer::zeroed(&stream, words).map_err(gpu_error)?;
        let sums = DeviceBuffer::zeroed(&stream, chunks * BINS).map_err(gpu_error)?;
        let bins = DeviceBuffer::zeroed(&stream, BINS).map_err(gpu_error)?;
        let errors = DeviceBuffer::zeroed(&stream, 1).map_err(gpu_error)?;
        Ok(Self {
            context,
            stream,
            module,
            histogram,
            sums,
            bins,
            errors,
            max_entries,
            staged: 0,
            coalesced: std::env::var("DGX_CUDA_RADIX_COALESCED").map_or(true, |value| value != "0"),
        })
    }

    // Between complete sorts the histogram is idle. Its block-aligned
    // allocation serves as the match output tile, then returns here before
    // the next pass overwrites all live bins.
    pub(super) fn exchange_tile(&mut self, tile: &mut DeviceBuffer<[u32; 4]>) -> Result<(), Error> {
        let empty = DeviceBuffer::zeroed(&self.stream, 0).map_err(gpu_error)?;
        let words = std::mem::replace(tile, empty)
            .cast_chunks::<u32>()
            .map_err(|_| Error::other("invalid CUDA match tile"))?;
        *tile = std::mem::replace(&mut self.histogram, words)
            .cast_chunks::<[u32; 4]>()
            .map_err(|_| Error::other("unaligned CUDA histogram tile"))?;
        Ok(())
    }

    // Packing runs after the final sort. The next histogram pass either
    // writes every active bin or clears it before staged appends.
    pub(super) fn packing_offsets(&mut self) -> &mut DeviceBuffer<u32> {
        &mut self.histogram
    }

    fn wait(&self, cancelled: &AtomicBool) -> Result<(), Error> {
        let started = Instant::now();
        loop {
            check_cancelled(cancelled)?;
            if self.stream.query().map_err(gpu_error)? {
                return self.context.check_err().map_err(gpu_error);
            }
            if started.elapsed() >= TIMEOUT {
                return Err(Error::new(ErrorKind::TimedOut, "CUDA radix sort timed out"));
            }
            std::thread::sleep(Duration::from_micros(100));
        }
    }

    /// Sort the packed T0 prefix. Only the carry matcher can keep the pairs.
    /// On insufficient scratch, always expand for the Rust fallback.
    #[cfg(feature = "cub")]
    pub(super) fn try_cub_initial(
        &mut self,
        input: &mut DeviceBuffer<[u32; 4]>,
        scratch: &mut DeviceBuffer<[u32; 4]>,
        count: usize,
        keep_packed: bool,
        cancelled: &AtomicBool,
    ) -> Result<bool, Error> {
        if count != 1 << 28 {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "expected a full k28 T0",
            ));
        }
        self.sort_cub_prefix(input, scratch, count, usize::MAX, keep_packed, cancelled)
    }

    // Process whole blocks so the packed prefix ends at an aligned CUB
    // workspace. Smaller prefixes and budgets exercise both expansion paths.
    #[cfg(feature = "cub")]
    fn sort_cub_prefix(
        &mut self,
        input: &mut DeviceBuffer<[u32; 4]>,
        scratch: &mut DeviceBuffer<[u32; 4]>,
        count: usize,
        temp_limit: usize,
        keep_packed: bool,
        cancelled: &AtomicBool,
    ) -> Result<bool, Error> {
        use std::ffi::c_void;
        unsafe extern "C" {
            fn dgx_cub_sort_initial(
                input: *mut c_void,
                scratch: *mut c_void,
                count: u32,
                temp_bytes: usize,
                keep_packed: u32,
                errors: *mut u32,
                stream: *mut c_void,
                selected: *mut i32,
            ) -> i32;
        }
        check_cancelled(cancelled)?;
        if count == 0
            || !count.is_multiple_of(256)
            || count > 1 << 28
            || count > self.max_entries
            || count > input.len()
            || count > scratch.len()
            || !Arc::ptr_eq(input.context(), &self.context)
            || !Arc::ptr_eq(scratch.context(), &self.context)
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "invalid CUDA CUB T0 buffers",
            ));
        }
        let temp_bytes = (input.num_bytes() - count * size_of::<u64>()).min(temp_limit);
        let mut selected = -1;
        self.run(cancelled, |sorter| {
            // SAFETY: Each distinct allocation holds count full rows, the
            // packed prefix needs half the capacity, and count * 8 is aligned.
            // The same stream finishes the sort before expansion, and run()
            // drains that stream before the allocations can be reused.
            let status = unsafe {
                dgx_cub_sort_initial(
                    input.cu_deviceptr() as *mut c_void,
                    scratch.cu_deviceptr() as *mut c_void,
                    count as u32,
                    temp_bytes,
                    u32::from(keep_packed),
                    sorter.errors.cu_deviceptr() as *mut u32,
                    sorter.stream.cu_stream().cast(),
                    &mut selected,
                )
            };
            if status != 0 {
                return Err(Error::other(format!(
                    "CUDA CUB T0 failed with status {status}"
                )));
            }
            Ok(())
        })?;
        match selected {
            -1 | 1 => std::mem::swap(input, scratch),
            0 => {}
            _ => return Err(Error::other("invalid CUB T0 buffer selection")),
        }
        Ok(selected != -1)
    }

    /// Returns None only when the storage query found insufficient space,
    /// before launching any work on these buffers.
    ///
    /// # Safety
    /// Call inside run() with nonempty, disjoint device ranges valid until
    /// the stream drains. Each must hold count aligned rows of the given
    /// layout. The entire temp allocation must be idle on this stream.
    #[cfg(feature = "cub")]
    unsafe fn enqueue_cub(
        &self,
        buffers: [u64; 2],
        count: usize,
        keys: CubKeys,
        temp: &DeviceBuffer<u32>,
        cancelled: &AtomicBool,
    ) -> Result<Option<usize>, Error> {
        // Only output from the matcher has already been checked to fit in
        // 56 bits. Leave the general fragment path and its width check alone.
        if !matches!(keys, CubKeys::MatchedFragments)
            || std::env::var_os("DGX_CUDA_LOCAL_T3").is_some_and(|v| v == "0")
        {
            return unsafe { self.enqueue_cub_pass(buffers, count, keys, temp) };
        }
        let local =
            unsafe { self.enqueue_cub_pass(buffers, count, CubKeys::LocalFragments, temp) }?;
        let Some(ranked) = local else {
            return Ok(None);
        };
        // Wait before cub_to can overwrite the other buffer. The local
        // kernel writes only to ranked, preserving its input for a retry.
        const LOCAL_T3_RETRY: u32 = 2;
        self.wait(cancelled)?;
        let mut flags = [0];
        self.errors
            .copy_to_host(&self.stream, &mut flags)
            .map_err(gpu_error)?;
        if flags[0] != LOCAL_T3_RETRY {
            return Ok(local);
        }
        check_cancelled(cancelled)?;
        let source = ranked ^ 1;
        let retry = [buffers[source], buffers[ranked]];
        // SAFETY: run owns this one-word error buffer on the same stream.
        // The prefix sort queried both workspace sizes before starting.
        unsafe {
            cuda_core::sys::cuMemsetD32Async(
                self.errors.cu_deviceptr(),
                0,
                1,
                self.stream.cu_stream(),
            )
        }
        .result()
        .map_err(gpu_error)?;
        let selected =
            unsafe { self.enqueue_cub_pass(retry, count, CubKeys::MatchedFragments, temp) }?
                .ok_or_else(|| {
                    Error::other("insufficient CUDA CUB workspace for fragment retry")
                })?;
        // Translate the CUB selector back into the caller's buffer order.
        Ok(Some(source ^ selected))
    }

    /// Safety requirements are the same as enqueue_cub.
    #[cfg(feature = "cub")]
    unsafe fn enqueue_cub_pass(
        &self,
        [input, scratch]: [u64; 2],
        count: usize,
        keys: CubKeys,
        temp: &DeviceBuffer<u32>,
    ) -> Result<Option<usize>, Error> {
        use std::ffi::c_void;
        unsafe extern "C" {
            fn dgx_cub_sort(
                input: *mut c_void,
                scratch: *mut c_void,
                count: u32,
                keys: u32,
                temp: *mut c_void,
                bytes: usize,
                errors: *mut u32,
                stream: *mut c_void,
                selected: *mut i32,
            ) -> i32;
        }

        if temp.is_empty() {
            return Ok(None);
        }
        let mut selected = -1;
        // SAFETY: The caller supplies the device ranges. CUB writes
        // selected synchronously and queues all device work on our stream.
        let status = unsafe {
            dgx_cub_sort(
                input as *mut c_void,
                scratch as *mut c_void,
                count as u32,
                keys as u32,
                temp.cu_deviceptr() as *mut c_void,
                temp.num_bytes(),
                self.errors.cu_deviceptr() as *mut u32,
                self.stream.cu_stream().cast(),
                &mut selected,
            )
        };
        if status != 0 {
            return Err(Error::other(format!(
                "CUDA CUB sort failed with status {status}"
            )));
        }
        match selected {
            -1 => Ok(None),
            0 | 1 => Ok(Some(selected as usize)),
            _ => Err(Error::other("invalid CUB radix buffer selection")),
        }
    }

    /// Split sorts have a fixed destination within the allocation.
    /// Safety requirements are the same as enqueue_cub. The destination
    /// must be one of the two ranges supplied to CUB.
    #[cfg(feature = "cub")]
    unsafe fn cub_to(
        &self,
        buffers: [u64; 2],
        dst: u64,
        count: usize,
        keys: CubKeys,
        temp: &DeviceBuffer<u32>,
        cancelled: &AtomicBool,
    ) -> Result<bool, Error> {
        debug_assert!(buffers.contains(&dst));
        let Some(selected) = (unsafe { self.enqueue_cub(buffers, count, keys, temp, cancelled) })?
        else {
            return Ok(false);
        };
        if buffers[selected] != dst {
            let stride = match keys {
                CubKeys::Initial
                | CubKeys::IndexedInitial
                | CubKeys::Fragments
                | CubKeys::MatchedFragments
                | CubKeys::LocalFragments => size_of::<u64>(),
                _ => ROW_BYTES,
            };
            unsafe {
                memcpy_dtod_async(
                    dst,
                    buffers[selected],
                    count * stride,
                    self.stream.cu_stream(),
                )
            }
            .map_err(gpu_error)?;
        }
        Ok(true)
    }

    /// Use the previous match index as scratch. The next stage rebuilds
    /// every index entry or overwrites it with the encoded payload.
    #[cfg(feature = "cub")]
    /// Set FROM_MATCH only for rows checked by write_match and a successful
    /// dispatch status. Other input needs a separate key-width check.
    pub(super) fn try_cub<const FROM_MATCH: bool>(
        &mut self,
        input: &mut DeviceBuffer<[u32; 4]>,
        scratch: &mut DeviceBuffer<[u32; 4]>,
        count: usize,
        fragments: bool,
        index: &mut DeviceBuffer<u32>,
        cancelled: &AtomicBool,
    ) -> Result<bool, Error> {
        check_cancelled(cancelled)?;
        if count > self.max_entries
            || count > input.len()
            || count > scratch.len()
            || !Arc::ptr_eq(index.context(), &self.context)
            || !Arc::ptr_eq(input.context(), &self.context)
            || !Arc::ptr_eq(scratch.context(), &self.context)
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "invalid CUDA CUB buffers",
            ));
        }
        if count == 0 {
            return Ok(true);
        }
        if index.is_empty() {
            return Ok(false);
        }
        let keys = match (FROM_MATCH, fragments) {
            (true, true) => CubKeys::MatchedFragments,
            (true, false) => CubKeys::MatchedInfo,
            (false, true) => CubKeys::Fragments,
            (false, false) => CubKeys::Info,
        };
        let mut selected = None;
        self.run(cancelled, |sorter| {
            // SAFETY: Both distinct, aligned device allocations have at
            // least count full rows. Packed fragments need only half that
            // space. The old index is idle until the sort completes.
            selected = unsafe {
                sorter.enqueue_cub(
                    [input.cu_deviceptr(), scratch.cu_deviceptr()],
                    count,
                    keys,
                    index,
                    cancelled,
                )
            }?;
            Ok(())
        })?;
        if selected == Some(1) {
            std::mem::swap(input, scratch);
        }
        Ok(selected.is_some())
    }

    pub fn sort(
        &mut self,
        input: &mut DeviceBuffer<[u32; 4]>,
        scratch: &mut DeviceBuffer<[u32; 4]>,
        count: usize,
        final_table: bool,
        cancelled: &AtomicBool,
    ) -> Result<(), Error> {
        self.sort_impl(input, scratch, count, final_table, false, cancelled)
    }

    /// Generation emits `[position, 0, info, 0]`. Only position and info need
    /// to travel between radix passes.
    pub fn sort_initial(
        &mut self,
        input: &mut DeviceBuffer<[u32; 4]>,
        scratch: &mut DeviceBuffer<[u32; 4]>,
        count: usize,
        cancelled: &AtomicBool,
    ) -> Result<(), Error> {
        self.sort_impl(input, scratch, count, false, true, cancelled)
    }

    /// Only the low two words of a final entry are part of the fragment.
    /// The remaining words are unspecified after sorting.
    pub fn sort_fragments(
        &mut self,
        input: &mut DeviceBuffer<[u32; 4]>,
        scratch: &mut DeviceBuffer<[u32; 4]>,
        count: usize,
        cancelled: &AtomicBool,
    ) -> Result<(), Error> {
        self.sort_impl(input, scratch, count, true, true, cancelled)
    }

    fn sort_impl(
        &mut self,
        input: &mut DeviceBuffer<[u32; 4]>,
        scratch: &mut DeviceBuffer<[u32; 4]>,
        count: usize,
        final_table: bool,
        narrow: bool,
        cancelled: &AtomicBool,
    ) -> Result<(), Error> {
        check_cancelled(cancelled)?;
        // For T0, both writes to scratch are packed. The fourth pass
        // expands back into the original input allocation.
        let scratch_rows = if narrow && self.coalesced && !final_table {
            count.div_ceil(2)
        } else {
            count
        };
        if count > self.max_entries
            || count > input.len()
            || scratch_rows > scratch.len()
            || !Arc::ptr_eq(input.context(), &self.context)
            || !Arc::ptr_eq(scratch.context(), &self.context)
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "CUDA radix input exceeds capacity or belongs to a different context",
            ));
        }
        if count == 0 {
            return Ok(());
        }
        let digits = if final_table { 7 } else { 4 };
        let layout = if narrow { Layout::Narrow } else { Layout::Full };
        self.run(cancelled, |sorter| {
            sorter.passes(
                [input.cu_deviceptr(), scratch.cu_deviceptr()],
                count,
                final_table,
                layout,
                0..digits,
                cancelled,
            )
        })?;
        if !digits.is_multiple_of(2) {
            std::mem::swap(input, scratch);
        }
        Ok(())
    }

    /// Stable T1/T2 sort for rows validated by write_match and a successful
    /// dispatch status. Only the high-digit partition offsets return to the host.
    pub(super) fn sort_split(
        &mut self,
        input: &mut DeviceBuffer<[u32; 4]>,
        scratch: &mut DeviceBuffer<[u32; 4]>,
        pairs: Option<&mut DeviceBuffer<[u32; 4]>>,
        count: usize,
        use_cub: bool,
        cancelled: &AtomicBool,
    ) -> Result<bool, Error> {
        check_cancelled(cancelled)?;
        let lengths = split_lengths(count);
        if count > self.max_entries
            || count > input.len()
            || lengths[0] > scratch.len()
            || pairs.as_ref().is_some_and(|p| {
                p.len() < count.div_ceil(2) || !Arc::ptr_eq(p.context(), &self.context)
            })
            || !Arc::ptr_eq(input.context(), &self.context)
            || !Arc::ptr_eq(scratch.context(), &self.context)
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "invalid CUDA split radix buffers",
            ));
        }
        if count < CHUNKS
            || (count <= scratch.len() && dimensions(count)?.0 * BINS <= self.histogram.len())
        {
            self.sort(input, scratch, count, false, cancelled)?;
            return Ok(false);
        }
        let rows = input.cu_deviceptr();
        let tile = scratch.cu_deviceptr();
        // Logical addresses concatenate input, optional pairs, then scratch.
        let (chunks, lengths, first, prefix) = if let Some(pairs) = pairs {
            let n = count.div_ceil(2);
            let mut halves = [0; CHUNKS];
            halves[..2].copy_from_slice(&[n, count - n]);
            (2, halves, pairs.cu_deviceptr(), count + n)
        } else {
            (CHUNKS, lengths, tile, count)
        };
        let address = |i: usize| {
            if i < count {
                rows + (i * ROW_BYTES) as u64
            } else if i < prefix {
                first + ((i - count) * ROW_BYTES) as u64
            } else {
                tile + ((i - prefix) * ROW_BYTES) as u64
            }
        };
        let mut high_cub = use_cub;
        let mut all_cub = use_cub;
        self.run(cancelled, |sorter| {
            let mut starts = [[0; PARTITIONS + 1]; CHUNKS];
            // The high digit uses only sixteen rows of the prefix sums.
            // Save all chunk bounds in the unused tail for one readback.
            const STRIDE: usize = (PARTITIONS + 1) * size_of::<u32>();
            let active = dimensions(lengths[0])?.1 * PARTITIONS;
            if active + chunks * (PARTITIONS + 1) > sorter.sums.len() {
                return Err(Error::other("CUDA radix prefix workspace is too small"));
            }
            let bounds = sorter.sums.cu_deviceptr() + (active * size_of::<u32>()) as u64;
            let mut source = 0;
            for (j, len) in lengths.into_iter().take(chunks).enumerate() {
                let target = if j == 0 { count } else { source - lengths[0] };
                let buffers = [address(source), address(target)];
                let chunk_bounds = bounds + (j * STRIDE) as u64;
                starts[j][0] = target;
                source += len;
                #[cfg(feature = "cub")]
                if all_cub {
                    // SAFETY: The first chunk goes to a separate allocation.
                    // The others fit in retired input since none exceeds lengths[0].
                    // The histogram is idle until CUB finishes on this stream.
                    if unsafe {
                        sorter.cub_to(
                            buffers,
                            buffers[1],
                            len,
                            CubKeys::MatchedHigh,
                            &sorter.histogram,
                            cancelled,
                        )
                    }? {
                        // The checked tail of sums holds one boundary array
                        // per chunk, including the last exclusive offset.
                        unsafe {
                            sorter.module.radix_chunk_bounds(
                                &sorter.stream,
                                LaunchConfig::for_num_elems((PARTITIONS + 1) as u32),
                                buffers[1] as *const [u32; 4],
                                len as u32,
                                chunk_bounds as *mut u32,
                            )
                        }
                        .map_err(gpu_error)?;
                        continue;
                    }
                }
                // Smaller low-digit bins can still fit CUB's workspace.
                high_cub = false;
                sorter.passes(buffers, len, false, Layout::Full, 3..4, cancelled)?;
                unsafe {
                    memcpy_dtod_async(
                        chunk_bounds,
                        sorter.bins.cu_deviceptr(),
                        STRIDE,
                        sorter.stream.cu_stream(),
                    )
                }
                .map_err(gpu_error)?;
            }
            sorter.check_output(cancelled)?;
            let mut bins = [[0u32; PARTITIONS + 1]; CHUNKS];
            unsafe {
                cuda_core::sys::cuMemcpyDtoH_v2(bins.as_mut_ptr().cast(), bounds, chunks * STRIDE)
            }
            .result()
            .map_err(gpu_error)?;
            for (j, len) in lengths.into_iter().take(chunks).enumerate() {
                let target = starts[j][0];
                starts[j] = partition_starts(&bins[j], len, len)?.map(|offset| target + offset);
            }
            let stream = sorter.stream.cu_stream();
            let copy = |from, to, len: usize| {
                unsafe { memcpy_dtod_async(address(to), address(from), len * ROW_BYTES, stream) }
                    .map_err(gpu_error)
            };
            let plan = if chunks == 2 {
                half_plan(count, scratch.len(), &starts, all_cub)?
            } else {
                split_plan(count, scratch.len(), &starts)?
            };
            for bin in plan {
                check_cancelled(cancelled)?;
                let tile = bin.tile;
                let gather = address(tile);
                let dst = address(bin.output.start);
                let len = bin.output.len();
                let (pieces, moves) = bin.copies.split_at(bin.gather);
                // Let CUB handle all three remaining bytes in one call.
                // For the Rust fallback, scatter the first byte directly
                // into retired space whenever possible.
                let direct = !all_cub && bin.direct && len > ITEMS;
                if direct {
                    // The first scatter targets only retired space. Once
                    // it finishes all input pieces are available for reuse.
                    let runs = split_runs(pieces, tile, len, address, copy)?;
                    sorter.passes(
                        [gather, dst],
                        len,
                        false,
                        Layout::Runs(&runs),
                        0..1,
                        cancelled,
                    )?;
                } else {
                    for &(from, to, rows) in pieces {
                        copy(from, to, rows)?;
                    }
                }
                for &(from, to, rows) in moves {
                    copy(from, to, rows)?;
                }
                if len != 0 {
                    let (buffers, digits) = if direct {
                        ([dst, gather], 1..3)
                    } else {
                        ([gather, dst], 0..3)
                    };
                    #[cfg(feature = "cub")]
                    if all_cub {
                        // SAFETY: Both plans reserve disjoint input and
                        // scratch ranges for each bin. Their moves are queued
                        // above. The next radix pass rebuilds the histogram.
                        if unsafe {
                            sorter.cub_to(
                                buffers,
                                dst,
                                len,
                                CubKeys::Partition,
                                &sorter.histogram,
                                cancelled,
                            )
                        }? {
                            continue;
                        }
                    }
                    all_cub = false;
                    sorter.passes(buffers, len, false, Layout::Full, digits, cancelled)?;
                }
            }
            Ok(())
        })?;
        Ok(high_cub && all_cub)
    }

    // The idle radix histogram holds bucket counts across launches.
    pub(super) fn begin_buckets(&mut self) -> Result<*mut u32, Error> {
        if self.histogram.len() < 2 * T1_BUCKETS + 1 || self.sums.len() <= T1_BUCKETS / PREFIX_ITEMS
        {
            return Err(Error::other("insufficient CUDA T1 bucket workspace"));
        }
        let counters = self.histogram.cu_deviceptr();
        unsafe {
            cuda_core::sys::cuMemsetD32Async(counters, 0, T1_BUCKETS, self.stream.cu_stream())
        }
        .result()
        .map_err(gpu_error)?;
        Ok(counters as *mut u32)
    }

    pub(super) fn bucket_starts(&self) -> *mut u32 {
        (self.histogram.cu_deviceptr() + (T1_BUCKETS * size_of::<u32>()) as u64) as *mut u32
    }

    // T0 and T1 sort into the half table. T2 expands in place in the full
    // table, using the retired half table to hold its wrapped tail.
    pub(super) fn expand_buckets(
        &mut self,
        table: u32,
        rows: &mut DeviceBuffer<[u32; 4]>,
        pairs: &mut DeviceBuffer<[u32; 4]>,
        index: &mut DeviceBuffer<u32>,
        spill: Option<&DeviceBuffer<u32>>,
        count: usize,
        cancelled: &AtomicBool,
    ) -> Result<Option<bool>, Error> {
        if count > rows.len()
            || rows.num_bytes() < T2_BUCKETS * T2_BYTES
            || pairs.num_bytes() < count * size_of::<u64>()
            || (table == 2 && spill.is_none() && pairs.num_bytes() < T2_ROTATION * T2_BYTES)
            || index.len() <= T1_BUCKETS * BINS
            || spill.is_some_and(|ext| {
                table != 2
                    || pairs.len() < count
                    || ext.len() < T2_BUCKETS * crate::radix_kernels::T1_SLOTS
            })
        {
            return Err(Error::other("invalid CUDA expansion workspace"));
        }
        let base = rows.cu_deviceptr();
        let save = pairs.cu_deviceptr();
        let n = match table {
            0 => T0_BUCKETS,
            1 => T1_BUCKETS,
            _ => T2_BUCKETS,
        };
        let chunks = n / PREFIX_ITEMS;
        let offsets = self.histogram.cu_deviceptr() as *mut u32;
        let sums = self.sums.cu_deviceptr() as *mut u32;
        let launch = |blocks: usize| LaunchConfig {
            grid_dim: (blocks as u32, 1, 1),
            block_dim: (BINS as u32, 1, 1),
            shared_mem_bytes: 0,
        };
        let mut expanded = false;
        self.run(cancelled, |sorter| {
            // Scan one logical bin. Append the overall total to the chunk
            // starts so only the small top level needs to cross PCIe.
            unsafe {
                sorter
                    .module
                    .radix_prefix_chunks(
                        &sorter.stream,
                        launch(chunks),
                        offsets,
                        n as u32,
                        chunks as u32,
                        sums,
                    )
                    .map_err(gpu_error)?;
                sorter
                    .module
                    .radix_prefix_totals(
                        &sorter.stream,
                        launch(1),
                        sums,
                        chunks as u32,
                        sums.add(chunks),
                    )
                    .map_err(gpu_error)?;
            }
            sorter.wait(cancelled)?;
            let mut starts = [0u32; T1_BUCKETS / PREFIX_ITEMS + 1];
            unsafe {
                cuda_core::sys::cuMemcpyDtoH_v2(
                    starts.as_mut_ptr().cast(),
                    sorter.sums.cu_deviceptr(),
                    (chunks + 1) * size_of::<u32>(),
                )
            }
            .result()
            .map_err(gpu_error)?;
            if starts[chunks] as usize != count {
                return Err(Error::other("CUDA bucket count mismatch"));
            }
            if table == 0 {
                sorter.bins.zero_async(&sorter.stream).map_err(gpu_error)?;
                unsafe {
                    sorter.module.t0_expand(
                        &sorter.stream,
                        launch(n),
                        base as *const u64,
                        offsets,
                        sums,
                        sorter.bins.cu_deviceptr() as *mut u32,
                        save as *mut u64,
                        index.cu_deviceptr() as *mut u32,
                    )
                }
                .map_err(gpu_error)?;
            } else if table == 1 {
                unsafe {
                    sorter.module.t1_expand(
                        &sorter.stream,
                        launch(n),
                        base as *const u64,
                        offsets,
                        sums,
                        sorter.bucket_starts(),
                        save as *mut u64,
                        index.cu_deviceptr() as *mut u32,
                    )
                }
                .map_err(gpu_error)?;
            } else if let Some(ext) = spill {
                // Compact T1 is retired. Write full T2 there directly, with no
                // rotation or wrapped-tail copy, while reading the other table.
                sorter.bins.zero_async(&sorter.stream).map_err(gpu_error)?;
                unsafe {
                    sorter.module.t2_expand_wide(
                        &sorter.stream,
                        launch(n),
                        base as *const u32,
                        offsets,
                        sums,
                        0,
                        save as *mut u128,
                        index.cu_deviceptr() as *mut u32,
                        sorter.bins.cu_deviceptr() as *mut u32,
                        ext.cu_deviceptr() as *const u32,
                    )
                }
                .map_err(gpu_error)?;
            } else {
                if !t2_groups_fit(&starts[..=T2_CHUNKS]) {
                    return Ok(());
                }
                sorter.bins.zero_async(&sorter.stream).map_err(gpu_error)?;
                // Preflight is complete. Both input buffers may now be overwritten.
                unsafe {
                    memcpy_dtod_async(
                        save,
                        base,
                        T2_ROTATION * T2_BYTES,
                        sorter.stream.cu_stream(),
                    )
                }
                .map_err(gpu_error)?;
                for first in (0..T2_BUCKETS).step_by(T2_GROUP) {
                    let slot = t2_bucket_slot(first);
                    let source = if slot < T2_ROTATION { save } else { base };
                    let src = source + (slot * T2_BYTES) as u64;
                    unsafe {
                        sorter.module.t2_expand(
                            &sorter.stream,
                            launch(T2_GROUP),
                            src as *const u32,
                            offsets,
                            sums,
                            first as u32,
                            base as *mut u128,
                            index.cu_deviceptr() as *mut u32,
                            sorter.bins.cu_deviceptr() as *mut u32,
                        )
                    }
                    .map_err(gpu_error)?;
                }
            }
            expanded = true;
            Ok(())
        })?;
        if !expanded {
            return Ok(None);
        }
        let mut flags = [0; BINS];
        if table != 1 {
            self.bins
                .copy_to_host(&self.stream, &mut flags)
                .map_err(gpu_error)?;
        }
        Ok(Some(table != 1 && flags[0] == 0))
    }

    /// Find the four section ranges before any matching can overwrite rows.
    pub(super) fn section_bounds(
        &mut self,
        input: &DeviceBuffer<[u32; 4]>,
        count: usize,
        cancelled: &AtomicBool,
    ) -> Result<[usize; 5], Error> {
        if count > self.max_entries
            || count > input.len()
            || !Arc::ptr_eq(input.context(), &self.context)
        {
            return Err(Error::other("invalid CUDA section input"));
        }
        unsafe {
            self.module.radix_section_bounds(
                &self.stream,
                LaunchConfig::for_num_elems(3),
                input,
                count as u32,
                self.bins.cu_deviceptr() as *mut u32,
            )
        }
        .map_err(gpu_error)?;
        self.wait(cancelled)?;
        let mut bounds = [0; BINS];
        self.bins
            .copy_to_host(&self.stream, &mut bounds)
            .map_err(gpu_error)?;
        Ok([
            0,
            bounds[0] as usize,
            bounds[1] as usize,
            bounds[2] as usize,
            count,
        ])
    }

    /// The full workspace can emit pairs directly into one table and use
    /// the other for the alternating passes. Leave the sorted pairs packed.
    pub(super) fn sort_fragment_pairs(
        &mut self,
        input: &mut DeviceBuffer<[u32; 4]>,
        scratch: &mut DeviceBuffer<[u32; 4]>,
        tile: &DeviceBuffer<u32>,
        count: usize,
        cancelled: &AtomicBool,
    ) -> Result<(), Error> {
        check_cancelled(cancelled)?;
        if count > self.max_entries
            || count > input.len()
            || count > scratch.len()
            || !Arc::ptr_eq(input.context(), &self.context)
            || !Arc::ptr_eq(scratch.context(), &self.context)
            || !Arc::ptr_eq(tile.context(), &self.context)
        {
            return Err(Error::other("invalid CUDA fragment pair buffers"));
        }
        if count != 0 {
            self.run(cancelled, |sorter| {
                sorter.passes(
                    [input.cu_deviceptr(), scratch.cu_deviceptr()],
                    count,
                    true,
                    Layout::Packed(tile),
                    0..7,
                    cancelled,
                )
            })?;
            std::mem::swap(input, scratch);
        }
        Ok(())
    }

    /// With a separate pair buffer, T0 stays there for matching and T3
    /// finishes in the main table for encoding. Otherwise sort between the
    /// two halves of the main table and expand T0 for section retirement.
    pub(super) fn sort_split_endpoint(
        &mut self,
        input: &mut DeviceBuffer<[u32; 4]>,
        pairs: Option<&mut DeviceBuffer<[u32; 4]>>,
        tile: &mut DeviceBuffer<u32>,
        count: usize,
        fragments: bool,
        use_cub: bool,
        cancelled: &AtomicBool,
    ) -> Result<bool, Error> {
        check_cancelled(cancelled)?;
        if (fragments && !self.coalesced)
            || count > self.max_entries
            || count > input.len()
            || pairs.as_ref().is_some_and(|p| {
                p.len() < count.div_ceil(2) || !Arc::ptr_eq(p.context(), &self.context)
            })
            || (count != 0 && tile.num_bytes() < size_of::<u64>())
            || !Arc::ptr_eq(input.context(), &self.context)
            || !Arc::ptr_eq(tile.context(), &self.context)
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "invalid CUDA split endpoint buffers",
            ));
        }
        if count == 0 {
            return Ok(false);
        }
        let base = input.cu_deviceptr();
        let separate = pairs.is_some();
        let buffers = match pairs {
            Some(pairs) => [pairs.cu_deviceptr(), base],
            None => [base, base + (count * size_of::<u64>()) as u64],
        };
        #[cfg(feature = "cub")]
        let dst = buffers[usize::from(separate && fragments)];
        let mut used_cub = use_cub;
        self.run(cancelled, |sorter| {
            #[cfg(feature = "cub")]
            if use_cub {
                check_cancelled(cancelled)?;
                // With separate buffers T0 is checked by resident_build_index
                // and T3 comes directly from validated write_match output.
                let keys = match (separate, fragments) {
                    (true, false) => CubKeys::IndexedInitial,
                    (true, true) => CubKeys::MatchedFragments,
                    (false, false) => CubKeys::Initial,
                    (false, true) => CubKeys::Fragments,
                };
                // SAFETY: Distinct allocations or disjoint halves hold
                // count aligned pairs. The index is idle during the sort.
                used_cub = unsafe { sorter.cub_to(buffers, dst, count, keys, tile, cancelled) }?;
            }
            if !cfg!(feature = "cub") || !used_cub {
                used_cub = false;
                let digits = if fragments { 7 } else { 4 };
                sorter.passes(
                    buffers,
                    count,
                    fragments,
                    Layout::Packed(tile),
                    0..digits,
                    cancelled,
                )?;
                if fragments && !separate {
                    // Only the in-place layout needs a copy after seven passes.
                    unsafe {
                        memcpy_dtod_async(
                            base,
                            buffers[1],
                            count * size_of::<u64>(),
                            sorter.stream.cu_stream(),
                        )
                    }
                    .map_err(gpu_error)?;
                }
            }
            if !fragments && !separate {
                sorter.expand(base, count, tile, false, cancelled)?;
            }
            Ok(())
        })?;
        Ok(used_cub)
    }

    pub(super) fn expand_fragments(
        &mut self,
        input: &mut DeviceBuffer<[u32; 4]>,
        count: usize,
        cancelled: &AtomicBool,
    ) -> Result<(), Error> {
        if count > input.len()
            || count > self.max_entries
            || !Arc::ptr_eq(input.context(), &self.context)
        {
            return Err(Error::other("invalid CUDA packed fragments"));
        }
        self.run(cancelled, |sorter| {
            sorter.expand(
                input.cu_deviceptr(),
                count,
                &sorter.histogram,
                true,
                cancelled,
            )
        })
    }

    /// T0 starts in the low half of the table. T3 is uploaded to the high
    /// half so its odd number of passes also leaves the result at the base.
    /// Each half has room for exactly count two-word records.
    pub(super) fn sort_packed(
        &mut self,
        device: &mut DeviceBuffer<[u32; 4]>,
        tile: &mut DeviceBuffer<u32>,
        fragments: Option<&PinnedHostBuffer<[u32; 4]>>,
        count: usize,
        cancelled: &AtomicBool,
    ) -> Result<(), Error> {
        check_cancelled(cancelled)?;
        let tile_rows = tile.num_bytes() / size_of::<u64>();
        if count > self.max_entries
            || count > device.len()
            || !Arc::ptr_eq(device.context(), &self.context)
            || !Arc::ptr_eq(tile.context(), &self.context)
            || fragments.is_some_and(|rows| {
                count > rows.len() || !Arc::ptr_eq(rows.context(), &self.context)
            })
            || (count != 0 && tile_rows == 0)
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "invalid packed CUDA radix buffers",
            ));
        }
        if count == 0 {
            return Ok(());
        }
        let low = device.cu_deviceptr();
        let high = low + (count * size_of::<u64>()) as u64;
        self.run(cancelled, |sorter| {
            let stream = sorter.stream.cu_stream();
            let final_table = fragments.is_some();
            let (buffers, digits) = if let Some(rows) = fragments {
                // run() drains this stream on error before releasing rows.
                unsafe { memcpy_htod_async(high, rows.as_ptr(), count * size_of::<u64>(), stream) }
                    .map_err(gpu_error)?;
                ([high, low], 7)
            } else {
                ([low, high], 4)
            };
            sorter.passes(
                buffers,
                count,
                final_table,
                Layout::Packed(tile),
                0..digits,
                cancelled,
            )?;

            sorter.expand(low, count, tile, final_table, cancelled)
        })
    }

    fn expand(
        &self,
        low: u64,
        count: usize,
        tile: &DeviceBuffer<u32>,
        final_table: bool,
        cancelled: &AtomicBool,
    ) -> Result<(), Error> {
        let tile_rows = tile.num_bytes() / size_of::<u64>();
        if count != 0 && tile_rows == 0 {
            return Err(Error::other("empty CUDA expansion tile"));
        }
        let stream = self.stream.cu_stream();
        // Expand from the end. For a live prefix of n pairs, rows at
        // ceil(n/2) and above expand entirely beyond the unread pairs.
        // Stage the final prefix in the idle index to avoid aliasing.
        let mut end = count;
        while end != 0 {
            check_cancelled(cancelled)?;
            let start = if end <= tile_rows { 0 } else { end.div_ceil(2) };
            let source = if start == 0 {
                unsafe {
                    memcpy_dtod_async(tile.cu_deviceptr(), low, end * size_of::<u64>(), stream)
                }
                .map_err(gpu_error)?;
                tile.cu_deviceptr()
            } else {
                low + (start * size_of::<u64>()) as u64
            };
            let rows = (end - start) as u32;
            unsafe {
                self.module.radix_expand(
                    &self.stream,
                    LaunchConfig::for_num_elems(rows),
                    source as *const u64,
                    (low + (start * ROW_BYTES) as u64) as *mut [u32; 4],
                    rows,
                    u32::from(final_table),
                )
            }
            .map_err(gpu_error)?;
            end = start;
        }
        Ok(())
    }

    /// Count T1/T2's high digit while the match output is still resident.
    /// Each call re-counts the preceding partial block, then retains the new
    /// tail in the first scratch rows for the following dispatch.
    pub(super) fn prepare_info_rows(
        &mut self,
        scratch: &DeviceBuffer<[u32; 4]>,
        next: &mut DeviceBuffer<[u32; 4]>,
        start: usize,
        rows: usize,
    ) -> Result<std::ops::Range<usize>, Error> {
        let window = stage_window(start, rows, self.max_entries, scratch.len())?;
        if start != self.staged
            || carry_rows(window.end) > next.len()
            || !Arc::ptr_eq(scratch.context(), &self.context)
            || !Arc::ptr_eq(next.context(), &self.context)
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "invalid CUDA radix staging sequence",
            ));
        }
        if rows == 0 {
            return Ok(start..start);
        }
        self.context.bind_to_thread().map_err(gpu_error)?;
        self.context.check_err().map_err(gpu_error)?;
        let (blocks, _) = dimensions(self.max_entries)?;
        let stream = self.stream.cu_stream();
        let source = scratch.cu_deviceptr();
        let result = (|| {
            // The final table length is unknown until the last dispatch.
            // Scan at the allocated stride, with zeroes beyond the live prefix.
            if start == 0 {
                self.errors.zero_async(&self.stream).map_err(gpu_error)?;
                self.histogram.zero_async(&self.stream).map_err(gpu_error)?;
            }
            let config = LaunchConfig {
                grid_dim: (window.len().div_ceil(ITEMS) as u32, 1, 1),
                block_dim: (256, 1, 1),
                shared_mem_bytes: 0,
            };
            let tail = carry_rows(window.end);
            let full = window.len() - tail;
            // Only the incomplete block moves to the next match tile.
            unsafe {
                self.module
                    .radix_histogram(
                        &self.stream,
                        config,
                        source as *const [u32; 4],
                        window.end as u32,
                        (window.start / ITEMS) as u32,
                        blocks as u32,
                        24,
                        0,
                        0,
                        self.histogram.cu_deviceptr() as *mut u32,
                        self.errors.cu_deviceptr() as *mut u32,
                    )
                    .map_err(gpu_error)?;
                if tail != 0 {
                    memcpy_dtod_async(
                        next.cu_deviceptr(),
                        source + (full * ROW_BYTES) as u64,
                        tail * ROW_BYTES,
                        stream,
                    )
                    .map_err(gpu_error)?;
                }
            }
            Ok::<_, Error>(())
        })();
        self.stream.synchronize().map_err(gpu_error)?;
        result?;
        self.staged = window.end;
        Ok(window)
    }

    #[cfg(test)]
    fn stage_info_rows(
        &mut self,
        scratch: &mut DeviceBuffer<[u32; 4]>,
        host: &mut PinnedHostBuffer<[u32; 4]>,
        start: usize,
        rows: usize,
    ) -> Result<(), Error> {
        let mut next = DeviceBuffer::zeroed(&self.stream, scratch.len()).map_err(gpu_error)?;
        let window = self.prepare_info_rows(scratch, &mut next, start, rows)?;
        download_window(&self.stream, scratch, host, window, false)?;
        if rows != 0 {
            std::mem::swap(scratch, &mut next);
        }
        Ok(())
    }

    /// Scatter each staged block once, then reuse the tile for local sorts.
    ///
    /// # Safety
    /// The first `count` host rows must be the unmodified output of sequential
    /// prepare_info_rows calls downloaded with download_window. Otherwise the scatter offsets
    /// would describe a different input and output ranges could overlap.
    pub(super) unsafe fn sort_from_host(
        &mut self,
        host: &PinnedHostBuffer<[u32; 4]>,
        device: &mut DeviceBuffer<[u32; 4]>,
        tile: &mut DeviceBuffer<u32>,
        count: usize,
        cancelled: &AtomicBool,
    ) -> Result<(), Error> {
        check_cancelled(cancelled)?;
        if count != self.staged
            || count > self.max_entries
            || count > device.len()
            || count > host.len()
            || !Arc::ptr_eq(host.context(), &self.context)
            || !Arc::ptr_eq(device.context(), &self.context)
            || !Arc::ptr_eq(tile.context(), &self.context)
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "CUDA radix input exceeds capacity or belongs to a different context",
            ));
        }
        if count == 0 {
            return Ok(());
        }
        // Preserve invalid-key flags across every match batch. run() clears
        // them only after all precomputed blocks have passed validation.
        self.context.bind_to_thread().map_err(gpu_error)?;
        self.check_output(cancelled)?;
        let capacity = tile.num_bytes() / ROW_BYTES;
        self.run(cancelled, |sorter| {
            sorter.passes(
                [tile.cu_deviceptr(), device.cu_deviceptr()],
                count,
                false,
                Layout::Staged { host, capacity },
                3..4,
                cancelled,
            )?;
            sorter.check_output(cancelled)?;
            let mut bins = [0; BINS];
            sorter
                .bins
                .copy_to_host(&sorter.stream, &mut bins)
                .map_err(gpu_error)?;
            let starts = partition_starts(&bins, count, capacity)?;
            for bounds in starts.windows(2) {
                let len = bounds[1] - bounds[0];
                if len <= 1 {
                    continue;
                }
                let base = device.cu_deviceptr() + (bounds[0] * ROW_BYTES) as u64;
                sorter.passes(
                    [base, tile.cu_deviceptr()],
                    len,
                    false,
                    Layout::Full,
                    0..3,
                    cancelled,
                )?;
                // Three passes leave the result in the tile.
                unsafe {
                    memcpy_dtod_async(
                        base,
                        tile.cu_deviceptr(),
                        len * ROW_BYTES,
                        sorter.stream.cu_stream(),
                    )
                }
                .map_err(gpu_error)?;
            }
            Ok(())
        })
    }

    fn run(
        &mut self,
        cancelled: &AtomicBool,
        enqueue: impl FnOnce(&mut Self) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.context.bind_to_thread().map_err(gpu_error)?;
        self.context.check_err().map_err(gpu_error)?;
        self.staged = 0;
        let result = (|| {
            self.errors.zero_async(&self.stream).map_err(gpu_error)?;
            enqueue(self)?;
            self.check_output(cancelled)
        })();
        if result.is_err() {
            self.stream.synchronize().map_err(gpu_error)?;
        }
        result
    }

    fn check_output(&self, cancelled: &AtomicBool) -> Result<(), Error> {
        self.wait(cancelled)?;
        let mut errors = [0];
        self.errors
            .copy_to_host(&self.stream, &mut errors)
            .map_err(gpu_error)?;
        if errors[0] != 0 {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!("CUDA radix rejected data: flags={:#x}", errors[0]),
            ));
        }
        check_cancelled(cancelled)
    }

    fn passes(
        &mut self,
        [mut input, mut scratch]: [u64; 2],
        count: usize,
        final_table: bool,
        layout: Layout<'_>,
        digits: std::ops::Range<u32>,
        cancelled: &AtomicBool,
    ) -> Result<(), Error> {
        let staged = matches!(layout, Layout::Staged { .. });
        let (blocks, chunks) = dimensions(if staged { self.max_entries } else { count })?;
        // The match index is idle throughout the packed endpoint sort.
        // Expansion reuses it after the last scatter on the same stream.
        let histogram = match layout {
            Layout::Packed(tile) if tile.len() > self.histogram.len() => tile,
            _ => &self.histogram,
        };
        let table_config = LaunchConfig {
            grid_dim: (blocks as u32, 1, 1),
            block_dim: (256, 1, 1),
            shared_mem_bytes: 0,
        };
        let chunk_config = LaunchConfig {
            grid_dim: (chunks as u32, BINS as u32, 1),
            ..table_config
        };
        let totals_config = LaunchConfig {
            grid_dim: (BINS as u32, 1, 1),
            ..table_config
        };
        let bins_config = LaunchConfig {
            grid_dim: (1, 1, 1),
            ..table_config
        };
        let narrow = matches!(layout, Layout::Narrow) && self.coalesced;
        let packed = matches!(layout, Layout::Packed(_));
        let batch_rows = match layout {
            Layout::Staged { capacity, .. } => upload_rows(count, capacity)?,
            _ => count,
        };
        let batches = match layout {
            Layout::Runs(runs) => runs.len(),
            _ => count.div_ceil(batch_rows),
        };
        let scatter = if packed {
            kernels::LoadedModule::radix_scatter_packed
        } else if narrow {
            kernels::LoadedModule::radix_scatter_narrow
        } else if self.coalesced {
            kernels::LoadedModule::radix_scatter_coalesced
        } else {
            kernels::LoadedModule::radix_scatter
        };
        for digit in digits {
            let shift = digit * 8;
            let bins = digit_bins(shift, u32::from(final_table));
            if blocks * bins > histogram.len() {
                return Err(Error::other("CUDA radix histogram exceeds its allocation"));
            }
            let mut chunk_config = chunk_config;
            let mut totals_config = totals_config;
            if bins < BINS {
                chunk_config.grid_dim.1 = bins as u32;
                totals_config.grid_dim.0 = bins as u32;
                self.bins.zero_async(&self.stream).map_err(gpu_error)?;
            }
            if !staged {
                check_cancelled(cancelled)?;
                let single = [Run {
                    address: input,
                    start: 0,
                    len: count,
                }];
                let runs = match layout {
                    Layout::Runs(runs) => runs,
                    _ => &single,
                };
                for run in runs {
                    let config = LaunchConfig {
                        grid_dim: (run.len.div_ceil(ITEMS) as u32, 1, 1),
                        ..table_config
                    };
                    unsafe {
                        self.module.radix_histogram(
                            &self.stream,
                            config,
                            run.address as *const [u32; 4],
                            count as u32,
                            (run.start / ITEMS) as u32,
                            blocks as u32,
                            shift,
                            u32::from(final_table),
                            u32::from(packed || narrow && shift != 0),
                            histogram.cu_deviceptr() as *mut u32,
                            self.errors.cu_deviceptr() as *mut u32,
                        )
                    }
                    .map_err(gpu_error)?;
                }
            }
            unsafe {
                self.module.radix_prefix_chunks(
                    &self.stream,
                    chunk_config,
                    histogram.cu_deviceptr() as *mut u32,
                    blocks as u32,
                    chunks as u32,
                    self.sums.cu_deviceptr() as *mut u32,
                )
            }
            .map_err(gpu_error)?;
            unsafe {
                self.module.radix_prefix_totals(
                    &self.stream,
                    totals_config,
                    self.sums.cu_deviceptr() as *mut u32,
                    chunks as u32,
                    self.bins.cu_deviceptr() as *mut u32,
                )
            }
            .map_err(gpu_error)?;
            unsafe {
                self.module.radix_prefix_bins(
                    &self.stream,
                    bins_config,
                    self.bins.cu_deviceptr() as *mut u32,
                )
            }
            .map_err(gpu_error)?;
            for batch in 0..batches {
                check_cancelled(cancelled)?;
                let (src, start, len) = if let Layout::Runs(runs) = layout {
                    let run = &runs[batch];
                    (run.address, run.start, run.len)
                } else {
                    let start = batch * batch_rows;
                    (input, start, batch_rows.min(count - start))
                };
                if let Layout::Staged { host, .. } = layout {
                    // Batch rows fit the tile, and run() drains the stream
                    // before the borrowed pinned input can be released.
                    unsafe {
                        memcpy_htod_async(
                            input,
                            host.as_ptr().add(start),
                            len * ROW_BYTES,
                            self.stream.cu_stream(),
                        )
                    }
                    .map_err(gpu_error)?;
                }
                let config = LaunchConfig {
                    grid_dim: (len.div_ceil(ITEMS) as u32, 1, 1),
                    ..table_config
                };
                unsafe {
                    scatter(
                        &self.module,
                        &self.stream,
                        config,
                        src as *const [u32; 4],
                        scratch as *mut [u32; 4],
                        count as u32,
                        (start / ITEMS) as u32,
                        blocks as u32,
                        chunks as u32,
                        shift,
                        u32::from(final_table),
                        histogram.cu_deviceptr() as *const u32,
                        self.sums.cu_deviceptr() as *const u32,
                        self.bins.cu_deviceptr() as *const u32,
                        self.errors.cu_deviceptr() as *mut u32,
                    )
                }
                .map_err(gpu_error)?;
            }
            std::mem::swap(&mut input, &mut scratch);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn bucket_expansion_checks_live_input_before_reusing_pairs() {
        let mut starts: [u32; T2_CHUNKS + 1] =
            std::array::from_fn(|i| (i * PREFIX_ITEMS * 2 * BINS) as u32);
        assert!(t2_groups_fit(&starts));
        let group = T2_GROUP / PREFIX_ITEMS;
        // Exact adjacency is safe. One extra row can overwrite live input.
        starts[group] = starts[2 * group];
        assert!(t2_groups_fit(&starts));
        starts[group] += 1;
        assert!(!t2_groups_fit(&starts));
        assert_eq!(t2_bucket_slot(T2_BUCKETS - T2_ROTATION), 0);
        assert_eq!(t2_bucket_slot(T2_BUCKETS - 1), T2_ROTATION - 1);
    }

    #[test]
    #[ignore = "requires an explicitly selected CUDA GPU"]
    fn cuda_radix_bucket_expansion_matches_cpu() {
        check_bucket_expansion(&[(0, 16), (0, 17), (1, 17), (2, 16), (2, 17)], false);
    }

    #[test]
    #[ignore = "requires an explicitly selected CUDA GPU"]
    fn cuda_radix_wide_t2_spill_expansion_matches_cpu() {
        check_bucket_expansion(&[(2, 16), (2, 17)], true);
    }

    fn check_bucket_expansion(cases: &[(usize, usize)], wide: bool) {
        use crate::radix_kernels::{T0_SLOTS, T1_SLOTS, T2_SLOTS};

        let ordinal = std::env::var("DGX_CUDA_TEST_DEVICE")
            .unwrap()
            .parse()
            .unwrap();
        let context = CudaContext::new(ordinal).unwrap();
        let stream = context.default_stream();
        let module = kernels::load(&context).unwrap();
        let end = PREFIX_ITEMS + 2;
        for &(table, ties) in cases {
            let t2 = table == 2;
            let (first, keys, stride, slots) = match table {
                0 => (0, 4 * BINS, 2 * T0_SLOTS, T0_SLOTS),
                1 => (0, BINS, 2 * T1_SLOTS, T1_SLOTS),
                _ => (PREFIX_ITEMS - 1, 2 * BINS, T2_WORDS, T2_SLOTS),
            };
            let mut buckets = vec![0u32; (end - first) * stride];
            let mut spill = wide.then(|| vec![0u32; end * T1_SLOTS]);
            let mut starts = vec![0u32; end + 1];
            let mut expected = Vec::new();
            for (bucket, len) in [
                (PREFIX_ITEMS - 1, ties),
                (PREFIX_ITEMS, slots),
                (end - 1, 3),
            ] {
                let base = (bucket - first) * stride;
                for i in 0..len {
                    let digit = if len == ties {
                        keys - 1
                    } else {
                        (419 * i + 255) % keys
                    };
                    let key = bucket * keys + digit;
                    let lo = expected.len() as u32;
                    let hi = 0x00ff_ffff - lo;
                    let x = 0x0fff_ffff - lo;
                    let packed = hi | ((digit as u32) << 24);
                    let tagged_x = x | ((digit as u32 & 256) << 20);
                    if let Some(ext) = spill.as_mut() {
                        if i < T1_SLOTS {
                            let j = base + 4 * i;
                            buckets[j..j + 4].copy_from_slice(&[lo, packed, tagged_x, 0]);
                        } else {
                            let head = bucket * T1_SLOTS;
                            let j = i - T1_SLOTS;
                            ext[head + j * 2] = lo;
                            ext[head + j * 2 + 1] = packed;
                            ext[head + 2 * (T2_SLOTS - T1_SLOTS) + j] = tagged_x;
                        }
                    } else if t2 {
                        let (low, tag) = crate::radix_kernels::t2_row_offsets(i);
                        buckets[base + low] = lo;
                        buckets[base + low + 1] = packed;
                        buckets[base + tag] = tagged_x;
                    } else {
                        buckets[base + 2 * i] = lo;
                        buckets[base + 2 * i + 1] = packed;
                    }
                    let row = if table == 0 {
                        buckets[base + 2 * i] = x;
                        buckets[base + 2 * i + 1] = (digit as u32) << 22;
                        [x, key as u32, 0, 0]
                    } else if t2 {
                        [lo, hi, key as u32, x]
                    } else {
                        [lo, packed, 0, 0]
                    };
                    expected.push((key, row));
                }
                starts[bucket + 1] = expected.len() as u32;
            }
            let sums = [0, starts[PREFIX_ITEMS]];
            let offsets: Vec<_> = starts
                .iter()
                .enumerate()
                .map(|(i, &start)| start - sums[i / PREFIX_ITEMS])
                .collect();
            let upload = |data: &[u32]| DeviceBuffer::from_host(&stream, data).unwrap();
            let input = upload(&buckets);
            let ext = spill.as_deref().map(upload);
            let offsets = upload(&offsets);
            let sums = upload(&sums);
            let aux =
                DeviceBuffer::<u32>::zeroed(&stream, if table == 1 { end } else { 1 }).unwrap();
            let output =
                DeviceBuffer::<u32>::zeroed(&stream, expected.len() * if t2 { 4 } else { 2 })
                    .unwrap();
            let index = DeviceBuffer::<u32>::zeroed(&stream, end * keys).unwrap();
            let launch = LaunchConfig {
                grid_dim: ((end - first) as u32, 1, 1),
                block_dim: (BINS as u32, 1, 1),
                shared_mem_bytes: 0,
            };
            let offsets_ptr = offsets.cu_deviceptr() as *const u32;
            let sums_ptr = sums.cu_deviceptr() as *const u32;
            let aux_ptr = aux.cu_deviceptr() as *mut u32;
            let index_ptr = index.cu_deviceptr() as *mut u32;
            unsafe {
                if table == 0 {
                    module.t0_expand(
                        &stream,
                        launch,
                        input.cu_deviceptr() as *const u64,
                        offsets_ptr,
                        sums_ptr,
                        aux_ptr,
                        output.cu_deviceptr() as *mut u64,
                        index_ptr,
                    )
                } else if let Some(ext) = &ext {
                    module.t2_expand_wide(
                        &stream,
                        launch,
                        input.cu_deviceptr() as *const u32,
                        offsets_ptr,
                        sums_ptr,
                        first as u32,
                        output.cu_deviceptr() as *mut u128,
                        index_ptr,
                        aux_ptr,
                        ext.cu_deviceptr() as *const u32,
                    )
                } else if t2 {
                    module.t2_expand(
                        &stream,
                        launch,
                        input.cu_deviceptr() as *const u32,
                        offsets_ptr,
                        sums_ptr,
                        first as u32,
                        output.cu_deviceptr() as *mut u128,
                        index_ptr,
                        aux_ptr,
                    )
                } else {
                    module.t1_expand(
                        &stream,
                        launch,
                        input.cu_deviceptr() as *const u64,
                        offsets_ptr,
                        sums_ptr,
                        aux_ptr,
                        output.cu_deviceptr() as *mut u64,
                        index_ptr,
                    )
                }
            }
            .unwrap();
            let aux = aux.to_host_vec(&stream).unwrap();
            if table != 1 {
                assert_eq!(aux, [u32::from(ties > 16)]);
            } else {
                assert_eq!(aux, starts[..end]);
            }
            let output = output.to_host_vec(&stream).unwrap();
            let mut rows: Vec<_> = output
                .chunks_exact(if t2 { 4 } else { 2 })
                .map(|v| {
                    if t2 {
                        [v[0], v[1], v[2], v[3]]
                    } else {
                        [v[0], v[1], 0, 0]
                    }
                })
                .collect();
            // Atomic reservations allow any permutation within each equal-key run.
            expected.sort_unstable();
            let mut cursor = 0;
            for (key, &start) in index
                .to_host_vec(&stream)
                .unwrap()
                .iter()
                .enumerate()
                .skip(first * keys)
            {
                assert_eq!(start as usize, cursor, "key {key}");
                while expected.get(cursor).is_some_and(|&(k, _)| k == key) {
                    cursor += 1;
                }
                rows[start as usize..cursor].sort_unstable();
            }
            assert_eq!(cursor, expected.len());
            assert_eq!(
                rows,
                expected.into_iter().map(|(_, row)| row).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn radix_metadata_budget_is_checked_and_bounded() {
        assert_eq!(scratch_bytes(0).unwrap(), 1028);
        assert_eq!(scratch_bytes(1).unwrap(), 3076);
        assert_eq!(scratch_bytes(2048).unwrap(), scratch_bytes(1).unwrap());
        assert_eq!(scratch_bytes(2049).unwrap(), 4100);
        assert!(scratch_bytes(310_000_000).unwrap() < 160 * 1024 * 1024);
        assert!(scratch_bytes(usize::MAX).is_err());
    }

    #[test]
    fn high_digit_and_tile_share_the_small_histogram() {
        let count = 1 << 28;
        assert_eq!(histogram_words(count, count).unwrap() * 4, 128 << 20);
        assert_eq!(histogram_words(count, 1 << 26).unwrap() * 4, 32 << 20);
        assert_eq!(histogram_words(count, 1).unwrap() * 4, 8 << 20);
        assert_eq!(digit_bins(24, 0), PARTITIONS);
        assert_eq!(digit_bins(24, 1), BINS);
    }

    #[test]
    fn staged_partitions_reject_invalid_bounds_and_missing_rows() {
        let starts: [usize; PARTITIONS + 1] = std::array::from_fn(|i| i * i);
        let mut bins: [u32; BINS] = std::array::from_fn(|i| starts[i.min(PARTITIONS)] as u32);
        let count = starts[PARTITIONS];
        let capacity = count - starts[PARTITIONS - 1];
        assert_eq!(partition_starts(&bins, count, capacity).unwrap(), starts);
        assert_eq!(
            partition_starts(&bins, count, capacity - 1)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        assert!(partition_starts(&bins, count + 1, capacity).is_err());
        bins[2] = 0;
        assert_eq!(
            partition_starts(&bins, count, count).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }

    #[test]
    fn staging_carries_only_the_incomplete_block_and_checks_capacity() {
        let cap = 3 * ITEMS;
        for start in [0, 1, ITEMS - 1, ITEMS, ITEMS + 1, 2 * ITEMS - 1] {
            let rows = ITEMS;
            let w = stage_window(start, rows, cap, 2 * ITEMS).unwrap();
            assert!(w.start.is_multiple_of(ITEMS));
            assert_eq!(w.len(), carry_rows(start) + rows);
            assert_eq!(w.end, start + rows);
            assert!(stage_window(start, rows, cap, w.len() - 1).is_err());
            assert!(stage_window(start, rows, w.end - 1, 2 * ITEMS).is_err());
        }
        assert!(stage_window(1, usize::MAX, cap, cap).is_err());
        assert!(stage_window(usize::MAX, 1, cap, cap).is_err());
    }

    #[test]
    fn uploads_are_bounded_and_preserve_block_boundaries() {
        assert_eq!(upload_rows(17, 17).unwrap(), 17);
        assert!(upload_rows(ITEMS, ITEMS - 1).is_err());
        assert_eq!(upload_rows(2 * ITEMS, ITEMS + 7).unwrap(), ITEMS);
        assert_eq!(
            upload_rows(3 * UPLOAD_ROWS, 2 * UPLOAD_ROWS).unwrap(),
            UPLOAD_ROWS
        );
    }

    #[test]
    fn half_plan_retires_bins_without_overwriting_equal_keys() {
        for count in [65_536usize, 65_537] {
            let first = count.div_ceil(2);
            let tile = count + first;
            let scratch = count / 4;
            let mut expected = split_entries(count);
            // Bin 14 in the second half cannot fit in the first half's
            // retired bin 15. Several other bins can be appended in place.
            for row in &mut expected[first..first + 1024] {
                row[2] = (14 << 24) | (row[2] & 255);
            }
            let mut rows = expected.clone();
            rows.resize(tile + scratch, [0; 4]);
            let mut starts = [[0; PARTITIONS + 1]; CHUNKS];
            for (j, (source, len, dst)) in [(0, first, count), (first, count - first, 0)]
                .into_iter()
                .enumerate()
            {
                rows[source..source + len].sort_by_key(|entry| entry[2] >> 24);
                rows.copy_within(source..source + len, dst);
                starts[j] = std::array::from_fn(|i| {
                    dst + rows[dst..dst + len].partition_point(|entry| (entry[2] >> 24) < i as u32)
                });
            }
            assert!(half_plan(count, 1, &starts, true).is_err());
            let plan = half_plan(count, scratch, &starts, true).unwrap();
            assert_eq!(plan[1].tile, tile);
            assert!(plan.iter().any(|bin| bin.tile < tile));
            for bin in plan {
                for (src, dst, len) in bin.copies {
                    assert!(dst >= count);
                    rows.copy_within(src..src + len, dst);
                }
                let end = bin.tile + bin.output.len();
                rows[bin.tile..end].sort_by_key(|entry| entry[2]);
                rows.copy_within(bin.tile..end, bin.output.start);
                rows[bin.tile..end].fill([0; 4]);
            }
            expected.sort_by_key(|entry| entry[2]);
            assert_eq!(rows[..count], expected);
        }
    }

    fn split_entries(count: usize) -> Vec<[u32; 4]> {
        (0..count as u32)
            .map(|i| {
                // Repeated keys cross chunks. Bias the tail of the last
                // chunk to force a partly overflowing transposed bin.
                let high = if count - i as usize <= 96 {
                    2
                } else {
                    15 - (i & 15)
                };
                [i, !i, (high << 24) | (i % 37), i * 3]
            })
            .collect()
    }

    #[test]
    fn split_runs_copy_only_blocks_crossing_piece_boundaries() {
        let count = 9 * ITEMS + 17;
        let mut rows = vec![0; count * 2];
        let mut pieces = Vec::new();
        let mut start = 0;
        for len in [ITEMS, 5, 3 * ITEMS, 3, 5 * ITEMS + 9] {
            let src = count - start - len;
            for i in 0..len {
                rows[src + i] = start + i + 1;
            }
            pieces.push((src, count + start, len));
            start += len;
        }
        let mut copied = 0;
        let runs = split_runs(
            &pieces,
            count,
            count,
            |i| i as u64,
            |from, to, len| {
                rows.copy_within(from..from + len, to);
                copied += len;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(copied, 2 * ITEMS);
        let mut done = 0;
        for run in runs {
            assert_eq!(run.start, done);
            assert_eq!(run.start % ITEMS, 0);
            for i in 0..run.len {
                assert_eq!(rows[run.address as usize + i], done + i + 1);
            }
            done += run.len;
        }
        assert_eq!(done, count);
    }

    #[test]
    fn split_plan_reuses_disjoint_ranges_and_preserves_order() {
        let count: usize = 65_537;
        let scratch = count / 4;
        let mut expected = split_entries(count);
        let mut rows = expected.clone();
        rows.resize(count + scratch, [0; 4]);
        let lengths = split_lengths(count);
        let mut source = 0;
        let starts = std::array::from_fn(|j| {
            let dst = if j == 0 { count } else { source - lengths[0] };
            let end = source + lengths[j];
            assert!(dst >= end || dst + lengths[j] <= source);
            rows[source..end].sort_by_key(|entry| entry[2] >> 24);
            rows.copy_within(source..end, dst);
            source = end;
            std::array::from_fn(|i| {
                dst + rows[dst..dst + lengths[j]]
                    .partition_point(|entry| (entry[2] >> 24) < i as u32)
            })
        });
        let tile = starts[0][PARTITIONS];
        let plan = split_plan(count, scratch, &starts).unwrap();
        assert!(split_plan(count, lengths[0], &starts).is_err());
        let mut overflow = false;
        for bin in plan {
            let end = tile + bin.output.len();
            for (from, to, len) in bin.copies {
                assert!(from + len <= to || to + len <= from);
                overflow |= to >= end;
                rows.copy_within(from..from + len, to);
            }
            rows[tile..end].sort_by_key(|entry| entry[2]);
            rows.copy_within(tile..end, bin.output.start);
            rows[tile..end].fill([0; 4]);
        }
        assert!(overflow);
        expected.sort_by_key(|entry| entry[2]);
        assert_eq!(rows[..count], expected);
    }

    #[cfg(feature = "cub")]
    #[test]
    #[ignore = "requires an explicitly selected CUDA GPU"]
    fn cub_initial_expands_before_rust_fallback() {
        let ordinal = std::env::var("DGX_CUDA_TEST_DEVICE")
            .unwrap()
            .parse()
            .unwrap();
        let context = CudaContext::new(ordinal).unwrap();
        let stream = context.default_stream();
        let cancelled = AtomicBool::new(false);
        let count = 1 << 21;
        let mut sorter = Sorter::new(context.clone(), stream.clone(), count).unwrap();
        let mut rows: Vec<_> = (0..count as u32)
            .map(|i| {
                let info = match i % 7 {
                    0 => (1 << 28) - 1,
                    1 => 0,
                    _ => i.wrapping_mul(3_201_771_437) & 0x0fff_ffff,
                };
                [i, 0, info, 0]
            })
            .collect();
        let mut packed = vec![[0u32; 4]; count];
        let pairs = bytemuck::cast_slice_mut::<_, [u32; 2]>(&mut packed);
        for (pair, row) in pairs.iter_mut().zip(&rows) {
            *pair = [row[0], row[2]];
        }
        let mut a = DeviceBuffer::from_host(&stream, &packed).unwrap();
        let mut b = DeviceBuffer::zeroed(&stream, count).unwrap();
        // No workspace. The fallback expects unsorted full rows in a.
        assert!(
            !sorter
                .sort_cub_prefix(&mut a, &mut b, count, 0, true, &cancelled)
                .unwrap()
        );
        assert!(a.to_host_vec(&stream).unwrap() == rows);
        rows.sort_by_key(|row| row[2]);
        sorter
            .sort_initial(&mut a, &mut b, count, &cancelled)
            .unwrap();
        assert!(a.to_host_vec(&stream).unwrap() == rows);
        a.copy_from_host(&stream, &packed).unwrap();
        assert!(
            sorter
                .sort_cub_prefix(&mut a, &mut b, count, usize::MAX, false, &cancelled)
                .unwrap()
        );
        assert!(a.to_host_vec(&stream).unwrap() == rows);
        a.copy_from_host(&stream, &packed).unwrap();
        assert!(
            sorter
                .sort_cub_prefix(&mut a, &mut b, count, usize::MAX, true, &cancelled)
                .unwrap()
        );
        let result = a.to_host_vec(&stream).unwrap();
        let pairs = bytemuck::cast_slice::<_, [u32; 2]>(&result);
        assert!(
            pairs[..count]
                .iter()
                .zip(&rows)
                .all(|(p, row)| *p == [row[0], row[2]])
        );
        packed[0][1] = 1 << 28;
        a.copy_from_host(&stream, &packed).unwrap();
        assert_eq!(
            sorter
                .sort_cub_prefix(&mut a, &mut b, count, 0, true, &cancelled)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );
    }

    #[cfg(feature = "cub")]
    #[test]
    #[ignore = "requires an explicitly selected CUDA GPU"]
    fn cub_matches_stable_rows_and_packed_fragments() {
        let ordinal = std::env::var("DGX_CUDA_TEST_DEVICE")
            .unwrap()
            .parse()
            .unwrap();
        let context = CudaContext::new(ordinal).unwrap();
        let stream = context.default_stream();
        let cancelled = AtomicBool::new(false);
        let max = 2_097_169;
        let mut sorter = Sorter::new(context.clone(), stream.clone(), max).unwrap();
        let mut index = DeviceBuffer::<u32>::zeroed(&stream, 8 << 20).unwrap();
        for n in [0, 1, 31, 257, 2049, 65_537, max] {
            let mut rows: Vec<_> = (0..n as u32)
                .map(|i| {
                    let key = match i % 7 {
                        0 => (1 << 28) - 1,
                        1 => 0,
                        _ => i.wrapping_mul(3_201_771_437) & 0x0fff_ffff,
                    };
                    [i, !i, key, i.rotate_left(16)]
                })
                .collect();
            let mut a = DeviceBuffer::from_host(&stream, &rows).unwrap();
            let mut b = DeviceBuffer::zeroed(&stream, n).unwrap();
            if n == max {
                let mut tiny = DeviceBuffer::zeroed(&stream, 1).unwrap();
                assert!(
                    !sorter
                        .try_cub::<true>(&mut a, &mut b, n, false, &mut tiny, &cancelled)
                        .unwrap()
                );
                assert!(a.to_host_vec(&stream).unwrap() == rows);
            }
            assert!(
                sorter
                    .try_cub::<true>(&mut a, &mut b, n, false, &mut index, &cancelled)
                    .unwrap()
            );
            rows.sort_by_key(|row| row[2]);
            assert!(a.to_host_vec(&stream).unwrap() == rows);

            let mut keys = (0..n as u64)
                .map(|i| {
                    if i.is_multiple_of(7) {
                        (1u64 << 56) - 1
                    } else {
                        i.wrapping_mul(0x9e37_79b9_7f4a_7c15) & ((1u64 << 56) - 1)
                    }
                })
                .collect::<Vec<_>>();
            keys.resize(n * 2, 0);
            a.copy_from_host(&stream, bytemuck::cast_slice(&keys))
                .unwrap();
            assert!(
                sorter
                    .try_cub::<true>(&mut a, &mut b, n, true, &mut index, &cancelled)
                    .unwrap()
            );
            keys[..n].sort_unstable();
            let result = a
                .cast_chunks::<u64>()
                .map_err(|_| "packed buffer alignment")
                .unwrap()
                .to_host_vec(&stream)
                .unwrap();
            assert!(result[..n] == keys[..n]);
        }
        for (fragments, invalid) in [(false, [0, 0, 1 << 28, 0]), (true, [0, 1 << 24, 0, 0])] {
            let mut a = DeviceBuffer::from_host(&stream, &[invalid]).unwrap();
            let mut b = DeviceBuffer::zeroed(&stream, 1).unwrap();
            let err = sorter
                .try_cub::<false>(&mut a, &mut b, 1, fragments, &mut index, &cancelled)
                .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidData);
            assert_eq!(
                sorter
                    .try_cub::<false>(&mut a, &mut b, 2, fragments, &mut index, &cancelled)
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidInput
            );
            assert_eq!(
                sorter
                    .try_cub::<false>(
                        &mut a,
                        &mut b,
                        1,
                        fragments,
                        &mut index,
                        &AtomicBool::new(true)
                    )
                    .unwrap_err()
                    .kind(),
                ErrorKind::Interrupted
            );
        }
    }

    #[cfg(feature = "cub")]
    #[test]
    #[ignore = "requires an explicitly selected CUDA GPU"]
    fn cub_matched_fragment_ranks_and_long_run_retries() {
        let ordinal = std::env::var("DGX_CUDA_TEST_DEVICE")
            .unwrap()
            .parse()
            .unwrap();
        let context = CudaContext::new(ordinal).unwrap();
        let stream = context.default_stream();
        let cancelled = AtomicBool::new(false);
        let mut sorter = Sorter::new(context, stream.clone(), 1024).unwrap();
        sorter.coalesced = true;
        let mut tile = DeviceBuffer::<u32>::zeroed(&stream, 8 << 20).unwrap();
        for run in [1usize, 2, 15, 16, 17, 31, 32, 33, 255, 256, 257, 513] {
            // Reverse-ordered pairs of duplicates between the minimum and
            // maximum prefix. Runs over 16 force a full-width retry.
            let n = run + 2;
            let mut keys = vec![0u64; n * 2];
            keys[0] = (1u64 << 56) - 1;
            for (j, key) in keys[1..=run].iter_mut().enumerate() {
                *key = (0x1234_5678u64 << 24) | ((run - j - 1) / 2) as u64;
            }
            let mut expected = keys[..n].to_vec();
            expected.sort_unstable();
            for split in [false, true] {
                let mut a = DeviceBuffer::from_host(&stream, bytemuck::cast_slice(&keys)).unwrap();
                let mut b = DeviceBuffer::zeroed(&stream, n).unwrap();
                let result = if split {
                    assert!(
                        sorter
                            .sort_split_endpoint(
                                &mut b,
                                Some(&mut a),
                                &mut tile,
                                n,
                                true,
                                true,
                                &cancelled
                            )
                            .unwrap()
                    );
                    b
                } else {
                    assert!(
                        sorter
                            .try_cub::<true>(&mut a, &mut b, n, true, &mut tile, &cancelled)
                            .unwrap()
                    );
                    a
                };
                let actual = result
                    .cast_chunks::<u64>()
                    .map_err(|_| "packed buffer alignment")
                    .unwrap()
                    .to_host_vec(&stream)
                    .unwrap();
                assert_eq!(
                    &actual[..n],
                    expected.as_slice(),
                    "run={run}, split={split}"
                );
            }
        }
    }

    #[cfg(feature = "cub")]
    #[test]
    #[ignore = "requires an explicitly selected CUDA GPU"]
    fn cub_split_sorts_keep_stable_rows_and_packed_fragments() {
        let ordinal = std::env::var("DGX_CUDA_TEST_DEVICE")
            .unwrap()
            .parse()
            .unwrap();
        let context = CudaContext::new(ordinal).unwrap();
        let stream = context.default_stream();
        let cancelled = AtomicBool::new(false);
        let count = 524_289;
        let mut sorter = Sorter::new(context, stream.clone(), count).unwrap();
        sorter.coalesced = true;
        // Ensure the CUB path is exercised even on devices whose temporary
        // storage for this small case exceeds the ordinary histogram.
        sorter.histogram = DeviceBuffer::zeroed(&stream, 8 << 20).unwrap();
        let mut entries = split_entries(count);
        // Move 1,024 rows out of bins 0 and 1. Bin 2 then overlaps the
        // last live chunk, exercising the same plan as the Rust fallback.
        for row in &mut entries[..8192] {
            if row[2] >> 24 < 2 {
                row[2] = (2 << 24) | (row[2] & 255);
            }
        }
        for row in &mut entries {
            // Vary all three low bytes, preserving ties across chunk boundaries.
            row[2] = (row[2] & 0x0f00_0000) | ((row[2] & 255) * 0x06_789a);
        }
        let mut input = DeviceBuffer::from_host(&stream, &entries).unwrap();
        let mut scratch = DeviceBuffer::zeroed(&stream, count / 4).unwrap();
        let mut pairs = DeviceBuffer::zeroed(&stream, count.div_ceil(2)).unwrap();
        let mut expected = entries.clone();
        expected.sort_by_key(|row| row[2]);
        for split in [None, Some(&mut pairs)] {
            input.copy_from_host(&stream, &entries).unwrap();
            assert!(
                sorter
                    .sort_split(&mut input, &mut scratch, split, count, true, &cancelled)
                    .unwrap()
            );
            assert!(input.to_host_vec(&stream).unwrap() == expected);
        }

        // Odd lengths leave the second half only u64-aligned. The tiny
        // tile forces pre-launch fallback on the same packed inputs.
        let mut tile = DeviceBuffer::zeroed(&stream, 8 << 20).unwrap();
        let mut tiny = DeviceBuffer::zeroed(&stream, 2).unwrap();
        for fragments in [false, true] {
            let mut rows = split_entries(count);
            let mut packed = vec![[0u32; 4]; count];
            if fragments {
                for row in &mut rows {
                    row[1] &= 0x00ff_ffff;
                }
                for (pair, row) in bytemuck::cast_slice_mut::<_, [u32; 2]>(&mut packed)
                    .iter_mut()
                    .zip(&rows)
                {
                    *pair = [row[0], row[1]];
                }
                rows.sort_by_key(|row| (row[1], row[0]));
                for row in &mut rows {
                    row[2..].fill(0);
                }
            } else {
                for (pair, row) in bytemuck::cast_slice_mut::<_, [u32; 2]>(&mut packed)
                    .iter_mut()
                    .zip(&mut rows)
                {
                    *pair = [row[0], row[2]];
                    row[1] = 0;
                    row[3] = 0;
                }
                rows.sort_by_key(|row| row[2]);
            }
            for (work, expect_cub) in [(&mut tile, true), (&mut tiny, false)] {
                input.copy_from_host(&stream, &packed).unwrap();
                assert_eq!(
                    sorter
                        .sort_split_endpoint(
                            &mut input, None, work, count, fragments, true, &cancelled
                        )
                        .unwrap(),
                    expect_cub
                );
                if fragments {
                    sorter
                        .expand_fragments(&mut input, count, &cancelled)
                        .unwrap();
                }
                assert!(input.to_host_vec(&stream).unwrap() == rows);
                // T0 stays in the separate allocation. T3 must end up at
                // the base of the full table, even on the Rust fallback.
                let mut pairs =
                    DeviceBuffer::from_host(&stream, &packed[..count.div_ceil(2)]).unwrap();
                input.zero_async(&stream).unwrap();
                assert_eq!(
                    sorter
                        .sort_split_endpoint(
                            &mut input,
                            Some(&mut pairs),
                            work,
                            count,
                            fragments,
                            true,
                            &cancelled,
                        )
                        .unwrap(),
                    expect_cub
                );
                let result = if fragments { &input } else { &pairs };
                let actual = result.to_host_vec(&stream).unwrap();
                let actual = bytemuck::cast_slice::<_, [u32; 2]>(&actual);
                for (pair, row) in actual[..count].iter().zip(&rows) {
                    assert_eq!(*pair, [row[0], row[if fragments { 1 } else { 2 }]]);
                }
            }
        }
        for (fragments, invalid) in [
            (false, [1 << 28, 0, 0, 0]),
            (false, [0, 1 << 28, 0, 0]),
            (true, [0, 1 << 24, 0, 0]),
        ] {
            for work in [&mut tile, &mut tiny] {
                let mut bad = DeviceBuffer::from_host(&stream, &[invalid]).unwrap();
                let err = sorter
                    .sort_split_endpoint(&mut bad, None, work, 1, fragments, true, &cancelled)
                    .unwrap_err();
                assert_eq!(err.kind(), ErrorKind::InvalidData);
            }
        }
    }

    #[test]
    #[ignore = "requires an explicitly selected CUDA GPU"]
    fn cuda_radix_split_preserves_stability_across_chunks() {
        let ordinal = std::env::var("DGX_CUDA_TEST_DEVICE")
            .expect("set DGX_CUDA_TEST_DEVICE to the selected hardware CUDA adapter")
            .parse::<usize>()
            .unwrap();
        let context = CudaContext::new(ordinal).unwrap();
        let stream = context.default_stream();
        let cancelled = AtomicBool::new(false);
        let capacity: usize = 524_289;
        let tile = capacity / 4;
        let mut sorter = Sorter::with_tile(context, stream.clone(), capacity, tile).unwrap();
        let mut scratch = DeviceBuffer::zeroed(&stream, tile).unwrap();
        let mut pairs = DeviceBuffer::zeroed(&stream, capacity.div_ceil(2)).unwrap();
        for count in [0, 1, 2, tile / 2, tile, tile + 1, capacity - 1, capacity] {
            let entries = split_entries(count);
            let mut expected = entries.clone();
            expected.sort_by_key(|entry| entry[2]);
            for split in [None, Some(&mut pairs)] {
                let mut input = DeviceBuffer::from_host(&stream, &entries).unwrap();
                sorter
                    .sort_split(&mut input, &mut scratch, split, count, false, &cancelled)
                    .unwrap();
                assert_eq!(
                    input.to_host_vec(&stream).unwrap(),
                    expected,
                    "count={count}"
                );
            }
        }
        let mut input = DeviceBuffer::zeroed(&stream, capacity).unwrap();
        let mut short = DeviceBuffer::zeroed(&stream, capacity / 8).unwrap();
        // Reject a short pair allocation before the first partition.
        assert_eq!(
            sorter
                .sort_split(
                    &mut input,
                    &mut scratch,
                    Some(&mut short),
                    capacity,
                    false,
                    &cancelled
                )
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        // Reject both a short scratch allocation and an oversized merged bin.
        for buffer in [&mut short, &mut scratch] {
            for split in [None, Some(&mut pairs)] {
                assert_eq!(
                    sorter
                        .sort_split(&mut input, buffer, split, capacity, false, &cancelled)
                        .unwrap_err()
                        .kind(),
                    ErrorKind::InvalidInput
                );
            }
        }
    }

    #[test]
    #[ignore = "requires an explicitly selected CUDA GPU"]
    fn cuda_radix_matches_stable_cpu_sort_and_rejects_invalid_inputs() {
        let ordinal = std::env::var("DGX_CUDA_TEST_DEVICE")
            .expect("set DGX_CUDA_TEST_DEVICE to the selected hardware CUDA adapter")
            .parse::<usize>()
            .expect("DGX_CUDA_TEST_DEVICE must be an adapter ordinal");
        let context = CudaContext::new(ordinal).unwrap();
        let stream = context.default_stream();
        let cancelled = AtomicBool::new(false);
        let maximum = 2_097_169;
        let mut sorter = Sorter::new(context.clone(), stream.clone(), maximum).unwrap();
        for count in [0, 1, 31, 33, 257, 2047, 2048, 2049, 65_537, maximum] {
            for final_table in [false, true] {
                let values: Vec<[u32; 4]> = (0..count)
                    .map(|index| {
                        let state = (index as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                        let key = if index % 17 == 0 {
                            0
                        } else if index % 19 == 0 {
                            (1u64 << 56) - 1
                        } else {
                            (state ^ (state >> 31)) & ((1u64 << 56) - 1)
                        };
                        if final_table {
                            [key as u32, (key >> 32) as u32, index as u32, 0]
                        } else {
                            [index as u32, 0, (key as u32) & ((1 << 28) - 1), 0]
                        }
                    })
                    .collect();
                let mut expected = values.clone();
                if final_table {
                    expected.sort_by_key(|entry| u64::from(entry[0]) | (u64::from(entry[1]) << 32));
                } else {
                    expected.sort_by_key(|entry| entry[2]);
                }
                for coalesced in [false, true] {
                    sorter.coalesced = coalesced;
                    let mut input = DeviceBuffer::from_host(&stream, &values).unwrap();
                    let mut scratch = DeviceBuffer::zeroed(&stream, count).unwrap();
                    sorter
                        .sort(&mut input, &mut scratch, count, final_table, &cancelled)
                        .unwrap();
                    assert_eq!(
                        input.to_host_vec(&stream).unwrap(),
                        expected,
                        "count={count}, final={final_table}, coalesced={coalesced}"
                    );
                    if !final_table {
                        // Simulate uneven match batches and appends that
                        // finish, cross, or stay within a partial block.
                        let mut host = PinnedHostBuffer::zeroed(&context, count).unwrap();
                        let capacity = count.div_ceil(4).max(ITEMS).min(count);
                        let mut sorter =
                            Sorter::with_tile(context.clone(), stream.clone(), count, capacity)
                                .unwrap();
                        sorter.coalesced = coalesced;
                        let mut tile = DeviceBuffer::zeroed(&stream, capacity * 4).unwrap();
                        let chunks = [1, ITEMS - 2, 1, 0, ITEMS + 1, 17, 65_555, 321_321];
                        let mut start = 0;
                        input.copy_from_host(&stream, &values).unwrap();
                        for size in chunks.into_iter().cycle() {
                            if start == count {
                                break;
                            }
                            let len = size.min(count - start);
                            if len != 0 {
                                // Carry and new rows fit in scratch because
                                // carry + len <= start + len <= count.
                                unsafe {
                                    memcpy_dtod_async(
                                        scratch.cu_deviceptr()
                                            + (carry_rows(start) * ROW_BYTES) as u64,
                                        input.cu_deviceptr() + (start * ROW_BYTES) as u64,
                                        len * ROW_BYTES,
                                        stream.cu_stream(),
                                    )
                                }
                                .unwrap();
                            }
                            sorter
                                .stage_info_rows(&mut scratch, &mut host, start, len)
                                .unwrap();
                            start += len;
                        }
                        assert_eq!(host.as_slice(), values);
                        scratch.zero_async(&stream).unwrap();
                        // SAFETY: all rows were just staged in order by this sorter.
                        unsafe {
                            sorter.sort_from_host(&host, &mut scratch, &mut tile, count, &cancelled)
                        }
                        .unwrap();
                        assert_eq!(
                            scratch.to_host_vec(&stream).unwrap(),
                            expected,
                            "staged count={count}, coalesced={coalesced}"
                        );
                        assert_eq!(host.as_slice(), values);
                    }
                }
                // Nonzero tags on the final table must not affect the fragment.
                // The generated table preserves the complete stable record.
                sorter.coalesced = true;
                let mut input = DeviceBuffer::from_host(&stream, &values).unwrap();
                let mut scratch = DeviceBuffer::zeroed(&stream, count).unwrap();
                if final_table {
                    sorter
                        .sort_fragments(&mut input, &mut scratch, count, &cancelled)
                        .unwrap();
                    for entry in &mut expected {
                        entry[2..].fill(0);
                    }
                } else {
                    sorter
                        .sort_initial(&mut input, &mut scratch, count, &cancelled)
                        .unwrap();
                }
                assert_eq!(
                    input.to_host_vec(&stream).unwrap(),
                    expected,
                    "narrow count={count}, final={final_table}"
                );
                let mut packed = vec![[0u32; 4]; count];
                for (pair, row) in bytemuck::cast_slice_mut::<_, [u32; 2]>(&mut packed)
                    .iter_mut()
                    .zip(&values)
                {
                    *pair = [row[0], row[if final_table { 1 } else { 2 }]];
                }
                let mut half = DeviceBuffer::zeroed(&stream, count.div_ceil(2)).unwrap();
                input
                    .copy_from_host(&stream, if final_table { &packed } else { &values })
                    .unwrap();
                if final_table {
                    let mut work = DeviceBuffer::zeroed(&stream, 2 * (count / 8).max(1)).unwrap();
                    sorter
                        .sort_split_endpoint(
                            &mut input, None, &mut work, count, true, false, &cancelled,
                        )
                        .unwrap();
                    sorter
                        .expand_fragments(&mut input, count, &cancelled)
                        .unwrap();
                } else {
                    sorter
                        .sort_initial(&mut input, &mut half, count, &cancelled)
                        .unwrap();
                }
                assert_eq!(
                    input.to_host_vec(&stream).unwrap(),
                    expected,
                    "half scratch count={count}, final={final_table}"
                );
                // Exercise both pass parities, odd lengths, and multiple
                // disjoint expansions before the final staged prefix.
                let host = PinnedHostBuffer::from_slice(&context, &packed).unwrap();
                let mut device = DeviceBuffer::from_host(&stream, &packed).unwrap();
                let mut tile = DeviceBuffer::zeroed(&stream, 2 * (count / 8).max(1)).unwrap();
                if final_table {
                    sorter
                        .sort_fragment_pairs(&mut device, &mut scratch, &tile, count, &cancelled)
                        .unwrap();
                    sorter
                        .expand_fragments(&mut device, count, &cancelled)
                        .unwrap();
                    assert_eq!(device.to_host_vec(&stream).unwrap(), expected);
                    device.copy_from_host(&stream, &packed).unwrap();
                }
                sorter
                    .sort_packed(
                        &mut device,
                        &mut tile,
                        final_table.then_some(&host),
                        count,
                        &cancelled,
                    )
                    .unwrap();
                assert_eq!(
                    device.to_host_vec(&stream).unwrap(),
                    expected,
                    "packed count={count}, final={final_table}"
                );
            }
        }
        let mut input = DeviceBuffer::from_host(&stream, &[[0u32; 4]; 2]).unwrap();
        let mut scratch = DeviceBuffer::zeroed(&stream, 2).unwrap();
        let mut host = PinnedHostBuffer::zeroed(&context, 2).unwrap();
        let mut tile = DeviceBuffer::zeroed(&stream, 4).unwrap();
        assert!(
            sorter
                .stage_info_rows(&mut scratch, &mut host, 1, 1)
                .is_err()
        );
        sorter
            .stage_info_rows(&mut scratch, &mut host, 0, 2)
            .unwrap();
        // SAFETY: all rows are unchanged since staging.
        assert_eq!(
            unsafe { sorter.sort_from_host(&host, &mut input, &mut tile, 2, &cancelled) }
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            sorter
                .sort(&mut input, &mut scratch, 3, false, &cancelled)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        let mut small = Sorter::new(context, stream.clone(), 1).unwrap();
        assert_eq!(
            small
                .sort(&mut input, &mut scratch, 2, false, &cancelled)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        cancelled.store(true, Ordering::Relaxed);
        assert_eq!(
            sorter
                .sort(&mut input, &mut scratch, 2, false, &cancelled)
                .unwrap_err()
                .kind(),
            ErrorKind::Interrupted
        );
        cancelled.store(false, Ordering::Relaxed);
        for (invalid, final_table) in [([0, 0, 1 << 28, 0], false), ([0, 1 << 24, 0, 0], true)] {
            if !final_table {
                scratch.copy_from_host(&stream, &[invalid, [0; 4]]).unwrap();
                sorter
                    .stage_info_rows(&mut scratch, &mut host, 0, 1)
                    .unwrap();
                sorter
                    .stage_info_rows(&mut scratch, &mut host, 1, 1)
                    .unwrap();
                // SAFETY: both staged rows are unchanged. The bad key must
                // be rejected before any scatter can run.
                assert_eq!(
                    unsafe { sorter.sort_from_host(&host, &mut input, &mut tile, 2, &cancelled) }
                        .unwrap_err()
                        .kind(),
                    ErrorKind::InvalidData
                );
            }
            for narrow in [false, true] {
                input.copy_from_host(&stream, &[invalid; 2]).unwrap();
                assert_eq!(
                    sorter
                        .sort_impl(&mut input, &mut scratch, 2, final_table, narrow, &cancelled)
                        .unwrap_err()
                        .kind(),
                    ErrorKind::InvalidData
                );
            }
        }
    }
}
