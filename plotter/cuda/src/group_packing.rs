//! Compress grouped k28 regions directly from sorted CUDA fragments. The CPU
//! writes the directory and streams the compacted bytes to the file.
use crate::{gpu_error, group_kernels, packing::wait, radix_kernels::kernels as radix};
use cuda_core::simt::{LaunchConfig, memory};
use cuda_core::{CudaContext, CudaStream, DeviceBuffer, PinnedHostBuffer};
use dg_xch_plotter::format::{group_encoding_tables, write_encoded_group};
use dg_xch_pos2::compute::{allocate, check_cancelled};
use dg_xch_pos2::params::ProofParams;
use std::io::{Error, Seek, Write};
use std::sync::{Arc, atomic::AtomicBool};
use std::time::{Duration, Instant};

const STAGING: usize = 8 << 20;
const REGIONS: usize = group_kernels::REGIONS;
const SLOT_BYTES: usize = group_kernels::SLOT_BYTES;
const CHUNK_REGIONS: usize = 1 << 16;
const CHUNKED_PAYLOAD: usize = 1 << 30;
// Covers host and device offsets, 16 KiB of scan sums, FSE tables, transfer
// staging and the Rice directory.
pub(super) const METADATA_BYTES: u64 = 128 << 20;
pub(super) const ENCODER_BYTES: u64 = 2 * (REGIONS * SLOT_BYTES) as u64 + METADATA_BYTES;
pub(super) const CHUNKED_ENCODER_BYTES: u64 =
    (CHUNK_REGIONS * SLOT_BYTES + CHUNKED_PAYLOAD) as u64 + METADATA_BYTES;

fn batch_regions(budget: u64, free: u64) -> Option<usize> {
    let available = budget.min(free);
    if available >= ENCODER_BYTES {
        Some(REGIONS)
    } else if available >= CHUNKED_ENCODER_BYTES {
        Some(CHUNK_REGIONS)
    } else {
        None
    }
}

// The table workspace has already been charged to the memory budget. The
// publisher owns the index until it finishes transferring the payload.
pub(super) struct Workspace<'a> {
    pub module: &'a crate::resident_kernels::kernels::LoadedModule,
    /// The publisher has returned the previous index and its stream is idle.
    pub directory_stream: Option<&'a CudaStream>,
    /// Packed fragments leave the tail of the input available for slots.
    pub packed: bool,
    /// When slots live in the input tail, the separate allocation is idle.
    pub prepare: &'a mut dyn FnMut(&mut DeviceBuffer<[u32; 4]>) -> Result<(), Error>,
    pub slots: &'a mut DeviceBuffer<[u32; 4]>,
    pub offsets: &'a mut DeviceBuffer<u32>,
    pub index: DeviceBuffer<u32>,
}

fn packed_slots(base: u64, allocation: usize, count: usize) -> Option<u64> {
    let prefix = count.checked_mul(size_of::<u64>())?;
    if !base.is_multiple_of(align_of::<u64>() as u64)
        || allocation.checked_sub(prefix)? < REGIONS * SLOT_BYTES
    {
        return None;
    }
    base.checked_add(allocation as u64)?;
    Some(base + prefix as u64)
}

fn workspace_regions(slots: usize, payload: usize) -> Option<usize> {
    if payload < CHUNKED_PAYLOAD {
        None
    } else if slots >= REGIONS * SLOT_BYTES {
        Some(REGIONS)
    } else if slots >= CHUNK_REGIONS * SLOT_BYTES {
        Some(CHUNK_REGIONS)
    } else {
        None
    }
}

// One absolute prefix scan across all batches. The last offset of a batch
// becomes the first offset of the next, even when their sizes differ.
fn scan_sizes(sizes: &mut [u32], mut bytes: u32) -> Result<u32, Error> {
    for size in sizes {
        if *size == 0 || *size as usize > SLOT_BYTES {
            return Err(Error::other("invalid encoded CUDA region size"));
        }
        let length = *size;
        *size = bytes;
        bytes = bytes
            .checked_add(length)
            .ok_or_else(|| Error::other("CUDA group payload length overflow"))?;
    }
    Ok(bytes)
}

