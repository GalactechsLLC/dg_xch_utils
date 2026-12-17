//! Encode one member at a time on CUDA. Retain the compressed lists on the
//! host until the indexed writer can interleave them in standard region order.
use crate::{CudaHasher, full_resident, gpu_error, group_packing, packing};
use cuda_core::CudaContext;
use dg_xch_plotter::{
    PlotInfo, PlotRequest, PreparedGroup, SignatureProfile,
    packed::{self, IndexedMember},
};
use dg_xch_pos2::{
    compact::CompactPlot,
    compute::{allocate, check_cancelled},
    params::ProofParams,
    plotting::PlotLimits,
};
use rayon::iter::{IndexedParallelIterator, repeat_n};
use std::fs::File;
use std::io::{Error, ErrorKind, Result};
use std::path::Path;
use std::sync::{Arc, atomic::AtomicBool};
use std::time::Instant;

const ASSEMBLY_BYTES: u64 = 128 << 20;
const MEMBER_SCRATCH: u64 = 8 << 20;

struct Group {
    context: Arc<CudaContext>,
    first: ProofParams,
    size: u16,
    meta_group: u8,
    limits: PlotLimits,
}

pub(super) fn create(
    request: &PlotRequest,
    profile: SignatureProfile,
    target: &Path,
    size: u16,
    device: usize,
    limits: PlotLimits,
    cancelled: &AtomicBool,
) -> Result<PlotInfo> {
    check_cancelled(cancelled)?;
    if size < 2 || request.index != 0 || !packed::destination(target) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "expected a multi-member indexed group",
        ));
    }
    PreparedGroup::new(request, profile)?.publish(target, cancelled, |first, file, memo| {
        let group = Group {
            context: CudaContext::new(device).map_err(gpu_error)?,
            first,
            size,
            meta_group: request.meta_group,
            limits,
        };
        if group.try_write(file, memo, cancelled)? {
            return Ok(());
        }
        // No bytes have been written and all encoded members have been released.
        group.context.check_err().map_err(gpu_error)?;
        group.write_compact(file, memo, cancelled)
    })
}

impl Group {
    fn params(&self, index: u16) -> Result<ProofParams> {
        let id = self
            .first
            .group_id()
            .ok_or_else(|| Error::other("missing plot group ID"))?;
        ProofParams::for_group(
            id,
            index,
            self.meta_group,
            self.first.k(),
            self.first.strength(),
        )
    }

    /// False means the accelerated path is unavailable before publication.
    /// Errors from the device, validation, cancellation or writer propagate.
    fn try_write(&self, file: &mut File, memo: &[u8], cancelled: &AtomicBool) -> Result<bool> {
        check_cancelled(cancelled)?;
        if self.first.k() != 28 || self.first.strength() != 2 || !packing::group_pack_enabled() {
            return Ok(false);
        }
        let profile = cfg!(test) || std::env::var_os("DGX_POS2_PROFILE").is_some();
        let mut remaining = self.limits;
        let reserved = ASSEMBLY_BYTES + u64::from(self.size) * size_of::<IndexedMember>() as u64;
        let Some(budget) = remaining.memory_bytes.checked_sub(reserved) else {
            return Ok(false);
        };
        remaining.memory_bytes = budget;
        let mut members = allocate(usize::from(self.size))?;
        for index in 0..self.size {
            check_cancelled(cancelled)?;
            let start = Instant::now();
            let unavailable = |reason: &str| {
                if index > 0 {
                    eprintln!(
                        "CUDA indexed packing stopped at member {}/{} ({reason}, {} MiB remaining). \
                         Discarding earlier members. CPU encoding requires rebuilding the entire group.",
                        index + 1,
                        self.size,
                        remaining.memory_bytes >> 20,
                    );
                }
                Ok(false)
            };
            let params = self.params(index)?;
            let Some(plot) =
                full_resident::build_device(self.context.clone(), &params, remaining, cancelled)?
            else {
                return unavailable("resident tables unavailable");
            };
            let built = start.elapsed();
            let encoded = group_packing::encode(
                group_packing::Layout::Indexed,
                &self.context,
                &plot.stream,
                &plot.entries,
                plot.count,
                remaining.memory_bytes,
                cancelled,
            )?;
            let stream = plot.stream.clone();
            drop(plot);
            self.context.check_err().map_err(gpu_error)?;
            let Some(encoded) = encoded else {
                return unavailable("encoding capacity or region limit");
            };
            let packed = start.elapsed();
            check_cancelled(cancelled)?;
            // During transfer both copies coexist. Construction only needs
            // its own scratch after the device payload is released.
            let live = encoded.packed.num_bytes() as u64;
            let directory = encoded.directory.capacity() as u64 * size_of::<u32>() as u64;
            let available = remaining
                .memory_bytes
                .saturating_sub(directory + live.max(MEMBER_SCRATCH));
            let bytes = encoded.packed.len();
            if bytes as u64 > available {
                return unavailable("transfer exceeds memory budget");
            }
            let mut payload = allocate::<u8>(bytes)?;
            if payload.capacity() as u64 > available {
                return unavailable("host buffer exceeds memory budget");
            }
            // Fault in the host pages in parallel before the direct transfer.
            // No second set of staging buffers or serial append is needed.
            repeat_n(0u8, bytes)
                .with_min_len(2 << 20)
                .collect_into_vec(&mut payload);
            check_cancelled(cancelled)?;
            encoded
                .packed
                .copy_to_host(&stream, &mut payload)
                .map_err(gpu_error)?;
            drop(encoded.packed);
            drop(stream);
            self.context.check_err().map_err(gpu_error)?;
            check_cancelled(cancelled)?;
            let member = IndexedMember::new(params, encoded.directory, payload, cancelled)?;
            remaining.memory_bytes = remaining
                .memory_bytes
                .checked_sub(member.memory_bytes())
                .ok_or_else(|| Error::other("indexed members exceed memory budget"))?;
            members.push(member);
            if profile {
                eprintln!(
                    "pos2_cuda_group member={index} build={:.6} encode={:.6} transfer_and_validate={:.6} bytes={bytes}",
                    built.as_secs_f64(),
                    (packed - built).as_secs_f64(),
                    (start.elapsed() - packed).as_secs_f64()
                );
            }
        }
        let start = Instant::now();
        packed::write_indexed_members(file, &members, self.meta_group, memo, cancelled)?;
        if profile {
            eprintln!(
                "pos2_cuda_group merge={:.6} members={}",
                start.elapsed().as_secs_f64(),
                self.size
            );
        }
        Ok(true)
    }

