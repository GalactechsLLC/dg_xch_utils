//! Filter k28 generation on the device before transferring rows to the solver.
use super::{BUFFER_BYTES, Hasher, allocation, cancelled_check, gpu_error};
use crate::compute::GenerationSink;
use crate::params::ProofParams;
use std::io::{Error, ErrorKind, Result};
use std::sync::atomic::AtomicBool;

const MAP_BYTES: usize = 1 << 25;
const BATCH: usize = 1 << 18;
const BATCHES: u32 = (1 << 28) / BATCH as u32;
// The shader's atomic u32 counter is padded to the first vec2's alignment.
const HEADER: usize = 8;
const ROW: usize = size_of::<[u32; 2]>();
const _: () = assert!(HEADER + ROW * BATCH <= BUFFER_BYTES as usize);
// The hash buffers already exist. Allow a device bitmap, its upload, one
// full host batch and spare room for parameters and alignment.
const BUDGET: u64 = 68 << 20;
const _: () = assert!(MAP_BYTES * 2 + ROW * BATCH < BUDGET as usize);

pub(super) fn run(
    engine: &mut Hasher,
    params: &ProofParams,
    bitmap: &[u8],
    memory_bytes: u64,
    cancelled: &AtomicBool,
    emit: &mut GenerationSink<'_, Hasher>,
) -> Result<bool> {
    batches(
        engine,
        params,
        bitmap,
        memory_bytes,
        cancelled,
        0..BATCHES,
        emit,
    )
}

fn batches(
    engine: &mut Hasher,
    params: &ProofParams,
    bitmap: &[u8],
    memory_bytes: u64,
    cancelled: &AtomicBool,
    range: std::ops::Range<u32>,
    emit: &mut GenerationSink<'_, Hasher>,
) -> Result<bool> {
    cancelled_check(cancelled)?;
    if params.k() != 28 || memory_bytes < BUDGET || !cfg!(target_endian = "little") {
        return Ok(false);
    }
    if bitmap.len() != MAP_BYTES
        || range.is_empty()
        || range.end > BATCHES
        || bytemuck::cast_slice::<_, u8>(&engine.key_words) != params.plot_id().const_bytes()
    {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "invalid Vulkan generation scan",
        ));
    }
    engine.check_error()?;
    let device = engine.device.clone();
    let limits = device.limits();
    if limits.max_buffer_size < MAP_BYTES as u64
        || limits.max_storage_buffer_binding_size < MAP_BYTES as u64
    {
        return Ok(false);
    }
    let mut rows = allocation::<[u32; 2]>(BATCH)?;
    if rows.capacity() > (BUDGET as usize - MAP_BYTES * 2) / ROW {
        return Ok(false);
    }
    let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("PoS2 target bitmap scan"),
        layout: None,
        module: &engine.shader,
        entry_point: Some("scan_generation"),
        compilation_options: Default::default(),
        cache: None,
    });
    if let Some(error) = pollster::block_on(validation.pop()) {
        return Err(gpu_error(error));
    }
    let map = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("PoS2 target bitmap"),
        size: MAP_BYTES as u64,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    engine.check_error()?;
    let bindings = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("PoS2 generation scan bindings"),
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[
            (0, &engine.configuration),
            (3, &engine.aes_table),
            (4, &engine.outputs),
            (5, &map),
        ]
        .map(|(binding, buffer)| wgpu::BindGroupEntry {
            binding,
            resource: buffer.as_entire_binding(),
        }),
    });
    engine.check_error()?;
    engine.queue.write_buffer(&map, 0, bitmap);
    let mut config = [0u32; 12];
    config[..8].copy_from_slice(&engine.key_words);
    config[8] = 16;
    config[9] = BATCH as u32;
    config[11] = if params.is_testnet() { 0xA3B1C4D7 } else { 0 };
    for batch in range {
        cancelled_check(cancelled)?;
        // The sink may hash pairing batches. Rebind all parameters and
        // clear the counter each time, after those independent submissions.
        if engine.device != device || engine.key_words != config[..8] {
            return Err(Error::other("Vulkan engine changed during generation scan"));
        }
        let start = batch * BATCH as u32;
        config[10] = start;
        engine
            .queue
            .write_buffer(&engine.configuration, 0, bytemuck::cast_slice(&config));
        let mut encoder = device.create_command_encoder(&Default::default());
        encoder.clear_buffer(&engine.outputs, 0, Some(HEADER as u64));
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &bindings, &[]);
            pass.dispatch_workgroups(BATCH as u32 / 64, 1, 1);
        }
        // Typical selectivity is under 1/64. Transfer a small prefix with
        // the count, then fetch the full result only for denser batches.
        rows.clear();
        let count = engine.read_output(encoder, 64 << 10, cancelled, |bytes| {
            read_hits(bytes, &mut rows)
        })?;
        if rows.len() != count {
            cancelled_check(cancelled)?;
            engine.read_output(
                device.create_command_encoder(&Default::default()),
                (HEADER + count * ROW) as u64,
                cancelled,
                |bytes| read_hits(bytes, &mut rows),
            )?;
            if rows.len() != count {
                return Err(Error::other("Vulkan generation hit count changed"));
            }
        }
        rows.sort_unstable();
        cancelled_check(cancelled)?;
        let start = u64::from(start);
        emit(engine, start..start + BATCH as u64, &rows)?;
    }
    cancelled_check(cancelled)?;
    engine.check_error()?;
    Ok(true)
}

