//! DGXP v1 keeps the residuals on-device through guide construction, then
//! transfers exact weighted intervals in batches before host range encoding.
use crate::{
    full_resident::DevicePlot,
    gpu_error,
    layered_kernels::{OVERSIZED, kernels},
    packing::wait,
    radix_kernels::kernels as radix,
    rectangle_kernels::LABELS,
};
use cuda_core::{CudaContext, CudaStream, DeviceBuffer, IntoResult, simt::LaunchConfig};
use dg_xch_plotter::packed::{LayeredMember, RectangleTable};
use dg_xch_pos2::compute::{allocate, check_cancelled, config};
use rayon::iter::{IndexedParallelIterator, repeat_n};
use std::io::{Error, ErrorKind, Result};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

const CLASSES: usize = LABELS / 4;
const BATCH: usize = 1 << 22;
const RECORD: usize = size_of::<u64>() + size_of::<[u32; 4]>();
const _: () = assert!(CLASSES + BATCH * RECORD <= LABELS);

// Reserve the existing device table and host rectangle data throughout.
// Counts and the CPU guide scratch precede the interval phase. The latter
// needs a class map on each side, guide wire, one GPU batch and both result
// vectors. Allow additional space for counters, the directory and staging.
fn required(count: usize) -> u64 {
    let guide = 6 * LABELS as u64;
    let intervals = (count as u64 + count.min(BATCH) as u64) * RECORD as u64 + 3 * CLASSES as u64;
    guide.max(intervals) + (64 << 20)
}

fn fits_residual(count: usize, available: u64, free: u64) -> bool {
    if count == 0 || count > u32::MAX as usize {
        return false;
    }
    let entries = count as u64 * size_of::<[u32; 4]>() as u64;
    // The interval phase covers the smaller temporary upload tile and
    // the host fragments, which are released after the upload.
    available >= entries + required(count) && free >= entries + LABELS as u64 + (64 << 20)
}

/// The detector needs two tables. Once the host has selected the patterns,
/// only the residual table is needed for GPU interval computation.
pub(super) fn encode_residual(
    context: &Arc<CudaContext>,
    member: LayeredMember,
    memory: u64,
    cancelled: &AtomicBool,
) -> Result<LayeredMember> {
    check_cancelled(cancelled)?;
    let LayeredMember::Compact { table, plot } = member else {
        return Ok(member);
    };
    let count = plot.fragments().len();
    if plot.params().k() != 28
        || table.fragments().is_empty()
        || !fits_residual(
            count,
            memory.saturating_sub(table.memory_bytes()),
            crate::free_device_bytes(context)?,
        )
    {
        return Ok(LayeredMember::Compact { table, plot });
    }
    let stream = context.default_stream();
    let device = DevicePlot {
        context: context.clone(),
        entries: upload_residual::<BATCH>(&stream, plot.fragments(), cancelled)?,
        stream,
        count,
        params: plot.params().clone(),
        table_counts: plot.table_counts,
    };
    drop(plot);
    encode(device, table, memory, cancelled)
}

fn upload_residual<const TILE: usize>(
    stream: &Arc<CudaStream>,
    fragments: &[u64],
    cancelled: &AtomicBool,
) -> Result<DeviceBuffer<[u32; 4]>> {
    const { assert!(TILE > 0 && TILE <= BATCH) }
    let context = stream.context();
    let module = radix::load(context).map_err(gpu_error)?;
    let entries = DeviceBuffer::<[u32; 4]>::zeroed(stream, fragments.len()).map_err(gpu_error)?;
    for (tile, values) in fragments.chunks(TILE).enumerate() {
        check_cancelled(cancelled)?;
        let input = DeviceBuffer::from_host(stream, values).map_err(gpu_error)?;
        let rows = values.len() as u32;
        let offset = (tile * TILE * size_of::<[u32; 4]>()) as u64;
        // Each chunk writes its own rows in the fragments.len() allocation.
        // The temporary input stays alive until the stream is drained.
        unsafe {
            module.radix_expand(
                stream,
                LaunchConfig::for_num_elems(rows),
                input.cu_deviceptr() as *const u64,
                (entries.cu_deviceptr() + offset) as *mut [u32; 4],
                rows,
                1,
            )
        }
        .map_err(gpu_error)?;
        wait(context, stream, cancelled)?;
    }
    Ok(entries)
}

