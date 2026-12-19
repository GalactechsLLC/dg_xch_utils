//! Bounded CUDA detection of complete rectangles among public k28 labels.
//! The resident records stay untouched. The caller selects disjoint tuples.
use crate::{
    gpu_error,
    packing::wait,
    radix_kernels::kernels as radix,
    rectangle_kernels::{
        BAD_SELECTION, BINS, CANDIDATE_LIMIT, CHUNK, CHUNKS, CYCLE_LIMIT, DEGREE, DEGREE_LIMIT,
        EMPTY_HALF, FULL, HALVES, INVALID, LABELS, MARKED, MISSING, PER_BIN, kernels,
    },
};
use cuda_core::simt::LaunchConfig;
use cuda_core::{CudaContext, CudaStream, DeviceBuffer, IntoResult};
use dg_xch_pos2::{
    ProofParams,
    compute::{allocate, check_cancelled, config},
};
use std::io::{Error, ErrorKind, Result};
use std::sync::{Arc, atomic::AtomicBool};

const BATCH: usize = 1 << 23;
const _: () = assert!(LABELS.is_multiple_of(BATCH));
const _: () = assert!(LABELS + CANDIDATE_LIMIT as usize <= u32::MAX as usize);
const _: () = assert!(CYCLE_LIMIT <= CANDIDATE_LIMIT);
type Candidates = (Vec<[u32; 4]>, Vec<[u32; 6]>);

fn grid(x: u32, y: u32) -> LaunchConfig {
    LaunchConfig {
        grid_dim: (x, y, 1),
        block_dim: (256, 1, 1),
        shared_mem_bytes: 0,
    }
}

struct Status {
    count: u32,
    has_all_halves: bool,
}

fn status(
    context: &CudaContext,
    stream: &CudaStream,
    counters: &DeviceBuffer<u32>,
    cancelled: &AtomicBool,
) -> Result<Option<Status>> {
    wait(context, stream, cancelled)?;
    let mut state = [0; 2];
    counters
        .copy_to_host(stream, &mut state)
        .map_err(gpu_error)?;
    check_cancelled(cancelled)?;
    if state[0] & INVALID != 0 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "CUDA rectangle detector rejected the fragment order, width, challenge size or adjacency bounds",
        ));
    }
    if state[0] & BAD_SELECTION != 0 {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "selected fragments must be strictly increasing 56-bit values",
        ));
    }
    if state[0] & MISSING != 0 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "selected rectangle fragment is missing from the sorted table",
        ));
    }
    if state[0] & (DEGREE | FULL) != 0 {
        return Ok(None);
    }
    Ok(Some(Status {
        count: state[1],
        has_all_halves: state[0] & EMPTY_HALF == 0,
    }))
}

fn scan(
    context: &Arc<CudaContext>,
    stream: &Arc<CudaStream>,
    module: &kernels::LoadedModule,
    rows: &mut DeviceBuffer<u32>,
    columns: &mut DeviceBuffer<u32>,
    cancelled: &AtomicBool,
) -> Result<()> {
    let prefix = radix::load(context).map_err(gpu_error)?;
    let sums = DeviceBuffer::<u32>::zeroed(stream, BINS * CHUNKS).map_err(gpu_error)?;
    let bins = DeviceBuffer::<u32>::zeroed(stream, BINS).map_err(gpu_error)?;
    for counts in [rows, columns] {
        check_cancelled(cancelled)?;
        // Leave counts[0] as the leading sentinel. The existing radix
        // hierarchy scans the remaining 256 × 1024 × 1024 label counts.
        let first = counts
            .cu_deviceptr()
            .checked_add(size_of::<u32>() as u64)
            .ok_or_else(|| Error::other("CUDA rectangle cursor overflow"))?;
        unsafe {
            prefix.radix_prefix_chunks(
                stream,
                grid(CHUNKS as u32, BINS as u32),
                first as *mut u32,
                PER_BIN as u32,
                CHUNKS as u32,
                sums.cu_deviceptr() as *mut u32,
            )
        }
        .map_err(gpu_error)?;
        unsafe {
            prefix.radix_prefix_totals(
                stream,
                grid(BINS as u32, 1),
                sums.cu_deviceptr() as *mut u32,
                CHUNKS as u32,
                bins.cu_deviceptr() as *mut u32,
            )
        }
        .map_err(gpu_error)?;
        unsafe { prefix.radix_prefix_bins(stream, grid(1, 1), bins.cu_deviceptr() as *mut u32) }
            .map_err(gpu_error)?;
        unsafe {
            module.rectangle_offsets(
                stream,
                grid(LABELS as u32 / 256, 1),
                counts.cu_deviceptr() as *mut u32,
                &sums,
                &bins,
            )
        }
        .map_err(gpu_error)?;
        wait(context, stream, cancelled)?;
    }
    Ok(())
}

