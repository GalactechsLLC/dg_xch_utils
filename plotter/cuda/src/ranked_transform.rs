//! Rank complete k28 tables on CUDA. The host-writer path transfers every
//! ranked word. The region path deduplicates and compresses on the device.
use crate::{
    gpu_error,
    packing::wait,
    ranked_kernels::{CUTS, LIMIT, REGIONS, SLOT, TERMINAL_TAG, WORDS, kernels},
};
use cuda_core::simt::LaunchConfig;
use cuda_core::{CudaContext, CudaStream, DeviceBuffer, IntoResult};
use dg_xch_plotter::packed;
use dg_xch_pos2::{
    ProofParams,
    compute::{allocate, check_cancelled, config},
};
use rayon::iter::{IndexedParallelIterator, repeat_n};
use std::io::{Error, ErrorKind, Result};
use std::sync::{Arc, atomic::AtomicBool};

const MAP_BYTES: usize = WORDS * size_of::<u32>();
const BATCH: usize = 1 << 23;
const THREADS: u32 = 256;
const _: () = assert!(REGIONS == 1 << (28 - packed::RANKED_BITS));

fn launch(threads: u32) -> LaunchConfig {
    LaunchConfig {
        grid_dim: (threads.div_ceil(THREADS), 1, 1),
        block_dim: (THREADS, 1, 1),
        shared_mem_bytes: 0,
    }
}

struct Table<'a> {
    context: &'a Arc<CudaContext>,
    stream: &'a Arc<CudaStream>,
    entries: &'a DeviceBuffer<[u32; 4]>,
    count: usize,
    keys: [[u32; 4]; 4],
    cancelled: &'a AtomicBool,
}

impl<'a> Table<'a> {
    fn new(
        context: &'a Arc<CudaContext>,
        stream: &'a Arc<CudaStream>,
        entries: &'a DeviceBuffer<[u32; 4]>,
        count: usize,
        params: &ProofParams,
        cancelled: &'a AtomicBool,
    ) -> Result<Self> {
        check_cancelled(cancelled)?;
        if params.k() != 28 || params.group_id().is_none() || !cfg!(target_endian = "little") {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "CUDA ranked encoding requires a grouped k28 plot on a little-endian host",
            ));
        }
        if !Arc::ptr_eq(context, stream.context())
            || !Arc::ptr_eq(context, entries.context())
            || count == 0
            || count > entries.len()
            || count > u32::MAX as usize
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "invalid CUDA ranked input",
            ));
        }
        context.bind_to_thread().map_err(gpu_error)?;
        context.check_err().map_err(gpu_error)?;
        Ok(Self {
            context,
            stream,
            entries,
            count,
            keys: config(params).fragment_keys,
            cancelled,
        })
    }

    // With a host destination reuse one batch. Otherwise keep all words
    // on the device, writing consecutive, disjoint batches into the table.
    fn rank(
        &self,
        module: &kernels::LoadedModule,
        output: &mut DeviceBuffer<u64>,
        bytes: &mut [u8],
        mut host: Option<&mut [u64]>,
    ) -> Result<()> {
        let stream = self.stream;
        let batch = self.count.min(BATCH);
        let capacity = if host.is_some() { batch } else { self.count };
        if output.len() != capacity || bytes.len() != MAP_BYTES {
            return Err(Error::other("invalid CUDA ranked workspace"));
        }
        check_cancelled(self.cancelled)?;
        let bitmap = DeviceBuffer::<u32>::zeroed(stream, WORDS).map_err(gpu_error)?;
        let errors = DeviceBuffer::<u32>::zeroed(stream, 1).map_err(gpu_error)?;
        // The mark pass validates the full sorted prefix before any code is
        // produced. Each bit is an atomic OR into the zeroed 2^28-bit map.
        unsafe {
            module.ranked_mark(
                stream,
                launch(self.count as u32),
                self.entries,
                self.count as u32,
                self.keys,
                bitmap.cu_deviceptr() as *mut u32,
                errors.cu_deviceptr() as *mut u32,
            )
        }
        .map_err(gpu_error)?;
        wait(self.context, stream, self.cancelled)?;
        let mut status = [0];
        errors
            .copy_to_host(stream, &mut status)
            .map_err(gpu_error)?;
        if status[0] != 0 {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "CUDA ranked fragments are unsorted or exceed 56 bits",
            ));
        }
        // The map's little-endian words already have the required bit order.
        unsafe {
            cuda_core::sys::cuMemcpyDtoH_v2(
                bytes.as_mut_ptr().cast(),
                bitmap.cu_deviceptr(),
                MAP_BYTES,
            )
        }
        .result()
        .map_err(gpu_error)?;
        for start in (0..self.count).step_by(batch) {
            check_cancelled(self.cancelled)?;
            let len = (self.count - start).min(batch);
            let offset = if host.is_some() { 0 } else { start };
            let destination = output
                .cu_deviceptr()
                .checked_add((offset * size_of::<u64>()) as u64)
                .ok_or_else(|| Error::other("CUDA ranked buffer offset overflow"))?;
            // Each warp owns one output element. The final warp always
            // writes within the actual count, including a short last batch.
            unsafe {
                module.ranked_codes(
                    stream,
                    launch(len as u32 * 32),
                    self.entries,
                    start as u32,
                    len as u32,
                    self.keys,
                    &bitmap,
                    destination as *mut u64,
                    errors.cu_deviceptr() as *mut u32,
                )
            }
            .map_err(gpu_error)?;
            // All device ranges are disjoint. Synchronizing every batch is
            // needed only when we reuse the buffer for a host copy.
            if host.is_some() || start + len == self.count || (start / batch + 1).is_multiple_of(4)
            {
                wait(self.context, stream, self.cancelled)?;
            }
            if let Some(codes) = host.as_deref_mut() {
                let chunk = &mut codes[start..start + len];
                // Copy synchronously before reusing this device batch.
                unsafe {
                    cuda_core::sys::cuMemcpyDtoH_v2(
                        chunk.as_mut_ptr().cast(),
                        destination,
                        size_of_val(chunk),
                    )
                }
                .result()
                .map_err(gpu_error)?;
            }
        }
        errors
            .copy_to_host(stream, &mut status)
            .map_err(gpu_error)?;
        if status[0] != 0 {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "CUDA ranked alphabet omitted the input symbol",
            ));
        }
        drop((bitmap, errors));
        self.context.check_err().map_err(gpu_error)?;
        check_cancelled(self.cancelled)
    }
}

