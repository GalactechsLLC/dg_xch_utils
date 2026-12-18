//! Lossless storage transform over complete, sorted k28 fragment records.
use crate::{device, group_kernels::indexed::Code};
use cuda_device::atomic::{AtomicOrdering, DeviceAtomicU32};
use cuda_device::{cuda_module, kernel, thread, warp};

const BITS: u32 = 28;
pub(super) const WORDS: usize = (1 << BITS) / 32;
pub(super) const REGIONS: usize = 1 << 21;
pub(super) const SLOT: usize = 1024;
pub(super) const LIMIT: usize = 256;
pub(super) const CUTS: usize = (LIMIT + 1) * (LIMIT + 4) / 2;
pub(super) const TERMINAL_TAG: u32 = 1 << 31;
const HIGH_BITS: u32 = BITS + 1;

#[inline(always)]
fn fragment(entry: [u32; 4]) -> u64 {
    u64::from(entry[0]) | (u64::from(entry[1]) << 32)
}

/// The two public fields of ProofFragmentCodec::decode, in high, low order.
#[inline(always)]
pub(super) fn decode(value: u64, keys: &[[u32; 4]; 4]) -> (u32, u32) {
    let left = (value >> BITS) as u32;
    let right = value as u32 & ((1 << BITS) - 1);
    let (right, left) = device::fragment_round_halves(BITS, right, left, keys[3]);
    let (right, left) = device::fragment_round_halves(BITS, right, left, keys[2]);
    let (right, left) = device::fragment_round_halves(BITS, right, left, keys[1]);
    let (right, left) = device::fragment_round_halves(BITS, right, left, keys[0]);
    (left, right)
}

#[inline(always)]
fn present(bitmap: &[u32], field: u32) -> bool {
    bitmap[(field >> 5) as usize] & (1 << (field & 31)) != 0
}

#[inline(always)]
fn allowed(value: u64, keys: &[[u32; 4]; 4], bitmap: &[u32]) -> bool {
    let (a, b) = decode(value, keys);
    present(bitmap, a) & present(bitmap, b)
}

#[inline(always)]
pub(super) fn code(value: u64, alphabet: u64) -> Option<u64> {
    let bit = 1u64 << (value & 63);
    if alphabet & bit == 0 {
        return None;
    }
    let rank = (alphabet & (bit - 1)).count_ones();
    let size = alphabet.count_ones();
    Some(((value >> 6) << 12) | u64::from(((size - 1) << 6) | rank))
}