/// Return all [a1, a2, b1, b2] rectangles in unspecified order. A degree,
/// candidate or memory limit returns None, never a partial candidate list.
pub(super) fn detect(
    context: &Arc<CudaContext>,
    stream: &Arc<CudaStream>,
    entries: &DeviceBuffer<[u32; 4]>,
    count: usize,
    params: &ProofParams,
    memory_bytes: u64,
    cancelled: &AtomicBool,
) -> Result<Option<Vec<[u32; 4]>>> {
    Ok(detect_impl::<false>(
        context,
        stream,
        entries,
        count,
        params,
        memory_bytes,
        cancelled,
    )?
    .map(|(rectangles, _)| rectangles))
}

/// DGXP k28 strength 2 additionally returns chordless [a,c,e,b,d,f]
/// cycles, ordered by b < d < f. If the optional search hits a limit,
/// keep the complete rectangle result and discard all cycle candidates.
pub(super) fn detect_layered(
    context: &Arc<CudaContext>,
    stream: &Arc<CudaStream>,
    entries: &DeviceBuffer<[u32; 4]>,
    count: usize,
    params: &ProofParams,
    memory_bytes: u64,
    cancelled: &AtomicBool,
) -> Result<Option<Candidates>> {
    detect_impl::<true>(
        context,
        stream,
        entries,
        count,
        params,
        memory_bytes,
        cancelled,
    )
}