fn degrees(
    plot: &DevicePlot,
    module: &kernels::LoadedModule,
    cancelled: &AtomicBool,
) -> Result<Option<Vec<u8>>> {
    check_cancelled(cancelled)?;
    let stream = &plot.stream;
    let counts = DeviceBuffer::<u32>::zeroed(stream, LABELS / 4).map_err(gpu_error)?;
    let status = DeviceBuffer::<u32>::zeroed(stream, 1).map_err(gpu_error)?;
    // Every decoded label is 28 bits, hence within the packed count array.
    unsafe {
        module.layered_degrees(
            stream,
            LaunchConfig::for_num_elems(plot.count as u32),
            &plot.entries,
            plot.count as u32,
            config(&plot.params).fragment_keys,
            counts.cu_deviceptr() as *mut u32,
            status.cu_deviceptr() as *mut u32,
        )
    }
    .map_err(gpu_error)?;
    wait(&plot.context, stream, cancelled)?;
    let mut state = [0];
    status.copy_to_host(stream, &mut state).map_err(gpu_error)?;
    if state[0] & !OVERSIZED != 0 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "invalid CUDA layered residuals",
        ));
    }
    if state[0] == OVERSIZED {
        return Ok(None);
    }
    let mut host = allocate::<u8>(LABELS)?;
    host.resize(LABELS, 0);
    // The packed byte lanes are in label order on little-endian hosts.
    // The CPU quantizer applies its own saturation at 27.
    unsafe {
        cuda_core::sys::cuMemcpyDtoH_v2(host.as_mut_ptr().cast(), counts.cu_deviceptr(), LABELS)
    }
    .result()
    .map_err(gpu_error)?;
    check_cancelled(cancelled)?;
    Ok(Some(host))
}

fn intervals(
    plot: &DevicePlot,
    module: &kernels::LoadedModule,
    classes: &[u8],
    values: &mut [u64],
    codes: &mut [[u32; 4]],
    cancelled: &AtomicBool,
) -> Result<()> {
    check_cancelled(cancelled)?;
    if classes.len() != CLASSES || values.len() != plot.count || codes.len() != plot.count {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "invalid CUDA layered buffers",
        ));
    }
    let stream = &plot.stream;
    let keys = config(&plot.params).fragment_keys;
    let map = DeviceBuffer::from_host(stream, classes).map_err(gpu_error)?;
    let batch = plot.count.min(BATCH);
    let raw = DeviceBuffer::<u64>::zeroed(stream, batch).map_err(gpu_error)?;
    let weighted = DeviceBuffer::<[u32; 4]>::zeroed(stream, batch).map_err(gpu_error)?;
    for start in (0..plot.count).step_by(batch) {
        check_cancelled(cancelled)?;
        let len = (plot.count - start).min(batch);
        let launch = LaunchConfig {
            grid_dim: ((len as u32).div_ceil(8), 1, 1),
            block_dim: (256, 1, 1),
            shared_mem_bytes: 0,
        };
        // One warp writes each slot, with exactly len active warps.
        unsafe {
            module.layered_intervals(
                stream,
                launch,
                &plot.entries,
                start as u32,
                len as u32,
                keys,
                &map,
                raw.cu_deviceptr() as *mut u64,
                weighted.cu_deviceptr() as *mut [u32; 4],
            )
        }
        .map_err(gpu_error)?;
        wait(&plot.context, stream, cancelled)?;
        let dest = &mut values[start..start + len];
        let records = &mut codes[start..start + len];
        // Only the initialized prefix of the last batch is transferred.
        unsafe {
            cuda_core::sys::cuMemcpyDtoH_v2(
                dest.as_mut_ptr().cast(),
                raw.cu_deviceptr(),
                size_of_val(dest),
            )
        }
        .result()
        .map_err(gpu_error)?;
        unsafe {
            cuda_core::sys::cuMemcpyDtoH_v2(
                records.as_mut_ptr().cast(),
                weighted.cu_deviceptr(),
                size_of_val(records),
            )
        }
        .result()
        .map_err(gpu_error)?;
    }
    check_cancelled(cancelled)
}

