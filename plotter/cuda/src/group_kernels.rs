//! Single-member k28 group chunks. Each lane owns one fixed-size slot until
//! compaction. A zero size signals that the host must use the CPU writer.
use cuda_device::atomic::{AtomicOrdering, DeviceAtomicU32};
use cuda_device::{cuda_module, kernel, thread};

#[path = "indexed_kernels.rs"]
pub(super) mod indexed;

pub(super) const REGIONS: usize = 1 << 22;
const SLOT_WORDS: usize = 128;
pub(super) const SLOT_BYTES: usize = SLOT_WORDS * size_of::<u32>();
const SPAN_BITS: u32 = 34;
// Larger packed regions amortize directory and padding costs within the same 2 GiB.
pub(super) const PACK_EXTRA: u32 = 2;
pub(super) const PACK_REGIONS: usize = REGIONS >> PACK_EXTRA;
pub(super) const PACK_SLOT: usize = SLOT_BYTES << PACK_EXTRA;
const PACK_WORDS: usize = PACK_SLOT / size_of::<u32>();
const PACK_BITS: u32 = SPAN_BITS + PACK_EXTRA;
pub(super) const DENSE_EXTRA: u32 = 5;
pub(super) const DENSE_REGIONS: usize = REGIONS >> DENSE_EXTRA;
pub(super) const DENSE_SLOT: usize = SLOT_BYTES << DENSE_EXTRA;
const DENSE_WORDS: usize = DENSE_SLOT / size_of::<u32>();
const DENSE_BITS: u32 = SPAN_BITS + DENSE_EXTRA;
const DENSE_LOW_BITS: u32 = 22;
const DENSE_SYMBOLS: u32 = 44;
const LOW_BITS: u32 = 20;
const SYMBOLS: u32 = 178;
const TABLE_SIZE: u32 = 1 << 11;

#[inline(always)]
fn fragment(entry: [u32; 4]) -> u64 {
    u64::from(entry[0]) | (u64::from(entry[1]) << 32)
}