fn detect_impl<const LAYERED: bool>(
    context: &Arc<CudaContext>,
    stream: &Arc<CudaStream>,
    entries: &DeviceBuffer<[u32; 4]>,
    count: usize,
    params: &ProofParams,
    memory_bytes: u64,
    cancelled: &AtomicBool,
) -> Result<Option<Candidates>> {
    check_cancelled(cancelled)?;
    if params.k() != 28
        || params.group_id().is_none()
        || !cfg!(target_endian = "little")
        || count == 0
        || count > entries.len()
        || count > u32::MAX as usize
        || !Arc::ptr_eq(context, stream.context())
        || !Arc::ptr_eq(context, entries.context())
    {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "invalid CUDA rectangle input",
        ));
    }
    // Each of the four edges has at most (D-1)^2 opposite corners.
    // All products below are bounded by the checked 32-bit record count.
    let count = count as u32;
    let bound = u64::from(count) * u64::from(DEGREE_LIMIT - 1).pow(2) / 4;
    let capacity = bound.min(u64::from(CANDIDATE_LIMIT)) as u32;
    let candidate_bytes = u64::from(capacity) * size_of::<[u32; 4]>() as u64;
    let words = (2 * (LABELS + 1) + BINS * CHUNKS + BINS + 2) as u64 + 2 * u64::from(count);
    let device_bytes = words * size_of::<u32>() as u64 + candidate_bytes;
    let remaining = memory_bytes.saturating_sub(entries.num_bytes() as u64);
    if remaining < device_bytes + candidate_bytes + 64 * 1024 {
        return Ok(None);
    }
    context.bind_to_thread().map_err(gpu_error)?;
    context.check_err().map_err(gpu_error)?;
    let mut free = 0;
    let mut total = 0;
    unsafe { cuda_core::sys::cuMemGetInfo_v2(&mut free, &mut total) }
        .result()
        .map_err(gpu_error)?;
    if (free as u64) < device_bytes + (64 << 20) {
        return Ok(None);
    }

    let module = kernels::load(context).map_err(gpu_error)?;
    let keys = config(params).fragment_keys;
    let mut rows = DeviceBuffer::<u32>::zeroed(stream, LABELS + 1).map_err(gpu_error)?;
    let mut columns = DeviceBuffer::<u32>::zeroed(stream, LABELS + 1).map_err(gpu_error)?;
    let counters = DeviceBuffer::<u32>::zeroed(stream, 2).map_err(gpu_error)?;
    let flags = counters.cu_deviceptr() as *mut u32;
    let records = grid(count.div_ceil(256), 1);
    // All label indices are 28-bit fields. Both offset arrays include the
    // sentinel required to scatter using the same memory as the counts.
    unsafe {
        module.rectangle_degrees(
            stream,
            records,
            entries,
            count,
            keys,
            rows.cu_deviceptr() as *mut u32,
            columns.cu_deviceptr() as *mut u32,
            flags,
        )
    }
    .map_err(gpu_error)?;
    if status(context, stream, &counters, cancelled)?.is_none() {
        return Ok(None);
    }
    scan(context, stream, &module, &mut rows, &mut columns, cancelled)?;
    context.check_err().map_err(gpu_error)?;
    let row_edges = DeviceBuffer::<u32>::zeroed(stream, count as usize).map_err(gpu_error)?;
    let column_edges = DeviceBuffer::<u32>::zeroed(stream, count as usize).map_err(gpu_error)?;
    // Both edge buffers fit the complete input before deduplication. The
    // column buffer's zeroed tails mark unused slots after pruning.
    unsafe {
        module.rectangle_rows(
            stream,
            records,
            entries,
            count,
            keys,
            rows.cu_deviceptr() as *mut u32,
            row_edges.cu_deviceptr() as *mut u32,
            flags,
        )
    }
    .map_err(gpu_error)?;
    if status(context, stream, &counters, cancelled)?.is_none() {
        return Ok(None);
    }
    // One lane per complete row. Each original column span can hold every
    // possible starting edge, and the cursors include a leading sentinel.
    unsafe {
        module.rectangle_columns(
            stream,
            grid(LABELS as u32 / 256, 1),
            &rows,
            &row_edges,
            columns.cu_deviceptr() as *mut u32,
            column_edges.cu_deviceptr() as *mut u32,
            flags,
        )
    }
    .map_err(gpu_error)?;
    if status(context, stream, &counters, cancelled)?.is_none() {
        return Ok(None);
    }
    let output = DeviceBuffer::<[u32; 4]>::zeroed(stream, capacity as usize).map_err(gpu_error)?;
    let mut found = 0;
    for start in (0..LABELS).step_by(BATCH) {
        check_cancelled(cancelled)?;
        // Each launch owns a disjoint range of smaller column labels.
        unsafe {
            module.rectangle_find(
                stream,
                grid(BATCH as u32 / 256, 1),
                start as u32,
                &rows,
                &columns,
                &row_edges,
                &column_edges,
                output.cu_deviceptr() as *mut [u32; 4],
                capacity,
                flags,
            )
        }
        .map_err(gpu_error)?;
        // The device checks the capacity on every insertion. Amortize
        // synchronizing the host across several independent label ranges.
        if !(start + BATCH).is_multiple_of(4 * BATCH) && start + BATCH != LABELS {
            continue;
        }
        let Some(state) = status(context, stream, &counters, cancelled)? else {
            return Ok(None);
        };
        found = state.count as usize;
    }
    // The original path drops the graph immediately. The optional pass can
    // tag a spare high bit in each cursor and reuse the candidate buffer.
    let cycles = LAYERED && params.strength() == 2 && (6..MARKED).contains(&count);
    let graph = cycles.then_some((rows, columns, row_edges, column_edges, counters));
    context.check_err().map_err(gpu_error)?;
    if found > output.len() {
        return Err(Error::other("invalid CUDA rectangle count"));
    }
    let mut rectangles = allocate::<[u32; 4]>(found)?;
    let host_bytes = rectangles.capacity() as u64 * size_of::<[u32; 4]>() as u64;
    if host_bytes > remaining - device_bytes {
        return Ok(None);
    }
    if found != 0 {
        check_cancelled(cancelled)?;
        rectangles.resize(found, [0; 4]);
        // The synchronized counter covers exactly the initialized prefix.
        unsafe {
            cuda_core::sys::cuMemcpyDtoH_v2(
                rectangles.as_mut_ptr().cast(),
                output.cu_deviceptr(),
                size_of_val(rectangles.as_slice()),
            )
        }
        .result()
        .map_err(gpu_error)?;
    }
    let mut cycles = Vec::new();
    if let Some((rows, columns, row_edges, column_edges, mut counters)) = graph {
        check_cancelled(cancelled)?;
        counters
            .copy_from_host(stream, &[0; 2])
            .map_err(gpu_error)?;
        if found != 0 {
            // Both column labels are validated by rectangle_columns and
            // rectangle_find. The stream finishes marking before overwriting
            // the now copied rectangle candidates with six-word cycles.
            unsafe {
                module.rectangle_mark_columns(
                    stream,
                    grid((found as u32).div_ceil(256), 1),
                    &output,
                    found as u32,
                    columns.cu_deviceptr() as *mut u32,
                )
            }
            .map_err(gpu_error)?;
        }
        let width = size_of::<[u32; 6]>();
        let capacity = CYCLE_LIMIT.min((output.num_bytes() / width) as u32);
        let mut total = 0;
        for start in (0..LABELS).step_by(BATCH) {
            check_cancelled(cancelled)?;
            unsafe {
                module.rectangle_find_cycles(
                    stream,
                    grid(BATCH as u32 / 256, 1),
                    start as u32,
                    &rows,
                    &columns,
                    &row_edges,
                    &column_edges,
                    output.cu_deviceptr() as *mut [u32; 6],
                    capacity,
                    flags,
                )
            }
            .map_err(gpu_error)?;
            if (start + BATCH).is_multiple_of(4 * BATCH) || start + BATCH == LABELS {
                let Some(state) = status(context, stream, &counters, cancelled)? else {
                    return Ok(Some((rectangles, Vec::new())));
                };
                total = state.count;
            }
        }
        if total > capacity {
            return Err(Error::other("invalid CUDA cycle count"));
        }
        drop((rows, columns, row_edges, column_edges, counters));
        context.check_err().map_err(gpu_error)?;
        // Only the resident entries, output and host rectangles remain.
        let available = remaining - output.num_bytes() as u64 - host_bytes;
        if total != 0
            && u64::from(total) * width as u64 <= available
            && cycles.try_reserve_exact(total as usize).is_ok()
            && cycles.capacity() as u64 * width as u64 <= available
        {
            cycles.resize(total as usize, [0; 6]);
            unsafe {
                cuda_core::sys::cuMemcpyDtoH_v2(
                    cycles.as_mut_ptr().cast(),
                    output.cu_deviceptr(),
                    size_of_val(cycles.as_slice()),
                )
            }
            .result()
            .map_err(gpu_error)?;
        } else {
            cycles = Vec::new();
        }
    }
    drop(output);
    context.check_err().map_err(gpu_error)?;
    check_cancelled(cancelled)?;
    Ok(Some((rectangles, cycles)))
}

