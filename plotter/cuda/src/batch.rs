//! One CUDA producer with a fixed pool of pinned buffers. The next transfer
//! can reuse each buffer once its previous write completes. The producer
//! still waits for the previous publication before reclaiming the next index.
use crate::{full_resident, gpu_error, packing};
use cuda_core::{CudaContext, CudaStream, DeviceBuffer, PinnedHostBuffer};
use dg_xch_plotter::format::write_encoded_group;
use dg_xch_plotter::{GroupReservation, PlotRequest, PreparedGroup, SignatureProfile};
use dg_xch_pos2::{compute::check_cancelled, plotting::PlotLimits};
use std::io::{Error, ErrorKind, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, mpsc};
use std::thread::{ScopedJoinHandle, scope};
use std::time::Instant;

const HOST_BYTES: usize = 1 << 30;
const TRANSFER_BYTES: usize = 8 << 20;
const HOST_RESERVE: u64 = HOST_BYTES as u64 + (64 << 20);
const BLOCK_BYTES: usize = 32 << 20;
#[cfg(target_os = "linux")]
mod registered;

enum Block {
    Driver(PinnedHostBuffer<u8>),
    #[cfg(target_os = "linux")]
    Registered(registered::Pages),
}

impl Block {
    fn driver(context: &Arc<CudaContext>, len: usize) -> Result<Self, cuda_core::DriverError> {
        PinnedHostBuffer::zeroed(context, len).map(Self::Driver)
    }

    fn context(&self) -> &Arc<CudaContext> {
        match self {
            Self::Driver(b) => b.context(),
            #[cfg(target_os = "linux")]
            Self::Registered(b) => &b.context,
        }
    }

    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Driver(b) => b.as_slice(),
            #[cfg(target_os = "linux")]
            Self::Registered(b) => b.as_slice(),
        }
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        match self {
            Self::Driver(b) => b.as_mut_slice(),
            #[cfg(target_os = "linux")]
            Self::Registered(b) => b.as_mut_slice(),
        }
    }
}

type Slot = mpsc::Receiver<Block>;
type Publisher<'a> = ScopedJoinHandle<'a, Result<(), Error>>;

fn finish(publisher: Publisher<'_>) -> Result<(), Error> {
    publisher
        .join()
        .map_err(|_| Error::other("plot publisher panicked"))?
}