/// The budget includes the resident table, both bitmap copies, the full
/// host result and one reusable batch of device codes. No host encoder runs.
pub(super) fn encode(
    context: &Arc<CudaContext>,
    stream: &Arc<CudaStream>,
    entries: &DeviceBuffer<[u32; 4]>,
    count: usize,
    params: &ProofParams,
    memory_bytes: u64,
    cancelled: &AtomicBool,
) -> Result<(Vec<u8>, Vec<u64>)> {
    let table = Table::new(context, stream, entries, count, params, cancelled)?;
    let batch = BATCH.min(count);
    let device_bytes = MAP_BYTES + batch * size_of::<u64>() + size_of::<u32>();
    let host_budget = memory_bytes
        .saturating_sub(entries.num_bytes() as u64)
        .saturating_sub(device_bytes as u64);
    let check_budget = |bytes: usize, records: usize| {
        if bytes as u64 + records as u64 * size_of::<u64>() as u64 > host_budget {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "insufficient memory budget for CUDA ranked encoding",
            ));
        }
        Ok(())
    };
    check_budget(MAP_BYTES, count)?;
    let module = kernels::load(context).map_err(gpu_error)?;
    let mut output = DeviceBuffer::<u64>::zeroed(stream, batch).map_err(gpu_error)?;
    let mut bytes = allocate::<u8>(MAP_BYTES)?;
    let mut codes = allocate::<u64>(count)?;
    check_budget(bytes.capacity(), codes.capacity())?;
    bytes.resize(MAP_BYTES, 0);
    repeat_n(0u64, count)
        .with_min_len(1 << 18)
        .collect_into_vec(&mut codes);
    table.rank(&module, &mut output, &mut bytes, Some(&mut codes))?;
    drop(output);
    context.check_err().map_err(gpu_error)?;
    check_cancelled(cancelled)?;
    Ok((bytes, codes))
}

pub(super) struct EncodedRegions {
    pub bitmap: Vec<u8>,
    pub tokens: Vec<u32>,
    pub payload: Vec<u8>,
}