/// Remove every selected value after checking membership. Retain the whole
/// first record of each other distinct value, in its original sorted order.
/// The final flag reports whether all k28 challenge sets still contain a
/// fragment. If false, the caller can use the untouched original instead.
pub(super) fn residual(
    context: &Arc<CudaContext>,
    stream: &Arc<CudaStream>,
    entries: &DeviceBuffer<[u32; 4]>,
    count: usize,
    selected: &[u64],
    memory_bytes: u64,
    cancelled: &AtomicBool,
) -> Result<(DeviceBuffer<[u32; 4]>, usize, bool)> {
    check_cancelled(cancelled)?;
    if !cfg!(target_endian = "little")
        || count > entries.len()
        || count > u32::MAX as usize
        || selected.len() > count
        || selected.len() > 1 << 24
        || !Arc::ptr_eq(context, stream.context())
        || !Arc::ptr_eq(context, entries.context())
    {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "invalid CUDA residual input",
        ));
    }
    // The 32-bit count bounds all products below. Reserve the full resident
    // allocation, both copies of the selection, the masks and scan workspace,
    // and the maximum output size before releasing the device selection.
    let words = count.div_ceil(32);
    let chunks = words.div_ceil(CHUNK);
    // Full k28 inputs share a 16 MiB index for lookup and coverage checks.
    // Shorter tables cannot cover all halves. One unused slot keeps the
    // device slice non-null without allocating the full index.
    let half_slots = if count >= HALVES { HALVES } else { 1 };
    let selection = size_of_val(selected) as u64;
    let max_output = (count - selected.len()) as u64 * size_of::<[u32; 4]>() as u64;
    let workspace = (2 * words + chunks + half_slots + 2) as u64 * size_of::<u32>() as u64;
    let device_bytes = selection + workspace + max_output;
    if memory_bytes.saturating_sub(entries.num_bytes() as u64) < selection + device_bytes {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "insufficient memory budget for CUDA residual table",
        ));
    }
    context.bind_to_thread().map_err(gpu_error)?;
    context.check_err().map_err(gpu_error)?;
    if count == 0 {
        return Ok((
            DeviceBuffer::zeroed(stream, 0).map_err(gpu_error)?,
            0,
            false,
        ));
    }
    let mut free = 0;
    let mut total = 0;
    unsafe { cuda_core::sys::cuMemGetInfo_v2(&mut free, &mut total) }
        .result()
        .map_err(gpu_error)?;
    if (free as u64) < device_bytes + (64 << 20) {
        return Err(Error::other("insufficient VRAM for CUDA residual table"));
    }

    let module = kernels::load(context).map_err(gpu_error)?;
    let prefix = radix::load(context).map_err(gpu_error)?;
    let selected = DeviceBuffer::from_host(stream, selected).map_err(gpu_error)?;
    let starts = DeviceBuffer::<u32>::zeroed(stream, half_slots).map_err(gpu_error)?;
    let excluded = DeviceBuffer::<u32>::zeroed(stream, words).map_err(gpu_error)?;
    let prefixes = DeviceBuffer::<u32>::zeroed(stream, words).map_err(gpu_error)?;
    let sums = DeviceBuffer::<u32>::zeroed(stream, chunks).map_err(gpu_error)?;
    let counters = DeviceBuffer::<u32>::zeroed(stream, 2).map_err(gpu_error)?;
    let flags = counters.cu_deviceptr() as *mut u32;
    let masks = excluded.cu_deviceptr() as *mut u32;
    let records = grid((count as u32).div_ceil(256), 1);
    // One exclusion word per complete or partial warp of input records.
    unsafe {
        module.residual_duplicates(
            stream,
            records,
            entries,
            count as u32,
            masks,
            starts.cu_deviceptr() as *mut u32,
            flags,
        )
    }
    .map_err(gpu_error)?;
    if !selected.is_empty() {
        unsafe {
            module.residual_exclude(
                stream,
                grid((selected.len() as u32).div_ceil(256), 1),
                entries,
                count as u32,
                &selected,
                &starts,
                masks,
                flags,
            )
        }
        .map_err(gpu_error)?;
    }
    // A single radix bucket supplies exclusive offsets within each 1024-word
    // chunk, the chunk bases and the exact output count in counters[1].
    unsafe {
        module.residual_counts(
            stream,
            grid((words as u32).div_ceil(256), 1),
            &excluded,
            prefixes.cu_deviceptr() as *mut u32,
        )
    }
    .map_err(gpu_error)?;
    unsafe {
        prefix.radix_prefix_chunks(
            stream,
            grid(chunks as u32, 1),
            prefixes.cu_deviceptr() as *mut u32,
            words as u32,
            chunks as u32,
            sums.cu_deviceptr() as *mut u32,
        )
    }
    .map_err(gpu_error)?;
    unsafe {
        prefix.radix_prefix_totals(
            stream,
            grid(1, 1),
            sums.cu_deviceptr() as *mut u32,
            chunks as u32,
            flags.wrapping_add(1),
        )
    }
    .map_err(gpu_error)?;
    let retained = status(context, stream, &counters, cancelled)?
        .map(|s| s.count)
        .filter(|&n| n as usize <= count - selected.len())
        .ok_or_else(|| Error::other("invalid CUDA residual count"))?;
    drop(selected);
    context.check_err().map_err(gpu_error)?;
    let output = DeviceBuffer::zeroed(stream, retained as usize).map_err(gpu_error)?;
    let mut has_all_halves = retained as usize >= HALVES;
    if retained != 0 {
        check_cancelled(cancelled)?;
        if has_all_halves {
            // At least HALVES inputs survived, so all start slots exist.
            // Validated one-based starts are bounded by the input count.
            unsafe {
                module.residual_halves(
                    stream,
                    grid(HALVES as u32 / 256, 1),
                    &starts,
                    entries,
                    count as u32,
                    &excluded,
                    &prefixes,
                    &sums,
                    retained,
                    flags,
                )
            }
            .map_err(gpu_error)?;
        }
        // Each surviving record has a unique position in the validated scan.
        unsafe {
            module.residual_copy(
                stream,
                records,
                entries,
                count as u32,
                &excluded,
                &prefixes,
                &sums,
                output.cu_deviceptr() as *mut [u32; 4],
                retained,
                flags,
            )
        }
        .map_err(gpu_error)?;
        let state = status(context, stream, &counters, cancelled)?
            .filter(|s| s.count == retained)
            .ok_or_else(|| Error::other("inconsistent CUDA residual copy"))?;
        has_all_halves &= state.has_all_halves;
    }
    drop((starts, excluded, prefixes, sums, counters));
    context.check_err().map_err(gpu_error)?;
    check_cancelled(cancelled)?;
    Ok((output, retained as usize, has_all_halves))
}