// Search the original, immutable table. Adjacent regions use the exact same
// boundary, even while threads remove duplicates from their own ranked words.
#[inline]
fn boundary(entries: &[[u32; 4]], region: usize) -> usize {
    let mut lo = 0;
    let mut hi = entries.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if entries[mid][1] >> 3 < region as u32 {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

// Preorder traversal of the CPU writer's high-coordinate tree. Even a
// completely occupied subtree may contain repeated coordinates. Only a
// singleton or a leaf ends the descent.
#[inline]
fn high(words: &[u64], cuts: &[u32], coder: &mut Code) -> bool {
    let mut pending = [0u32; HIGH_BITS as usize];
    let mut depth = 0;
    let mut first = 0;
    let mut end = words.len();
    let mut bits = HIGH_BITS;
    loop {
        let n = end - first;
        if bits != 0 {
            if n == 1 {
                let value = (words[first] >> 12) as u32;
                if bits > 16 && !coder.fixed(value >> 16, bits - 16) {
                    return false;
                }
                if !coder.fixed(value, bits.min(16)) {
                    return false;
                }
            } else {
                bits -= 1;
                let mask = 1u64 << (bits + 12);
                let mut lo = first;
                let mut hi = end;
                while lo < hi {
                    let mid = (lo + hi) / 2;
                    if words[mid] & mask == 0 {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                if !coder.split(cuts, n, lo - first) {
                    return false;
                }
                if lo != first && lo != end {
                    // Save just the right boundary and its remaining width.
                    pending[depth] = ((end as u32) << 5) | bits;
                    depth += 1;
                    end = lo;
                }
                continue;
            }
        }
        if depth == 0 {
            return true;
        }
        depth -= 1;
        let resume = pending[depth];
        first = end;
        end = (resume >> 5) as usize;
        bits = resume & 31;
    }
}

/// Return a count/length token, zero for unsupported dimensions, or
/// u32::MAX for inconsistent ranked input.
///
/// # Safety
/// The caller owns SLOT writable bytes at slot, disjoint from the inputs.
#[inline]
unsafe fn encode_region(
    words: &mut [u64],
    region: usize,
    cuts: &[u32],
    slot: *mut u8,
    rectangles: bool,
) -> u32 {
    if region >= REGIONS || cuts.len() < CUTS {
        return u32::MAX;
    }
    let mut n = 0;
    let mut last = 0;
    for i in 0..words.len() {
        let word = words[i];
        if word >> (HIGH_BITS + 12) != region as u64
            || (word & 63) > ((word >> 6) & 63)
            || word < last
            || (n != 0 && word >> 12 == last >> 12 && word >> 6 != last >> 6)
        {
            return u32::MAX;
        }
        if n != 0 && word == last {
            continue;
        }
        if n == LIMIT {
            return 0;
        }
        if n != i {
            words[n] = word;
        }
        n += 1;
        last = word;
    }
    if n == 0 {
        return 0;
    }
    let words = &words[..n];
    let mut coder = unsafe { Code::short(slot, SLOT) };
    if !high(words, cuts, &mut coder) {
        return 0;
    }
    for &word in words {
        let rank = word as u32 & 63;
        let radix = ((word >> 6) as u32 & 63) + 1;
        if !coder.uniform(rank, radix) {
            return 0;
        }
    }
    if rectangles {
        // Finish in the slot to propagate carries. The compact pass copies
        // only the prefix, leaving the last byte in the directory token.
        let (size, terminal) = coder.finish_coarsest();
        if size <= 1 || size > n * 8 {
            return 0;
        }
        let tagged = TERMINAL_TAG | (u32::from(terminal) << 23);
        return tagged | ((n as u32) << 12) | (size - 1) as u32;
    }
    let size = coder.finish_short();
    if size == 0 || size > n * 8 {
        return 0;
    }
    ((n as u32) << 16) | size as u32
}

#[cuda_module]
pub mod kernels {
    use super::*;

    #[kernel]
    pub fn ranked_mark(
        entries: &[[u32; 4]],
        count: u32,
        keys: [[u32; 4]; 4],
        bitmap: *mut u32,
        errors: *mut u32,
    ) {
        let i = thread::index_1d().get();
        if i >= count as usize {
            return;
        }
        let value = fragment(entries[i]);
        if value >> (2 * BITS) != 0 || (i > 0 && value < fragment(entries[i - 1])) {
            unsafe { DeviceAtomicU32::from_ptr(errors) }.fetch_or(1, AtomicOrdering::Relaxed);
            return;
        }
        let (a, b) = decode(value, &keys);
        for field in [a, b] {
            // Each field is exactly 28 bits, so the word index is below WORDS.
            let word = unsafe { DeviceAtomicU32::from_ptr(bitmap.add((field >> 5) as usize)) };
            word.fetch_or(1 << (field & 31), AtomicOrdering::Relaxed);
        }
    }

    #[kernel]
    pub fn ranked_codes(
        entries: &[[u32; 4]],
        start: u32,
        count: u32,
        keys: [[u32; 4]; 4],
        bitmap: &[u32],
        output: *mut u64,
        errors: *mut u32,
    ) {
        // One complete warp per input. Both ballots include every lane, even
        // for the last record of a batch. Padding warps return together.
        let thread = thread::index_1d().get();
        let i = thread >> 5;
        if i >= count as usize {
            return;
        }
        let lane = thread & 31;
        let value = fragment(entries[start as usize + i]);
        let base = (value & !63) | lane as u64;
        let low = allowed(base, &keys, bitmap);
        let high = allowed(base | 32, &keys, bitmap);
        let low = warp::ballot_sync(u32::MAX, low);
        let high = warp::ballot_sync(u32::MAX, high);
        if lane == 0 {
            let alphabet = u64::from(low) | (u64::from(high) << 32);
            if let Some(packed) = code(value, alphabet) {
                unsafe { output.add(i).write(packed) };
            } else {
                unsafe { DeviceAtomicU32::from_ptr(errors) }.fetch_or(2, AtomicOrdering::Relaxed);
            }
        }
    }

    #[kernel]
    pub fn ranked_regions(
        entries: &[[u32; 4]],
        count: u32,
        words: *mut u64,
        cuts: &[u32],
        slots: *mut u8,
        tokens: *mut u32,
        rectangles: u32,
    ) {
        let region = thread::index_1d().get();
        if region >= REGIONS {
            return;
        }
        let entries = &entries[..count as usize];
        let start = boundary(entries, region);
        let end = boundary(entries, region + 1);
        // Each half must be representable in the standard group format.
        // At most LIMIT distinct words can reach the accelerated writer.
        if start == end || entries[start][1] & 4 != 0 || entries[end - 1][1] & 4 == 0 {
            unsafe { tokens.add(region).write(u32::MAX) };
            return;
        }
        // The boundaries partition exactly count scratch words. No lane
        // reads another lane's words, slots or tokens.
        unsafe {
            let values = core::slice::from_raw_parts_mut(words.add(start), end - start);
            let slot = slots.add(region * SLOT);
            let token = encode_region(values, region, cuts, slot, rectangles != 0);
            tokens.add(region).write(token);
        }
    }

    #[kernel]
    pub fn ranked_compact(
        slots: *const u8,
        offsets: &[u32],
        output: *mut u8,
        capacity: u32,
        errors: *mut u32,
    ) {
        let i = thread::index_1d().get();
        let region = i / 32;
        if region >= REGIONS {
            return;
        }
        let start = offsets[region];
        let end = offsets[region + 1];
        if end <= start || end > capacity || end - start > SLOT as u32 {
            unsafe { DeviceAtomicU32::from_ptr(errors) }.fetch_or(4, AtomicOrdering::Relaxed);
            return;
        }
        // Host-validated exclusive offsets assign one disjoint span per warp.
        let mut j = i % 32;
        while j < (end - start) as usize {
            unsafe {
                output
                    .add(start as usize + j)
                    .write(slots.add(region * SLOT + j).read());
            }
            j += 32;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dg_xch_plotter::packed::indexed_encoding_tables;

    fn encode_mode(mut words: Vec<u64>, region: usize, rectangles: bool) -> (u32, Vec<u8>) {
        let (_, cuts) = indexed_encoding_tables();
        let mut out = [0xa5; SLOT + 2];
        let slot = out[1..].as_mut_ptr();
        let token = unsafe { encode_region(&mut words, region, &cuts[..CUTS], slot, rectangles) };
        assert_eq!((out[0], out[SLOT + 1]), (0xa5, 0xa5));
        let n = if matches!(token, 0 | u32::MAX) {
            0
        } else if rectangles {
            let len = (token & 0xfff) as usize;
            assert_eq!((token >> 23) as u8, out[1 + len]);
            len
        } else {
            (token & 65535) as usize
        };
        (token, out[1..1 + n].to_vec())
    }

    fn encode(words: Vec<u64>, region: usize) -> (u32, Vec<u8>) {
        encode_mode(words, region, false)
    }

    #[test]
    fn rectangle_tokens_exclude_the_terminal_byte_and_keep_the_distinct_count() {
        assert_eq!(encode_mode(vec![0, 0], 0, true), (0x8000_1003, vec![0; 3]));
        assert_eq!(
            encode_mode(vec![16 << 12], 0, true),
            (0xc000_1003, vec![0; 3])
        );
        let full: Vec<_> = (0..LIMIT as u64).map(|i| i << 12).collect();
        let (token, prefix) = encode_mode(full.clone(), 0, true);
        assert_ne!(token & TERMINAL_TAG, 0);
        assert_eq!((token >> 12) & 0x7ff, LIMIT as u32);
        assert_eq!(prefix.len() + 1, encode(full, 0).1.len());
        assert_eq!(encode_mode(vec![1], 0, true).0, u32::MAX);
        assert_eq!(encode_mode(Vec::new(), 0, true).0, 0);
    }

    #[test]
    fn ranked_short_codes_keep_endpoints_and_distinct_ranks() {
        assert_eq!(encode(vec![0], 0), (0x1_0004, vec![0; 4]));
        let max = ((1u64 << 50) - 1) << 12;
        assert_eq!(
            encode(vec![max], REGIONS - 1),
            (0x1_0004, vec![0xff, 0xff, 0xff, 0xf7])
        );
        let ranks: Vec<_> = (0..64).map(|i| (63 << 6) | i).collect();
        let duplicates = ranks.iter().flat_map(|&v| [v, v]).collect();
        let result = encode(ranks, 0);
        assert_eq!(result.0 >> 16, 64);
        assert_eq!(encode(duplicates, 0), result);
        let mut guard = [0xa5; 3];
        let mut tiny = unsafe { Code::short(guard[1..].as_mut_ptr(), 1) };
        assert!(!tiny.fixed(0, 16));
        assert_eq!(tiny.finish_short(), 0);
        assert_eq!((guard[0], guard[2]), (0xa5, 0xa5));
    }

    #[test]
    fn ranked_regions_partition_the_input_and_check_limits() {
        let entries = [[0; 4], [1, 7, 0, 0], [0, 8, 0, 0], [0, 24, 0, 0]];
        let bounds = [0, 1, 2, 3, 4].map(|i| boundary(&entries, i));
        assert_eq!(bounds, [0, 2, 3, 3, 4]);
        let full: Vec<_> = (0..LIMIT as u64).map(|i| i << 12).collect();
        assert_eq!(encode(full.clone(), 0).0 >> 16, LIMIT as u32);
        let mut too_many = full;
        too_many.push((LIMIT as u64) << 12);
        assert_eq!(encode(too_many, 0).0, 0);
        assert_eq!(encode(Vec::new(), 0).0, 0);
        for bad in [vec![1], vec![64, 128], vec![4096, 0], vec![1 << 41]] {
            assert_eq!(encode(bad, 0).0, u32::MAX);
        }
    }
}
