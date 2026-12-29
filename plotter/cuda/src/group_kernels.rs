//! Single-member k28 group chunks. Each lane owns one fixed-size slot until
//! compaction. A zero size signals that the host must use the CPU writer.
use cuda_device::atomic::{AtomicOrdering, DeviceAtomicU32};
use cuda_device::{cuda_module, kernel, thread};

pub(super) const REGIONS: usize = 1 << 22;
const SLOT_WORDS: usize = 128;
pub(super) const SLOT_BYTES: usize = SLOT_WORDS * size_of::<u32>();
// Interleave neighboring slots so lanes writing the same word index
// can coalesce their stores even when slot sizes differ.
pub(super) const SLOT_STRIDE: usize = 32;
// radix_prefix_chunks scans four words per thread in each 256-thread block.
pub(super) const SCAN_CHUNK: usize = crate::radix_kernels::PREFIX_ITEMS;
const _: () = assert!(REGIONS * SLOT_BYTES <= u32::MAX as usize);
const SPAN_BITS: u32 = 34;
const LOW_BITS: u32 = 20;
const SYMBOLS: u32 = 178;
const TABLE_SIZE: u32 = 1 << 11;

// Each stripe holds STRIDE complete slots. A lane owns one column within
// it, with STRIDE words between successive writes to the same slot.
#[inline(always)]
fn slot_base<const STRIDE: usize>(local: usize) -> usize {
    (local / STRIDE) * (SLOT_WORDS * STRIDE) + local % STRIDE
}

#[inline(always)]
fn fragment<const WORDS: usize>(entry: [u32; WORDS]) -> u64 {
    u64::from(entry[0]) | (u64::from(entry[1]) << 32)
}