#[cfg(test)]
mod tests {
    use super::*;
    use dg_xch_pos2::ProofCore;

    #[test]
    #[ignore = "requires DGX_CUDA_TEST_DEVICE and a hardware CUDA GPU"]
    fn cuda_cycles_skip_rectangle_columns_and_enforce_capacity() -> Result<()> {
        let device = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(Error::other)?
            .parse::<usize>()
            .map_err(Error::other)?;
        let context = CudaContext::new(device).map_err(gpu_error)?;
        let stream = context.default_stream();
        let module = kernels::load(&context).map_err(gpu_error)?;
        let cancelled = AtomicBool::new(false);
        // A tiny graph with three cycles. The middle cycle touches the
        // rectangle in rows 6,7 at column 7. Its mark must not interfere
        // with the third cycle, anchored on the next column.
        let edges = [
            [2u32, 0],
            [1, 2],
            [0, 1],
            [5, 7],
            [6, 5],
            [7, 6],
            [4, 7],
            [4, 7],
            [8, 9],
            [8, 10],
            [10, 9],
        ];
        let mut rows = [0u32; 257];
        let mut columns = [0u32; 257];
        for (i, pair) in edges.iter().enumerate() {
            rows[i + 1] = 2 * (i as u32 + 1);
            for &b in pair {
                columns[b as usize + 1] += 1;
            }
        }
        rows[edges.len() + 1..].fill(edges.as_flattened().len() as u32);
        let mut sum = 0;
        for degree in &mut columns[1..] {
            sum += std::mem::replace(degree, sum);
        }
        let rows = DeviceBuffer::from_host(&stream, &rows).map_err(gpu_error)?;
        let columns = DeviceBuffer::from_host(&stream, &columns).map_err(gpu_error)?;
        let row_edges =
            DeviceBuffer::from_host(&stream, edges.as_flattened()).map_err(gpu_error)?;
        let column_edges =
            DeviceBuffer::<u32>::zeroed(&stream, row_edges.len()).map_err(gpu_error)?;
        let rectangles = DeviceBuffer::from_host(&stream, &[[6u32, 7, 4, 7]]).map_err(gpu_error)?;
        let output = DeviceBuffer::<[u32; 6]>::zeroed(&stream, 2).map_err(gpu_error)?;
        let mut counters = DeviceBuffer::<u32>::zeroed(&stream, 2).map_err(gpu_error)?;
        let flags = counters.cu_deviceptr() as *mut u32;
        let cols = columns.cu_deviceptr() as *mut u32;
        unsafe {
            module.rectangle_columns(
                &stream,
                grid(1, 1),
                &rows,
                &row_edges,
                cols,
                column_edges.cu_deviceptr() as *mut u32,
                flags,
            )
        }
        .map_err(gpu_error)?;
        assert!(status(&context, &stream, &counters, &cancelled)?.is_some());
        unsafe { module.rectangle_mark_columns(&stream, grid(1, 1), &rectangles, 1, cols) }
            .map_err(gpu_error)?;
        for capacity in [1, 2] {
            counters
                .copy_from_host(&stream, &[0; 2])
                .map_err(gpu_error)?;
            unsafe {
                module.rectangle_find_cycles(
                    &stream,
                    grid(1, 1),
                    0,
                    &rows,
                    &columns,
                    &row_edges,
                    &column_edges,
                    output.cu_deviceptr() as *mut [u32; 6],
                    capacity,
                    flags,
                )
            }
            .map_err(gpu_error)?;
            let state = status(&context, &stream, &counters, &cancelled)?;
            assert_eq!(state.map(|s| s.count), (capacity == 2).then_some(2));
        }
        let mut actual = [[0; 6]; 2];
        output
            .copy_to_host(&stream, &mut actual)
            .map_err(gpu_error)?;
        actual.sort_unstable();
        assert_eq!(actual, [[2, 0, 1, 0, 1, 2], [8, 9, 10, 8, 9, 10]]);
        Ok(())
    }