struct DeviceScan {
    prefix: radix::LoadedModule,
    sums: DeviceBuffer<u32>,
}

fn checked_end(directory: &[u32], base: u32, length: u32) -> Result<u32, Error> {
    let count = directory.len().saturating_sub(1);
    let end = base.checked_add(length);
    if !(1..=REGIONS).contains(&count)
        || !(count..=count * SLOT_BYTES).contains(&(length as usize))
        || directory[0] != base
        || end != Some(directory[count])
    {
        return Err(Error::other("invalid CUDA group scan result"));
    }
    Ok(directory[count])
}

impl DeviceScan {
    fn new(
        stream: &Arc<CudaStream>,
        encoder: &group_kernels::kernels::LoadedModule,
        count: usize,
    ) -> Result<Self, Error> {
        Ok(Self {
            prefix: radix::from_module(encoder.as_cuda_module().clone()).map_err(gpu_error)?,
            sums: DeviceBuffer::zeroed(stream, count.div_ceil(group_kernels::SCAN_CHUNK))
                .map_err(gpu_error)?,
        })
    }

    fn enqueue(
        &self,
        stream: &Arc<CudaStream>,
        encoder: &group_kernels::kernels::LoadedModule,
        ranges: &mut DeviceBuffer<u32>,
        status: &DeviceBuffer<u32>,
        count: usize,
        base: u32,
    ) -> Result<(), Error> {
        let chunks = count.div_ceil(group_kernels::SCAN_CHUNK);
        if count == 0
            || count > REGIONS
            || ranges.len() <= count
            || status.len() < 2
            || chunks > self.sums.len()
            || base as usize > (REGIONS - count) * SLOT_BYTES
        {
            return Err(Error::other("invalid CUDA group scan bounds"));
        }
        let grid = |blocks| LaunchConfig {
            grid_dim: (blocks, 1, 1),
            block_dim: (256, 1, 1),
            shared_mem_bytes: 0,
        };
        let offsets = ranges.cu_deviceptr() as *mut u32;
        let sums = self.sums.cu_deviceptr() as *mut u32;
        // One radix bucket scans this window in place. Preserve status[0]
        // from the encoder and use the next word for the batch length.
        unsafe {
            self.prefix
                .radix_prefix_chunks(
                    stream,
                    grid(chunks as u32),
                    offsets,
                    count as u32,
                    chunks as u32,
                    sums,
                )
                .map_err(gpu_error)?;
            self.prefix
                .radix_prefix_totals(
                    stream,
                    grid(1),
                    sums,
                    chunks as u32,
                    (status.cu_deviceptr() as *mut u32).wrapping_add(1),
                )
                .map_err(gpu_error)?;
            encoder
                .group_offsets(
                    stream,
                    LaunchConfig::for_num_elems(count as u32),
                    offsets,
                    &self.sums,
                    status,
                    count as u32,
                    base,
                )
                .map_err(gpu_error)
        }
    }
}

pub(super) struct Encoded {
    /// Exclusive offsets for the standard Chia group directory.
    pub directory: Vec<u32>,
    pub packed: DeviceBuffer<u8>,
    pub bytes: usize,
}

impl Encoded {
    pub(super) fn write(
        self,
        output: &mut (impl Write + Seek),
        stream: &CudaStream,
        params: &ProofParams,
        meta_group: u8,
        memo: &[u8],
        cancelled: &AtomicBool,
    ) -> Result<(), Error> {
        let started = Instant::now();
        write_encoded_group(
            output,
            params,
            meta_group,
            memo,
            &self.directory,
            cancelled,
            |out| stream_payload(out, stream, &self.packed, self.bytes, cancelled),
        )?;
        if std::env::var_os("DGX_POS2_PROFILE").is_some() {
            eprintln!(
                "pos2_cuda_group directory_and_write={:.3}",
                started.elapsed().as_secs_f64()
            );
        }
        drop(self);
        stream.context().check_err().map_err(gpu_error)
    }
}