#[inline]
fn lower_bound<const WORDS: usize>(
    entries: &[[u32; WORDS]],
    mut lo: usize,
    mut hi: usize,
    region: u32,
) -> usize {
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if entries[mid][1] >> (SPAN_BITS - 32) < region {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

#[inline]
fn bounds<const WORDS: usize>(
    entries: &[[u32; WORDS]],
    count: usize,
    region: u32,
) -> (usize, usize) {
    // Both binary searches take identical steps until the first hit. Split
    // there so adjacent lanes still compute exactly the same shared boundary.
    let mut lo = 0;
    let mut hi = count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let key = entries[mid][1] >> (SPAN_BITS - 32);
        if key < region {
            lo = mid + 1;
        } else if key > region {
            hi = mid;
        } else {
            return (
                lower_bound(entries, lo, mid, region),
                lower_bound(entries, mid + 1, hi, region + 1),
            );
        }
    }
    (lo, lo)
}

struct Stream<const STRIDE: usize> {
    slot: *mut u32,
    bits: u32,
    first: u32,
    pending: u32,
}

impl<const STRIDE: usize> Stream<STRIDE> {
    // The caller supplies at most 32 bits with all higher bits clear. Keep
    // the first word in a register until the ANS byte count is known.
    #[inline(always)]
    fn put(&mut self, value: u32, width: u32) -> bool {
        let shift = self.bits & 31;
        let word = (self.bits >> 5) as usize;
        self.bits += width;
        if self.bits > SLOT_WORDS as u32 * 32 {
            return false;
        }
        let packed = u64::from(self.pending) | (u64::from(value) << shift);
        if shift + width >= 32 {
            if word == 0 {
                self.first = packed as u32;
            } else {
                unsafe { self.slot.add(word * STRIDE).write(packed as u32) };
            }
            self.pending = (packed >> 32) as u32;
        } else {
            self.pending = packed as u32;
        }
        true
    }

    #[inline(always)]
    fn suffix(&mut self, delta: u64) -> bool {
        let low = delta as u32 & ((1 << LOW_BITS) - 1);
        let mut q = (delta >> LOW_BITS) as u32 / SYMBOLS;
        if q < 12 {
            return self.put(low | (((1 << q) - 1) << LOW_BITS), LOW_BITS + q + 1);
        }
        if q >= 64 || !self.put(low, LOW_BITS) {
            return false;
        }
        if q >= 32 {
            if !self.put(u32::MAX, 32) {
                return false;
            }
            q -= 32;
        }
        self.put((1u32 << q) - 1, q + 1)
    }
}

#[inline]
fn encode<const WORDS: usize, const STRIDE: usize>(
    entries: &[[u32; WORDS]],
    count: usize,
    region: usize,
    transforms: &[[u32; 4]],
    states: &[u32],
    slot: *mut u32,
) -> u32 {
    let (first, end) = bounds(entries, count, region as u32);
    if first >= end || (region == 0 && first != 0) || (region + 1 == REGIONS && end != count) {
        return 0;
    }
    let base = (region as u64) << SPAN_BITS;
    let mut stream = Stream::<STRIDE> {
        slot,
        bits: 8,
        first: 0,
        pending: 0,
    };

    // Read backwards, encoding the difference at the first occurrence of
    // each distinct value. A fragment exactly at the region base is valid.
    let mut position = end;
    let mut current = fragment(entries[end - 1]);
    let mut a = 0;
    let mut b = 0;
    let mut symbols = 0;
    while position > first {
        position -= 1;
        let previous = if position == first {
            base
        } else {
            fragment(entries[position - 1])
        };
        if current >> SPAN_BITS != region as u64 || current < previous {
            return 0;
        }
        if current != previous || position == first {
            let symbol = ((current - previous) >> LOW_BITS) as u32 % SYMBOLS;
            let transform = transforms[symbol as usize];
            if symbols < 2 {
                let initial = transform[2];
                if !(TABLE_SIZE..TABLE_SIZE * 2).contains(&initial) {
                    return 0;
                }
                if symbols == 0 {
                    a = initial;
                } else {
                    b = initial;
                }
            } else {
                let width = a.wrapping_add(transform[0]) >> 16;
                if width > 11 || !stream.put(a & ((1 << width) - 1), width) {
                    return 0;
                }
                let index = (a >> width).wrapping_add(transform[1]);
                if index >= TABLE_SIZE {
                    return 0;
                }
                let next = states[index as usize];
                if !(TABLE_SIZE..TABLE_SIZE * 2).contains(&next) {
                    return 0;
                }
                a = b;
                b = next;
            }
            symbols += 1;
        }
        current = previous;
    }
    if symbols <= 2 {
        return 0;
    }

    // After the swaps, a is state 2 and b is state 1 for either parity.
    // Each state contributes 11 bits, followed by the stop bit and padding.
    let trailer = (a & 2047) | ((b & 2047) << 11) | (1 << 22);
    let aligned = (stream.bits + 23 + 7) & !7;
    let ans_bytes = (aligned >> 3) - 1;
    if ans_bytes > 127 || !stream.put(trailer, aligned - stream.bits) {
        return 0;
    }

    let mut previous = base;
    for (offset, &entry) in entries[first..end].iter().enumerate() {
        let current = fragment(entry);
        if (offset == 0 || current != previous) && !stream.suffix(current - previous) {
            return 0;
        }
        previous = current;
    }
    unsafe { slot.write(stream.first | ans_bytes) };
    if stream.bits & 31 != 0 {
        let word = (stream.bits >> 5) as usize;
        if word >= SLOT_WORDS {
            return 0;
        }
        unsafe { slot.add(word * STRIDE).write(stream.pending) };
    }
    stream.bits.div_ceil(8)
}

// One warp per region, with disjoint output ranges derived from verified sizes.
#[inline(always)]
fn compact<const STRIDE: usize>(
    idx: usize,
    slots: *const u8,
    offsets: &[u32],
    output: *mut u8,
    capacity: u32,
) {
    let region = idx / 32;
    if region >= REGIONS || region + 1 >= offsets.len() {
        return;
    }
    let start = offsets[region];
    let end = offsets[region + 1];
    if end > capacity || end < start || end - start > SLOT_BYTES as u32 {
        return;
    }
    let base = slot_base::<STRIDE>(region);
    let mut i = idx % 32;
    while i < (end - start) as usize {
        let word = base + (i / 4) * STRIDE;
        unsafe {
            output
                .add(start as usize + i)
                .write(slots.add(word * 4 + i % 4).read());
        }
        i += 32;
    }
}

#[cuda_module]
pub mod kernels {
    use super::*;

    // The radix kernels leave one exclusive prefix per slot, one per
    // chunk, and the total in status[1]. Include the end sentinel in the
    // same pass. All three contributions fit because each region has at
    // most SLOT_BYTES payload bytes, including across window boundaries.
    #[kernel]
    pub fn group_offsets(offsets: *mut u32, sums: &[u32], status: &[u32], count: u32, base: u32) {
        let i = thread::index_1d().get();
        if i < count as usize {
            unsafe {
                let slot = offsets.add(i);
                slot.write(base + sums[i / SCAN_CHUNK] + slot.read());
                if i == 0 {
                    offsets.add(count as usize).write(base + status[1]);
                }
            }
        }
    }

    #[kernel]
    pub fn group_compact(slots: *const u8, offsets: &[u32], output: *mut u8, capacity: u32) {
        compact::<SLOT_STRIDE>(thread::index_1d().get(), slots, offsets, output, capacity);
    }

    #[kernel]
    #[allow(clippy::too_many_arguments)]
    pub fn group_encode(
        entries: &[[u32; 4]],
        count: u32,
        window: [u32; 2],
        transforms: &[[u32; 4]],
        states: &[u32],
        output: *mut u32,
        sizes: *mut u32,
        errors: *mut u32,
    ) {
        encode_lane(
            thread::index_1d().get(),
            entries,
            count,
            window,
            transforms,
            states,
            output,
            sizes,
            errors,
        );
    }

    #[kernel]
    #[allow(clippy::too_many_arguments)]
    pub fn group_encode_packed(
        input: *const [u32; 2],
        count: u32,
        window: [u32; 2],
        transforms: &[[u32; 4]],
        states: &[u32],
        output: *mut u32,
        sizes: *mut u32,
        errors: *mut u32,
    ) {
        // Only borrow the checked fragment prefix. The slots starting at its
        // end are writable and must stay outside the shared slice.
        let entries = unsafe { core::slice::from_raw_parts(input, count as usize) };
        encode_lane(
            thread::index_1d().get(),
            entries,
            count,
            window,
            transforms,
            states,
            output,
            sizes,
            errors,
        );
    }

    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    fn encode_lane<const WORDS: usize>(
        local: usize,
        entries: &[[u32; WORDS]],
        count: u32,
        window: [u32; 2],
        transforms: &[[u32; 4]],
        states: &[u32],
        output: *mut u32,
        sizes: *mut u32,
        errors: *mut u32,
    ) {
        if local >= window[1] as usize {
            return;
        }
        let region = window[0] as usize + local;
        let size = if region >= REGIONS
            || window[1] as usize % SLOT_STRIDE != 0
            || count as usize > entries.len()
            || transforms.len() < SYMBOLS as usize
            || states.len() < TABLE_SIZE as usize
        {
            0
        } else {
            // The full stripe fits because each window holds an integral
            // number of stripes. Slot positions are local to this window.
            let slot = unsafe { output.add(slot_base::<SLOT_STRIDE>(local)) };
            encode::<WORDS, SLOT_STRIDE>(entries, count as usize, region, transforms, states, slot)
        };
        if size == 0 || size > SLOT_BYTES as u32 {
            // A failed lane still participates in the on-device scan before
            // the host reads the error flag. Never scan a stale slot size.
            unsafe { sizes.add(local).write(0) };
            unsafe { DeviceAtomicU32::from_ptr(errors) }.fetch_or(1, AtomicOrdering::Relaxed);
        } else {
            unsafe { sizes.add(local).write(size) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dg_xch_plotter::format::{group_encoding_tables, write_compact};
    use dg_xch_pos2::{compact::CompactPlot, params::ProofParams};
    use std::io::{Cursor, ErrorKind};
    use std::sync::atomic::AtomicBool;

    const GUARD: u32 = 0xdead_beef;

    fn entries(values: &[u64]) -> Vec<[u32; 4]> {
        values
            .iter()
            .map(|&v| [v as u32, (v >> 32) as u32, 0, 0])
            .collect()
    }

    fn region_bytes<const WORDS: usize>(
        input: &[[u32; WORDS]],
        region: usize,
        transforms: &[[u32; 4]],
        states: &[u32],
    ) -> Vec<u8> {
        let mut slot = [GUARD; SLOT_WORDS + 2];
        let size = encode::<WORDS, 1>(
            input,
            input.len(),
            region,
            transforms,
            states,
            slot[1..].as_mut_ptr(),
        ) as usize;
        assert_eq!(slot[0], GUARD);
        assert_eq!(slot[SLOT_WORDS + 1], GUARD);
        assert!(size <= SLOT_WORDS * 4);
        slot[1..]
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .take(size)
            .collect()
    }

    #[test]
    #[ignore = "requires an explicitly selected CUDA device"]
    fn group_transfer_packed_preserves_prefix_and_slot_guards() -> Result<(), std::io::Error> {
        use crate::gpu_error;
        use cuda_core::{CudaContext, DeviceBuffer, simt::LaunchConfig};
        use std::io::Error;

        let ordinal = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(Error::other)?
            .parse::<usize>()
            .map_err(Error::other)?;
        let context = CudaContext::new(ordinal).map_err(gpu_error)?;
        let stream = context.default_stream();
        let base = 1u64 << SPAN_BITS;
        // Cross at least one stripe boundary. Vary region lengths, include
        // duplicates, and keep the fragment prefix only u64-aligned.
        const COUNT: usize = 64;
        let mut fragments = vec![0, 1, 1, 5, 8, base, base + 1, base + 12, base + 17];
        for region in 2..COUNT as u64 {
            for i in 0..2 * (region % 31 + 2) {
                fragments.push(region * base + i * 8_718_391);
            }
        }
        let prefix = fragments.len() * 2;
        let mut words = vec![GUARD; prefix + COUNT * SLOT_WORDS + 1];
        words[..prefix].copy_from_slice(bytemuck::cast_slice(&fragments));
        let input = DeviceBuffer::from_host(&stream, &words).map_err(gpu_error)?;
        let slots = input.cu_deviceptr() + size_of_val(fragments.as_slice()) as u64;
        let sizes = DeviceBuffer::<u32>::zeroed(&stream, COUNT).map_err(gpu_error)?;
        let errors = DeviceBuffer::<u32>::zeroed(&stream, 1).map_err(gpu_error)?;
        let (transforms, states) = group_encoding_tables()?;
        let tables = DeviceBuffer::from_host(&stream, &transforms).map_err(gpu_error)?;
        let transitions = DeviceBuffer::from_host(&stream, &states).map_err(gpu_error)?;
        let encoder = kernels::load(&context).map_err(gpu_error)?;
        unsafe {
            encoder.group_encode_packed(
                &stream,
                LaunchConfig::for_num_elems(COUNT as u32),
                input.cu_deviceptr() as *const [u32; 2],
                fragments.len() as u32,
                [0, COUNT as u32],
                &tables,
                &transitions,
                slots as *mut u32,
                sizes.cu_deviceptr() as *mut u32,
                errors.cu_deviceptr() as *mut u32,
            )
        }
        .map_err(gpu_error)?;
        assert_eq!(errors.to_host_vec(&stream).map_err(gpu_error)?, [0]);
        let sizes = sizes.to_host_vec(&stream).map_err(gpu_error)?;
        let actual = input.to_host_vec(&stream).map_err(gpu_error)?;
        assert_eq!(actual[..prefix], words[..prefix]);
        assert_eq!(actual.last(), Some(&GUARD));
        let expanded = entries(&fragments);
        let mut directory = vec![0u32];
        let mut payload = Vec::new();
        for (region, &size) in sizes.iter().enumerate() {
            let expected = region_bytes(&expanded, region, &transforms, &states);
            assert!(!expected.is_empty());
            assert_eq!(size as usize, expected.len());
            payload.extend_from_slice(&expected);
            directory.push(payload.len() as u32);
            let last = slot_base::<SLOT_STRIDE>(region) + (SLOT_WORDS - 1) * SLOT_STRIDE;
            assert_eq!(actual[prefix + last], GUARD);
        }
        let offsets = DeviceBuffer::from_host(&stream, &directory).map_err(gpu_error)?;
        let output = DeviceBuffer::from_host(&stream, &vec![0xa5u8; payload.len() + 2])
            .map_err(gpu_error)?;
        unsafe {
            encoder.group_compact(
                &stream,
                LaunchConfig::for_num_elems((COUNT * 32) as u32),
                slots as *const u8,
                &offsets,
                (output.cu_deviceptr() + 1) as *mut u8,
                payload.len() as u32,
            )
        }
        .map_err(gpu_error)?;
        let actual = output.to_host_vec(&stream).map_err(gpu_error)?;
        assert_eq!(actual.first(), Some(&0xa5));
        assert_eq!(actual.last(), Some(&0xa5));
        assert_eq!(actual[1..=payload.len()], payload);
        context.check_err().map_err(gpu_error)
    }

    #[test]
    fn interleaved_slot_bytes_round_trip_across_stripes() {
        let count = 2 * SLOT_STRIDE;
        let mut slots = vec![0u32; count * SLOT_WORDS];
        let mut offsets = vec![0u32];
        let mut expected = Vec::new();
        for region in 0..count {
            let size = SLOT_BYTES - region % 4;
            let base = slot_base::<SLOT_STRIDE>(region);
            let mut stream = Stream::<SLOT_STRIDE> {
                slot: slots.as_mut_ptr().wrapping_add(base),
                bits: 0,
                first: 0,
                pending: 0,
            };
            for i in 0..SLOT_WORDS {
                let value = (region * SLOT_WORDS + i) as u32;
                assert!(stream.put(value, 32));
                expected.extend_from_slice(&value.to_le_bytes());
            }
            assert!(!stream.put(1, 1));
            slots[base] = stream.first;
            expected.truncate(expected.len() - (SLOT_BYTES - size));
            offsets.push(expected.len() as u32);
        }
        let mut actual = vec![0x5a; expected.len() + 1];
        for idx in 0..count * 32 {
            compact::<SLOT_STRIDE>(
                idx,
                slots.as_ptr().cast(),
                &offsets,
                actual.as_mut_ptr(),
                expected.len() as u32,
            );
        }
        assert_eq!(actual.pop(), Some(0x5a));
        assert_eq!(actual, expected);
    }

    #[test]
    fn compact_window_writes_at_absolute_offsets() {
        let mut slots = [0u8; 2 * SLOT_BYTES];
        slots[..2].copy_from_slice(&[1, 2]);
        slots[SLOT_BYTES..SLOT_BYTES + 3].copy_from_slice(&[3, 4, 5]);
        let mut output = [0xaa; 10];
        for index in 0..64 {
            compact::<1>(index, slots.as_ptr(), &[4, 6, 9], output.as_mut_ptr(), 9);
        }
        assert_eq!(output, [0xaa, 0xaa, 0xaa, 0xaa, 1, 2, 3, 4, 5, 0xaa]);
    }

    #[test]
    fn k28_compaction_respects_slot_width_and_output_bounds() {
        let mut slots = vec![0x11; SLOT_BYTES * 2];
        slots[SLOT_BYTES..].fill(0x22);
        let bytes = SLOT_BYTES + 7;
        let mut output = vec![0x33; bytes + 2];
        let offsets = [0, 7, bytes as u32];
        for idx in 0..64 {
            compact::<1>(
                idx,
                slots.as_ptr(),
                &offsets,
                output[1..].as_mut_ptr(),
                bytes as u32,
            );
        }
        assert_eq!(output[0], 0x33);
        assert_eq!(output[bytes + 1], 0x33);
        assert_eq!(&output[1..8], &[0x11; 7]);
        assert!(output[8..=bytes].iter().all(|v| *v == 0x22));
        for invalid in [[0, SLOT_BYTES as u32 + 1], [2, 1], [0, 7]] {
            compact::<1>(0, slots.as_ptr(), &invalid, output.as_mut_ptr(), 6);
            assert_eq!(output[0], 0x33);
        }
    }

    #[test]
    fn k28_group_regions_match_canonical_cpu_bytes() {
        let mut fragments = Vec::new();
        for region in 0..4096u64 {
            let base = region << SPAN_BITS;
            if region < 64 {
                // Every supported quotient, duplicate base and interior values,
                // maximum low bits and high symbol, odd and even symbol counts.
                let value = base + (((region + 1) * 178) << 20) - 1;
                fragments.extend([base, base, value, value, value + 1]);
                if region % 2 != 0 {
                    fragments.push(value + 2);
                }
            } else if (192..224).contains(&region) {
                // Grow an identical-symbol stream past the one-byte ANS limit.
                for i in 1..=120 + region - 192 {
                    fragments.push(base + ((i * 100) << 20));
                }
            } else {
                let count = if region < 192 { 3 + region % 110 } else { 64 };
                for i in 0..count {
                    let value = base + i * ((1 << 34) / count) + ((region + i * 7919) & 0xfffff);
                    fragments.push(value);
                }
            }
        }

        // Capture just the start of a canonical k28 plot. A full first batch
        // flushes into this bounded cursor before the writer needs more data.
        let cancelled = AtomicBool::new(false);
        let params = ProofParams::for_group([42; 32].into(), 0, 0, 28, 2).unwrap();
        let counts = [1 << 28, 0, 0, fragments.len()];
        let plot =
            CompactPlot::from_sorted_fragments(params, fragments, counts, &cancelled).unwrap();
        let mut cpu = vec![0; 128 * 1024];
        let mut output = Cursor::new(cpu.as_mut_slice());
        let error = write_compact(&mut output, &plot, 0, 0, &[0; 112], &cancelled).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::WriteZero);
        let mut payload = &cpu[51 + 112..];
        let (transforms, states) = group_encoding_tables().unwrap();
        let input = entries(plot.fragments());
        let packed = input.iter().map(|v| [v[0], v[1]]).collect::<Vec<_>>();
        let mut first = 0;
        let mut saw_limit = false;
        let mut saw_overflow = false;
        for region in 0..224 {
            let base = (region as u64) << SPAN_BITS;
            let end = plot.fragments().partition_point(|v| *v < base + (1 << 34));
            assert_eq!(bounds(&input, input.len(), region as u32), (first, end));
            let mut previous = base;
            let mut suffix_bits = 0usize;
            for &value in &plot.fragments()[first..end] {
                if value != previous || suffix_bits == 0 {
                    suffix_bits += 21 + ((value - previous) / (178 << 20)) as usize;
                    previous = value;
                }
            }
            let (prefix, ans) = if payload[0] < 128 {
                (1, usize::from(payload[0]))
            } else {
                (
                    2,
                    usize::from(payload[0] & 127) | (usize::from(payload[1]) << 7),
                )
            };
            let size = prefix + ans + suffix_bits.div_ceil(8);
            let actual = region_bytes(&input, region, &transforms, &states);
            assert_eq!(
                region_bytes(&packed, region, &transforms, &states),
                actual,
                "packed region {region}"
            );
            if ans <= 127 && size <= 512 {
                saw_limit |= ans == 127;
                assert_eq!(actual, payload[..size], "region {region}");
            } else {
                saw_overflow |= ans > 127 && size <= 512;
                assert!(actual.is_empty(), "region {region}");
            }
            payload = &payload[size..];
            first = end;
        }
        assert!(saw_limit && saw_overflow);
    }

    #[test]
    fn k28_group_encoder_checks_final_boundary_and_invalid_fragments() {
        let (transforms, states) = group_encoding_tables().unwrap();
        let bytes =
            |values: &[u64], region| region_bytes(&entries(values), region, &transforms, &states);
        let limit = 1u64 << 56;
        let span = 1u64 << 34;
        let last = [limit - span, limit - span / 2, limit - 1];
        let first = bytes(&[0, span / 2, span - 1], 0);
        assert!(!first.is_empty());
        assert_eq!(bytes(&last, REGIONS - 1), first);
        assert!(bytes(&[last[0], last[1], last[2], limit], REGIONS - 1).is_empty());
        assert!(bytes(&[], 0).is_empty());
        assert!(bytes(&[0, 1, 1, 1], 0).is_empty());
        assert!(bytes(&[0, 2, 1, 3], 0).is_empty());
        assert!(bytes(&[0, 1, 1 + ((178 * 64) << 20)], 0).is_empty());
        assert!(bytes(&[0, 1, 2, 2 * span], 1).is_empty());
    }

    #[test]
    fn k28_group_slot_accepts_last_bit_and_rejects_overrun() {
        let mut slot = [GUARD; SLOT_WORDS + 1];
        let mut stream = Stream::<1> {
            slot: slot.as_mut_ptr(),
            bits: 4095,
            first: 0,
            pending: 0,
        };
        assert!(stream.put(1, 1));
        assert_eq!(slot[SLOT_WORDS - 1], 1 << 31);
        assert!(!stream.put(1, 1));
        assert_eq!(slot[SLOT_WORDS], GUARD);
    }
}
