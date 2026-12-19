//! Rank and encode complete k28 regions on-device when resources allow. Each member is published in order without a group-sized buffer.
use crate::{
    Arguments, CudaHasher, full_resident, gpu_error, packing, ranked_transform, rectangle_detect,
};
use cuda_core::CudaContext;
use dg_xch_plotter::{
    PlotRequest, PreparedGroup, SignatureProfile,
    packed::{
        LayeredMember, RankedMember, RectangleTable, write_layered_group, write_ranked_group,
        write_rectangle_group,
    },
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
    rectangles: bool,
}

struct Work {
    member: RankedMember,
    table: Option<RectangleTable>,
    backend: &'static str,
    prepared: Option<full_resident::DevicePlot>,
}

impl Encoder<'_> {
    fn separate(
        &self,
        plot: &mut full_resident::DevicePlot,
        params: &ProofParams,
        following: Option<ProofParams>,
        prepared: &mut Option<full_resident::DevicePlot>,
        layered: bool,
    ) -> Result<Option<RectangleTable>> {
        if !self.rectangles {
            return Ok(None);
        }
        let start = Instant::now();
        let detected = if layered && params.k() == 28 && params.strength() == 2 {
            rectangle_detect::detect_layered(
                &self.context,
                &plot.stream,
                &plot.entries,
                plot.count,
                params,
                self.limits.memory_bytes,
                self.cancelled,
            )?
        } else {
            rectangle_detect::detect(
                &self.context,
                &plot.stream,
                &plot.entries,
                plot.count,
                params,
                self.limits.memory_bytes,
                self.cancelled,
            )?
            .map(|candidates| (candidates, Vec::new()))
        };
        let Some((candidates, cycles)) = detected else {
            return Ok(None);
        };
        let detected = start.elapsed();
        let found = candidates.len();
        let cycle_count = cycles.len();
        // Building a second member while the CPU selects and packs the
        // first is optional. Reserve the first member's device allocation
        // and a conservative allowance for host candidates, sets, rows,
        // endpoint encoding and expansion before offering the GPU any space.
        let available = self
            .limits
            .memory_bytes
            .saturating_sub(plot.entries.num_bytes() as u64)
            .saturating_sub(2 << 30);
        let pack = || {
            if layered {
                RectangleTable::from_layered_cycles(params, candidates, cycles, self.cancelled)
            } else {
                RectangleTable::from_candidates(params, candidates, self.cancelled)
            }
        };
        let table = if let Some(next) = following
            && available >= full_resident::managed_bytes(self.limits.max_entries)?
        {
            std::thread::scope(|scope| -> Result<_> {
                let task = std::thread::Builder::new().spawn_scoped(scope, pack)?;
                let next = full_resident::build_device(
                    self.context.clone(),
                    &next,
                    PlotLimits {
                        memory_bytes: available,
                        ..self.limits
                    },
                    self.cancelled,
                );
                let table = task
                    .join()
                    .map_err(|_| Error::other("rectangle packing thread panicked"))??;
                *prepared = next?;
                Ok(table)
            })?
        } else {
            pack()?
        };
        let packed = start.elapsed();
        // The residual pass charges both the input slice and its GPU copy.
        let rest = table.memory_bytes() - size_of_val(table.fragments()) as u64;
        let memory = self
            .limits
            .memory_bytes
            .saturating_sub(rest)
            .saturating_sub(retained(prepared));
        let (entries, count, has_all_halves) = rectangle_detect::residual(
            &self.context,
            &plot.stream,
            &plot.entries,
            plot.count,
            table.fragments(),
            memory,
            self.cancelled,
        )?;
        if !has_all_halves {
            // Keep the original, as in the CPU encoder. The ranked writer
            // requires a nonempty list for each standard challenge set.
            return RectangleTable::from_candidates(params, Vec::new(), self.cancelled).map(Some);
        }
        plot.entries = entries;
        plot.count = count;
        plot.table_counts[3] = count;
        if cfg!(test) || std::env::var_os("DGX_POS2_PROFILE").is_some() {
            eprintln!(
                "pos2_rectangles found={found} cycles={cycle_count} selected={} residual={count} detect_s={:.6} pack_s={:.6} compact_s={:.6} overlap={}",
                table.fragments().len(),
                detected.as_secs_f64(),
                (packed - detected).as_secs_f64(),
                (start.elapsed() - packed).as_secs_f64(),
                prepared.is_some()
            );
        }
        Ok(Some(table))
    }

    fn layered(&self, params: ProofParams) -> Result<LayeredMember> {
        check_cancelled(self.cancelled)?;
        let memory = self.limits.memory_bytes;
        if self.accelerated
            && let Some(mut plot) = full_resident::build_device(
                self.context.clone(),
                &params,
                self.limits,
                self.cancelled,
            )?
        {
            if let Some(table) = self.separate(&mut plot, &params, None, &mut None, true)? {
                let member = crate::layered::encode(plot, table, memory, self.cancelled)?;
                self.context.check_err().map_err(gpu_error)?;
                return Ok(member);
            }
            // The detector declined this table. Nothing has been removed.
            return LayeredMember::from_plot(
                plot.download(self.cancelled)?,
                memory,
                self.cancelled,
            );
        }
        let mut engine = CudaHasher::with_context(&params, self.context.clone())?;
        let plot =
            CompactPlot::build_with_engine(params, self.limits, self.cancelled, &mut engine)?;
        LayeredMember::from_plot(plot, memory, self.cancelled)
    }

    fn run(
        self,
        params: ProofParams,
        current: Option<full_resident::DevicePlot>,
        following: Option<ProofParams>,
    ) -> Result<Work> {
        check_cancelled(self.cancelled)?;
        let start = Instant::now();
        let device = if let Some(plot) = current {
            if plot.params != params || !Arc::ptr_eq(&plot.context, &self.context) {
                return Err(Error::other("prefetched a different ranked plot"));
            }
            self.context.bind_to_thread().map_err(gpu_error)?;
            self.context.check_err().map_err(gpu_error)?;
            Some(plot)
        } else if self.accelerated && params.k() == 28 && params.strength() == 2 {
            full_resident::build_device(self.context.clone(), &params, self.limits, self.cancelled)?
        } else {
            None
        };
        if let Some(mut plot) = device {
            let build = start.elapsed();
            let mut prepared = None;
            let table = self.separate(&mut plot, &params, following, &mut prepared, false)?;
            if self.rectangles && table.is_none() {
                return Err(Error::other(
                    "CUDA rectangle detector exceeded its degree, memory or candidate limit",
                ));
            }
            let memory_bytes = self
                .limits
                .memory_bytes
                .saturating_sub(table.as_ref().map_or(0, RectangleTable::memory_bytes))
                .saturating_sub(retained(&prepared));
            let transfer = Instant::now();
            let count = plot.count;
            let backend;
            let member = if let Some(encoded) = ranked_transform::encode_regions(
                &self.context,
                &plot.stream,
                &plot.entries,
                count,
                &params,
                self.rectangles,
                memory_bytes,
                self.cancelled,
            )? {
                backend = "cuda";
                RankedMember::Regions {
                    params,
                    bitmap: encoded.bitmap,
                    tokens: encoded.tokens,
                    payload: encoded.payload,
                }
            } else {
                backend = "cuda_rank";
                let (bitmap, words) = ranked_transform::encode(
                    &self.context,
                    &plot.stream,
                    &plot.entries,
                    plot.count,
                    &params,
                    memory_bytes,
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
                    backend,
                    count,
                    build.as_secs_f64(),
                    transfer.elapsed().as_secs_f64()
                );
            }
            return Ok(Work {
                member,
                table,
                backend,
                prepared,
            });
        }
        let mut engine = CudaHasher::with_context(&params, self.context.clone())?;
        let plot =
            CompactPlot::build_with_engine(params, self.limits, self.cancelled, &mut engine)?;
        let (table, member) = if self.rectangles {
            let (table, member) =
                RectangleTable::separate(plot, self.limits.memory_bytes, self.cancelled)?;
            (Some(table), member)
        } else {
            (None, RankedMember::Compact(plot))
        };
        Ok(Work {
            member,
            table,
            backend: "fallback",
            prepared: None,
        })
    }
}