/// Return None if the group needs host encoding.
pub(super) fn encode(
    context: &Arc<CudaContext>,
    stream: &Arc<CudaStream>,
    entries: &DeviceBuffer<[u32; 4]>,
    count: usize,
    memory_bytes: u64,
    cancelled: &AtomicBool,
    workspace: Option<Workspace<'_>>,
) -> Result<Option<Encoded>, Error> {
    check_cancelled(cancelled)?;
    let start = Instant::now();
    if !Arc::ptr_eq(context, stream.context())
        || !Arc::ptr_eq(context, entries.context())
        || count == 0
        || count > entries.len()
        || count > u32::MAX as usize
    {
        return Err(Error::other("invalid CUDA group input"));
    }
    const { assert!(REGIONS.is_multiple_of(CHUNK_REGIONS)) }
    const { assert!(CHUNK_REGIONS.is_multiple_of(group_kernels::SLOT_STRIDE)) }
    let budget = memory_bytes.saturating_sub(entries.num_bytes() as u64);
    context.check_err().map_err(gpu_error)?;
    let free = crate::free_device_bytes(context)?;
    let allocated;
    let mut allocated_offsets;
    let mut idle = None;
    let mut resident = None;
    let mut copy_stream = None;
    let (batch, slots, ranges, mut packed, packed_input) = if let Some(Workspace {
        module,
        directory_stream,
        packed,
        prepare,
        slots,
        offsets,
        index,
    }) = workspace
    {
        if !Arc::ptr_eq(context, offsets.context())
            || !Arc::ptr_eq(context, slots.context())
            || !Arc::ptr_eq(context, index.context())
            || directory_stream.is_some_and(|s| !Arc::ptr_eq(context, s.context()))
        {
            return Err(Error::other(
                "CUDA group workspace belongs to a different context",
            ));
        }
        if budget.min(free) < METADATA_BYTES {
            return Ok(None);
        }
        resident = Some(module);
        copy_stream = directory_stream;
        let (batch, slot_ptr) = if packed {
            // A single batch computes the exact payload length before
            // compaction. Oversize groups can still use the host writer.
            let Some(ptr) = packed_slots(entries.cu_deviceptr(), entries.num_bytes(), count) else {
                return Ok(None);
            };
            idle = Some((prepare, slots));
            (REGIONS, ptr)
        } else {
            let Some(batch) = workspace_regions(slots.num_bytes(), index.num_bytes()) else {
                return Ok(None);
            };
            (batch, slots.cu_deviceptr())
        };
        let payload = index
            .cast_chunks::<u8>()
            .map_err(|_| Error::other("invalid CUDA group workspace index"))?;
        if offsets.len() <= batch {
            return Ok(None);
        }
        (batch, slot_ptr, offsets, Some(payload), packed)
    } else if let Some(batch) = batch_regions(budget, free) {
        allocated =
            DeviceBuffer::<u32>::zeroed(stream, batch * (SLOT_BYTES / 4)).map_err(gpu_error)?;
        allocated_offsets = DeviceBuffer::<u32>::zeroed(stream, batch + 1).map_err(gpu_error)?;
        (
            batch,
            allocated.cu_deviceptr(),
            &mut allocated_offsets,
            None,
            false,
        )
    } else {
        if std::env::var_os("DGX_POS2_PROFILE").is_some() {
            let reason = if budget < CHUNKED_ENCODER_BYTES {
                "budget"
            } else {
                "free_vram"
            };
            eprintln!("pos2_cuda_group fallback={reason} budget={budget} free={free}");
        }
        return Ok(None);
    };
    let errors = DeviceBuffer::<u32>::zeroed(stream, 2).map_err(gpu_error)?;
    // The resident module already contains the group kernels. Keep it
    // loaded across plots instead of loading a second copy for every file.
    let encoder = match resident {
        Some(module) => group_kernels::kernels::from_module(module.as_cuda_module().clone())
            .map_err(gpu_error)?,
        None => group_kernels::kernels::load(context).map_err(gpu_error)?,
    };
    let scan = std::env::var("DGX_CUDA_GROUP_SCAN")
        .map_or(true, |value| value != "0")
        .then(|| DeviceScan::new(stream, &encoder, batch))
        .transpose()?;
    let (transforms, states) = group_encoding_tables()?;
    let tables = DeviceBuffer::from_host(stream, &transforms).map_err(gpu_error)?;
    let transitions = DeviceBuffer::from_host(stream, &states).map_err(gpu_error)?;
    let mut offsets = allocate(REGIONS + 1)?;
    let mut bytes = 0u32;
    let mut compact_time = Duration::ZERO;
    // Drain previously enqueued work if a later launch in the scan fails.
    let _drain = Drain(stream);
    // Allocate the encoder metadata first. A device allocation can otherwise
    // synchronize the independent stream before the encoder even starts.
    if let Some((prepare, scratch)) = idle {
        check_cancelled(cancelled)?;
        prepare(scratch)?;
    }
    for first in (0..REGIONS).step_by(batch) {
        check_cancelled(cancelled)?;
        let end = first + batch;
        let launch = LaunchConfig::for_num_elems(batch as u32);
        let window = [first as u32, batch as u32];
        // Each lane owns one local slot and one size in this window.
        unsafe {
            if packed_input {
                encoder.group_encode_packed(
                    stream,
                    launch,
                    entries.cu_deviceptr() as *const [u32; 2],
                    count as u32,
                    window,
                    &tables,
                    &transitions,
                    slots as *mut u32,
                    ranges.cu_deviceptr() as *mut u32,
                    errors.cu_deviceptr() as *mut u32,
                )
            } else {
                encoder.group_encode(
                    stream,
                    launch,
                    entries,
                    count as u32,
                    window,
                    &tables,
                    &transitions,
                    slots as *mut u32,
                    ranges.cu_deviceptr() as *mut u32,
                    errors.cu_deviceptr() as *mut u32,
                )
            }
        }
        .map_err(gpu_error)?;
        if let Some(scan) = &scan {
            scan.enqueue(stream, &encoder, ranges, &errors, batch, bytes)?;
        }
        // Touch the host directory pages while the first encoding kernel
        // runs. The vector was reserved before launching either stream.
        if first == 0 {
            offsets.resize(REGIONS + 1, 0u32);
        }
        wait(context, stream, cancelled)?;
        let mut status = [0; 2];
        errors
            .copy_to_host(stream, &mut status)
            .map_err(gpu_error)?;
        if status[0] != 0 {
            if std::env::var_os("DGX_POS2_PROFILE").is_some() {
                eprintln!(
                    "pos2_cuda_group fallback=region_limit flags={:#x}",
                    status[0]
                );
            }
            return Ok(None);
        }

        let compact = Instant::now();
        // With a single device scan the exact length is already known.
        // The copy and compaction both read the completed offsets. The
        // kernel validates each range and writes only the separate index.
        let launch_compact = |output: &DeviceBuffer<u8>, length| {
            unsafe {
                encoder.group_compact(
                    stream,
                    LaunchConfig::for_num_elems((batch * 32) as u32),
                    slots as *const u8,
                    ranges,
                    output.cu_deviceptr() as *mut u8,
                    length,
                )
            }
            .map_err(gpu_error)
        };
        let transfer = if let Some(copy) = copy_stream
            && batch == REGIONS
            && scan.is_some()
            && let Some(output) = &packed
            && (REGIONS..=output.len()).contains(&(status[1] as usize))
        {
            launch_compact(output, status[1])?;
            Some(copy)
        } else {
            None
        };
        // The directory is needed by the host writer. The device path
        // downloads absolute offsets once, including the end sentinel.
        let copy = transfer.unwrap_or(stream);
        let _drain_copy = transfer.map(Drain);
        let directory = &mut offsets[first..end + usize::from(scan.is_some())];
        unsafe {
            memory::memcpy_dtoh_async(
                directory.as_mut_ptr(),
                ranges.cu_deviceptr(),
                size_of_val(directory),
                copy.cu_stream(),
            )
        }
        .map_err(gpu_error)?;
        copy.synchronize().map_err(gpu_error)?;
        if scan.is_some() {
            bytes = checked_end(directory, bytes, status[1])?;
        } else {
            bytes = scan_sizes(&mut offsets[first..end], bytes)?;
            offsets[end] = bytes;
        }
        check_cancelled(cancelled)?;
        let output = if let Some(ref buffer) = packed {
            buffer
        } else {
            // The full pass already knows the exact length. A windowed pass
            // reserves a fixed payload and checks each append before launch.
            let capacity = if batch == REGIONS {
                bytes as usize
            } else {
                CHUNKED_PAYLOAD
            };
            if crate::free_device_bytes(context)? < capacity as u64 + (64 << 20) {
                if std::env::var_os("DGX_POS2_PROFILE").is_some() {
                    eprintln!("pos2_cuda_group fallback=free_vram");
                }
                return Ok(None);
            }
            packed.insert(DeviceBuffer::zeroed(stream, capacity).map_err(gpu_error)?)
        };
        if bytes as usize > output.len() {
            if std::env::var_os("DGX_POS2_PROFILE").is_some() {
                eprintln!("pos2_cuda_group fallback=payload_limit bytes={bytes}");
            }
            return Ok(None);
        }
        if scan.is_none() {
            let prefix = &offsets[first..=end];
            unsafe {
                memory::memcpy_htod_sync(
                    ranges.cu_deviceptr(),
                    prefix.as_ptr(),
                    size_of_val(prefix),
                )
            }
            .map_err(gpu_error)?;
        }
        // Disjoint absolute ranges write into the same payload. Wait before
        // reusing the slot buffer and its offsets for the next window.
        if transfer.is_none() {
            launch_compact(output, bytes)?;
        }
        wait(context, stream, cancelled)?;
        compact_time += compact.elapsed();
    }
    let packed = packed.ok_or_else(|| Error::other("missing CUDA group payload"))?;
    if std::env::var_os("DGX_POS2_BENCHMARK_BATCH").is_some() {
        println!("benchmark_group_scan device={}", scan.is_some());
    }
    if std::env::var_os("DGX_POS2_PROFILE").is_some() {
        eprintln!(
            "pos2_cuda_group encode={:.3} compact={:.3} bytes={bytes} batch_regions={batch} device_scan={}",
            (start.elapsed() - compact_time).as_secs_f64(),
            compact_time.as_secs_f64(),
            scan.is_some()
        );
    }
    Ok(Some(Encoded {
        directory: offsets,
        bytes: bytes as usize,
        packed,
    }))
}