    fn write_compact(&self, file: &mut File, memo: &[u8], cancelled: &AtomicBool) -> Result<()> {
        let mut remaining = self.limits;
        let mut plots = allocate(usize::from(self.size))?;
        for index in 0..self.size {
            check_cancelled(cancelled)?;
            let params = self.params(index)?;
            let mut engine = CudaHasher::with_context(&params, self.context.clone())?;
            let plot = CompactPlot::build_with_engine(params, remaining, cancelled, &mut engine)?;
            remaining.memory_bytes = remaining
                .memory_bytes
                .checked_sub(size_of_val(plot.fragments()) as u64)
                .ok_or_else(|| Error::other("group plots exceed memory budget"))?;
            plots.push(plot);
        }
        packed::write_indexed_compact(file, &plots, self.meta_group, memo, cancelled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    #[ignore = "replays a multi-member k28 .gplot on CUDA in release mode"]
    fn k28_indexed_group_plotting() -> Result<()> {
        if cfg!(debug_assertions) {
            return Err(Error::other("run plotting benchmarks in release mode"));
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
        if output.try_exists()? {
            return Err(Error::new(
                ErrorKind::AlreadyExists,
                "output already exists",
            ));
        }
        let seed = dg_xch_plotter::read_metadata(&input)?;
        let info = seed.info;
        if info.group_size < 2
            || info.is_packed()
            || info.k != 28
            || info.strength != 2
            || !packed::destination(&output)
        {
            return Err(Error::other(
                "expected a multi-member k28 strength-2 .gplot and a new .dgplot",
            ));
        }
        let id = info
            .group_id
            .ok_or_else(|| Error::other("missing plot group ID"))?;
        let parent = output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut tmp = tempfile::Builder::new()
            .prefix(".pos2-benchmark-")
            .suffix(".partial")
            .tempfile_in(parent)?;
        let start = Instant::now();
        let group = Group {
            context: CudaContext::new(device).map_err(gpu_error)?,
            first: ProofParams::for_group(id.into(), 0, info.meta_group, info.k, info.strength)?,
            size: info.group_size,
            meta_group: info.meta_group,
            limits: PlotLimits {
                memory_bytes: 40 << 30,
                max_entries: 310_000_000,
                max_work: 100_000_000_000,
            },
        };
        if !group.try_write(tmp.as_file_mut(), &seed.memo, &AtomicBool::new(false))? {
            return Err(Error::other(
                "benchmark requires accelerated indexed group encoding",
            ));
        }
        tmp.as_file().sync_all()?;
        let result = dg_xch_plotter::read_metadata(tmp.path())?;
        assert!(result.info.is_indexed());
        assert!(result.memo.as_slice() == seed.memo.as_slice());
        let mut expected = info;
        expected.chunks = 1 << (expected.k - packed::INDEXED_BITS);
        expected.file_bytes = tmp.as_file().metadata()?.len();
        assert_eq!(result.info, expected);
        tmp.persist_noclobber(&output)
            .map_err(|error| error.error)?;
        #[cfg(unix)]
        File::open(parent)?.sync_all()?;
        println!(
            "benchmark_indexed_group backend=cuda device={device} members={} bytes={} total={:.6}",
            group.size,
            expected.file_bytes,
            start.elapsed().as_secs_f64()
        );
        Ok(())
    }
}