fn scan(
    tokens: &[u32],
    count: usize,
    rectangles: bool,
    cancelled: &AtomicBool,
) -> Result<Option<Vec<u32>>> {
    let mut offsets = allocate(tokens.len() + 1)?;
    let mut end = 0u32;
    let mut distinct = 0;
    for (i, &token) in tokens.iter().enumerate() {
        if i % 65536 == 0 {
            check_cancelled(cancelled)?;
        }
        if token == 0 {
            return Ok(None);
        }
        let (n, len) = if rectangles {
            (((token >> 12) & 0x7ff) as usize, token & 0xfff)
        } else {
            ((token >> 16) as usize, token & 65535)
        };
        // A tagged slot includes the terminal byte, but the compact payload
        // excludes it. Validate the full slot before advancing by the prefix.
        if (token & TERMINAL_TAG != 0) != rectangles
            || !(1..=LIMIT).contains(&n)
            || len == 0
            || len as usize + usize::from(rectangles) > SLOT.min(8 * n)
        {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "invalid CUDA ranked region token",
            ));
        }
        distinct += n;
        offsets.push(end);
        end = end
            .checked_add(len)
            .ok_or_else(|| Error::other("CUDA ranked payload overflow"))?;
    }
    if distinct > count {
        return Err(Error::other("ranked output exceeds its input count"));
    }
    offsets.push(end);
    Ok(Some(offsets))
}

fn device_space(bytes: u64) -> Result<bool> {
    let mut available = 0;
    let mut total = 0;
    unsafe { cuda_core::sys::cuMemGetInfo_v2(&mut available, &mut total) }
        .result()
        .map_err(gpu_error)?;
    Ok(available as u64 >= bytes + (64 << 20))
}