/// Finish any transfer before its source or pinned destination can be freed,
/// including when the output writer fails or panics during a transfer.
struct Drain<'a>(&'a CudaStream);

impl Drop for Drain<'_> {
    fn drop(&mut self) {
        self.0.context().record_err(self.0.synchronize());
    }
}

fn stream_payload(
    out: &mut impl Write,
    stream: &CudaStream,
    packed: &DeviceBuffer<u8>,
    bytes: usize,
    cancelled: &AtomicBool,
) -> Result<(), Error> {
    if bytes > packed.len() {
        return Err(Error::other("CUDA transfer exceeds encoded allocation"));
    }
    let context = stream.context();
    let mut ready = PinnedHostBuffer::<u8>::zeroed(context, STAGING).map_err(gpu_error)?;
    let mut next = PinnedHostBuffer::<u8>::zeroed(context, STAGING).map_err(gpu_error)?;
    let _drain = Drain(stream);
    let mut ready_len = 0;
    for pos in (0..bytes).step_by(STAGING) {
        check_cancelled(cancelled)?;
        let len = STAGING.min(bytes - pos);
        // Only CUDA touches next until wait succeeds. The CPU can write the
        // previous transfer from a separate slot while this copy is in flight.
        unsafe {
            memory::memcpy_dtoh_async(
                next.as_mut_ptr(),
                packed.cu_deviceptr() + pos as u64,
                len,
                stream.cu_stream(),
            )
        }
        .map_err(gpu_error)?;
        out.write_all(&ready.as_slice()[..ready_len])?;
        wait(context, stream, cancelled)?;
        std::mem::swap(&mut ready, &mut next);
        ready_len = len;
    }
    out.write_all(&ready.as_slice()[..ready_len])
}