    #[test]
    #[ignore = "requires DGX_CUDA_TEST_DEVICE and a hardware CUDA GPU"]
    fn cuda_rectangle_residual_removes_all_copies_and_checks_membership() -> Result<()> {
        let device = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(Error::other)?
            .parse::<usize>()
            .map_err(Error::other)?;
        let context = CudaContext::new(device).map_err(gpu_error)?;
        let stream = context.default_stream();
        let run = |values: &[u64], selected: &[u64], memory_bytes, cancelled| {
            let mut input: Vec<_> = values
                .iter()
                .enumerate()
                .map(|(i, &v)| [v as u32, (v >> 32) as u32, i as u32, 42])
                .collect();
            // Padding must neither appear in output nor satisfy a selection.
            input.push([99, 0, 0, 0]);
            let entries = DeviceBuffer::from_host(&stream, &input).map_err(gpu_error)?;
            let (output, count, has_all_halves) = residual(
                &context,
                &stream,
                &entries,
                values.len(),
                selected,
                memory_bytes,
                &AtomicBool::new(cancelled),
            )?;
            assert!(!has_all_halves);
            assert_eq!(output.len(), count);
            let mut actual = vec![[0; 4]; count];
            if count > 0 {
                output
                    .copy_to_host(&stream, &mut actual)
                    .map_err(gpu_error)?;
            }
            let mut after = vec![[0; 4]; input.len()];
            entries
                .copy_to_host(&stream, &mut after)
                .map_err(gpu_error)?;
            assert!(after == input);
            input.pop();
            input.dedup_by_key(|item| [item[0], item[1]]);
            input.retain(|item| {
                let v = u64::from(item[0]) | (u64::from(item[1]) << 32);
                selected.binary_search(&v).is_err()
            });
            assert!(actual == input);
            Ok::<_, Error>(count)
        };
        let budget = 64 << 20;
        let last = (1u64 << 56) - 1;
        let input = [0, 0, 2, 2, 4, 4, 4, last, last];
        assert_eq!(run(&input, &[0, 4, last], budget, false)?, 1);
        assert_eq!(run(&input, &[0, 2, 4, last], budget, false)?, 0);
        assert_eq!(run(&input, &[], budget, false)?, 4);
        assert_eq!(run(&[], &[], budget, false)?, 0);
        // Three copies per value cross warp, block and 1024-word scan
        // boundaries. The last partial warp must exclude its padding.
        let long: Vec<_> = (0..66_001u64).map(|i| (i / 3) << 20).collect();
        let selected: Vec<_> = (0..22_001u64).step_by(3).map(|i| i << 20).collect();
        assert_eq!(
            run(&long, &selected, budget, false)?,
            22_001 - selected.len()
        );
        for missing in [1, 3, 99] {
            assert_eq!(
                run(&[2, 4, 4], &[missing], budget, false)
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidData
            );
        }
        for invalid in [&[2, 2][..], &[4, 2], &[1 << 56]] {
            assert_eq!(
                run(&input, invalid, budget, false).unwrap_err().kind(),
                ErrorKind::InvalidInput
            );
        }
        assert_eq!(
            run(&[4, 2], &[], budget, false).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(
            run(&input, &[2], 1, false).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            run(&input, &[2], budget, true).unwrap_err().kind(),
            ErrorKind::Interrupted
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires DGX_CUDA_TEST_DEVICE and 256 MiB of available GPU memory"]
    fn cuda_rectangle_residual_checks_every_challenge_half() -> Result<()> {
        let device = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(Error::other)?
            .parse::<usize>()
            .map_err(Error::other)?;
        let context = CudaContext::new(device).map_err(gpu_error)?;
        let stream = context.default_stream();
        // The first half has two distinct values and a duplicate. Removing a
        // singleton elsewhere can leave HALVES records with one empty half.
        let mut records = Vec::with_capacity(HALVES + 2);
        records.extend([[0, 0, 0, 0], [0, 0, 1, 0], [1, 0, 2, 0]]);
        for half in 1..HALVES as u32 {
            records.push([0, half << 2, 0, 0]);
        }
        let entries = DeviceBuffer::from_host(&stream, &records).map_err(gpu_error)?;
        drop(records);
        let run = |selected: &[u64], memory| {
            residual(
                &context,
                &stream,
                &entries,
                entries.len(),
                selected,
                memory,
                &AtomicBool::new(false),
            )
            .map(|(_, count, complete)| (count, complete))
        };
        let budget = 192 << 20;
        assert_eq!(run(&[0], budget)?, (HALVES, true));
        assert_eq!(run(&[1 << 34], budget)?, (HALVES, false));
        let last = ((HALVES - 1) as u64) << 34;
        assert_eq!(run(&[last], budget)?, (HALVES, false));
        assert_eq!(run(&[0, 1], budget)?, (HALVES - 1, false));
        assert_eq!(
            run(&[last + 1], budget).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        // Enough for two tables and the scan, short of the half index.
        let short = 2 * entries.num_bytes() as u64 + (2 << 20);
        assert_eq!(
            run(&[0], short).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
        drop(entries);
        // Last-half bounds use count, including when the resident buffer
        // has unused capacity. One duplicate keeps the first case valid.
        let mut records: Vec<_> = (0..HALVES as u32).map(|h| [0, h << 2, 0, 0]).collect();
        records.extend((0..=4096).map(|i| [i, (HALVES as u32 - 1) << 2, 0, 0]));
        let entries = DeviceBuffer::from_host(&stream, &records).map_err(gpu_error)?;
        let check = |n| {
            residual(
                &context,
                &stream,
                &entries,
                n,
                &[last],
                budget,
                &AtomicBool::new(false),
            )
            .map(|(_, _, complete)| complete)
        };
        assert!(check(entries.len() - 1)?);
        assert_eq!(
            check(entries.len()).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires DGX_CUDA_TEST_DEVICE and 3 GiB of available GPU memory"]
    fn cuda_rectangle_pruning_preserves_candidates_and_checks_both_degrees() -> Result<()> {
        let device = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(Error::other)?
            .parse::<usize>()
            .map_err(Error::other)?;
        let context = CudaContext::new(device).map_err(gpu_error)?;
        let stream = context.default_stream();
        let params = ProofParams::for_group([0x3c; 32].into(), 2, 4, 28, 2)?;
        let codec = ProofCore::new(params.clone())?.fragment_codec;
        let edge = |a: u32, b: u32| codec.encode_bits((u64::from(a) << 28) | u64::from(b));
        let run = |values: &mut [u64]| {
            values.sort_unstable();
            let records: Vec<_> = values
                .iter()
                .map(|&v| [v as u32, (v >> 32) as u32, 0, 0])
                .collect();
            let entries = DeviceBuffer::from_host(&stream, &records).map_err(gpu_error)?;
            detect(
                &context,
                &stream,
                &entries,
                records.len(),
                &params,
                3 << 30,
                &AtomicBool::new(false),
            )
        };
        // Column 0 has 64 singletons. Column 1's 64 active rows follow the
        // full zero tail. Their other common neighbor is the last column.
        let last = LABELS as u32 - 1;
        let mut values = vec![edge(0, 1)];
        let mut expected = Vec::new();
        for a in 0..64 {
            values.extend([edge(64 + a, 0), edge(a, 1), edge(a, last)]);
            for c in a + 1..64 {
                expected.push([a, c, 1, last]);
            }
        }
        // Column 8 is a possible start for rows 200 and 201, the maximum
        // for 202, and the only edge for 203. Column 9 has one active row.
        for a in [200, 201] {
            values.extend([edge(a, 7), edge(a, 8), edge(a, 9)]);
            expected.push([a, 202, 7, 8]);
        }
        values.extend([
            edge(202, 7),
            edge(202, 8),
            edge(203, 8),
            edge(204, 9),
            edge(204, 10),
        ]);
        expected.extend([[200, 201, 7, 8], [200, 201, 7, 9], [200, 201, 8, 9]]);
        let mut actual =
            run(&mut values)?.ok_or_else(|| Error::other("CUDA rectangle detector unavailable"))?;
        expected.sort_unstable();
        actual.sort_unstable();
        assert_eq!(actual, expected);

        // The detector enforces the unpruned column limit even if every
        // incident row is a singleton, and also when both limits fail.
        values.push(edge(128, 0));
        assert!(run(&mut values)?.is_none());
        values.extend((0..=DEGREE_LIMIT).map(|i| edge(800, 128 + i)));
        assert!(run(&mut values)?.is_none());
        Ok(())
    }

    #[test]
    #[ignore = "requires DGX_CUDA_TEST_DEVICE and 3 GiB of available GPU memory"]
    fn cuda_rectangles_preserve_edges_and_reject_partial_results() -> Result<()> {
        let device = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(Error::other)?
            .parse::<usize>()
            .map_err(Error::other)?;
        let context = CudaContext::new(device).map_err(gpu_error)?;
        let stream = context.default_stream();
        let params = ProofParams::for_group([0xab; 32].into(), 7, 5, 28, 2)?;
        let codec = ProofCore::new(params.clone())?.fragment_codec;
        let edge = |a: u32, b: u32| codec.encode_bits((u64::from(a) << 28) | u64::from(b));
        let run = |values: &[u64], budget, cancelled| {
            let mut records: Vec<_> = values
                .iter()
                .map(|&v| [v as u32, (v >> 32) as u32, 0, 0])
                .collect();
            // The unused tail of the resident allocation is not an edge.
            records.push([u32::MAX; 4]);
            let entries = DeviceBuffer::from_host(&stream, &records).map_err(gpu_error)?;
            let result = detect(
                &context,
                &stream,
                &entries,
                values.len(),
                &params,
                budget,
                &AtomicBool::new(cancelled),
            );
            let mut after = vec![[0; 4]; records.len()];
            entries
                .copy_to_host(&stream, &mut after)
                .map_err(gpu_error)?;
            assert!(after == records);
            result
        };
        let budget = 3 << 30;
        let last = LABELS as u32 - 1;
        let per_bin = PER_BIN as u32;
        // Include chunk and bin transitions, zero and the final label.
        let rows = [0, 1023, 1024, per_bin - 1, per_bin, last];
        let columns = [0, 1, 1024, per_bin - 1, per_bin + 1, last];
        let mut values = vec![edge(0, 0); 70];
        let mut expected = Vec::new();
        for &a in &rows {
            for &b in &columns {
                values.push(edge(a, b));
                for &c in &rows {
                    for &d in &columns {
                        if a < c && b < d {
                            expected.push([a, c, b, d]);
                        }
                    }
                }
            }
        }
        // Two unconnected edges leave their fourth corner absent.
        values.extend([edge(3, 0), edge(0, 7)]);
        values.sort_unstable();
        let mut actual = run(&values, budget, false)?
            .ok_or_else(|| Error::other("CUDA rectangle detector unavailable"))?;
        expected.sort_unstable();
        actual.sort_unstable();
        assert_eq!(actual, expected);
        assert!(run(&values, 1, false)?.is_none());
        assert_eq!(
            run(&values, budget, true).unwrap_err().kind(),
            ErrorKind::Interrupted
        );
        for invalid in [[1, 0], [0, 1 << 56]] {
            assert_eq!(
                run(&invalid, budget, false).unwrap_err().kind(),
                ErrorKind::InvalidData
            );
        }
        let mut star: Vec<_> = (0..=DEGREE_LIMIT).map(|b| edge(0, b)).collect();
        star.sort_unstable();
        assert_eq!(run(&star[1..], budget, false)?, Some(Vec::new()));
        assert!(run(&star, budget, false)?.is_none());

        // Three disjoint K64,64 components produce 12,192,768 rectangles
        // without exceeding the degree limit. Never publish the first 2^23.
        let mut many = Vec::new();
        for base in [0, 64, 128] {
            for a in base..base + 64 {
                for b in base..base + 64 {
                    many.push(edge(a, b * 1024));
                }
            }
        }
        many.sort_unstable();
        assert!(run(&many, budget, false)?.is_none());
        Ok(())
    }
}
