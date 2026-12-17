//! One CUDA producer and one publisher. A single reusable host slot bounds
//! the queue and applies backpressure when durable storage is slower than CUDA.
use crate::{full_resident, gpu_error, group_packing, packing};
use cuda_core::{CudaContext, IntoResult, PinnedHostBuffer};
use dg_xch_plotter::{PlotRequest, PreparedGroup, SignatureProfile, format::write_encoded_group};
use dg_xch_pos2::{compute::check_cancelled, plotting::PlotLimits};
use std::io::{Error, ErrorKind, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::thread::{ScopedJoinHandle, scope};
use std::time::Instant;

const HOST_BYTES: usize = 1 << 30;
type Slot = PinnedHostBuffer<u8>;
type Publisher<'a> = ScopedJoinHandle<'a, Result<Slot, Error>>;

fn finish(publisher: Publisher<'_>) -> Result<Slot, Error> {
    publisher
        .join()
        .map_err(|_| Error::other("plot publisher panicked"))?
}

pub(super) fn create(
    request: &PlotRequest,
    directory: &Path,
    count: u32,
    device: usize,
    mut limits: PlotLimits,
    cancelled: &AtomicBool,
) -> Result<(), Error> {
    let started = Instant::now();
    let group_pack = packing::group_pack_enabled();
    if group_pack {
        // One pinned payload, offsets and Rice index can coexist with the next plot's tables.
        limits.memory_bytes = limits
            .memory_bytes
            .checked_sub(HOST_BYTES as u64 + (64 << 20))
            .ok_or_else(|| {
                Error::new(ErrorKind::InvalidInput, "insufficient batch memory budget")
            })?;
    }
    let context = CudaContext::new(device).map_err(gpu_error)?;
    let meta_group = request.meta_group;
    scope(|threads| {
        let mut pending: Option<Publisher<'_>> = None;
        for ordinal in 1..=count {
            check_cancelled(cancelled)?;
            let job = PreparedGroup::new(request, SignatureProfile::Bls12381Aug)?;
            let name = format!(
                "{}.gplot",
                hex::encode(job.params().plot_id().const_bytes())
            );
            let path = directory.join(name);
            let plot =
                full_resident::build_device(context.clone(), job.params(), limits, cancelled)?
                    .ok_or_else(|| {
                        Error::other("CUDA batch needs resident tables, try --memory-mib 12288")
                    })?;
            let encoded = if group_pack {
                group_packing::encode(
                    &context,
                    &plot.stream,
                    &plot.entries,
                    plot.count,
                    limits.memory_bytes,
                    cancelled,
                )?
            } else {
                None
            };
            let slot = pending.take().map(finish).transpose()?;
            let Some(encoded) = encoded.filter(|payload| payload.packed.len() <= HOST_BYTES) else {
                // Opt-out and oversized payloads both use the original resident
                // fragments directly, without allocating a slot or encoding again.
                drop(slot);
                let info = job.publish(&path, cancelled, |params, file, memo| {
                    packing::write_streaming(
                        file,
                        plot.context,
                        plot.stream,
                        &plot.entries,
                        plot.count,
                        &params,
                        0,
                        meta_group,
                        memo,
                        limits.memory_bytes,
                        cancelled,
                    )
                })?;
                println!(
                    "plot={ordinal} elapsed={:.6} bytes={} path={}",
                    started.elapsed().as_secs_f64(),
                    info.file_bytes,
                    path.display()
                );
                continue;
            };
            drop(plot);
            context.check_err().map_err(gpu_error)?;
            let mut slot = match slot {
                Some(slot) => slot,
                None => Slot::zeroed(&context, HOST_BYTES).map_err(gpu_error)?,
            };
            let bytes = encoded.packed.len();
            // The producer owns the slot exclusively until the synchronous
            // transfer completes. The publisher returns it after both fsyncs.
            unsafe {
                cuda_core::sys::cuMemcpyDtoH_v2(
                    slot.as_mut_ptr().cast(),
                    encoded.packed.cu_deviceptr(),
                    bytes,
                )
            }
            .result()
            .map_err(gpu_error)?;
            let offsets = encoded.offsets;
            pending = Some(threads.spawn(move || {
                let info = job.publish(&path, cancelled, |params, file, memo| {
                    write_encoded_group(
                        file,
                        &params,
                        meta_group,
                        memo,
                        &offsets,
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
                println!(
                    "plot={ordinal} elapsed={:.6} bytes={} path={}",
                    started.elapsed().as_secs_f64(),
                    info.file_bytes,
                    path.display()
                );
                Ok(slot)
            }));
        }
        if let Some(writer) = pending {
            finish(writer)?;
        }
        context.check_err().map_err(gpu_error)
    })
}