#[inline]
fn lower_bound<const BITS: u32>(
    entries: &[[u32; 4]],
    mut lo: usize,
    mut hi: usize,
    region: u32,
) -> usize {
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if entries[mid][1] >> (BITS - 32) < region {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

#[inline]
fn bounds<const BITS: u32>(entries: &[[u32; 4]], count: usize, region: u32) -> (usize, usize) {
    // Both binary searches take identical steps until the first hit. Split
    // there so adjacent lanes still compute exactly the same shared boundary.
    let mut lo = 0;
    let mut hi = count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let key = entries[mid][1] >> (BITS - 32);
        if key < region {
            lo = mid + 1;
        } else if key > region {
            hi = mid;
        } else {
            return (
                lower_bound::<BITS>(entries, lo, mid, region),
                lower_bound::<BITS>(entries, mid + 1, hi, region + 1),
            );
        }
    }
    (lo, lo)
}

struct Stream<const WORDS: usize> {
    slot: *mut u32,
    bits: u32,
    first: u32,
    pending: u32,
}

impl<const WORDS: usize> Stream<WORDS> {
    // The caller supplies at most 32 bits with all higher bits clear. Keep
    // the first word in a register until the ANS byte count is known.
    #[inline(always)]
    fn put(&mut self, value: u32, width: u32) -> bool {
        let shift = self.bits & 31;
        let word = (self.bits >> 5) as usize;
        self.bits += width;
        if self.bits > WORDS as u32 * 32 {
            return false;
        }
        let packed = u64::from(self.pending) | (u64::from(value) << shift);
        if shift + width >= 32 {
            if word == 0 {
                self.first = packed as u32;
            } else {
                unsafe { self.slot.add(word).write(packed as u32) };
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

    #[inline(always)]
    fn golomb(&mut self, delta: u64) -> bool {
        let high = (delta >> 24) as u32;
        let mut zeros = high / 11;
        let b = high % 11;
        // Store the three-bit prefix first, then the extra bit when present.
        let (suffix, width) = if b < 5 {
            (b, 3)
        } else {
            let extended = b + 5;
            ((extended >> 1) | ((extended & 1) << 3), 4)
        };
        let low = delta as u32 & 0x00ff_ffff;
        let code = 1 | (suffix << 1) | (low << (width + 1));
        let bits = 1 + width + 24;
        // Most complete codes fit in one put. Split longer unary runs into words.
        while zeros + bits > 32 {
            let skip = zeros.min(32);
            if !self.put(0, skip) {
                return false;
            }
            zeros -= skip;
        }
        self.put(code << zeros, zeros + bits)
    }

    #[inline(always)]
    fn finish_packed(self) -> u32 {
        // A single short code can leave the entire region in the pending word.
        if self.bits >= 32 {
            unsafe { self.slot.write(self.first) };
        }
        if self.bits & 31 != 0 {
            let word = (self.bits >> 5) as usize;
            if word >= WORDS {
                return 0;
            }
            unsafe { self.slot.add(word).write(self.pending) };
        }
        self.bits.div_ceil(8)
    }
}

#[inline]
fn encode(
    entries: &[[u32; 4]],
    count: usize,
    region: usize,
    transforms: &[[u32; 4]],
    states: &[u32],
    slot: *mut u32,
) -> u32 {
    let (first, end) = bounds::<SPAN_BITS>(entries, count, region as u32);
    if first >= end || (region == 0 && first != 0) || (region + 1 == REGIONS && end != count) {
        return 0;
    }
    let base = (region as u64) << SPAN_BITS;
    let mut stream = Stream::<SLOT_WORDS> {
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
                if initial < TABLE_SIZE || initial >= TABLE_SIZE * 2 {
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
                if next < TABLE_SIZE || next >= TABLE_SIZE * 2 {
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
    for position in first..end {
        let current = fragment(entries[position]);
        if (position == first || current != previous) && !stream.suffix(current - previous) {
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
        unsafe { slot.add(word).write(stream.pending) };
    }
    stream.bits.div_ceil(8)
}

#[inline]
fn encode_packed(entries: &[[u32; 4]], count: usize, region: usize, slot: *mut u32) -> u32 {
    let (first, end) = bounds::<PACK_BITS>(entries, count, region as u32);
    if first >= end || (region == 0 && first != 0) || (region + 1 == PACK_REGIONS && end != count) {
        return 0;
    }
    let mut stream = Stream::<PACK_WORDS> {
        slot,
        bits: 0,
        first: 0,
        pending: 0,
    };
    let mut previous = (region as u64) << PACK_BITS;
    for position in first..end {
        let current = fragment(entries[position]);
        if current >> PACK_BITS != region as u64 || current < previous {
            return 0;
        }
        if (position == first || current != previous) && !stream.golomb(current - previous) {
            return 0;
        }
        previous = current;
    }
    stream.finish_packed()
}

#[inline]
fn encode_dense(
    entries: &[[u32; 4]],
    count: usize,
    region: usize,
    transforms: &[[u32; 4]],
    states: &[u32],
    slot: *mut u32,
) -> u32 {
    let (first, end) = bounds::<DENSE_BITS>(entries, count, region as u32);
    if first >= end || (region == 0 && first != 0) || (region + 1 == DENSE_REGIONS && end != count)
    {
        return 0;
    }
    let mut stream = Stream::<DENSE_WORDS> {
        slot,
        bits: 0,
        first: 0,
        pending: 0,
    };
    let base = (region as u64) << DENSE_BITS;
    let mut state = TABLE_SIZE;
    let mut symbols = 0u32;
    let mut position = end;
    let mut current = fragment(entries[end - 1]);
    // Reverse order puts the first delta immediately below the final state.
    while position > first {
        position -= 1;
        let previous = if position == first {
            base
        } else {
            fragment(entries[position - 1])
        };
        if current >> DENSE_BITS != region as u64 || current < previous {
            return 0;
        }
        if position == first || current != previous {
            if symbols == 4096 {
                return 0;
            }
            let delta = current - previous;
            let low = delta as u32 & ((1 << DENSE_LOW_BITS) - 1);
            let high = (delta >> DENSE_LOW_BITS) as u32;
            let transform = transforms[(high % DENSE_SYMBOLS) as usize];
            let width = state.wrapping_add(transform[0]) >> 16;
            if width != 5 && width != 6 {
                return 0;
            }
            let index = (state >> width).wrapping_add(transform[1]);
            if index >= TABLE_SIZE {
                return 0;
            }
            let transition = (state & ((1 << width) - 1)) | (1 << width);
            state = states[index as usize];
            if state < TABLE_SIZE || state >= TABLE_SIZE * 2 {
                return 0;
            }
            // The transition and its unary marker fit with the low bits in
            // one word. Long quotients add only zero bits to subsequent words.
            let code = low | (transition << DENSE_LOW_BITS);
            let bits = DENSE_LOW_BITS + width + 1 + high / DENSE_SYMBOLS;
            if !stream.put(code, bits.min(32)) {
                return 0;
            }
            let mut written = 32;
            while written < bits {
                if !stream.put(0, (bits - written).min(32)) {
                    return 0;
                }
                written += 32;
            }
            symbols += 1;
        }
        current = previous;
    }
    let trailer = (state - TABLE_SIZE) | ((symbols - 1) << 11) | (1 << 23);
    if !stream.put(trailer, 24) {
        return 0;
    }
    stream.finish_packed()
}

// One warp per region, with disjoint output ranges derived from verified sizes.
#[inline(always)]
fn compact<const N: usize, const SLOT: usize>(
    idx: usize,
    slots: *const u8,
    offsets: &[u32],
    output: *mut u8,
    capacity: u32,
) {
    let region = idx / 32;
    if region >= N || region + 1 >= offsets.len() {
        return;
    }
    let start = offsets[region];
    let end = offsets[region + 1];
    if end > capacity || end < start || end - start > SLOT as u32 {
        return;
    }
    let mut i = idx % 32;
    while i < (end - start) as usize {
        unsafe {
            output
                .add(start as usize + i)
                .write(slots.add(region * SLOT + i).read());
        }
        i += 32;
    }
}

#[cuda_module]
pub mod kernels {
    use super::*;

    #[kernel]
    pub fn indexed_compact(
        slots: *const u8,
        pages: &[u32],
        segments: &[u32],
        headers: &[u8],
        output: *mut u8,
        capacity: u32,
        errors: *mut u32,
    ) {
        let idx = thread::index_1d().get();
        if idx < REGIONS * 32
            && !unsafe { indexed::compact(idx, slots, pages, segments, headers, output, capacity) }
        {
            unsafe { DeviceAtomicU32::from_ptr(errors) }.fetch_or(4, AtomicOrdering::Relaxed);
        }
    }

    #[kernel]
    pub fn indexed_plan(
        slots: *const u8,
        segments: *mut u32,
        headers: *mut u8,
        tokens: *mut u32,
        shapes: &[u32],
        cuts: &[u32],
        errors: *mut u32,
    ) {
        let page = thread::index_1d().get();
        if page >= REGIONS / indexed::LISTS {
            return;
        }
        // One lane owns the sixteen descriptors and one page header.
        let token = unsafe {
            let first = page * indexed::LISTS;
            indexed::plan(
                segments.add(first),
                headers.add(page * indexed::HEADER_SLOT),
                slots.add(first * SLOT_BYTES + 2),
                shapes,
                cuts,
            )
        };
        unsafe {
            tokens.add(page).write(token);
        }
        if token == 0 {
            unsafe { DeviceAtomicU32::from_ptr(errors) }.fetch_or(2, AtomicOrdering::Relaxed);
        }
    }

    #[kernel]
    pub fn indexed_encode(
        entries: &[[u32; 4]],
        count: u32,
        shapes: &[u32],
        cuts: &[u32],
        output: *mut u32,
        tokens: *mut u32,
        errors: *mut u32,
    ) {
        let region = thread::index_1d().get();
        if region >= REGIONS {
            return;
        }
        let slot = unsafe { output.add(region * SLOT_WORDS) } as *mut u8;
        let token = unsafe { indexed::encode(entries, count as usize, region, shapes, cuts, slot) };
        unsafe {
            tokens.add(region).write(token);
        }
        if token == 0 {
            unsafe { DeviceAtomicU32::from_ptr(errors) }.fetch_or(1, AtomicOrdering::Relaxed);
        }
    }

    #[kernel]
    pub fn group_compact(slots: *const u8, offsets: &[u32], output: *mut u8, capacity: u32) {
        compact::<REGIONS, SLOT_BYTES>(thread::index_1d().get(), slots, offsets, output, capacity);
    }

    #[kernel]
    pub fn packed_compact(slots: *const u8, offsets: &[u32], output: *mut u8, capacity: u32) {
        compact::<PACK_REGIONS, PACK_SLOT>(
            thread::index_1d().get(),
            slots,
            offsets,
            output,
            capacity,
        );
    }

    #[kernel]
    pub fn dense_compact(slots: *const u8, offsets: &[u32], output: *mut u8, capacity: u32) {
        compact::<DENSE_REGIONS, DENSE_SLOT>(
            thread::index_1d().get(),
            slots,
            offsets,
            output,
            capacity,
        );
    }

    #[kernel]
    pub fn dense_encode(
        entries: &[[u32; 4]],
        count: u32,
        transforms: &[[u32; 4]],
        states: &[u32],
        output: *mut u32,
        sizes: *mut u32,
        errors: *mut u32,
    ) {
        let region = thread::index_1d().get();
        if region >= DENSE_REGIONS {
            return;
        }
        let size = if count as usize > entries.len()
            || transforms.len() < DENSE_SYMBOLS as usize
            || states.len() < TABLE_SIZE as usize
        {
            0
        } else {
            let slot = unsafe { output.add(region * DENSE_WORDS) };
            encode_dense(entries, count as usize, region, transforms, states, slot)
        };
        unsafe { sizes.add(region).write(size) };
        if size == 0 {
            unsafe { DeviceAtomicU32::from_ptr(errors) }.fetch_or(1, AtomicOrdering::Relaxed);
        }
    }

    #[kernel]
    pub fn packed_encode(
        entries: &[[u32; 4]],
        count: u32,
        output: *mut u32,
        sizes: *mut u32,
        errors: *mut u32,
    ) {
        let region = thread::index_1d().get();
        if region >= PACK_REGIONS {
            return;
        }
        let size = if count as usize > entries.len() {
            0
        } else {
            let slot = unsafe { output.add(region * PACK_WORDS) };
            encode_packed(entries, count as usize, region, slot)
        };
        unsafe { sizes.add(region).write(size) };
        if size == 0 {
            unsafe { DeviceAtomicU32::from_ptr(errors) }.fetch_or(1, AtomicOrdering::Relaxed);
        }
    }

    #[kernel]
    pub fn group_encode(
        entries: &[[u32; 4]],
        count: u32,
        transforms: &[[u32; 4]],
        states: &[u32],
        output: *mut u32,
        sizes: *mut u32,
        errors: *mut u32,
    ) {
        let region = thread::index_1d().get();
        if region >= REGIONS {
            return;
        }
        let size = if count as usize > entries.len()
            || transforms.len() < SYMBOLS as usize
            || states.len() < TABLE_SIZE as usize
        {
            0
        } else {
            let slot = unsafe { output.add(region * SLOT_WORDS) };
            encode(entries, count as usize, region, transforms, states, slot)
        };
        unsafe { sizes.add(region).write(size) };
        if size == 0 {
            unsafe { DeviceAtomicU32::from_ptr(errors) }.fetch_or(1, AtomicOrdering::Relaxed);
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

    fn region_bytes(
        input: &[[u32; 4]],
        region: usize,
        transforms: &[[u32; 4]],
        states: &[u32],
    ) -> Vec<u8> {
        let mut slot = [GUARD; SLOT_WORDS + 2];
        let size = encode(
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

    fn packed_bytes(values: &[u64], region: usize) -> Vec<u8> {
        let input = entries(values);
        let mut slot = [GUARD; PACK_WORDS + 2];
        let size = encode_packed(&input, input.len(), region, slot[1..].as_mut_ptr()) as usize;
        assert_eq!(slot[0], GUARD);
        assert_eq!(slot[PACK_WORDS + 1], GUARD);
        assert!(size <= PACK_SLOT);
        slot[1..]
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .take(size)
            .collect()
    }

    fn check_packed_region(values: &[u64], region: usize) {
        let base = (region as u64) << PACK_BITS;
        let mut distinct: Vec<_> = values
            .iter()
            .copied()
            .filter(|v| *v >> PACK_BITS == region as u64)
            .collect();
        distinct.dedup();
        let mut cpu = Vec::new();
        dg_xch_plotter::packed::encode_region(&distinct, 28, base, &mut cpu).unwrap();
        assert_eq!(packed_bytes(values, region), cpu, "region {region}");
    }

    #[test]
    fn k28_packed_regions_match_cpu_golomb_codes() {
        let span = 1u64 << PACK_BITS;
        // Every valid high part, including unary runs crossing multiple full words.
        for high in 0..(span >> 24) {
            let region = high as usize + 1;
            let base = (region as u64) << PACK_BITS;
            for low in [0, 0x00ab_cdef, 0x00ff_ffff] {
                let value = base + (high << 24) + low;
                check_packed_region(&[value], region);
                check_packed_region(
                    &[
                        base - 1,
                        base,
                        base,
                        value,
                        value,
                        base + span - 1,
                        base + span,
                    ],
                    region,
                );
            }
        }
        let limit = 1u64 << 56;
        check_packed_region(&[limit - span, limit - 2, limit - 1], PACK_REGIONS - 1);
    }

    #[test]
    fn k28_packed_slot_checks_overflow_and_invalid_fragments() {
        // Fill the slot with short codes and use the first unary run for the spare bits.
        let bits = PACK_SLOT as u64 * 8;
        let first = ((bits % 28) * 11) << 24;
        let values: Vec<_> = (0..bits / 28).map(|i| first + i).collect();
        check_packed_region(&values, 0);
        assert_eq!(packed_bytes(&values, 0).len(), PACK_SLOT);
        let over: Vec<_> = values.iter().map(|v| v + (11 << 24)).collect();
        assert!(packed_bytes(&over, 0).is_empty());
        assert!(packed_bytes(&[], 0).is_empty());
        assert!(packed_bytes(&[0, 2, 1], 0).is_empty());
        assert!(packed_bytes(&[0, 2 << PACK_BITS], 1).is_empty());
        let limit = 1u64 << 56;
        assert!(packed_bytes(&[limit - 1, limit], PACK_REGIONS - 1).is_empty());
    }

    fn dense_bytes(
        values: &[u64],
        region: usize,
        transforms: &[[u32; 4]],
        states: &[u32],
    ) -> Vec<u8> {
        let input = entries(values);
        let mut slot = [GUARD; DENSE_WORDS + 2];
        let size = encode_dense(
            &input,
            input.len(),
            region,
            transforms,
            states,
            slot[1..].as_mut_ptr(),
        ) as usize;
        assert_eq!(slot[0], GUARD);
        assert_eq!(slot[DENSE_WORDS + 1], GUARD);
        assert!(size <= DENSE_SLOT);
        slot[1..]
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .take(size)
            .collect()
    }

    #[test]
    fn k28_dense_regions_match_cpu_fse_bytes() {
        use dg_xch_plotter::packed::{dense_encoding_tables, encode_dense_region};
        let (transforms, states) = dense_encoding_tables().unwrap();
        let check = |values: &[u64], region: usize| {
            let mut distinct: Vec<_> = values
                .iter()
                .copied()
                .filter(|v| *v >> DENSE_BITS == region as u64)
                .collect();
            distinct.dedup();
            let mut cpu = Vec::new();
            let base = (region as u64) << DENSE_BITS;
            encode_dense_region(&distinct, 28, base, &mut cpu).unwrap();
            assert_eq!(
                dense_bytes(values, region, &transforms, &states),
                cpu,
                "region {region}"
            );
        };
        let span = 1u64 << DENSE_BITS;
        let limit = 1u64 << 56;
        check(&[0, 0], 0);
        check(&[limit - 1], DENSE_REGIONS - 1);
        // Exercise every FSE symbol, partial bytes and unary runs spanning words.
        for symbol in 0..44u64 {
            let base = (symbol + 1) * span;
            for q in [0, 1, 3, 4, 5, 31, 32, 33, 64, 2977] {
                let v = base + (((q * 44 + symbol + 1) << 22) - 1);
                check(
                    &[base - 1, base, base, v, v, base + span - 1, base + span],
                    symbol as usize + 1,
                );
            }
        }
        // The 12-bit count stores distinct fragments only, even at its limit.
        let mut values = Vec::new();
        let mut current = 0;
        for i in 0..4096u64 {
            current += ((i % 44) << 22) | ((i * 7919) & 0x3f_ffff);
            values.extend([current, current]);
        }
        check(&values, 0);
    }

    #[test]
    fn k28_dense_encoder_rejects_overflow_and_invalid_inputs() {
        let (mut transforms, mut states) = dg_xch_plotter::packed::dense_encoding_tables().unwrap();
        let bytes = |values: &[u64], region| dense_bytes(values, region, &transforms, &states);
        let limit = 1u64 << 56;
        assert!(bytes(&[], 0).is_empty());
        assert!(bytes(&[0, 2, 1], 0).is_empty());
        assert!(bytes(&[0, 2 << DENSE_BITS], 1).is_empty());
        assert!(bytes(&[limit - 1, limit], DENSE_REGIONS - 1).is_empty());
        assert!(bytes(&(0..4097).collect::<Vec<_>>(), 0).is_empty());
        states.fill(TABLE_SIZE * 2);
        assert!(dense_bytes(&[0], 0, &transforms, &states).is_empty());
        states.fill(TABLE_SIZE);
        transforms[0][0] = u32::MAX >> 1;
        assert!(dense_bytes(&[0], 0, &transforms, &states).is_empty());
    }

    #[test]
    fn k28_compaction_respects_slot_widths_and_output_bounds() {
        fn check<const SLOT: usize>() {
            let mut slots = vec![0x11; SLOT * 2];
            slots[SLOT..].fill(0x22);
            let bytes = SLOT + 7;
            let mut output = vec![0x33; bytes + 2];
            let offsets = [0, 7, bytes as u32];
            for idx in 0..64 {
                compact::<2, SLOT>(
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
            for invalid in [[0, SLOT as u32 + 1], [2, 1], [0, 7]] {
                compact::<2, SLOT>(0, slots.as_ptr(), &invalid, output.as_mut_ptr(), 6);
                assert_eq!(output[0], 0x33);
            }
        }
        check::<SLOT_BYTES>();
        check::<PACK_SLOT>();
        check::<DENSE_SLOT>();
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
        let mut first = 0;
        let mut saw_limit = false;
        let mut saw_overflow = false;
        for region in 0..224 {
            let base = (region as u64) << SPAN_BITS;
            let end = plot.fragments().partition_point(|v| *v < base + (1 << 34));
            assert_eq!(
                bounds::<SPAN_BITS>(&input, input.len(), region as u32),
                (first, end)
            );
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
        let mut stream = Stream::<SLOT_WORDS> {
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