fn read_hits(bytes: &[u8], rows: &mut Vec<[u32; 2]>) -> Result<usize> {
    let (header, payload) = bytes
        .split_at_checked(HEADER)
        .ok_or_else(|| Error::other("truncated Vulkan generation header"))?;
    let count = bytemuck::pod_read_unaligned::<u32>(&header[..4]) as usize;
    if count > BATCH {
        return Err(Error::other("Vulkan generation hit count exceeds batch"));
    }
    if let Some(selected) = payload.get(..count * ROW) {
        rows.extend(
            selected
                .as_chunks::<ROW>()
                .0
                .iter()
                .map(|row| bytemuck::pod_read_unaligned::<[u32; 2]>(row)),
        );
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compute::{BATCH_SIZE, CpuHasher, HashEngine};
    use std::sync::atomic::Ordering;

    fn device() -> usize {
        std::env::var("DGX_VULKAN_TEST_DEVICE")
            .expect("set Vulkan ordinal")
            .parse()
            .unwrap()
    }

    #[test]
    fn generation_readback_needs_complete_rows_and_bounded_count() {
        let mut rows = Vec::new();
        assert!(read_hits(&[], &mut rows).is_err());
        let mut header = [0u8; HEADER];
        header[..4].copy_from_slice(&(BATCH as u32 + 1).to_ne_bytes());
        assert!(read_hits(&header, &mut rows).is_err());
        let bytes = [2u32, 0, 7, 23, 11, 29];
        assert_eq!(
            read_hits(bytemuck::cast_slice(&bytes[..5]), &mut rows).unwrap(),
            2
        );
        assert!(rows.is_empty());
        assert_eq!(
            read_hits(bytemuck::cast_slice(&bytes), &mut rows).unwrap(),
            2
        );
        assert_eq!(rows, [[7, 23], [11, 29]]);
    }

    #[test]
    #[ignore = "requires DGX_VULKAN_TEST_DEVICE and hardware Vulkan"]
    fn generation_scan_matches_cpu_and_preserves_pairing() -> Result<()> {
        let stop = AtomicBool::new(false);
        for (params, range, dense) in [
            (
                ProofParams::for_group([23; 32].into(), 5, 9, 28, 2)?,
                BATCHES - 2..BATCHES,
                false,
            ),
            (ProofParams::new([99; 32].into(), 28, 3, true)?, 0..1, true),
        ] {
            let mut engine = Hasher::for_params(&params, device())?;
            let mut cpu = CpuHasher::new(&params);
            let mut map = vec![0u8; MAP_BYTES];
            if dense {
                map.fill(255);
            } else {
                for byte in map.iter_mut().step_by(16) {
                    *byte = 0x81;
                }
            }
            let mut next = u64::from(range.start) * BATCH as u64;
            let end = u64::from(range.end) * BATCH as u64;
            let ran = batches(
                &mut engine,
                &params,
                &map,
                BUDGET,
                &stop,
                range,
                &mut |engine, range, rows| {
                    assert_eq!(range, next..next + BATCH as u64);
                    next = range.end;
                    assert!(!rows.is_empty());
                    let mut actual = rows.iter().copied();
                    let domain = if params.is_testnet() { 0xA3B1C4D7 } else { 0 };
                    for start in range.step_by(BATCH_SIZE) {
                        let inputs: Vec<_> = (start..start + BATCH_SIZE as u64)
                            .map(|right| [right as u32 ^ domain, 0, 0, 0])
                            .collect();
                        for (index, hash) in cpu.hash(&inputs, 16, &stop)?.iter().enumerate() {
                            let info = hash[0] & ((1 << params.k()) - 1);
                            if map[info as usize / 8] & (1 << (info % 8)) != 0 {
                                assert_eq!(
                                    actual.next(),
                                    Some([start as u32 + index as u32, info])
                                );
                            }
                        }
                    }
                    assert_eq!(actual.next(), None);
                    let other = [[124, 0, 1234, 0]];
                    assert_eq!(
                        engine.hash(&other, 32, &stop)?,
                        cpu.hash(&other, 32, &stop)?
                    );
                    Ok(())
                },
            )?;
            assert!(ran);
            assert_eq!(next, end);
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires DGX_VULKAN_TEST_DEVICE and hardware Vulkan"]
    fn generation_scan_rejects_bad_inputs_and_stops_without_retry() -> Result<()> {
        let params = ProofParams::for_group([37; 32].into(), 1, 3, 28, 2)?;
        let mut engine = Hasher::for_params(&params, device())?;
        let stop = AtomicBool::new(false);
        let map = vec![0u8; MAP_BYTES];
        let mut never = |_: &mut Hasher, _: std::ops::Range<u64>, _: &[[u32; 2]]| -> Result<()> {
            panic!("unexpected batch")
        };
        assert!(!engine.scan_generation(&params, &map, BUDGET - 1, &stop, &mut never)?);
        let small = ProofParams::new(params.plot_id(), 18, 2, false)?;
        assert!(!engine.scan_generation(&small, &[], BUDGET, &stop, &mut never)?);
        let wrong = ProofParams::new([0; 32].into(), 28, 2, false)?;
        for (params, map) in [(&params, &map[1..]), (&wrong, &map[..])] {
            let error = engine
                .scan_generation(params, map, BUDGET, &stop, &mut never)
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::InvalidInput);
        }
        let error = engine
            .scan_generation(&params, &map, BUDGET, &stop, &mut |_, range, rows| {
                assert_eq!(range, 0..BATCH as u64);
                assert!(rows.is_empty());
                stop.store(true, Ordering::Relaxed);
                Ok(())
            })
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Interrupted);
        assert_eq!(
            engine
                .scan_generation(&params, &map, BUDGET, &stop, &mut never)
                .unwrap_err()
                .kind(),
            ErrorKind::Interrupted
        );
        stop.store(false, Ordering::Relaxed);
        let error = engine
            .scan_generation(&params, &map, BUDGET, &stop, &mut |_, _, _| {
                Err(Error::other("pairing failed"))
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "pairing failed");
        Ok(())
    }
}