/// Return None for a workspace or region outside the CUDA encoder's limits.
/// The immutable resident entries remain available to the streaming ranker.
#[allow(clippy::too_many_arguments)]
pub(super) fn encode_regions(
    context: &Arc<CudaContext>,
    stream: &Arc<CudaStream>,
    entries: &DeviceBuffer<[u32; 4]>,
    count: usize,
    params: &ProofParams,
    rectangles: bool,
    memory_bytes: u64,
    cancelled: &AtomicBool,
) -> Result<Option<EncodedRegions>> {
    let table = Table::new(context, stream, entries, count, params, cancelled)?;
    // Reserve both bitmap copies, host and device tokens, scans, the shared
    // probability model and launch scratch. The large buffers live in pairs:
    // words + slots, slots + compact output, device output + host output.
    const SLOTS: usize = REGIONS * SLOT;
    let budget = memory_bytes
        .saturating_sub(entries.num_bytes() as u64)
        .saturating_sub(128 << 20);
    let work = SLOTS as u64 + count as u64 * size_of::<u64>() as u64;
    if count < REGIONS || work > budget || !device_space(work)? {
        return Ok(None);
    }
    let module = kernels::load(context).map_err(gpu_error)?;
    let mut bitmap = allocate(MAP_BYTES)?;
    bitmap.resize(MAP_BYTES, 0);
    let mut words = DeviceBuffer::<u64>::zeroed(stream, count).map_err(gpu_error)?;
    table.rank(&module, &mut words, &mut bitmap, None)?;

    // The indexed model contains all binary split rows through count 2048.
    // Only upload the prefix ending at the largest accelerated ranked row.
    let (_, cuts) = packed::indexed_encoding_tables();
    let cuts = DeviceBuffer::from_host(stream, &cuts[..CUTS]).map_err(gpu_error)?;
    let slots = DeviceBuffer::<u8>::zeroed(stream, SLOTS).map_err(gpu_error)?;
    let directory = DeviceBuffer::<u32>::zeroed(stream, REGIONS).map_err(gpu_error)?;
    check_cancelled(cancelled)?;
    // One lane per fixed slot. Table::rank initialized exactly count words.
    unsafe {
        module.ranked_regions(
            stream,
            launch(REGIONS as u32),
            entries,
            count as u32,
            words.cu_deviceptr() as *mut u64,
            &cuts,
            slots.cu_deviceptr() as *mut u8,
            directory.cu_deviceptr() as *mut u32,
            u32::from(rectangles),
        )
    }
    .map_err(gpu_error)?;
    wait(context, stream, cancelled)?;
    let mut tokens = allocate(REGIONS)?;
    tokens.resize(REGIONS, 0);
    directory
        .copy_to_host(stream, &mut tokens)
        .map_err(gpu_error)?;
    drop((words, cuts, directory));
    context.check_err().map_err(gpu_error)?;
    let Some(offsets) = scan(&tokens, count, rectangles, cancelled)? else {
        return Ok(None);
    };
    let bytes = offsets[REGIONS];
    if SLOTS as u64 + u64::from(bytes) > budget || !device_space(u64::from(bytes))? {
        return Ok(None);
    }
    check_cancelled(cancelled)?;
    let ranges = DeviceBuffer::from_host(stream, &offsets).map_err(gpu_error)?;
    let compact = DeviceBuffer::<u8>::zeroed(stream, bytes as usize).map_err(gpu_error)?;
    let errors = DeviceBuffer::<u32>::zeroed(stream, 1).map_err(gpu_error)?;
    // The scan checked every length, making all destination spans disjoint.
    unsafe {
        module.ranked_compact(
            stream,
            launch(REGIONS as u32 * 32),
            slots.cu_deviceptr() as *const u8,
            &ranges,
            compact.cu_deviceptr() as *mut u8,
            bytes,
            errors.cu_deviceptr() as *mut u32,
        )
    }
    .map_err(gpu_error)?;
    wait(context, stream, cancelled)?;
    let mut status = [0];
    errors
        .copy_to_host(stream, &mut status)
        .map_err(gpu_error)?;
    if status[0] != 0 {
        return Err(Error::other("inconsistent CUDA ranked region boundaries"));
    }
    drop((slots, ranges, offsets, errors));
    context.check_err().map_err(gpu_error)?;
    check_cancelled(cancelled)?;
    let mut payload = allocate(bytes as usize)?;
    if payload.capacity() as u64 + u64::from(bytes) > budget {
        return Ok(None);
    }
    repeat_n(0u8, bytes as usize)
        .with_min_len(2 << 20)
        .collect_into_vec(&mut payload);
    check_cancelled(cancelled)?;
    compact
        .copy_to_host(stream, &mut payload)
        .map_err(gpu_error)?;
    drop(compact);
    context.check_err().map_err(gpu_error)?;
    check_cancelled(cancelled)?;
    Ok(Some(EncodedRegions {
        bitmap,
        tokens,
        payload,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ranked_kernels::{code, decode};
    use dg_xch_pos2::{ProofCore, ProofFragmentCodec};

    const MASK: u64 = (1 << 28) - 1;

    fn fixture(codec: &ProofFragmentCodec) -> Vec<u64> {
        let mut values = vec![0, 0, 32, 63, (1 << 56) - 1];
        // Exercise the boundary between both ballots, all 64 ranks, repeats
        // and the first and last bits of the occupancy bitmap.
        values.extend((0u64..64).map(|i| (0x1234_5678_9abc << 6) | i));
        for field in [0, 7, 8, 31, 32, MASK] {
            values.push(codec.encode_bits((field << 28) | (MASK - field)));
        }
        values.sort_unstable();
        values
    }

    #[test]
    fn ranked_fields_and_symbols_match_group_codec() -> Result<()> {
        for index in [0, 17] {
            let params = ProofParams::for_group([0x6c; 32].into(), index, 5, 28, 2)?;
            let keys = config(&params).fragment_keys;
            let codec = ProofCore::new(params)?.fragment_codec;
            for value in fixture(&codec) {
                let (high, low) = decode(value, &keys);
                assert_eq!(
                    (u64::from(high) << 28) | u64::from(low),
                    codec.decode(value)
                );
                let symbol = value & 63;
                let prefix = (value >> 6) << 12;
                assert_eq!(code(value, 0), None);
                assert_eq!(code(value, 1 << symbol), Some(prefix));
                assert_eq!(code(value, u64::MAX), Some(prefix | (63 << 6) | symbol));
            }
        }
        let sparse = (1 << 63) | (1 << 32) | (1 << 31) | 1;
        assert_eq!(code(32, sparse), Some((3 << 6) | 2));
        assert_eq!(code(33, sparse), None);
        Ok(())
    }

    #[test]
    #[ignore = "requires DGX_CUDA_TEST_DEVICE and a hardware CUDA GPU"]
    fn ranked_cuda_matches_public_codec() -> Result<()> {
        let device = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(Error::other)?
            .parse::<usize>()
            .map_err(Error::other)?;
        let context = CudaContext::new(device).map_err(gpu_error)?;
        let stream = context.default_stream();
        let params = ProofParams::for_group([0x5b; 32].into(), 3, 9, 28, 2)?;
        let codec = ProofCore::new(params.clone())?.fragment_codec;
        let values = fixture(&codec);
        let mut records: Vec<_> = values
            .iter()
            .map(|&v| [v as u32, (v >> 32) as u32, 0, 0])
            .collect();
        // Padding outside the supplied count must have no effect.
        records.push([0; 4]);
        let run = |input: &[[u32; 4]], count, budget, cancelled| {
            let entries = DeviceBuffer::from_host(&stream, input).map_err(gpu_error)?;
            encode(
                &context,
                &stream,
                &entries,
                count,
                &params,
                budget,
                &AtomicBool::new(cancelled),
            )
        };
        let count = values.len();
        let budget = 128 << 20;
        assert_eq!(
            run(&records, count, budget, true).unwrap_err().kind(),
            ErrorKind::Interrupted
        );
        assert_eq!(
            run(&records, count, 1, false).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
        for invalid in [[0; 4], [u32::MAX; 4]] {
            records[count] = invalid;
            assert_eq!(
                run(&records, count + 1, budget, false).unwrap_err().kind(),
                ErrorKind::InvalidData
            );
        }
        let (bitmap, codes) = run(&records, count, budget, false)?;
        let mut expected = vec![0u8; MAP_BYTES];
        for &v in &values {
            let decoded = codec.decode(v);
            for field in [decoded >> 28, decoded & MASK] {
                expected[(field / 8) as usize] |= 1 << (field % 8);
            }
        }
        assert!(bitmap == expected);
        let present = |field: u64| expected[(field / 8) as usize] & (1 << (field % 8)) != 0;
        assert_eq!(codes.len(), count);
        for (&value, packed) in values.iter().zip(codes) {
            let alphabet: Vec<_> = (0u64..64)
                .filter(|&j| {
                    let decoded = codec.decode((value & !63) | j);
                    present(decoded >> 28) && present(decoded & MASK)
                })
                .collect();
            assert_eq!(packed >> 12, value >> 6);
            assert_eq!(((packed >> 6) & 63) + 1, alphabet.len() as u64);
            assert_eq!(alphabet[(packed & 63) as usize], value & 63);
        }
        Ok(())
    }

    #[test]
    fn ranked_scan_rejects_bad_tokens_and_excess_counts() -> Result<()> {
        let cancel = AtomicBool::new(false);
        let tokens = [0x1_0004, 0x2_0008, 0x100_0400];
        assert_eq!(
            scan(&tokens, 259, false, &cancel)?,
            Some(vec![0, 4, 12, 1036])
        );
        assert!(scan(&tokens, 258, false, &cancel).is_err());
        assert!(scan(&tokens, 259, true, &cancel).is_err());
        for token in [1, 0x1_0000, 0x1_0009, 0x100_0401, 0x101_0001, u32::MAX] {
            assert!(scan(&[token], 300, false, &cancel).is_err());
        }
        assert!(scan(&[0], 1, false, &cancel)?.is_none());
        assert_eq!(
            scan(&tokens, 259, false, &AtomicBool::new(true))
                .unwrap_err()
                .kind(),
            ErrorKind::Interrupted
        );
        Ok(())
    }

    #[test]
    fn rectangle_scan_bounds_full_slots_and_copies_only_prefixes() -> Result<()> {
        let cancel = AtomicBool::new(false);
        // Terminal bytes 0, 128 and 255. The final slot is exactly full.
        let tokens = [0x8000_1007, 0xc000_2008, 0xff90_03ff];
        assert_eq!(
            scan(&tokens, 259, true, &cancel)?,
            Some(vec![0, 7, 15, 1038])
        );
        assert!(scan(&tokens, 258, true, &cancel).is_err());
        assert!(scan(&tokens, 259, false, &cancel).is_err());
        assert!(scan(&[0], 1, true, &cancel)?.is_none());
        for token in [
            0x0000_1001,
            0x8000_0001,
            0x8000_1000,
            0x8000_1008,
            0x8010_0400,
            0x8010_1001,
            u32::MAX,
        ] {
            assert!(scan(&[token], 300, true, &cancel).is_err());
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires DGX_CUDA_TEST_DEVICE and 3 GiB of available GPU memory"]
    fn ranked_regions_match_cpu_writer_byte_for_byte() -> Result<()> {
        compare_regions(false)
    }

    #[test]
    #[ignore = "requires DGX_CUDA_TEST_DEVICE and 3 GiB of available GPU memory"]
    fn rectangle_regions_match_cpu_writer_byte_for_byte() -> Result<()> {
        compare_regions(true)
    }

    fn compare_regions(rectangles: bool) -> Result<()> {
        use packed::{RankedMember, RectangleTable, write_ranked_group, write_rectangle_group};
        use std::io::Cursor;

        let device = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(Error::other)?
            .parse::<usize>()
            .map_err(Error::other)?;
        let context = CudaContext::new(device).map_err(gpu_error)?;
        let stream = context.default_stream();
        let params = ProofParams::for_group([0x5b; 32].into(), 0, 9, 28, 2)?;
        let cancel = AtomicBool::new(false);
        // A complete k28 directory, with one record in most half-regions. Include
        // identical fragments, repeated high coordinates, a full 256-item
        // region, and singleton endpoints on both sides of a boundary.
        let mut input = Vec::with_capacity(2 * REGIONS + 512);
        let mut push = |v: u64| input.push([v as u32, (v >> 32) as u32, 0, 0]);
        for j in 0..64 {
            push(j);
            push(j);
        }
        push(1 << 34);
        let mask = (1u64 << 35) - 1;
        for j in 0..256 {
            push((1 << 35) + j * mask / 255);
        }
        for i in 2..REGIONS as u64 {
            let offset = match i {
                2 => mask,
                3 => 0,
                _ => (i * 0x9e37_79b9) & mask,
            };
            push((i << 35) | (offset & (mask >> 1)));
            push((i << 35) | offset | (1 << 34));
        }
        let count = input.len();
        let entries = DeviceBuffer::from_host(&stream, &input).map_err(gpu_error)?;
        drop(input);
        let run = |memory| {
            encode_regions(
                &context, &stream, &entries, count, &params, rectangles, memory, &cancel,
            )
        };
        assert!(run(1 << 30)?.is_none());
        let result = run(3 << 30)?.ok_or_else(|| Error::other("CUDA regions unavailable"))?;
        let size = |token: u32| {
            if rectangles {
                assert_ne!(token & TERMINAL_TAG, 0);
                (token >> 12) & 0x7ff
            } else {
                token >> 16
            }
        };
        assert_eq!(size(result.tokens[0]), 65);
        assert_eq!(size(result.tokens[1]), LIMIT as u32);
        let (bitmap, words) = encode(
            &context,
            &stream,
            &entries,
            count,
            &params,
            3 << 30,
            &cancel,
        )?;
        let write = |member| -> Result<Vec<u8>> {
            let mut file = Cursor::new(Vec::with_capacity(48 << 20));
            let mut member = Some(member);
            if rectangles {
                write_rectangle_group(&mut file, &params, 9, 1, &[0; 112], &cancel, |p| {
                    let table = RectangleTable::from_candidates(&p, Vec::new(), &cancel)?;
                    Ok((table, member.take().unwrap()))
                })?;
            } else {
                write_ranked_group(&mut file, &params, 9, 1, &[0; 112], &cancel, |_| {
                    Ok(member.take().unwrap())
                })?;
            }
            Ok(file.into_inner())
        };
        let expected = write(RankedMember::Encoded {
            params: params.clone(),
            bitmap,
            words,
        })?;
        let actual = write(RankedMember::Regions {
            params: params.clone(),
            bitmap: result.bitmap,
            tokens: result.tokens,
            payload: result.payload,
        })?;
        assert_eq!(actual.len(), expected.len());
        assert_eq!(actual.iter().zip(&expected).position(|(a, b)| a != b), None);
        Ok(())
    }
}