#[allow(clippy::too_many_arguments)]
pub(super) fn try_write(
    output: &mut (impl Write + Seek),
    context: &Arc<CudaContext>,
    stream: &Arc<CudaStream>,
    entries: &DeviceBuffer<[u32; 4]>,
    count: usize,
    params: &ProofParams,
    meta_group: u8,
    memo: &[u8],
    memory_bytes: u64,
    cancelled: &AtomicBool,
) -> Result<bool, Error> {
    let Some(encoded) = encode(
        context,
        stream,
        entries,
        count,
        memory_bytes,
        cancelled,
        None,
    )?
    else {
        return Ok(false);
    };
    encoded.write(output, stream, params, meta_group, memo, cancelled)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packing_checks_managed_and_free_memory_for_each_batch_size() {
        let full = ENCODER_BYTES;
        let small = CHUNKED_ENCODER_BYTES;
        assert_eq!(batch_regions(full, full), Some(REGIONS));
        assert_eq!(batch_regions(full - 1, full), Some(CHUNK_REGIONS));
        assert_eq!(batch_regions(full, full - 1), Some(CHUNK_REGIONS));
        assert_eq!(batch_regions(small, small), Some(CHUNK_REGIONS));
        assert_eq!(batch_regions(small - 1, full), None);
        assert_eq!(batch_regions(full, small - 1), None);
    }

    #[test]
    fn packed_region_slots_start_after_the_last_fragment_and_fit_in_the_tail() {
        let base = 0x1000;
        let count = (1usize << 28) + 1;
        let prefix = count * size_of::<u64>();
        let allocation = prefix + REGIONS * SLOT_BYTES;
        assert_eq!(
            packed_slots(base, allocation, count),
            Some(base + prefix as u64)
        );
        assert_eq!(packed_slots(base + 4, allocation, count), None);
        assert_eq!(packed_slots(base, allocation - 1, count), None);
        assert_eq!(packed_slots(base, prefix - 1, count), None);
        assert_eq!(packed_slots(base, allocation, usize::MAX), None);
        assert_eq!(packed_slots(u64::MAX - 7, allocation, count), None);
    }

    #[test]
    fn borrowed_slots_and_index_bound_the_encoder() {
        let full = REGIONS * SLOT_BYTES;
        let small = CHUNK_REGIONS * SLOT_BYTES;
        assert_eq!(workspace_regions(full, CHUNKED_PAYLOAD), Some(REGIONS));
        assert_eq!(
            workspace_regions(full - 1, CHUNKED_PAYLOAD),
            Some(CHUNK_REGIONS)
        );
        assert_eq!(
            workspace_regions(small, CHUNKED_PAYLOAD),
            Some(CHUNK_REGIONS)
        );
        assert_eq!(workspace_regions(small - 1, CHUNKED_PAYLOAD), None);
        assert_eq!(workspace_regions(full, CHUNKED_PAYLOAD - 1), None);
    }

    #[test]
    fn packing_windows_share_the_same_exclusive_offsets() {
        let mut offsets = [4, 2, 1, 9, SLOT_BYTES as u32, 3];
        let mut expected = offsets;
        let total = scan_sizes(&mut expected, 0).unwrap();
        let mut bytes = 0;
        for sizes in offsets.chunks_mut(2) {
            bytes = scan_sizes(sizes, bytes).unwrap();
        }
        assert_eq!(bytes, total);
        assert_eq!(offsets, expected);
        assert_eq!(offsets, [0, 4, 6, 7, 16, 16 + SLOT_BYTES as u32]);
        assert!(scan_sizes(&mut [0], 0).is_err());
        assert!(scan_sizes(&mut [SLOT_BYTES as u32 + 1], 0).is_err());
        assert!(scan_sizes(&mut [1], u32::MAX).is_err());
    }

    #[test]
    fn scan_checks_continuity_and_exclusive_sentinel() {
        assert_eq!(checked_end(&[4, 7, 10], 4, 6).unwrap(), 10);
        assert!(checked_end(&[], 0, 0).is_err());
        assert!(checked_end(&[4], 4, 0).is_err());
        assert!(checked_end(&[5, 10], 4, 6).is_err());
        assert!(checked_end(&[4, 9], 4, 6).is_err());
        assert!(checked_end(&[4, 4], 4, 0).is_err());
        let oversized = SLOT_BYTES as u32 + 1;
        assert!(checked_end(&[0, oversized], 0, oversized).is_err());
        assert!(checked_end(&[u32::MAX, 0], u32::MAX, 1).is_err());
    }

    #[test]
    #[ignore = "requires an explicitly selected CUDA device"]
    fn group_scan_matches_host_windows_and_sentinel() -> Result<(), Error> {
        let device = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(Error::other)?
            .parse::<usize>()
            .map_err(Error::other)?;
        let context = CudaContext::new(device).map_err(gpu_error)?;
        let stream = context.default_stream();
        let encoder = group_kernels::kernels::load(&context).map_err(gpu_error)?;
        let scan = DeviceScan::new(&stream, &encoder, REGIONS)?;
        let status = DeviceBuffer::from_host(&stream, &[17u32, 0]).map_err(gpu_error)?;
        let cancelled = AtomicBool::new(false);
        let mut base = 0;
        for count in [1, 1023, 1024, 1025, CHUNK_REGIONS, REGIONS] {
            // Full-sized windows start a new plot. All-maximum sizes
            // produce the largest legal end offset, exactly 2 GiB.
            if count == REGIONS {
                base = 0;
            }
            let mut sizes = (0..count)
                .map(|i| if count == REGIONS { SLOT_BYTES } else { 1 + (i * 17) % SLOT_BYTES } as u32)
                .collect::<Vec<_>>();
            sizes.extend([0, 0xdead_beef]);
            let mut ranges = DeviceBuffer::from_host(&stream, &sizes).map_err(gpu_error)?;
            let _drain = Drain(&stream);
            scan.enqueue(&stream, &encoder, &mut ranges, &status, count, base)?;
            wait(&context, &stream, &cancelled)?;
            let end = scan_sizes(&mut sizes[..count], base)?;
            sizes[count] = end;
            assert_eq!(
                status.to_host_vec(&stream).map_err(gpu_error)?,
                [17, end - base]
            );
            let actual = ranges.to_host_vec(&stream).map_err(gpu_error)?;
            assert_eq!(actual, sizes);
            base = end;
        }
        context.check_err().map_err(gpu_error)
    }

    #[test]
    #[ignore = "requires an explicitly selected CUDA device"]
    fn group_transfer_drains_on_write_error_and_preserves_partial_tail() -> Result<(), Error> {
        let device = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(Error::other)?
            .parse::<usize>()
            .map_err(Error::other)?;
        let context = CudaContext::new(device).map_err(gpu_error)?;
        let stream = context.default_stream();
        let cancelled = AtomicBool::new(false);
        let bytes = (0..2 * STAGING + 137)
            .map(|i| (i % 251) as u8)
            .collect::<Vec<_>>();
        let packed = DeviceBuffer::from_host(&stream, &bytes).map_err(gpu_error)?;
        // An undersized destination fails while the next copy is in flight.
        let mut short = [0; 19];
        let failure = stream_payload(
            &mut short.as_mut_slice(),
            &stream,
            &packed,
            bytes.len(),
            &cancelled,
        );
        assert_eq!(failure.unwrap_err().kind(), std::io::ErrorKind::WriteZero);
        assert!(stream.query().map_err(gpu_error)?);
        let mut actual = Vec::new();
        stream_payload(&mut actual, &stream, &packed, bytes.len(), &cancelled)?;
        assert_eq!(actual, bytes);
        context.check_err().map_err(gpu_error)
    }
}
