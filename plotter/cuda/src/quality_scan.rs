//! Transfer the standard solver's k28 generation hits in bounded batches.
use crate::{CudaHasher, gpu_error};
use cuda_core::{DeviceBuffer, IntoResult, simt::LaunchConfig};
use dg_xch_pos2::{
    ProofParams,
    compute::{GenerationSink, allocate, check_cancelled},
};
use std::{
    io::{Error, ErrorKind, Result},
    ops::Range,
    sync::{Arc, atomic::AtomicBool},
};

const BATCH: usize = 1 << 20;
const BATCHES: u32 = (1 << 28) / BATCH as u32;
const MAP_BYTES: usize = 1 << 25;
// 72 MiB on device plus the 8 MiB host staging area and two counters.
const BUDGET: u64 = 88 << 20;
const DEVICE_BYTES: u64 = (MAP_BYTES
    + BATCH * (2 * size_of::<[u32; 4]>() + size_of::<[u32; 2]>())
    + size_of::<u32>()) as u64;
const _: () = assert!(BATCHES as usize * BATCH == 1 << 28);
const _: () = assert!(DEVICE_BYTES + (BATCH * size_of::<[u32; 2]>()) as u64 + 4 < BUDGET);

pub(super) fn scan(
    engine: &mut CudaHasher,
    params: &ProofParams,
    bitmap: &[u8],
    memory_bytes: u64,
    cancelled: &AtomicBool,
    emit: &mut GenerationSink<'_, CudaHasher>,
) -> Result<bool> {
    scan_batches(
        engine,
        params,
        bitmap,
        memory_bytes,
        cancelled,
        0..BATCHES,
        emit,
    )
}

