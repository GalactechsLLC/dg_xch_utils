//! Encode each DGXP v1 member in order, keeping one plot resident at a time.
use crate::{Arguments, CudaHasher, full_resident, gpu_error, packing, rectangle_detect};
use cuda_core::CudaContext;
use dg_xch_plotter::{
    PlotRequest, PreparedGroup, SignatureProfile,
    packed::{LayeredMember, RectangleTable, write_layered_group},
};
use dg_xch_pos2::{
    ProofParams, compact::CompactPlot, compute::check_cancelled, plotting::PlotLimits,
};
use std::io::Result;
use std::path::Path;
use std::sync::{Arc, atomic::AtomicBool};
use std::time::Instant;

struct Encoder<'a> {
    context: Arc<CudaContext>,
    limits: PlotLimits,
    cancelled: &'a AtomicBool,
    accelerated: bool,
}

impl Encoder<'_> {
    fn separate(
        &self,
        plot: &mut full_resident::DevicePlot,
        params: &ProofParams,
    ) -> Result<Option<RectangleTable>> {
        let start = Instant::now();
        let Some((candidates, cycles)) = rectangle_detect::detect(
            &self.context,
            &plot.stream,
            &plot.entries,
            plot.count,
            params,
            self.limits.memory_bytes,
            self.cancelled,
        )?
        else {
            return Ok(None);
        };
        let detected = start.elapsed();
        let found = candidates.len();
        let cycle_count = cycles.len();
        let table =
            RectangleTable::from_layered_cycles(params, candidates, cycles, self.cancelled)?;
        let packed = start.elapsed();
        // The residual pass charges both the input slice and its GPU copy.
        let rest = table.memory_bytes() - size_of_val(table.fragments()) as u64;
        let memory = self.limits.memory_bytes.saturating_sub(rest);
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
            // Keep the original, as in the CPU encoder. The DGXP writer
            // requires a nonempty list for each standard challenge set.
            return RectangleTable::from_candidates(params, Vec::new(), self.cancelled).map(Some);
        }
        plot.entries = entries;
        plot.count = count;
        plot.table_counts[3] = count;
        if cfg!(test) || std::env::var_os("DGX_POS2_PROFILE").is_some() {
            eprintln!(
                "pos2_rectangles found={found} cycles={cycle_count} selected={} residual={count} detect_s={:.6} pack_s={:.6} compact_s={:.6}",
                table.fragments().len(),
                detected.as_secs_f64(),
                (packed - detected).as_secs_f64(),
                (start.elapsed() - packed).as_secs_f64(),
            );
        }
        Ok(Some(table))
    }

    fn member(&self, params: ProofParams) -> Result<LayeredMember> {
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
            if let Some(table) = self.separate(&mut plot, &params)? {
                let member = crate::layered::encode(plot, table, memory, self.cancelled)?;
                self.context.check_err().map_err(gpu_error)?;
                return Ok(member);
            }
            // The original table is intact. Host selection can free enough
            // VRAM to run the remaining encoding stages on this device.
            let member = LayeredMember::from_plot(
                plot.download(memory, self.cancelled)?,
                memory,
                self.cancelled,
            )?;
            return crate::layered::encode_residual(&self.context, member, memory, self.cancelled);
        }
        let mut engine = CudaHasher::with_context(&params, self.context.clone())?;
        let plot =
            CompactPlot::build_with_engine(params, self.limits, self.cancelled, &mut engine)?;
        LayeredMember::from_plot(plot, memory, self.cancelled)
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
    let profile = if args.falcon {
        SignatureProfile::FnDsa512V2
    } else {
        SignatureProfile::Bls12381Aug
    };
    let context = CudaContext::new(args.device()).map_err(gpu_error)?;
    let encoder = Encoder {
        limits: args.device_limits(&context, limits, false)?,
        context,
        cancelled,
        accelerated: packing::group_pack_enabled(),
    };
    let job = PreparedGroup::new(request, profile)?;
    let info = job.publish(output, cancelled, |first, file, memo| {
        write_layered_group(
            file,
            &first,
            request.meta_group,
            args.group_members,
            memo,
            cancelled,
            |params| encoder.member(params),
        )
    })?;
    println!("{info:?}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Error};
    use std::path::PathBuf;

    #[test]
    #[ignore = "requires DGX_CUDA_TEST_DEVICE and a hardware CUDA GPU"]
    fn dgxp_group_matches_cpu_bytes() -> Result<()> {
        let device = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(Error::other)?
            .parse::<usize>()
            .map_err(Error::other)?;
        let request = PlotRequest {
            farmer_public_key: crate::decode(
                "97f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb",
            )?,
            pool: dg_xch_plotter::PoolBinding::Contract([9; 32]),
            k: 18,
            strength: 2,
            index: 0,
            meta_group: 7,
            testnet: false,
        };
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("group.dgplot");
        let job = PreparedGroup::new(&request, SignatureProfile::Bls12381Aug)?;
        let limits = PlotLimits::default();
        let cancelled = AtomicBool::new(false);
        let encoder = Encoder {
            context: CudaContext::new(device).map_err(gpu_error)?,
            limits,
            cancelled: &cancelled,
            accelerated: true,
        };
        let mut cpu = Cursor::new(Vec::new());
        let info = job.publish(&path, &cancelled, |first, gpu, memo| {
            write_layered_group(
                &mut cpu,
                &first,
                request.meta_group,
                2,
                memo,
                &cancelled,
                |params| {
                    let plot = CompactPlot::build(params, limits, &cancelled)?;
                    LayeredMember::from_plot(plot, limits.memory_bytes, &cancelled)
                },
            )?;
            write_layered_group(
                gpu,
                &first,
                request.meta_group,
                2,
                memo,
                &cancelled,
                |params| encoder.member(params),
            )
        })?;
        assert!(std::fs::read(path)? == cpu.into_inner());
        assert!(info.is_packed());
        assert_eq!(info.group_size, 2);
        Ok(())
    }

    #[test]
    #[ignore = "replays one full k28 group on the selected CUDA device"]
    fn k28_dgxp_group_plotting() -> Result<()> {
        if cfg!(debug_assertions) {
            return Err(Error::other("DGXP group replay requires --release"));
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
            || !(2..=4).contains(&info.strength)
            || !dg_xch_plotter::packed::destination(&output)
            || output.try_exists()?
        {
            return Err(Error::other(
                "expected a k28 group at strength 2–4 and a new .dgplot output",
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
            .prefix(".dgxp-")
            .suffix(".partial")
            .tempfile_in(parent)?;
        let cancelled = AtomicBool::new(false);
        let start = Instant::now();
        let encoder = Encoder {
            context: CudaContext::new(device).map_err(gpu_error)?,
            limits: PlotLimits {
                memory_bytes: 12 << 30,
                max_entries: 310_000_000,
                max_work: 10_000_000_000 << (info.strength - 2),
            },
            cancelled: &cancelled,
            accelerated: true,
        };
        write_layered_group(
            tmp.as_file_mut(),
            &first,
            info.meta_group,
            info.group_size,
            &seed.memo,
            &cancelled,
            |params| match encoder.member(params)? {
                member @ LayeredMember::Bundled { .. } => Ok(member),
                _ => Err(Error::other("expected accelerated layered encoding")),
            },
        )?;
        tmp.as_file().sync_all()?;
        let meta = dg_xch_plotter::read_metadata(tmp.path())?;
        assert!(meta.info.is_packed());
        assert!(meta.memo.as_slice() == seed.memo.as_slice());
        let mut expected = info;
        expected.chunks = 1 << (28 - dg_xch_plotter::packed::LAYERED_BITS);
        expected.file_bytes = tmp.as_file().metadata()?.len();
        assert_eq!(meta.info, expected);
        tmp.persist_noclobber(&output).map_err(|err| err.error)?;
        #[cfg(unix)]
        std::fs::File::open(parent)?.sync_all()?;
        println!(
            "benchmark_dgxp_group backend=cuda device={device} members={} bytes={} total={:.6}",
            expected.group_size,
            expected.file_bytes,
            start.elapsed().as_secs_f64()
        );
        Ok(())
    }
}