pub(super) fn encode(
    plot: DevicePlot,
    table: RectangleTable,
    memory: u64,
    cancelled: &AtomicBool,
) -> Result<LayeredMember> {
    check_cancelled(cancelled)?;
    let count = plot.count;
    if count == 0 || count > plot.entries.len() || count > u32::MAX as usize {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "invalid CUDA residual count",
        ));
    }
    let plot_budget = memory.saturating_sub(table.memory_bytes());
    let available = plot_budget.saturating_sub(plot.entries.num_bytes() as u64);
    plot.context.bind_to_thread().map_err(gpu_error)?;
    plot.context.check_err().map_err(gpu_error)?;
    let mut free = 0;
    let mut total = 0;
    unsafe { cuda_core::sys::cuMemGetInfo_v2(&mut free, &mut total) }
        .result()
        .map_err(gpu_error)?;
    // Empty tables may retain the original, non-deduplicated records.
    // Oversized bundles need the individual-region fallback too.
    if table.fragments().is_empty() || available < required(count) || free < LABELS + (64 << 20) {
        return Ok(LayeredMember::Compact {
            table,
            plot: plot.download(plot_budget, cancelled)?,
        });
    }
    let start = Instant::now();
    let module = kernels::load(&plot.context).map_err(gpu_error)?;
    let Some(counts) = degrees(&plot, &module, cancelled)? else {
        return Ok(LayeredMember::Compact {
            table,
            plot: plot.download(plot_budget, cancelled)?,
        });
    };
    let counted = start.elapsed();
    let guide = table.into_layered_guide(counts, cancelled)?;
    let guided = start.elapsed();
    let mut values = allocate::<u64>(count)?;
    let mut codes = allocate::<[u32; 4]>(count)?;
    if required(values.capacity().max(codes.capacity())) > available {
        return Err(Error::other("CUDA layered output exceeds memory budget"));
    }
    repeat_n(0u64, count)
        .with_min_len(1 << 18)
        .collect_into_vec(&mut values);
    repeat_n([0; 4], count)
        .with_min_len(1 << 18)
        .collect_into_vec(&mut codes);
    intervals(
        &plot,
        &module,
        guide.classes(),
        &mut values,
        &mut codes,
        cancelled,
    )?;
    plot.context.check_err().map_err(gpu_error)?;
    if cfg!(test) || std::env::var_os("DGX_POS2_PROFILE").is_some() {
        eprintln!(
            "pos2_layered backend=cuda residual={count} counts_s={:.6} guide_s={:.6} intervals_and_transfer_s={:.6}",
            counted.as_secs_f64(),
            (guided - counted).as_secs_f64(),
            (start.elapsed() - guided).as_secs_f64()
        );
    }
    Ok(LayeredMember::Bundled {
        guide,
        values,
        intervals: codes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use dg_xch_pos2::{ProofCore, ProofFragmentCodec, ProofParams};
    use std::collections::BTreeMap;

    const MASK: u64 = (1 << 28) - 1;

    #[test]
    fn host_selected_residual_requires_space_for_upload_and_encoding() {
        let rows = 1 << 28;
        let entries = (rows as u64) * 16;
        let budget = entries + required(rows);
        let free = entries + LABELS as u64 + (64 << 20);
        assert!(fits_residual(rows, budget, free));
        assert!(!fits_residual(rows, budget - 1, free));
        assert!(!fits_residual(rows, budget, free - 1));
        assert!(!fits_residual(0, budget, free));
        assert!(!fits_residual(usize::MAX, budget, free));
    }

    #[test]
    fn layered_transfer_budget_includes_host_and_device() {
        let count = 1 << 28;
        let entries = count as u64 * 16;
        let retained = 256 << 20;
        assert!(entries + retained + required(count) <= 12 << 30);
        assert!(required(count) >= ((count + BATCH) * RECORD + 2 * CLASSES) as u64);
        assert!(required(1) >= 6 * LABELS as u64);
    }

    fn reference(codec: &ProofFragmentCodec, v: u64) -> [u32; 4] {
        const WEIGHTS: [u32; 6] = [137 * 137, 137 * 342, 342 * 342, 137, 342, 1];
        let weight = |label: u64| [137, 1, 137, 342][(label & 3) as usize];
        let category = |item| {
            let fields = codec.decode(item);
            let w = weight(fields >> 28) * weight(fields);
            WEIGHTS.iter().position(|&x| x == w).unwrap()
        };
        let class = category(v);
        let mut widths = [0; 4];
        let mut start = 0;
        let mut sum = 0;
        for (band, width) in widths.iter_mut().enumerate() {
            let mut mass = 0u32;
            for symbol in 0..128 {
                let item = (v & !511) | (band as u64) << 7 | symbol;
                let index = category(item);
                mass += WEIGHTS[index];
                if item >> 7 == v >> 7 {
                    sum += WEIGHTS[index];
                    if (index, item) < (class, v) {
                        start += WEIGHTS[index];
                    }
                }
            }
            *width = mass.div_ceil(4);
        }
        let lo: u32 = widths[..(v as usize >> 7) & 3].iter().sum();
        [lo | (class as u32) << 24, widths.iter().sum(), start, sum]
    }

    #[test]
    #[ignore = "requires DGX_CUDA_TEST_DEVICE and a hardware CUDA GPU"]
    fn layered_cuda_matches_cpu_counts_and_all_suffix_intervals() -> Result<()> {
        let ordinal = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(Error::other)?
            .parse()
            .map_err(Error::other)?;
        let context = CudaContext::new(ordinal).map_err(gpu_error)?;
        let stream = context.default_stream();
        let module = kernels::load(&context).map_err(gpu_error)?;
        let cancelled = AtomicBool::new(false);
        let params = ProofParams::for_group([0x4c; 32].into(), 3, 11, 28, 2)?;
        let codec = ProofCore::new(params.clone())?.fragment_codec;
        let device = |values: &[u64]| -> Result<DevicePlot> {
            Ok(DevicePlot {
                context: context.clone(),
                stream: stream.clone(),
                // Exercise multiple uploads and a partial final tile.
                entries: upload_residual::<127>(&stream, values, &cancelled)?,
                count: values.len(),
                params: params.clone(),
                table_counts: [LABELS, 0, 0, values.len()],
            })
        };
        let mut original: Vec<u64> = (0..512).collect();
        original.push((1 << 56) - 1);
        for x in [0, 1, 2, 3, MASK] {
            original.push(codec.encode_bits(x << 28 | x));
        }
        // The low label participates in both roles past the quantizer cap.
        for x in 1..=63 {
            original.push(codec.encode_bits(x));
            original.push(codec.encode_bits(x << 28));
        }
        original.sort_unstable();
        original.dedup();
        let plot = device(&original)?;
        let counts = degrees(&plot, &module, &cancelled)?.unwrap();
        let mut expected = BTreeMap::<usize, u8>::new();
        for &value in &original {
            let pair = codec.decode(value);
            for label in [pair >> 28, pair & MASK] {
                *expected.entry(label as usize).or_default() += 1;
            }
        }
        for (label, count) in expected {
            assert_eq!(counts[label], count, "label {label}");
        }
        assert_eq!(
            counts.iter().map(|&n| usize::from(n)).sum::<usize>(),
            original.len() * 2
        );
        drop(counts);
        let map = vec![0b10_01_00_01; CLASSES];
        let mut values = vec![0; original.len()];
        let mut codes = vec![[0; 4]; original.len()];
        intervals(&plot, &module, &map, &mut values, &mut codes, &cancelled)?;
        assert_eq!(values, original);
        for (&value, &interval) in original.iter().zip(&codes) {
            assert_eq!(interval, reference(&codec, value), "value {value}");
        }
        let crowded: Vec<_> = (0..2049).collect();
        assert!(degrees(&device(&crowded)?, &module, &cancelled)?.is_none());
        for malformed in [&[0, 0], &[2, 1], &[0, 1 << 56]] {
            assert_eq!(
                degrees(&device(malformed)?, &module, &cancelled)
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidData
            );
        }
        Ok(())
    }
}