fn scan_batches(
    engine: &mut CudaHasher,
    params: &ProofParams,
    bitmap: &[u8],
    memory_bytes: u64,
    cancelled: &AtomicBool,
    batches: Range<u32>,
    emit: &mut GenerationSink<'_, CudaHasher>,
) -> Result<bool> {
    check_cancelled(cancelled)?;
    if params.k() != 28 || memory_bytes < BUDGET || !cfg!(target_endian = "little") {
        return Ok(false);
    }
    let keys = engine.keys;
    let id = *AsRef::<[u8; 32]>::as_ref(&params.plot_id());
    if bitmap.len() != MAP_BYTES
        || batches.is_empty()
        || batches.end > BATCHES
        || keys
            .iter()
            .flatten()
            .zip(id.as_chunks::<4>().0)
            .any(|(&key, &word)| key != u32::from_le_bytes(word))
    {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "invalid CUDA generation scan",
        ));
    }
    let context = engine.context.clone();
    context.bind_to_thread().map_err(gpu_error)?;
    context.check_err().map_err(gpu_error)?;
    let mut free = 0;
    let mut total = 0;
    unsafe { cuda_core::sys::cuMemGetInfo_v2(&mut free, &mut total) }
        .result()
        .map_err(gpu_error)?;
    if (free as u64) < DEVICE_BYTES + (64 << 20) {
        return Ok(false);
    }
    let mut host = allocate::<[u32; 2]>(BATCH)?;
    if DEVICE_BYTES + host.capacity() as u64 * 8 + 4 > BUDGET {
        return Ok(false);
    }
    host.resize(BATCH, [0; 2]);
    let stream = context.default_stream();
    let bitmap = DeviceBuffer::from_host(&stream, bitmap).map_err(gpu_error)?;
    let mut inputs = DeviceBuffer::<[u32; 4]>::zeroed(&stream, BATCH).map_err(gpu_error)?;
    let mut hashes = DeviceBuffer::<[u32; 4]>::zeroed(&stream, BATCH).map_err(gpu_error)?;
    let hits = DeviceBuffer::<[u32; 2]>::zeroed(&stream, BATCH).map_err(gpu_error)?;
    let mut count = DeviceBuffer::<u32>::zeroed(&stream, 1).map_err(gpu_error)?;
    let xor = if params.is_testnet() { 0xA3B1C4D7 } else { 0 };
    let launch = LaunchConfig::for_num_elems(BATCH as u32);

    // No fallback after starting. Each interval is hashed once and reported
    // even when it contains zero hits. Pairing may use engine.hash in emit.
    for batch in batches {
        check_cancelled(cancelled)?;
        if !Arc::ptr_eq(&context, &engine.context) || engine.keys != keys {
            return Err(Error::other("CUDA engine changed during generation scan"));
        }
        context.bind_to_thread().map_err(gpu_error)?;
        count.copy_from_host(&stream, &[0]).map_err(gpu_error)?;
        let start = batch * BATCH as u32;
        // The three launches share a stream and equally sized record buffers.
        // The exact k28 bitmap size covers every masked hash index.
        unsafe {
            engine
                .module
                .generation_inputs(&stream, launch, start, xor, &mut inputs)
        }
        .map_err(gpu_error)?;
        unsafe {
            engine
                .module
                .hash_batch(&stream, launch, keys, &inputs, 16, &mut hashes)
        }
        .map_err(gpu_error)?;
        unsafe {
            engine.module.generation_hits(
                &stream,
                launch,
                start,
                &hashes,
                &bitmap,
                hits.cu_deviceptr() as *mut [u32; 2],
                count.cu_deviceptr() as *mut u32,
            )
        }
        .map_err(gpu_error)?;
        let mut n = [0];
        count.copy_to_host(&stream, &mut n).map_err(gpu_error)?;
        check_cancelled(cancelled)?;
        let selected = host
            .get_mut(..n[0] as usize)
            .ok_or_else(|| Error::other("CUDA generation hit count exceeds batch"))?;
        if !selected.is_empty() {
            // The synchronous counter copy covers all preceding writes. Only
            // its initialized prefix crosses PCIe, in arbitrary atomic order.
            unsafe {
                cuda_core::sys::cuMemcpyDtoH_v2(
                    selected.as_mut_ptr().cast(),
                    hits.cu_deviceptr(),
                    size_of_val(selected),
                )
            }
            .result()
            .map_err(gpu_error)?;
            selected.sort_unstable();
        }
        check_cancelled(cancelled)?;
        let start = u64::from(start);
        emit(engine, start..start + BATCH as u64, selected)?;
    }
    check_cancelled(cancelled)?;
    context.check_err().map_err(gpu_error)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dg_xch_pos2::compute::{BATCH_SIZE, CpuHasher, HashEngine};
    use std::sync::atomic::Ordering;

    fn device() -> Result<usize> {
        std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(Error::other)?
            .parse()
            .map_err(Error::other)
    }

    #[test]
    #[ignore = "requires DGX_CUDA_TEST_DEVICE and a hardware CUDA GPU"]
    fn cuda_generation_hits_match_cpu_for_sparse_and_dense_batches() -> Result<()> {
        let cancelled = AtomicBool::new(false);
        for (params, batches, dense) in [
            (
                ProofParams::for_group([37; 32].into(), 5, 7, 28, 2)?,
                BATCHES - 2..BATCHES,
                false,
            ),
            (ProofParams::new([19; 32].into(), 28, 3, true)?, 0..1, true),
        ] {
            let mut engine = CudaHasher::new(&params, device()?)?;
            let mut cpu = CpuHasher::new(&params);
            let mut bitmap = vec![0; MAP_BYTES];
            if dense {
                bitmap.fill(255);
            } else {
                for byte in bitmap.iter_mut().step_by(128) {
                    *byte = 0x81;
                }
            }
            let mut next = u64::from(batches.start) * BATCH as u64;
            let end = u64::from(batches.end) * BATCH as u64;
            let mut seen = 0;
            let ran = scan_batches(
                &mut engine,
                &params,
                &bitmap,
                BUDGET,
                &cancelled,
                batches,
                &mut |engine, range, rows| {
                    assert_eq!(range, next..next + BATCH as u64);
                    next = range.end;
                    seen += rows.len();
                    let mut actual = rows.iter().copied();
                    for start in range.step_by(BATCH_SIZE) {
                        let inputs: Vec<_> = (start..start + BATCH_SIZE as u64)
                            .map(|right| {
                                let xor = if params.is_testnet() { 0xA3B1C4D7 } else { 0 };
                                [right as u32 ^ xor, 0, 0, 0]
                            })
                            .collect();
                        let hashes = cpu.hash(&inputs, 16, &cancelled)?;
                        for (i, hash) in hashes.iter().enumerate() {
                            let info = hash[0] & ((1 << params.k()) - 1);
                            if bitmap[info as usize / 8] & (1 << (info % 8)) != 0 {
                                assert_eq!(actual.next(), Some([start as u32 + i as u32, info]));
                            }
                        }
                    }
                    assert_eq!(actual.next(), None);
                    // The solver can run independent pairing work between batches.
                    let other = [[123, 0, 456, 0]];
                    assert_eq!(
                        engine.hash(&other, 32, &cancelled)?,
                        cpu.hash(&other, 32, &cancelled)?
                    );
                    Ok(())
                },
            )?;
            assert!(ran);
            assert_eq!(next, end);
            if dense {
                assert_eq!(seen, BATCH);
            } else {
                assert!((1..2 * BATCH).contains(&seen));
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires DGX_CUDA_TEST_DEVICE and a hardware CUDA GPU"]
    fn cuda_generation_guards_empty_batches_cancellation_and_sink_errors() -> Result<()> {
        let params = ProofParams::new([42; 32].into(), 28, 2, false)?;
        let mut engine = CudaHasher::new(&params, device()?)?;
        let bitmap = vec![0; MAP_BYTES];
        let cancelled = AtomicBool::new(false);
        let mut never = |_: &mut CudaHasher, _: Range<u64>, _: &[[u32; 2]]| -> Result<()> {
            panic!("unexpected batch")
        };
        assert!(!scan(
            &mut engine,
            &params,
            &bitmap,
            BUDGET - 1,
            &cancelled,
            &mut never
        )?);
        assert_eq!(
            scan(
                &mut engine,
                &params,
                &bitmap[1..],
                BUDGET,
                &cancelled,
                &mut never
            )
            .unwrap_err()
            .kind(),
            ErrorKind::InvalidInput
        );
        let mut calls = 0;
        let result = scan_batches(
            &mut engine,
            &params,
            &bitmap,
            BUDGET,
            &cancelled,
            0..2,
            &mut |_, range, rows| {
                calls += 1;
                assert_eq!(range, 0..BATCH as u64);
                assert!(rows.is_empty());
                cancelled.store(true, Ordering::Relaxed);
                Ok(())
            },
        );
        assert_eq!(result.unwrap_err().kind(), ErrorKind::Interrupted);
        assert_eq!(calls, 1);
        assert_eq!(
            scan(
                &mut engine,
                &params,
                &bitmap,
                BUDGET,
                &cancelled,
                &mut never
            )
            .unwrap_err()
            .kind(),
            ErrorKind::Interrupted
        );
        cancelled.store(false, Ordering::Relaxed);
        let failure = scan_batches(
            &mut engine,
            &params,
            &bitmap,
            BUDGET,
            &cancelled,
            0..2,
            &mut |_, _, _| Err(Error::other("pairing failed")),
        );
        assert_eq!(failure.unwrap_err().to_string(), "pairing failed");
        Ok(())
    }
}
