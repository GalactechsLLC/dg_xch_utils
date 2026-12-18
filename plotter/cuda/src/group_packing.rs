//! Compress grouped k28 regions directly from sorted CUDA fragments. The CPU
//! writes the directory and streams the compacted bytes to the file.
use crate::{gpu_error, group_kernels, packing::wait};
use cuda_core::simt::{LaunchConfig, memory};
use cuda_core::{CudaContext, CudaStream, DeviceBuffer, IntoResult, PinnedHostBuffer};
use dg_xch_plotter::format::{group_encoding_tables, write_encoded_group};
use dg_xch_pos2::compute::{allocate, check_cancelled};
use dg_xch_pos2::params::ProofParams;
use std::io::{Error, Seek, Write};
use std::sync::{Arc, atomic::AtomicBool};
use std::time::Instant;

const STAGING: usize = 8 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Layout {
    Chia,
    Dgx(dg_xch_plotter::packed::Layout),
    Indexed,
}

impl Layout {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn write<W: Write + Seek>(
        self,
        output: &mut W,
        params: &ProofParams,
        meta_group: u8,
        memo: &[u8],
        directory: &[u32],
        cancelled: &AtomicBool,
        payload: impl FnOnce(&mut W) -> Result<(), Error>,
    ) -> Result<(), Error> {
        match self {
            Self::Chia => write_encoded_group(
                output, params, meta_group, memo, directory, cancelled, payload,
            ),
            Self::Dgx(variant) => variant.write_encoded(
                output, params, meta_group, memo, directory, cancelled, payload,
            ),
            Self::Indexed => dg_xch_plotter::packed::write_indexed_encoded(
                output, params, meta_group, memo, directory, cancelled, payload,
            ),
        }
    }
}

// The device codec operates on the same address ranges as the CPU reader.
const _: () = assert!(dg_xch_plotter::packed::REGION_BITS as u32 == 6 + group_kernels::PACK_EXTRA);

const _: () = assert!(dg_xch_plotter::packed::DENSE_BITS as u32 == 6 + group_kernels::DENSE_EXTRA);
const _: () =
    assert!(dg_xch_plotter::packed::INDEXED_LIST_LIMIT == group_kernels::indexed::LIST_LIMIT);
const _: () =
    assert!(1usize << (dg_xch_plotter::packed::INDEXED_BITS - 6) == group_kernels::indexed::LISTS);
use dg_xch_plotter::packed::Layout::{Dense, Packed};

pub(super) struct Encoded {
    /// Exclusive offsets for Chia, Golomb and dense layouts. Indexed pages use (count, prefix) tokens.
    pub directory: Vec<u32>,
    pub packed: DeviceBuffer<u8>,
}