fn allocate_slot(context: &Arc<CudaContext>) -> Result<Option<Slot>, Error> {
    context.bind_to_thread().map_err(gpu_error)?;
    let (free, slot) = mpsc::channel();
    const { assert!(HOST_BYTES.is_multiple_of(BLOCK_BYTES)) }
    #[cfg(target_os = "linux")]
    let mut register = true;
    for _ in 0..HOST_BYTES / BLOCK_BYTES {
        #[cfg(target_os = "linux")]
        if register {
            if let Some(pages) = registered::Pages::new(context, BLOCK_BYTES) {
                free.send(Block::Registered(pages))
                    .expect("new slot is connected");
                continue;
            }
            // Unsupported host registration should only cost one attempt.
            register = false;
        }
        match Block::driver(context, BLOCK_BYTES) {
            Ok(block) => free.send(block).expect("new slot is connected"),
            Err(e) if e.0 == cuda_core::sys::cudaError_enum_CUDA_ERROR_OUT_OF_MEMORY => {
                return Ok(None);
            }
            Err(e) => return Err(gpu_error(e)),
        }
    }
    Ok(Some(slot))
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

// Move ownership between DMA and the file writer. Even when the previous
// writer is behind, no buffer can be overwritten until write_all returns.
fn download(
    stream: &CudaStream,
    packed: &DeviceBuffer<u8>,
    slot: Slot,
    bytes: usize,
    ready: mpsc::Sender<(Block, usize)>,
) -> Result<(), Error> {
    if bytes > packed.len()
        || bytes > HOST_BYTES
        || !Arc::ptr_eq(stream.context(), packed.context())
    {
        return Err(Error::other("invalid CUDA batch transfer"));
    }
    stream.context().bind_to_thread().map_err(gpu_error)?;
    let mut copied = 0;
    for mut block in slot {
        if !Arc::ptr_eq(stream.context(), block.context()) {
            return Err(Error::other(
                "CUDA host buffer belongs to a different context",
            ));
        }
        let len = block.as_slice().len().min(bytes - copied);
        for part in block.as_mut_slice()[..len].chunks_mut(TRANSFER_BYTES) {
            // SAFETY: this worker owns the pinned block and waits for the
            // stream before transferring ownership to the writer.
            unsafe {
                cuda_core::simt::memory::memcpy_dtoh_async(
                    part.as_mut_ptr(),
                    packed.cu_deviceptr() + copied as u64,
                    part.len(),
                    stream.cu_stream(),
                )
            }
            .map_err(gpu_error)?;
            stream.synchronize().map_err(gpu_error)?;
            copied += part.len();
        }
        // Forward unused capacity too, since the next plot may be larger.
        if ready.send((block, len)).is_err() {
            // The writer has the original I/O error.
            return Ok(());
        }
    }
    if copied != bytes {
        return Err(Error::other(
            "CUDA publisher did not return enough host storage",
        ));
    }
    Ok(())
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
        if args.parallel.batch_worker {
            // Same completion protocol as the CPU worker. No path parsing
            // is needed, even when the destination contains whitespace.
            println!("{}", path.file_stem().unwrap_or_default().to_string_lossy());
            return;
        }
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
    let context = CudaContext::new(args.device()).map_err(gpu_error)?;
    let transfer = if group_pack && count > 1 {
        download_stream(&context)?
    } else {
        None
    };
    // Size once, before the first workspace is allocated and reused.
    let limits = args.device_limits(&context, limits, group_pack)?;
    let profile = std::env::var_os("DGX_POS2_PROFILE").is_some();
    if profile {
        eprintln!("pos2_cuda_batch overlap_download={}", transfer.is_some());
    }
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
    let reserve_output = cfg!(target_os = "linux")
        && transfer.is_some()
        && !args.parallel.worker_cpus.is_empty()
        && dg_xch_plotter::cpu::ram_output_reserve(directory, 1) > 0;
    scope(|threads| {
        let early_slot = group_pack
            && count > 1
            && std::env::var_os("DGX_CUDA_EARLY_SLOT").is_none_or(|v| v != "0");
        let mut recycled = None;
        let mut pending: Option<Publisher<'_>> = None;
        let mut batch = full_resident::Batch::new(context.clone(), limits, args.match_threads());
        let mut queued = None;
        for ordinal in 1..=count {
            check_cancelled(cancelled)?;
            // The parent reserves the first job at launch.
            if args.parallel.batch_worker && ordinal > 1 && !crate::utilization::another()? {
                break;
            }
            let job = match queued.take() {
                Some(job) => job,
                None => PreparedGroup::new(request, SignatureProfile::Bls12381Aug)?,
            };
            // The packed workspace may start one more T0 while encoding.
            // Keep the corresponding memo with the job that publishes it.
            let prepare_next = || {
                let Some(stream) = transfer.as_ref().filter(|_| ordinal < count) else {
                    return Ok(None);
                };
                let next =
                    queued.insert(PreparedGroup::new(request, SignatureProfile::Bls12381Aug)?);
                Ok(Some((stream.clone(), next.params().clone())))
            };
            let path = directory.join(plot_name(job.params().plot_id().const_bytes()));
            let mut first_slot = None;
            let mut reservation = None;
            let plot = batch.try_build_with_publisher(
                job.params(),
                group_pack,
                cancelled,
                transfer.as_deref(),
                prepare_next,
                |full| {
                    // Only workers with dedicated CPU cores and full tables
                    // can hide tmpfs allocation without competing for matching
                    // threads. Leave the last few MiB to the exact-size writer.
                    if full && reserve_output {
                        let destination = path.clone();
                        reservation = std::thread::Builder::new()
                            .spawn_scoped(threads, move || {
                                GroupReservation::try_tmpfs(&destination, 950 << 20)
                            })
                            .ok();
                    }
                    if ordinal == 1 && early_slot {
                        first_slot = std::thread::Builder::new()
                            .spawn_scoped(threads, || {
                                let result = allocate_slot(&context);
                                edge("early_slot");
                                result
                            })
                            .ok();
                    }
                },
            );
            if ordinal == 1 {
                edge("first_built");
            }
            let reservation = reservation
                .map(|handle| {
                    handle
                        .join()
                        .map_err(|_| Error::other("output reservation panicked"))
                })
                .transpose()?
                .flatten();
            let attempted_early = first_slot.is_some();
            let slot = if let Some(handle) = first_slot {
                handle
                    .join()
                    .map_err(|_| Error::other("CUDA slot allocation panicked"))??
            } else {
                recycled.take()
            };
            if benchmark && attempted_early {
                println!("benchmark_early_slot allocated={}", slot.is_some());
            }
            // Only the resident path can overlap two publications. Preserve
            // ordered errors and release the pool before a streaming fallback.
            let overlap = matches!(
                &plot,
                Ok(Some(full_resident::BatchPlot::Packed(encoded))) if encoded.bytes <= HOST_BYTES
            ) && transfer.is_some()
                && batch.can_overlap_publication();
            if !overlap && let Some(writer) = pending.take() {
                finish(writer)?;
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
                    drop(reservation);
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
            let Some(slot) = slot else {
                drop(reservation);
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
            let (ready, parts) = mpsc::channel();
            let (recycle, next) = mpsc::channel();
            recycled = Some(next);
            let mut previous = pending.take();
            // A non-resident payload must drain before allocating new tables.
            let deferred = if let Some(stream) = transfer.as_deref()
                && let Some(sender) = batch.recycle_index()
            {
                Some((stream, sender, encoded.packed, slot, ready))
            } else {
                download(
                    &context.default_stream(),
                    &encoded.packed,
                    slot,
                    bytes,
                    ready,
                )?;
                None
            };
            pending = Some(threads.spawn(move || {
                let info =
                    job.publish_reserved(&path, reservation, cancelled, |params, file, memo| {
                        scope(|workers| {
                            let copy = deferred.map(|(stream, sender, packed, slot, ready)| {
                                let previous = previous.take();
                                workers.spawn(move || {
                                    let result = download(stream, &packed, slot, bytes, ready);
                                    // Keep publications in order. Returning the index
                                    // gates further plots, bounding the pipeline to
                                    // two writers even if the filesystem stalls.
                                    if let Some(writer) = previous {
                                        finish(writer)?;
                                    }
                                    result?;
                                    let index = packed.cast_chunks::<u32>().map_err(|_| {
                                        Error::other("invalid CUDA index allocation")
                                    })?;
                                    let _ = sender.send(index);
                                    Ok::<_, Error>(())
                                })
                            });
                            let result = write_encoded_group(
                                file,
                                &params,
                                meta_group,
                                memo,
                                &encoded_directory,
                                cancelled,
                                |out| {
                                    for (block, len) in parts {
                                        check_cancelled(cancelled)?;
                                        out.write_all(&block.as_slice()[..len])?;
                                        let _ = recycle.send(block);
                                    }
                                    Ok(())
                                },
                            );
                            if let Some(copy) = copy {
                                copy.join()
                                    .map_err(|_| Error::other("CUDA download panicked"))??;
                            }
                            result
                        })
                    });
                // Creation may fail before the callback joins the previous writer.
                if let Some(writer) = previous {
                    finish(writer)?;
                }
                let info = info?;
                report(ordinal, info.file_bytes, &path, "cuda");
                Ok(())
            }));
        }
        edge("producer_done");
        // Unpin the final blocks while the publisher writes its tail. The
        // scoped thread can only receive blocks after their write completes.
        if let Some(blocks) = recycled.take() {
            // If the OS refuses another thread, the dropped receiver
            // simply leaves the last writer to free its own buffers.
            let _ = std::thread::Builder::new().spawn_scoped(threads, move || {
                for block in blocks {
                    drop(block);
                }
            });
        }
        // The last transfer owns its payload. Its return channel may close
        // without a receiver because no more plots will reclaim the index.
        if std::env::var_os("DGX_CUDA_EARLY_RELEASE").is_none_or(|v| v != "0") {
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
        Ok::<_, Error>(())
    })?;
    edge("shutdown");
    context.check_err().map_err(gpu_error)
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
    fn publisher_recycles_a_block_while_the_previous_tail_is_still_busy() -> Result<(), Error> {
        let device = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(Error::other)?
            .parse::<usize>()
            .map_err(Error::other)?;
        let context = CudaContext::new(device).map_err(gpu_error)?;
        let transfer = context.new_stream().map_err(gpu_error)?;
        let expected = [1, 2, 3, 4, 5, 6, 7u8];
        let packed = DeviceBuffer::from_host(&transfer, &expected).map_err(gpu_error)?;
        let (free, slot) = mpsc::channel();
        let (ready, parts) = mpsc::channel();
        let block = || Block::driver(&context, 4).map_err(gpu_error);
        let tail = block()?;
        free.send(block()?).unwrap();
        scope(|workers| {
            let copy = workers.spawn(|| download(&transfer, &packed, slot, expected.len(), ready));
            // The second block remains owned by the previous writer until
            // the first block of the new payload has reached this writer.
            let (first, n) = parts
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            assert_eq!(&first.as_slice()[..n], &expected[..4]);
            free.send(tail).unwrap();
            drop(free);
            let (last, n) = parts.recv().unwrap();
            assert_eq!(&last.as_slice()[..n], &expected[4..]);
            copy.join().unwrap()
        })?;

        // An incomplete slot must fail the transfer even if the last
        // successfully copied block was exactly full.
        let (free, slot) = mpsc::channel();
        free.send(block()?).unwrap();
        drop(free);
        let (ready, _parts) = mpsc::channel();
        assert!(download(&transfer, &packed, slot, expected.len(), ready).is_err());
        context.check_err().map_err(gpu_error)
    }

    #[test]
    #[cfg(target_os = "linux")]
    #[ignore = "requires an explicitly selected CUDA device with host registration"]
    fn registered_block_handles_partial_download_and_cross_thread_release() -> Result<(), Error> {
        let device = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(Error::other)?
            .parse::<usize>()
            .map_err(Error::other)?;
        let context = CudaContext::new(device).map_err(gpu_error)?;
        context.bind_to_thread().map_err(gpu_error)?;
        let stream = context.new_stream().map_err(gpu_error)?;
        assert!(registered::Pages::new(&context, 1).is_none());
        let pages = registered::Pages::new(&context, BLOCK_BYTES)
            .ok_or_else(|| Error::other("host registration unavailable"))?;
        let expected = vec![0xb7u8; TRANSFER_BYTES + 17];
        let packed = DeviceBuffer::from_host(&stream, &expected).map_err(gpu_error)?;
        let (free, slot) = mpsc::channel();
        free.send(Block::Registered(pages)).unwrap();
        drop(free);
        let (ready, parts) = mpsc::channel();
        download(&stream, &packed, slot, expected.len(), ready)?;
        let (block, len) = parts.recv().unwrap();
        assert_eq!(block.as_slice().len(), BLOCK_BYTES);
        assert_eq!(&block.as_slice()[..len], &expected);
        assert_eq!(block.as_slice()[len], 0);
        std::thread::spawn(move || drop(block)).join().unwrap();
        context.check_err().map_err(gpu_error)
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
        let capacity = 3 * TRANSFER_BYTES;
        let (free, mut slot) = mpsc::channel();
        for _ in 0..3 {
            free.send(Block::driver(&context, TRANSFER_BYTES).map_err(gpu_error)?)
                .unwrap();
        }
        drop(free);
        let mut expected = vec![0u8; capacity];
        for (len, byte) in [
            (capacity, 0x37),
            (TRANSFER_BYTES + 4099, 0xa1),
            (capacity, 0xbb),
        ] {
            expected[..len].fill(byte);
            expected[TRANSFER_BYTES..len].fill(byte + 1);
            let packed = DeviceBuffer::from_host(&context.default_stream(), &expected[..len])
                .map_err(gpu_error)?;
            let (ready, parts) = mpsc::channel();
            download(&transfer, &packed, slot, len, ready)?;
            let (recycle, next) = mpsc::channel();
            let mut total = 0;
            for (block, size) in parts {
                assert_eq!(&block.as_slice()[..size], &expected[total..total + size]);
                total += size;
                recycle.send(block).unwrap();
            }
            assert_eq!(total, len);
            assert!(transfer.query().map_err(gpu_error)?);
            drop(recycle);
            slot = next;
        }
        context.check_err().map_err(gpu_error)
    }
}
