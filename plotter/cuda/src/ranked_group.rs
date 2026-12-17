//! Rank and encode complete k28 regions on-device when resources allow. Each member is published in order without a group-sized buffer.
use crate::{Arguments, CudaHasher, full_resident, gpu_error, packing, ranked_transform};
use cuda_core::CudaContext;
use dg_xch_plotter::{
    PlotRequest, PreparedGroup, SignatureProfile,
    packed::{RankedMember, write_ranked_group},
};
use dg_xch_pos2::{
    ProofParams, compact::CompactPlot, compute::check_cancelled, plotting::PlotLimits,
};
use std::io::{Error, Result};
use std::path::Path;
use std::sync::{Arc, atomic::AtomicBool};
use std::time::Instant;

#[derive(Clone)]
struct Encoder<'a> {
    context: Arc<CudaContext>,
    limits: PlotLimits,
    cancelled: &'a AtomicBool,
    accelerated: bool,
    backend: &'static str,
}

impl Encoder<'_> {
    fn build(&mut self, params: ProofParams) -> Result<RankedMember> {
        check_cancelled(self.cancelled)?;
        let start = Instant::now();
        if self.accelerated
            && params.k() == 28
            && params.strength() == 2
            && let Some(plot) = full_resident::build_device(
                self.context.clone(),
                &params,
                self.limits,
                self.cancelled,
            )?
        {
            let build = start.elapsed();
            let count = plot.count;
            let result = if let Some(encoded) = ranked_transform::encode_regions(
                &self.context,
                &plot.stream,
                &plot.entries,
                count,
                &params,
                self.limits.memory_bytes,
                self.cancelled,
            )? {
                self.backend = "cuda";
                RankedMember::Regions {
                    params,
                    bitmap: encoded.bitmap,
                    tokens: encoded.tokens,
                    payload: encoded.payload,
                }
            } else {
                self.backend = "cuda_rank";
                let (bitmap, words) = ranked_transform::encode(
                    &self.context,
                    &plot.stream,
                    &plot.entries,
                    plot.count,
                    &params,
                    self.limits.memory_bytes,
                    self.cancelled,
                )?;
                RankedMember::Encoded {
                    params,
                    bitmap,
                    words,
                }
            };
            drop(plot);
            self.context.check_err().map_err(gpu_error)?;
            if cfg!(test) || std::env::var_os("DGX_POS2_PROFILE").is_some() {
                eprintln!(
                    "pos2_ranked backend={} records={} build_s={:.6} rank_and_transfer_s={:.6}",
                    self.backend,
                    count,
                    build.as_secs_f64(),
                    (start.elapsed() - build).as_secs_f64()
                );
            }
            return Ok(result);
        }
        self.accelerated = false;
        self.backend = "fallback";
        let mut engine = CudaHasher::with_context(&params, self.context.clone())?;
        let plot =
            CompactPlot::build_with_engine(params, self.limits, self.cancelled, &mut engine)?;
        Ok(RankedMember::Compact(plot))
    }
}

// Keep at most one completed member and one active job. The group writer
// consumes members in order, with no channel or long-lived worker on errors.
type Work = (RankedMember, &'static str);
type Pending<'a, T> = (T, std::thread::ScopedJoinHandle<'a, Result<Work>>);
impl Encoder<'_> {
    fn run(mut self, params: ProofParams) -> Result<Work> {
        let member = self.build(params)?;
        Ok((member, self.backend))
    }

    fn next(&self, current: &RankedMember) -> Result<Option<Self>> {
        let RankedMember::Regions {
            bitmap,
            tokens,
            payload,
            ..
        } = current
        else {
            return Ok(None);
        };
        // Account for the retained host payload, directory streams, fixed row
        // table and I/O buffers before starting another full set of GPU tables.
        let live = bitmap.capacity() as u64
            + tokens.capacity() as u64 * 4
            + payload.capacity() as u64
            + (64 << 20);
        let available = self.limits.memory_bytes.saturating_sub(live);
        if available < full_resident::managed_bytes(self.limits.max_entries)? {
            return Ok(None);
        }
        let mut next = self.clone();
        next.limits.memory_bytes = available;
        Ok(Some(next))
    }

    fn pipeline<T, R>(
        &self,
        count: u32,
        mut prepare: impl FnMut(u32) -> Result<(T, ProofParams)>,
        consume: impl FnOnce(&mut dyn FnMut() -> Result<(T, Work)>) -> Result<R>,
    ) -> Result<R> {
        std::thread::scope(|threads| {
            let mut pending: Option<Pending<'_, T>> = None;
            let mut index = 0;
            let mut take = || {
                check_cancelled(self.cancelled)?;
                if index >= count {
                    return Err(Error::other("unexpected extra ranked member"));
                }
                let (tag, work) = if let Some((tag, task)) = pending.take() {
                    (
                        tag,
                        task.join()
                            .map_err(|_| Error::other("ranked encoder thread panicked"))??,
                    )
                } else {
                    let (tag, p) = prepare(index)?;
                    (tag, self.clone().run(p)?)
                };
                index += 1;
                if index < count
                    && let Some(next) = self.next(&work.0)?
                {
                    check_cancelled(self.cancelled)?;
                    let (tag, params) = prepare(index)?;
                    pending = Some((
                        tag,
                        std::thread::Builder::new()
                            .spawn_scoped(threads, move || next.run(params))?,
                    ));
                }
                Ok((tag, work))
            };
            let result = consume(&mut take);
            // A failed publication may leave one in-flight GPU job. Join it
            // explicitly so its panic cannot mask the original write error.
            if let Some((_, task)) = pending {
                let _ = task.join();
            }
            let value = result?;
            if index != count {
                return Err(Error::other("missing ranked members"));
            }
            Ok(value)
        })
    }

    fn write(
        &self,
        file: &mut std::fs::File,
        first: &ProofParams,
        meta_group: u8,
        size: u16,
        memo: &[u8],
    ) -> Result<()> {
        let id = first
            .group_id()
            .ok_or_else(|| Error::other("missing ranked group ID"))?;
        self.pipeline(
            u32::from(size),
            |i| {
                Ok((
                    (),
                    ProofParams::for_group(id, i as u16, meta_group, first.k(), first.strength())?,
                ))
            },
            |take| {
                write_ranked_group(file, first, meta_group, size, memo, self.cancelled, |_| {
                    let (_, (member, backend)) = take()?;
                    if cfg!(test) && backend != "cuda" {
                        return Err(Error::other("ranked replay requires CUDA entropy coding"));
                    }
                    Ok(member)
                })
            },
        )
    }
}