/// Return None if the selected layout needs host encoding.
pub(super) fn encode(
    layout: Layout,
    context: &Arc<CudaContext>,
    stream: &Arc<CudaStream>,
    entries: &DeviceBuffer<[u32; 4]>,
    count: usize,
    memory_bytes: u64,
    cancelled: &AtomicBool,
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
    // Table construction has released its second table and the matching index.
    // Allow room for both worst-case 2 GiB payload buffers, region offsets on
    // device and host, FSE metadata, staging and the Rice directory.
    let (regions, slot) = match layout {
        Layout::Chia | Layout::Indexed => (group_kernels::REGIONS, group_kernels::SLOT_BYTES),
        Layout::Dgx(Packed) => (group_kernels::PACK_REGIONS, group_kernels::PACK_SLOT),
        Layout::Dgx(Dense) => (group_kernels::DENSE_REGIONS, group_kernels::DENSE_SLOT),
    };
    let scratch = if layout == Layout::Indexed { 256 } else { 128 };
    let need = 2 * (regions * slot) as u64 + (scratch << 20);
    if (entries.num_bytes() as u64).saturating_add(need) > memory_bytes {
        if std::env::var_os("DGX_POS2_PROFILE").is_some() {
            eprintln!("pos2_cuda_group layout={layout:?} fallback=budget");
        }
        return Ok(None);
    }
    context.bind_to_thread().map_err(gpu_error)?;
    context.check_err().map_err(gpu_error)?;
    let mut available = 0;
    let mut total = 0;
    unsafe { cuda_core::sys::cuMemGetInfo_v2(&mut available, &mut total) }
        .result()
        .map_err(gpu_error)?;
    if (available as u64) < need {
        if std::env::var_os("DGX_POS2_PROFILE").is_some() {
            eprintln!("pos2_cuda_group layout={layout:?} fallback=free_vram");
        }
        return Ok(None);
    }
    let slots = DeviceBuffer::<u32>::zeroed(stream, regions * (slot / 4)).map_err(gpu_error)?;
    let sizes = DeviceBuffer::<u32>::zeroed(stream, regions).map_err(gpu_error)?;
    let errors = DeviceBuffer::<u32>::zeroed(stream, 1).map_err(gpu_error)?;
    let encoder = group_kernels::kernels::load(context).map_err(gpu_error)?;
    let launch = LaunchConfig::for_num_elems(regions as u32);
    // All encoders assign each lane one slot and one size, with a shared error word.
    let destinations = (
        slots.cu_deviceptr() as *mut u32,
        sizes.cu_deviceptr() as *mut u32,
        errors.cu_deviceptr() as *mut u32,
    );
    let mut pages = None;
    match layout {
        Layout::Indexed => {
            let (shapes, cuts) = dg_xch_plotter::packed::indexed_encoding_tables();
            let shapes = DeviceBuffer::from_host(stream, shapes).map_err(gpu_error)?;
            let cuts = DeviceBuffer::from_host(stream, cuts).map_err(gpu_error)?;
            let count_pages = regions / group_kernels::indexed::LISTS;
            let headers = DeviceBuffer::<u8>::zeroed(
                stream,
                count_pages * group_kernels::indexed::HEADER_SLOT,
            )
            .map_err(gpu_error)?;
            let tokens = DeviceBuffer::<u32>::zeroed(stream, count_pages).map_err(gpu_error)?;
            unsafe {
                encoder.indexed_encode(
                    stream,
                    launch,
                    entries,
                    count as u32,
                    &shapes,
                    &cuts,
                    destinations.0,
                    destinations.1,
                    destinations.2,
                )
            }
            .map_err(gpu_error)?;
            // The same stream orders both kernels. Every page lane reads
            // sixteen complete tokens and replaces them with relative offsets.
            unsafe {
                encoder.indexed_plan(
                    stream,
                    LaunchConfig::for_num_elems(count_pages as u32),
                    slots.cu_deviceptr() as *const u8,
                    destinations.1,
                    headers.cu_deviceptr() as *mut u8,
                    tokens.cu_deviceptr() as *mut u32,
                    &shapes,
                    &cuts,
                    destinations.2,
                )
            }
            .map_err(gpu_error)?;
            wait(context, stream, cancelled)?;
            pages = Some((headers, tokens));
        }
        Layout::Chia | Layout::Dgx(Dense) => {
            let (transforms, states) = if layout == Layout::Chia {
                group_encoding_tables()?
            } else {
                dg_xch_plotter::packed::dense_encoding_tables()?
            };
            let encode = if layout == Layout::Chia {
                group_kernels::kernels::LoadedModule::group_encode
            } else {
                group_kernels::kernels::LoadedModule::dense_encode
            };
            let tables = DeviceBuffer::from_host(stream, &transforms).map_err(gpu_error)?;
            let transitions = DeviceBuffer::from_host(stream, &states).map_err(gpu_error)?;
            unsafe {
                encode(
                    &encoder,
                    stream,
                    launch,
                    entries,
                    count as u32,
                    &tables,
                    &transitions,
                    destinations.0,
                    destinations.1,
                    destinations.2,
                )
            }
            .map_err(gpu_error)?;
            wait(context, stream, cancelled)?;
        }
        Layout::Dgx(Packed) => {
            unsafe {
                encoder.packed_encode(
                    stream,
                    launch,
                    entries,
                    count as u32,
                    destinations.0,
                    destinations.1,
                    destinations.2,
                )
            }
            .map_err(gpu_error)?;
            wait(context, stream, cancelled)?;
        }
    }
    let mut status = [0];
    errors
        .copy_to_host(stream, &mut status)
        .map_err(gpu_error)?;
    if status[0] != 0 {
        if std::env::var_os("DGX_POS2_PROFILE").is_some() {
            eprintln!(
                "pos2_cuda_group layout={layout:?} fallback=region_limit flags={:#x}",
                status[0]
            );
        }
        return Ok(None);
    }
    let encoded = start.elapsed();
    let mut index = None;
    let mut bytes = 0u32;
    let mut offsets;
    if let Some((headers, tokens)) = pages {
        let mut directory = allocate(tokens.len())?;
        directory.resize(tokens.len(), 0u32);
        tokens
            .copy_to_host(stream, &mut directory)
            .map_err(gpu_error)?;
        let (shapes, _) = dg_xch_plotter::packed::indexed_encoding_tables();
        let pages = &shapes[group_kernels::indexed::LIST_LIMIT + 1..];
        offsets = allocate(directory.len() + 1)?;
        for &word in &directory {
            let count = (word >> 16) as usize;
            let shape = pages
                .get(count)
                .copied()
                .ok_or_else(|| Error::other("invalid CUDA page size"))?;
            if count < group_kernels::indexed::LISTS || word & 65535 >= shape >> 16 {
                return Err(Error::other("invalid CUDA page token"));
            }
            offsets.push(bytes);
            bytes = bytes
                .checked_add(shape & 65535)
                .ok_or_else(|| Error::other("indexed CUDA payload overflow"))?;
        }
        index = Some((headers, directory));
    } else {
        offsets = allocate(regions + 1)?;
        offsets.resize(regions, 0u32);
        sizes
            .copy_to_host(stream, &mut offsets)
            .map_err(gpu_error)?;
        for size in &mut offsets {
            if *size == 0 || *size as usize > slot {
                return Err(Error::other("invalid encoded CUDA region size"));
            }
            let length = *size;
            *size = bytes;
            bytes += length;
        }
    }
    offsets.push(bytes);
    check_cancelled(cancelled)?;
    let ranges = DeviceBuffer::from_host(stream, &offsets).map_err(gpu_error)?;
    let packed = DeviceBuffer::<u8>::zeroed(stream, bytes as usize).map_err(gpu_error)?;
    // The exclusive scan above proves all output ranges are disjoint and fit.
    let launch = LaunchConfig::for_num_elems((regions * 32) as u32);
    let directory = if let Some((headers, tokens)) = index {
        let compact_start = Instant::now();
        unsafe {
            encoder.indexed_compact(
                stream,
                launch,
                slots.cu_deviceptr() as *const u8,
                &ranges,
                &sizes,
                &headers,
                packed.cu_deviceptr() as *mut u8,
                bytes,
                destinations.2,
            )
        }
        .map_err(gpu_error)?;
        wait(context, stream, cancelled)?;
        errors
            .copy_to_host(stream, &mut status)
            .map_err(gpu_error)?;
        if status[0] != 0 {
            return Err(Error::other("inconsistent indexed CUDA segment boundaries"));
        }
        if std::env::var_os("DGX_POS2_PROFILE").is_some() {
            eprintln!(
                "pos2_cuda_index compact_kernel={:.4}",
                compact_start.elapsed().as_secs_f64()
            );
        }
        tokens
    } else {
        let compact = match layout {
            Layout::Chia => group_kernels::kernels::LoadedModule::group_compact,
            Layout::Dgx(Packed) => group_kernels::kernels::LoadedModule::packed_compact,
            Layout::Dgx(Dense) => group_kernels::kernels::LoadedModule::dense_compact,
            Layout::Indexed => return Err(Error::other("missing indexed CUDA headers")),
        };
        unsafe {
            compact(
                &encoder,
                stream,
                launch,
                slots.cu_deviceptr() as *const u8,
                &ranges,
                packed.cu_deviceptr() as *mut u8,
                bytes,
            )
        }
        .map_err(gpu_error)?;
        wait(context, stream, cancelled)?;
        offsets
    };
    if std::env::var_os("DGX_POS2_PROFILE").is_some() {
        eprintln!(
            "pos2_cuda_group encode={:.3} compact={:.3} bytes={bytes} layout={layout:?}",
            encoded.as_secs_f64(),
            (start.elapsed() - encoded).as_secs_f64()
        );
    }
    Ok(Some(Encoded { directory, packed }))
}