fn retained(plot: &Option<full_resident::DevicePlot>) -> u64 {
    plot.as_ref().map_or(0, |p| p.entries.num_bytes() as u64)
}

// Keep one completed output, one active job and at most one extra resident
// table when the caller supplied additional memory. The group writer
// consumes members in order, with no channel or long-lived worker on errors.
type Pending<'a, T> = (T, std::thread::ScopedJoinHandle<'a, Result<Work>>);
impl Encoder<'_> {
    fn next(&self, current: &Work) -> Result<Option<Self>> {
        let RankedMember::Regions {
            bitmap,
            tokens,
            payload,
            ..
        } = &current.member
        else {
            return Ok(None);
        };
        // Account for the retained host payload, directory streams, fixed row
        // table and I/O buffers before starting another full set of GPU tables.
        let live = bitmap.capacity() as u64
            + tokens.capacity() as u64 * 4
            + payload.capacity() as u64
            + current
                .table
                .as_ref()
                .map_or(0, RectangleTable::memory_bytes)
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
            let overlap =
                self.accelerated && self.rectangles && self.limits.memory_bytes >= 20 << 30;
            let mut queued = None;
            let mut schedule = |index| -> Result<_> {
                let (tag, params) = match queued.take() {
                    Some(job) => job,
                    None => prepare(index)?,
                };
                // Keep identities on the publishing thread. Only the public
                // parameters for the following member cross into the worker.
                let following =
                    if overlap && index + 1 < count && params.k() == 28 && params.strength() == 2 {
                        let job = prepare(index + 1)?;
                        let next = job.1.clone();
                        queued = Some(job);
                        Some(next)
                    } else {
                        None
                    };
                Ok((tag, params, following))
            };
            let mut current = None;
            let mut index = 0;
            let mut take = || {
                check_cancelled(self.cancelled)?;
                if index >= count {
                    return Err(Error::other("unexpected extra ranked member"));
                }
                let (tag, mut work) = if let Some((tag, task)) = pending.take() {
                    (
                        tag,
                        task.join()
                            .map_err(|_| Error::other("ranked encoder thread panicked"))??,
                    )
                } else {
                    let (tag, p, next) = schedule(index)?;
                    (tag, self.clone().run(p, current.take(), next)?)
                };
                current = work.prepared.take();
                index += 1;
                if index < count
                    && let Some(next) = self.next(&work)?
                {
                    check_cancelled(self.cancelled)?;
                    let (tag, params, following) = schedule(index)?;
                    let built = current.take();
                    pending = Some((
                        tag,
                        std::thread::Builder::new()
                            .spawn_scoped(threads, move || next.run(params, built, following))?,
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

    fn publish_members(
        &self,
        file: &mut std::fs::File,
        first: &ProofParams,
        meta_group: u8,
        size: u16,
        memo: &[u8],
        mut take: impl FnMut() -> Result<Work>,
    ) -> Result<()> {
        if self.rectangles {
            write_rectangle_group(file, first, meta_group, size, memo, self.cancelled, |_| {
                let work = take()?;
                let table = work
                    .table
                    .ok_or_else(|| Error::other("missing rectangle table"))?;
                Ok((table, work.member))
            })
        } else {
            write_ranked_group(file, first, meta_group, size, memo, self.cancelled, |_| {
                Ok(take()?.member)
            })
        }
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
                self.publish_members(file, first, meta_group, size, memo, || {
                    let (_, work) = take()?;
                    if cfg!(test) && work.backend != "cuda" {
                        return Err(Error::other("ranked replay requires CUDA entropy coding"));
                    }
                    Ok(work)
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
        rectangles: args.rectangles || args.uses_layered(),
    };
    if args.count == 1 {
        let job = PreparedGroup::new(request, profile)?;
        let info = job.publish(output, cancelled, |first, file, memo| {
            if args.uses_layered() {
                eprintln!("DGXP v1 uses CUDA plot construction and a CPU guide and range coder. Allow 256 MiB per active k28 reader.");
                return write_layered_group(
                    file, &first, request.meta_group, args.group_members, memo, cancelled,
                    |params| encoder.layered(params),
                );
            }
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
                let (job, work) = take()?;
                let backend = work.backend;
                let path = output.join(format!(
                    "{}.dgplot",
                    hex::encode(job.params().plot_id().const_bytes())
                ));
                let mut ready = Some(work);
                let info = job.publish(&path, cancelled, |first, file, memo| {
                    encoder.publish_members(file, &first, request.meta_group, 1, memo, || {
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
    #[ignore = "replays one full k28 group on the selected CUDA device"]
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
        let layered = std::env::var_os("DGX_POS2_BENCHMARK_LAYERED").is_some();
        if info.k != 28
            || !(2..=if layered { 4 } else { 2 }).contains(&info.strength)
            || (info.is_packed() && !layered)
            || !dg_xch_plotter::packed::destination(&output)
            || output.try_exists()?
        {
            return Err(Error::other(
                "expected a k28 group and a new .dgplot output, with a standard strength-2 input unless replaying DGXP",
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
                memory_bytes: if std::env::var_os("DGX_POS2_BENCHMARK_OVERLAP").is_some() {
                    20 << 30
                } else {
                    12 << 30
                },
                max_entries: 310_000_000,
                max_work: 10_000_000_000 << (info.strength - 2),
            },
            cancelled: &cancelled,
            accelerated: true,
            rectangles: layered || std::env::var_os("DGX_POS2_BENCHMARK_RECTANGLES").is_some(),
        };
        if layered {
            write_layered_group(
                tmp.as_file_mut(),
                &first,
                info.meta_group,
                info.group_size,
                &seed.memo,
                &cancelled,
                |params| match encoder.layered(params)? {
                    member @ LayeredMember::Bundled { .. } => Ok(member),
                    _ => Err(Error::other("expected accelerated layered encoding")),
                },
            )?;
        } else {
            encoder.write(
                tmp.as_file_mut(),
                &first,
                info.meta_group,
                info.group_size,
                &seed.memo,
            )?;
        }
        tmp.as_file().sync_all()?;
        let meta = dg_xch_plotter::read_metadata(tmp.path())?;
        assert!(meta.info.is_ranked());
        assert!(meta.memo.as_slice() == seed.memo.as_slice());
        let mut expected = info;
        assert_eq!(meta.info.is_rectangular(), encoder.rectangles);
        assert_eq!(meta.info.is_layered(), layered);
        let size_bits = if layered {
            dg_xch_plotter::packed::LAYERED_BITS
        } else if encoder.rectangles {
            dg_xch_plotter::packed::RECTANGLE_BITS
        } else {
            dg_xch_plotter::packed::RANKED_BITS
        };
        expected.chunks = 1 << (28 - size_bits);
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
