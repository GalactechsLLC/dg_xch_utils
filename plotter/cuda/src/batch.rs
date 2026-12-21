//! One CUDA producer and one publisher. A single reusable host slot bounds
//! the queue and applies backpressure when durable storage is slower than CUDA.
use crate::{full_resident, gpu_error, packing};
use cuda_core::{CudaContext, CudaStream, DeviceBuffer, PinnedHostBuffer};
use dg_xch_plotter::format::write_encoded_group;
use dg_xch_plotter::{PlotRequest, PreparedGroup, SignatureProfile};
use dg_xch_pos2::{compute::check_cancelled, plotting::PlotLimits};
use std::io::{Error, ErrorKind, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::thread::{ScopedJoinHandle, scope};
use std::time::Instant;

const HOST_BYTES: usize = 1 << 30;
const HOST_RESERVE: u64 = HOST_BYTES as u64 + (64 << 20);
type Slot = PinnedHostBuffer<u8>;
type Publisher<'a> = ScopedJoinHandle<'a, Result<Slot, Error>>;

fn finish(publisher: Publisher<'_>) -> Result<Slot, Error> {
    publisher
        .join()
        .map_err(|_| Error::other("plot publisher panicked"))?
}

fn allocate_slot(context: &Arc<CudaContext>) -> Result<Option<Slot>, Error> {
    context.bind_to_thread().map_err(gpu_error)?;
    match Slot::zeroed(context, HOST_BYTES) {
        Ok(slot) => Ok(Some(slot)),
        Err(e) if e.0 == cuda_core::sys::cudaError_enum_CUDA_ERROR_OUT_OF_MEMORY => Ok(None),
        Err(e) => Err(gpu_error(e)),
    }
}

// None means the GPU encoder fell back to fragments. Consume and drop
// unused slots before either streaming writer allocates pinned buffers.
fn publication_slot<T>(
    payload_bytes: Option<usize>,
    slot: Option<T>,
    attempted_early: bool,
    allocate: impl FnOnce() -> Result<Option<T>, Error>,
) -> Result<Option<T>, Error> {
    if payload_bytes.is_none_or(|bytes| bytes > HOST_BYTES) {
        return Ok(None);
    }
    if slot.is_some() || attempted_early {
        return Ok(slot);
    }
    allocate()
}

fn download_stream(context: &Arc<CudaContext>) -> Result<Option<Arc<CudaStream>>, Error> {
    match context.new_stream() {
        Ok(stream) => Ok(Some(stream)),
        Err(e) if e.0 == cuda_core::sys::cudaError_enum_CUDA_ERROR_OUT_OF_MEMORY => Ok(None),
        Err(e) => Err(gpu_error(e)),
    }
}

fn download(
    stream: &CudaStream,
    packed: &DeviceBuffer<u8>,
    slot: &mut Slot,
    bytes: usize,
) -> Result<(), Error> {
    if bytes > packed.len()
        || bytes > slot.len()
        || !Arc::ptr_eq(stream.context(), packed.context())
        || !Arc::ptr_eq(stream.context(), slot.context())
    {
        return Err(Error::other("invalid CUDA batch transfer"));
    }
    stream.context().bind_to_thread().map_err(gpu_error)?;
    // Only the encoded prefix is live. Keep the entire allocation intact
    // so it can become the next match index as soon as the copy completes.
    unsafe {
        cuda_core::simt::memory::memcpy_dtoh_async(
            slot.as_mut_ptr(),
            packed.cu_deviceptr(),
            bytes,
            stream.cu_stream(),
        )
    }
    .map_err(gpu_error)?;
    stream.synchronize().map_err(gpu_error)
}

fn plot_name(plot_id: [u8; 32]) -> String {
    format!("{}.gplot", hex::encode(plot_id))
}

pub(super) fn create(
    args: &crate::Arguments,
    request: &PlotRequest,
    directory: &Path,
    mut limits: PlotLimits,
    cancelled: &AtomicBool,
) -> Result<(), Error> {
    check_cancelled(cancelled)?;
    let count = args.count;
    let started = Instant::now();
    let benchmark = std::env::var_os("DGX_POS2_BENCHMARK_BATCH").is_some();
    let report = move |ordinal: u32, bytes: u64, path: &Path, backend: &str| {
        println!(
            "plot={ordinal} elapsed={:.6} bytes={bytes} path={}",
            started.elapsed().as_secs_f64(),
            path.display()
        );
        if benchmark {
            println!("benchmark_encoding plot={ordinal} backend={backend}");
        }
    };
    let group_pack = packing::group_pack_enabled();
    if group_pack {
        // One pinned payload, offsets and directory can coexist with the next plot's tables.
        limits.memory_bytes = limits
            .memory_bytes
            .checked_sub(HOST_RESERVE)
            .ok_or_else(|| {
                Error::new(ErrorKind::InvalidInput, "insufficient batch memory budget")
            })?;
    }
    let context = CudaContext::new(args.device).map_err(gpu_error)?;
    let transfer = if group_pack && count > 1 {
        download_stream(&context)?
    } else {
        None
    };
    // Size once, before the first workspace is allocated and reused.
    let limits = args.device_limits(&context, limits, group_pack)?;
    if std::env::var_os("DGX_POS2_PROFILE").is_some() {
        eprintln!("pos2_cuda_batch overlap_download={}", transfer.is_some());
    }
    let profile = std::env::var_os("DGX_POS2_PROFILE").is_some();
    let edge = move |label: &str| {
        if profile {
            eprintln!(
                "pos2_cuda_batch_edge {label} seconds={:.6}",
                started.elapsed().as_secs_f64()
            );
        }
    };
    edge("initialized");
    let meta_group = request.meta_group;
    scope(|threads| {
        let early_slot =
            group_pack && count > 1 && std::env::var("DGX_CUDA_EARLY_SLOT").as_deref() == Ok("1");
        let mut pending: Option<Publisher<'_>> = None;
        let mut batch = full_resident::Batch::new(context.clone(), limits);
        for ordinal in 1..=count {
            check_cancelled(cancelled)?;
            let job = PreparedGroup::new(request, SignatureProfile::Bls12381Aug)?;
            let path = directory.join(plot_name(job.params().plot_id().const_bytes()));
            // A failed download also disconnects the waiting producer. Join
            // first so the caller sees the original CUDA or publication error.
            let mut first_slot = None;
            let plot = batch.try_build_with_publisher(job.params(), group_pack, cancelled, || {
                if ordinal == 1 && early_slot {
                    first_slot = Some(threads.spawn(|| {
                        let result = allocate_slot(&context);
                        edge("early_slot");
                        result
                    }));
                }
            });
            if ordinal == 1 {
                edge("first_built");
            }
            let attempted_early = first_slot.is_some();
            let slot = if let Some(handle) = first_slot {
                handle
                    .join()
                    .map_err(|_| Error::other("CUDA slot allocation panicked"))??
            } else {
                pending.take().map(finish).transpose()?
            };
            if benchmark && attempted_early {
                println!("benchmark_early_slot allocated={}", slot.is_some());
            }
            let plot = plot?.ok_or_else(|| {
                Error::other("insufficient free VRAM or managed memory for CUDA batch tables")
            })?;
            check_cancelled(cancelled)?;
            let bytes = match &plot {
                full_resident::BatchPlot::Packed(encoded) => Some(encoded.bytes),
                full_resident::BatchPlot::Fragments(_) => None,
            };
            let slot = publication_slot(bytes, slot, attempted_early, || allocate_slot(&context))?;
            let encoded = match plot {
                full_resident::BatchPlot::Packed(encoded) => encoded,
                full_resident::BatchPlot::Fragments(plot) => {
                    let info = job.publish(&path, cancelled, |_, file, memo| {
                        plot.write_streaming(
                            file,
                            0,
                            meta_group,
                            memo,
                            limits.memory_bytes,
                            cancelled,
                        )
                    })?;
                    report(ordinal, info.file_bytes, &path, "fallback");
                    continue;
                }
            };
            let bytes = encoded.bytes;
            if ordinal == 1 {
                edge("first_slot_ready");
            }
            let Some(mut slot) = slot else {
                // Keep already encoded bytes if a full pinned buffer is unavailable.
                // Publish synchronously with the smaller single-file transfer buffers.
                context.check_err().map_err(gpu_error)?;
                if std::env::var_os("DGX_POS2_PROFILE").is_some() {
                    eprintln!("pos2_cuda_group fallback=stream_transfer bytes={bytes}");
                }
                let info = job.publish(&path, cancelled, |params, file, memo| {
                    encoded.write(
                        file,
                        &context.default_stream(),
                        &params,
                        meta_group,
                        memo,
                        cancelled,
                    )
                })?;
                report(ordinal, info.file_bytes, &path, "cuda");
                continue;
            };
            context.check_err().map_err(gpu_error)?;
            check_cancelled(cancelled)?;
            let encoded_directory = encoded.directory;
            // Only the retained workspace owns an index suitable for reuse.
            // A separately allocated payload still downloads synchronously.
            let deferred = if let Some(stream) = transfer.as_deref()
                && let Some(sender) = batch.recycle_index()
            {
                Some((stream, sender, encoded.packed))
            } else {
                download(&context.default_stream(), &encoded.packed, &mut slot, bytes)?;
                None
            };
            pending = Some(threads.spawn(move || {
                if let Some((stream, sender, packed)) = deferred {
                    download(stream, &packed, &mut slot, bytes)?;
                    let index = packed
                        .cast_chunks::<u32>()
                        .map_err(|_| Error::other("invalid CUDA index allocation"))?;
                    // A disconnected receiver means the producer already stopped.
                    let _ = sender.send(index);
                }
                check_cancelled(cancelled)?;
                let info = job.publish(&path, cancelled, |params, file, memo| {
                    write_encoded_group(
                        file,
                        &params,
                        meta_group,
                        memo,
                        &encoded_directory,
                        cancelled,
                        |out| {
                            for part in slot.as_slice()[..bytes].chunks(8 << 20) {
                                check_cancelled(cancelled)?;
                                out.write_all(part)?;
                            }
                            Ok(())
                        },
                    )
                })?;
                report(ordinal, info.file_bytes, &path, "cuda");
                Ok(slot)
            }));
        }
        edge("producer_done");
        // The last transfer owns its payload. Its return channel may close
        // without a receiver because no more plots will reclaim the index.
        if std::env::var("DGX_CUDA_EARLY_RELEASE").as_deref() == Ok("1") {
            drop(batch);
            edge("workspace_freed");
            if benchmark {
                println!("benchmark_early_release publisher={}", pending.is_some());
            }
            if let Some(writer) = pending {
                finish(writer)?;
            }
        } else {
            if let Some(writer) = pending {
                finish(writer)?;
            }
            drop(batch);
        }
        edge("shutdown");
        context.check_err().map_err(gpu_error)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_names_keep_the_member_id() {
        let id = [0xab; 32];
        assert_eq!(plot_name(id), format!("{}.gplot", hex::encode(id)));
    }

    #[test]
    fn streaming_releases_early_and_recycled_slots_before_readback() {
        for payload in [None, Some(HOST_BYTES + 1)] {
            for attempted_early in [false, true] {
                let slot = Arc::new(());
                let released = Arc::downgrade(&slot);
                let selected = publication_slot(payload, Some(slot), attempted_early, || {
                    panic!("streaming must not allocate a publisher slot")
                })
                .unwrap();
                assert!(selected.is_none());
                assert!(released.upgrade().is_none());
            }
        }
    }

    #[test]
    fn publisher_reuses_slots_and_does_not_retry_early_oom() {
        for (slot, attempted_early) in [(None, true), (Some(1), true), (Some(1), false)] {
            assert_eq!(
                publication_slot(Some(HOST_BYTES), slot, attempted_early, || {
                    panic!("unexpected second allocation")
                })
                .unwrap(),
                slot
            );
        }
        assert_eq!(
            publication_slot(Some(HOST_BYTES), None, false, || Ok(Some(2))).unwrap(),
            Some(2)
        );
    }

    #[test]
    #[ignore = "requires an explicitly selected CUDA device"]
    fn publisher_download_preserves_tail_and_reuses_slot() -> Result<(), Error> {
        let device = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(Error::other)?
            .parse::<usize>()
            .map_err(Error::other)?;
        let context = CudaContext::new(device).map_err(gpu_error)?;
        let transfer = context.new_stream().map_err(gpu_error)?;
        let mut slot = Slot::zeroed(&context, 8192).map_err(gpu_error)?;
        let mut expected = vec![0u8; slot.len()];
        for (len, byte) in [(8192, 0x37), (4099, 0xa1)] {
            expected[..len].fill(byte);
            let packed = DeviceBuffer::from_host(&context.default_stream(), &vec![byte; 8192])
                .map_err(gpu_error)?;
            let stream = &transfer;
            slot = scope(|threads| {
                finish(threads.spawn(move || {
                    download(stream, &packed, &mut slot, len)?;
                    Ok(slot)
                }))
            })?;
            assert!(transfer.query().map_err(gpu_error)?);
            assert_eq!(slot.as_slice(), expected);
        }
        context.check_err().map_err(gpu_error)
    }
}