/// Finish any transfer before its source or pinned destination can be freed,
/// including when the output writer fails or panics during a transfer.
struct Drain<'a>(&'a CudaStream);

impl Drop for Drain<'_> {
    fn drop(&mut self) {
        self.0.context().record_err(self.0.synchronize());
    }
}

pub(super) fn stream_payload(
    out: &mut impl Write,
    stream: &CudaStream,
    packed: &DeviceBuffer<u8>,
    cancelled: &AtomicBool,
) -> Result<(), Error> {
    let context = stream.context();
    let mut ready = PinnedHostBuffer::<u8>::zeroed(context, STAGING).map_err(gpu_error)?;
    let mut next = PinnedHostBuffer::<u8>::zeroed(context, STAGING).map_err(gpu_error)?;
    let _drain = Drain(stream);
    let mut ready_len = 0;
    for pos in (0..packed.len()).step_by(STAGING) {
        check_cancelled(cancelled)?;
        let len = STAGING.min(packed.len() - pos);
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
    layout: Layout,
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
    let Some(Encoded { directory, packed }) = encode(
        layout,
        context,
        stream,
        entries,
        count,
        memory_bytes,
        cancelled,
    )?
    else {
        return Ok(false);
    };
    let started = Instant::now();
    layout.write(
        output,
        params,
        meta_group,
        memo,
        &directory,
        cancelled,
        |out| stream_payload(out, stream, &packed, cancelled),
    )?;
    if std::env::var_os("DGX_POS2_PROFILE").is_some() {
        eprintln!(
            "pos2_cuda_group directory_and_write={:.3}",
            started.elapsed().as_secs_f64()
        );
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let failure = stream_payload(&mut short.as_mut_slice(), &stream, &packed, &cancelled);
        assert_eq!(failure.unwrap_err().kind(), std::io::ErrorKind::WriteZero);
        assert!(stream.query().map_err(gpu_error)?);
        let mut actual = Vec::new();
        stream_payload(&mut actual, &stream, &packed, &cancelled)?;
        assert_eq!(actual, bytes);
        context.check_err().map_err(gpu_error)
    }
}