pub(super) fn create(
    args: &Arguments,
    request: &PlotRequest,
    output: &Path,
    limits: PlotLimits,
    cancelled: &AtomicBool,
) -> Result<()> {
    check_cancelled(cancelled)?;
    let start = Instant::now();
    let profile = if args.falcon {
        SignatureProfile::FnDsa512V2
    } else {
        SignatureProfile::Bls12381Aug
    };
    let encoder = Encoder {
        context: CudaContext::new(args.device).map_err(gpu_error)?,
        limits,
        cancelled,
        accelerated: packing::group_pack_enabled(),
        backend: "fallback",
    };
    if args.count == 1 {
        let job = PreparedGroup::new(request, profile)?;
        let info = job.publish(output, cancelled, |first, file, memo| {
            encoder.write(file, &first, request.meta_group, args.group_members, memo)
        })?;
        println!("{info:?}");
        return Ok(());
    }
    let benchmark = std::env::var_os("DGX_POS2_BENCHMARK_BATCH").is_some();
    encoder.pipeline(
        args.count,
        |_| {
            let job = PreparedGroup::new(request, profile)?;
            let params = job.params().clone();
            Ok((job, params))
        },
        |take| {
            for i in 1..=args.count {
                let (job, (member, backend)) = take()?;
                let path = output.join(format!(
                    "{}.dgplot",
                    hex::encode(job.params().plot_id().const_bytes())
                ));
                let mut ready = Some(member);
                let info = job.publish(&path, cancelled, |first, file, memo| {
                    write_ranked_group(file, &first, request.meta_group, 1, memo, cancelled, |_| {
                        ready
                            .take()
                            .ok_or_else(|| Error::other("missing ranked batch member"))
                    })
                })?;
                println!(
                    "plot={i} elapsed={:.6} bytes={} path={}",
                    start.elapsed().as_secs_f64(),
                    info.file_bytes,
                    path.display()
                );
                if benchmark {
                    println!("benchmark_encoding plot={i} backend={backend}");
                }
            }
            Ok(())
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    #[ignore = "replays one full k28 standard group on the selected CUDA device"]
    fn k28_ranked_group_plotting() -> Result<()> {
        if cfg!(debug_assertions) {
            return Err(Error::other("ranked group replay requires --release"));
        }
        let path = |name: &str| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .ok_or_else(|| Error::other(format!("set {name}")))
        };
        let input = path("DGX_POS2_BENCHMARK_INPUT")?;
        let output = path("DGX_POS2_BENCHMARK_OUTPUT")?;
        let device = std::env::var("DGX_POS2_BENCHMARK_DEVICE")
            .map_err(Error::other)?
            .parse::<usize>()
            .map_err(Error::other)?;
        let seed = dg_xch_plotter::read_metadata(&input)?;
        let info = seed.info;
        if info.k != 28
            || info.strength != 2
            || info.is_packed()
            || !dg_xch_plotter::packed::destination(&output)
            || output.try_exists()?
        {
            return Err(Error::other(
                "expected a standard k28 strength-2 input and a new .dgplot output",
            ));
        }
        let id = info
            .group_id
            .ok_or_else(|| Error::other("missing group ID"))?;
        let first = ProofParams::for_group(id.into(), 0, info.meta_group, info.k, info.strength)?;
        let parent = output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut tmp = tempfile::Builder::new()
            .prefix(".ranked-")
            .suffix(".partial")
            .tempfile_in(parent)?;
        let cancelled = AtomicBool::new(false);
        let start = Instant::now();
        let encoder = Encoder {
            context: CudaContext::new(device).map_err(gpu_error)?,
            limits: PlotLimits {
                memory_bytes: 12 << 30,
                max_entries: 310_000_000,
                max_work: 10_000_000_000,
            },
            cancelled: &cancelled,
            accelerated: true,
            backend: "fallback",
        };
        encoder.write(
            tmp.as_file_mut(),
            &first,
            info.meta_group,
            info.group_size,
            &seed.memo,
        )?;
        tmp.as_file().sync_all()?;
        let meta = dg_xch_plotter::read_metadata(tmp.path())?;
        assert!(meta.info.is_ranked());
        assert!(meta.memo.as_slice() == seed.memo.as_slice());
        let mut expected = info;
        expected.chunks = 1 << (28 - dg_xch_plotter::packed::RANKED_BITS);
        expected.file_bytes = tmp.as_file().metadata()?.len();
        assert_eq!(meta.info, expected);
        tmp.persist_noclobber(&output).map_err(|err| err.error)?;
        #[cfg(unix)]
        std::fs::File::open(parent)?.sync_all()?;
        println!(
            "benchmark_ranked_group backend=cuda device={device} members={} bytes={} total={:.6}",
            expected.group_size,
            expected.file_bytes,
            start.elapsed().as_secs_f64()
        );
        Ok(())
    }
}
