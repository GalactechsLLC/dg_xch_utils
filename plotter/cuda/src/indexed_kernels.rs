//! DGXT indexed storage on k28. Each lane encodes one final sorted list in its own
//! zeroed slot. A second kernel combines the list prefixes into page headers.
//! The host only scans page sizes. A zero token asks the caller to use the Rust writer.
use super::{REGIONS, SLOT_BYTES, SPAN_BITS, bounds, fragment};

pub(crate) const LIST_LIMIT: usize = 128;
pub(crate) const HEADER_SLOT: usize = 96;
pub(crate) const LISTS: usize = 16;
const LIMIT: usize = LIST_LIMIT * LISTS;
const CUTS: usize = (LIMIT + 1) * (LIMIT + 4) / 2;
const SHAPES: usize = LIST_LIMIT + 2 + LIMIT;
const NORMAL: u32 = 1 << 24;
const LOG: u32 = 22;

pub(crate) struct Code {
    slot: *mut u8,
    low: u64,
    range: u32,
    front: usize,
    front_word: u32,
    back: usize,
    word: u64,
    pending: u32,
}

impl Code {
    /// Start a ranked region without the indexed page's external prefix.
    ///
    /// # Safety
    /// The caller owns `capacity` writable bytes at `slot` until completion.
    #[inline(always)]
    pub(crate) unsafe fn short(slot: *mut u8, capacity: usize) -> Self {
        Self {
            slot,
            low: 0,
            range: u32::MAX,
            front: 0,
            front_word: 0,
            back: capacity,
            word: 0,
            pending: 0,
        }
    }

    #[inline(always)]
    fn carry(&mut self) {
        if self.front == 0 {
            return;
        }
        // Even a complete four-byte word stays in the register until the
        // next shift has applied its carry. Only an all-FF word spills over.
        let held = (self.front - 1) % 4 + 1;
        let mask = u32::MAX >> (8 * (4 - held));
        self.front_word = self.front_word.wrapping_add(1) & mask;
        if self.front_word != 0 {
            return;
        }
        let mut j = self.front - held;
        while j != 0 {
            j -= 1;
            let v = unsafe { self.slot.add(j).read() }.wrapping_add(1);
            unsafe {
                self.slot.add(j).write(v);
            }
            if v != 0 {
                break;
            }
        }
    }

    #[inline(always)]
    fn store_front_word(&self) {
        // Full words end at a multiple of four. Device slots are aligned,
        // but the codec also accepts arbitrary byte slices.
        let dst = unsafe { self.slot.add(self.front - 4).cast::<u32>() };
        let word = self.front_word.to_be();
        if dst.is_aligned() {
            unsafe { dst.write(word) };
        } else {
            unsafe { dst.write_unaligned(word) };
        }
    }

    #[inline(always)]
    fn flush_front(&self) {
        if self.front == 0 {
            return;
        }
        let held = self.front % 4;
        if held == 0 {
            self.store_front_word();
            return;
        }
        // Never write padding into the list suffix or the next slot.
        for i in 0..held {
            unsafe {
                self.slot
                    .add(self.front - 1 - i)
                    .write((self.front_word >> (8 * i)) as u8);
            }
        }
    }

    #[inline(always)]
    pub(crate) fn split(&mut self, cuts: &[u32], n: usize, left: usize) -> bool {
        let pos = n * (n + 3) / 2 + left;
        let a = (u64::from(self.range) * u64::from(cuts[pos])) >> LOG;
        let b = (u64::from(self.range) * u64::from(cuts[pos + 1])) >> LOG;
        self.advance(a, b)
    }

    #[inline(always)]
    pub(crate) fn uniform(&mut self, value: u32, radix: u32) -> bool {
        let a = (u64::from(self.range) * u64::from(value)) / u64::from(radix);
        let b = (u64::from(self.range) * u64::from(value + 1)) / u64::from(radix);
        self.advance(a, b)
    }

    /// Exact uniform subdivision for a field of one to sixteen low bits.
    #[inline(always)]
    pub(crate) fn fixed(&mut self, value: u32, width: u32) -> bool {
        let range = u64::from(self.range);
        let lower = range * u64::from(value & ((1 << width) - 1));
        self.advance(lower >> width, (lower + range) >> width)
    }

    #[inline(always)]
    fn shift(&mut self) -> bool {
        if self.front >= self.back {
            return false;
        }
        if self.low >> 32 != 0 {
            self.carry();
        }
        if self.front != 0 && self.front & 3 == 0 {
            self.store_front_word();
            self.front_word = 0;
        }
        self.front_word = (self.front_word << 8) | u32::from((self.low >> 24) as u8);
        self.front += 1;
        self.low = u64::from((self.low as u32) << 8);
        true
    }

    /// Select the first byte-aligned point in the last normalized interval.
    #[inline(always)]
    pub(crate) fn finish_short(mut self) -> usize {
        self.low = self.low.next_multiple_of(u64::from(NORMAL));
        if !self.shift() {
            return 0;
        }
        self.flush_front();
        self.front
    }

    /// Rectangle regions carry their terminal byte in the directory. Choose
    /// the admissible byte with the most trailing zero bits, counting 0 as 8.
    #[inline(always)]
    pub(crate) fn finish_coarsest(mut self) -> (usize, u8) {
        // Work in unwrapped coordinates so choosing byte zero across a
        // boundary still propagates the carry through the preceding bytes.
        let first = ((self.low + u64::from(NORMAL) - 1) >> 24) as u32;
        let last = ((self.low + u64::from(self.range) - 1) >> 24) as u32;
        // The highest differing bit of first-1 and last gives the coarsest
        // grid boundary in [first, last]. Wrapping first-1 covers first=0.
        let different = first.wrapping_sub(1) ^ last;
        let shift = (31 - different.leading_zeros()).min(8);
        let point = last & (u32::MAX << shift);
        self.low = u64::from(point) << 24;
        (self.finish_short(), point as u8)
    }

    #[inline(always)]
    fn advance(&mut self, a: u64, b: u64) -> bool {
        if b <= a || b > u64::from(self.range) {
            return false;
        }
        self.low += a;
        self.range = (b - a) as u32;
        while self.range < NORMAL {
            if !self.shift() {
                return false;
            }
            self.range <<= 8;
        }
        true
    }

    #[inline(always)]
    fn literal(&mut self, value: u64, width: u32) -> bool {
        let v = value & ((1u64 << width) - 1);
        self.word |= v << self.pending;
        self.pending += width;
        if self.pending >= 64 {
            self.pending -= 64;
            if self.back < self.front + 8 {
                return false;
            }
            // The initial low padding makes every full word naturally
            // aligned, even when the final list length is not. Only the
            // original body length is copied out during compaction.
            self.back -= 8;
            unsafe {
                self.slot
                    .add(self.back)
                    .cast::<u64>()
                    .write(self.word.to_be());
            }
            self.word = v >> (width - self.pending);
        }
        true
    }

    #[inline]
    fn finish(&mut self, bytes: usize) -> bool {
        let cap = (self.back - self.front) * 8;
        if cap < self.pending as usize {
            return false;
        }
        let free = cap - self.pending as usize;
        while self.pending != 0 {
            self.back -= 1;
            unsafe {
                self.slot.add(self.back).write(self.word as u8);
            }
            self.word >>= 8;
            self.pending = self.pending.saturating_sub(8);
        }
        let grid = 1u64 << (32 - free.min(32));
        let mut tail = 0u64;
        let mut i = 0;
        while i < 4 {
            tail <<= 8;
            if self.front + i < bytes {
                tail |= u64::from(unsafe { self.slot.add(self.front + i).read() });
            }
            i += 1;
        }
        tail &= grid - 1;
        let mut point = self.low & !(grid - 1);
        if point + tail < self.low {
            point += grid;
        }
        if point + tail >= self.low + u64::from(self.range) {
            return false;
        }
        if point >> 32 != 0 {
            self.carry();
        }
        self.flush_front();
        let mut i = 0;
        while i < 4 && self.front + i < bytes {
            let p = unsafe { self.slot.add(self.front + i) };
            unsafe {
                p.write(p.read() | ((point >> (24 - i * 8)) as u8));
            }
            i += 1;
        }
        true
    }
}

/// Depth-first traversal in the same order as packed::indexed::tree. The
/// stack holds only the end and bit width of pending right children.
#[inline]
fn tree(values: &[u64], cuts: &[u32], code: &mut Code) -> bool {
    let mut next = [0u32; SPAN_BITS as usize];
    let mut depth = 0usize;
    let mut first = 0;
    let mut end = values.len();
    let mut bits = SPAN_BITS;
    loop {
        let n = end - first;
        if n == 1 {
            if !code.literal(values[first], bits) {
                return false;
            }
        } else if n == 2 {
            // Pairs account for most of the deep splits. Empty siblings
            // require no stack space. A full two-value subtree is implicit.
            let x = values[first];
            let y = values[first + 1];
            while bits > 1 {
                bits -= 1;
                let left = 2 - (((x >> bits) & 1) + ((y >> bits) & 1)) as usize;
                if !code.split(cuts, 2, left) {
                    return false;
                }
                if left == 1 {
                    if !code.literal(x, bits) || !code.literal(y, bits) {
                        return false;
                    }
                    break;
                }
            }
        } else if n as u64 != 1u64 << bits {
            if bits == 0 {
                return false;
            }
            bits -= 1;
            let mut lo = first;
            let mut hi = end;
            while lo < hi {
                let mid = (lo + hi) / 2;
                if values[mid] & (1u64 << bits) == 0 {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            if !code.split(cuts, n, lo - first) {
                return false;
            }
            if lo != first && lo != end {
                if depth >= next.len() {
                    return false;
                }
                next[depth] = ((end as u32) << 6) | bits;
                depth += 1;
                end = lo;
            }
            continue;
        }
        if depth == 0 {
            return true;
        }
        depth -= 1;
        let resume = next[depth];
        first = end;
        end = (resume >> 6) as usize;
        bits = resume & 63;
    }
}

/// # Safety
/// The slot must have SLOT_BYTES exclusively writable, zeroed bytes.
#[inline]
pub(super) unsafe fn encode(
    entries: &[[u32; 4]],
    count: usize,
    region: usize,
    shapes: &[u32],
    cuts: &[u32],
    slot: *mut u8,
) -> u32 {
    if region >= REGIONS || count > entries.len() || shapes.len() < SHAPES || cuts.len() < CUTS {
        return 0;
    }
    let (first, end) = bounds::<SPAN_BITS>(entries, count, region as u32);
    if first >= end || (region == 0 && first != 0) || (region + 1 == REGIONS && end != count) {
        return 0;
    }
    let mut values = [0u64; LIST_LIMIT];
    let mut n = 0;
    let mut last = 0;
    for position in first..end {
        let v = fragment(entries[position]);
        if v >> SPAN_BITS != region as u64 || v < last {
            return 0;
        }
        if n == 0 || v != last {
            if n == LIST_LIMIT {
                return 0;
            }
            values[n] = v;
            n += 1;
        }
        last = v;
    }
    let shape = shapes[n];
    let bytes = (shape & 0xffff) as usize + 2;
    let radix = shape >> 16;
    if bytes > SLOT_BYTES || bytes < 2 || (region % LISTS == 0 && bytes < 6) || radix < 256 {
        return 0;
    }
    let padding = (slot as usize).wrapping_add(bytes).wrapping_neg() & 7;
    if bytes + padding > SLOT_BYTES {
        return 0;
    }
    let mut code = Code {
        slot,
        low: 0,
        range: radix << 16,
        front: 0,
        front_word: 0,
        back: bytes + padding,
        word: 0,
        pending: padding as u32 * 8,
    };
    if !tree(&values[..n], cuts, &mut code) || !code.finish(bytes) {
        return 0;
    }
    let prefix = unsafe { (u32::from(slot.read()) << 8) | u32::from(slot.add(1).read()) };
    if prefix >= radix {
        return 0;
    }
    ((n as u32) << 16) | prefix
}

/// Combine sixteen independent list prefixes into the same shared byte
/// sequence as the Rust page writer. The first two header bytes are scratch
/// for the arithmetic prefix. The first body supplies four lookahead bytes.
///
/// # Safety
/// segments points to LISTS exclusive u32 words with the list tokens,
/// header to HEADER_SLOT exclusive zeroed bytes and lead to at least four
/// initialized bytes of the first list body. All three ranges are disjoint.
#[inline]
pub(super) unsafe fn plan(
    segments: *mut u32,
    header: *mut u8,
    lead: *const u8,
    shapes: &[u32],
    cuts: &[u32],
) -> u32 {
    if shapes.len() < SHAPES || cuts.len() < CUTS {
        return 0;
    }
    let mut counts = [0u32; LISTS + 1];
    let mut bodies = 0;
    for i in 0..LISTS {
        let t = unsafe { segments.add(i).read() };
        let n = (t >> 16) as usize;
        if n == 0 || n > LIST_LIMIT {
            return 0;
        }
        let shape = shapes[n];
        let bytes = (shape & 65535) as usize;
        if bytes + 2 > SLOT_BYTES
            || bytes == 0
            || (i == 0 && bytes < 4)
            || (t & 65535) >= shape >> 16
        {
            return 0;
        }
        counts[i + 1] = counts[i] + n as u32;
        bodies += bytes;
    }
    let total = counts[LISTS];
    let page = shapes[LIST_LIMIT + 1 + total as usize];
    let bytes = (page & 65535) as usize;
    let radix = page >> 16;
    if bytes < bodies || bytes - bodies + 6 > HEADER_SLOT || radix < 256 {
        return 0;
    }
    let len = bytes - bodies;
    let mut code = Code {
        slot: header,
        low: 0,
        range: radix << 16,
        front: 0,
        front_word: 0,
        back: len + 2,
        word: 0,
        pending: 0,
    };
    // Preorder splits of the fixed sixteen-leaf tree, identical to put_counts.
    const SPLITS: [(usize, usize); 15] = [
        (0, 16),
        (0, 8),
        (0, 4),
        (0, 2),
        (2, 2),
        (4, 4),
        (4, 2),
        (6, 2),
        (8, 8),
        (8, 4),
        (8, 2),
        (10, 2),
        (12, 4),
        (12, 2),
        (14, 2),
    ];
    for (i, width) in SPLITS {
        let n = counts[i + width] - counts[i];
        let left = counts[i + width / 2] - counts[i];
        if !code.split(cuts, n as usize, left as usize) {
            return 0;
        }
    }
    let mut offset = 0u32;
    for i in 0..LISTS {
        let p = unsafe { segments.add(i) };
        let token = unsafe { p.read() };
        let shape = shapes[(token >> 16) as usize];
        if !code.uniform(token & 65535, shape >> 16) {
            return 0;
        }
        let size = (shape & 65535) + if i == 0 { len as u32 } else { 0 };
        unsafe {
            p.write((offset << 16) | size);
        }
        offset += size;
    }
    for i in 0..4 {
        unsafe {
            header.add(len + 2 + i).write(lead.add(i).read());
        }
    }
    if !code.finish(len + 6) {
        return 0;
    }
    let prefix = unsafe { u32::from(header.read()) << 8 | u32::from(header.add(1).read()) };
    if prefix >= radix {
        return 0;
    }
    unsafe {
        header.write(len as u8);
    }
    (total << 16) | prefix
}

/// Each warp writes one list and, for the first slot of each page, its
/// shared header. Reject inconsistent segment boundaries before publishing.
///
/// # Safety
/// slots contains one initialized SLOT_BYTES block per segment. output
/// has capacity writable bytes. Each thread owns its lane's output bytes
/// in disjoint pages defined by the host's checked exclusive scan.
#[inline(always)]
pub(super) unsafe fn compact(
    idx: usize,
    slots: *const u8,
    pages: &[u32],
    segments: &[u32],
    headers: &[u8],
    output: *mut u8,
    capacity: u32,
) -> bool {
    let region = idx / 32;
    let page = region / LISTS;
    if region >= REGIONS || region >= segments.len() || page + 1 >= pages.len() {
        return false;
    }
    let header = page * HEADER_SLOT;
    if header + HEADER_SLOT > headers.len() {
        return false;
    }
    let descriptor = segments[region];
    let offset = descriptor >> 16;
    let len = descriptor & 65535;
    let base = pages[page];
    let end = pages[page + 1];
    if base > end || end > capacity || offset + len > end - base {
        return false;
    }
    let first = region % LISTS == 0;
    if first {
        if offset != 0 {
            return false;
        }
    } else {
        let prev = segments[region - 1];
        if (prev >> 16) + (prev & 65535) != offset {
            return false;
        }
    }
    if region % LISTS == LISTS - 1 && offset + len != end - base {
        return false;
    }
    let n = if first { headers[header] as usize } else { 0 };
    let len = len as usize;
    if n + 6 > HEADER_SLOT || len <= n || len - n > SLOT_BYTES - 2 {
        return false;
    }
    let mut j = idx % 32;
    while j < len {
        let byte = if j < n {
            headers[header + 2 + j]
        } else {
            unsafe { slots.add(region * SLOT_BYTES + 2 + j - n).read() }
        };
        unsafe {
            output.add((base + offset) as usize + j).write(byte);
        }
        j += 32;
    }
    true
}
#[cfg(test)]
mod tests {
    use super::*;
    use dg_xch_plotter::packed::indexed_encoding_tables;

    fn entries(region: usize, values: &[u64]) -> Vec<[u32; 4]> {
        values
            .iter()
            .map(|v| {
                let v = ((region as u64) << 34) + v;
                [v as u32, (v >> 32) as u32, 0, 0]
            })
            .collect()
    }

    #[test]
    fn indexed_front_word_carries_match_bytewise_output_at_all_alignments() {
        for start in 1..=4 {
            for len in 0..=16 {
                for trailing in 0..=len {
                    let mut slot = [0xa5; 24];
                    let mut code = unsafe { Code::short(slot[start..].as_mut_ptr(), len + 1) };
                    let mut expected = vec![0x5f_u8; len];
                    expected[len - trailing..].fill(0xff);
                    for &byte in &expected {
                        code.low = u64::from(byte) << 24;
                        assert!(code.shift());
                    }
                    // Rounding the endpoint carries through every trailing FF,
                    // including complete words already stored in the slot.
                    code.low = u64::from(u32::MAX);
                    assert_eq!(code.finish_short(), len + 1);
                    for byte in expected.iter_mut().rev() {
                        *byte = byte.wrapping_add(1);
                        if *byte != 0 {
                            break;
                        }
                    }
                    expected.push(0);
                    assert_eq!(&slot[start..start + expected.len()], expected);
                    assert!(slot[..start].iter().all(|&v| v == 0xa5));
                    assert!(slot[start + expected.len()..].iter().all(|&v| v == 0xa5));
                }
            }
        }
    }

    #[test]
    fn coarsest_terminal_matches_grid_search_and_carries_through_flushed_words() {
        let grid = u64::from(NORMAL);
        for byte in 0..512 {
            for offset in [0, 1, grid - 1] {
                let low = byte * grid + offset;
                for range in [NORMAL, NORMAL + 1, 7 * NORMAL, 128 * NORMAL, u32::MAX] {
                    let end = low + u64::from(range);
                    if end > 1 << 33 {
                        continue;
                    }
                    // Independent reference, trying all nine possible grids.
                    let point = (24..=32)
                        .rev()
                        .map(|shift| low.next_multiple_of(1u64 << shift))
                        .find(|&p| p < end)
                        .unwrap();
                    let mut slot = [0xa5; 12];
                    let mut code = unsafe { Code::short(slot[1..].as_mut_ptr(), 10) };
                    for i in 0..9 {
                        code.low = if i == 0 { 0x5500_0000 } else { 0xff00_0000 };
                        assert!(code.shift());
                    }
                    code.low = low;
                    code.range = range;
                    let terminal = (point >> 24) as u8;
                    assert_eq!(code.finish_coarsest(), (10, terminal));
                    let carry = point >= 1 << 32;
                    assert_eq!(slot[1], 0x55 + u8::from(carry));
                    assert_eq!(slot[2..10], [if carry { 0 } else { 0xff }; 8]);
                    assert_eq!((slot[0], slot[10], slot[11]), (0xa5, terminal, 0xa5));
                }
            }
        }
    }

    #[test]
    fn indexed_final_carry_preserves_suffix_and_short_slot_bounds() {
        for len in 1..=12 {
            let mut slot = [0; 16];
            slot[len + 3] = 0xa5;
            let mut code = unsafe { Code::short(slot.as_mut_ptr(), len + 3) };
            for i in 0..len {
                code.low = if i == 0 { 0x5f00_0000 } else { 0xff00_0000 };
                assert!(code.shift());
            }
            assert!(code.literal(0xabcd, 16));
            code.low = 0x1_1200_0000;
            assert!(code.finish(len + 3));
            assert_eq!(slot[0], 0x60);
            assert!(slot[1..len].iter().all(|&v| v == 0));
            assert_eq!(&slot[len..len + 4], &[0x12, 0xab, 0xcd, 0xa5]);
        }
    }

    #[test]
    fn indexed_slots_match_fixed_rust_vectors_and_preserve_guards() {
        let (shapes, cuts) = indexed_encoding_tables();
        let last = (1u64 << 34) - 1;
        // Reference bytes include a full occupied subtree, long carries,
        // literals in a prefix, unequal gaps and an exact duplicate.
        for (values, token, body) in [
            (vec![last], 0x0001_03ff, "ffffff"),
            (vec![0, 1], 0x0002_0800, "fffffffffffffe"),
            (vec![1, 1, (1 << 33) + 3], 0x0002_0400, "00000600000001"),
            (
                vec![2, 12, 144, 9823, 1000000007, last],
                0x0006_059a,
                "3bc9765cffffffffffd54f22ffffffffee6b281ccbe422",
            ),
            (
                (0..8).collect(),
                0x0008_01a0,
                "fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffe5e",
            ),
        ] {
            let input = entries(1, &values);
            let mut bytes = [0; SLOT_BYTES + 2];
            bytes[0] = 0x5a;
            bytes[SLOT_BYTES + 1] = 0xa5;
            let actual = unsafe {
                encode(
                    &input,
                    input.len(),
                    1,
                    shapes,
                    cuts,
                    bytes[1..].as_mut_ptr(),
                )
            };
            assert_eq!(actual, token);
            let len = (shapes[(token >> 16) as usize] & 0xffff) as usize;
            assert_eq!(hex::encode(&bytes[3..3 + len]), body);
            assert_eq!((bytes[0], bytes[SLOT_BYTES + 1]), (0x5a, 0xa5));
        }
    }

    #[test]
    fn indexed_pages_match_rust_writer_including_boundaries() {
        let (shapes, cuts) = indexed_encoding_tables();
        for (sample, expected, len, checksum) in [
            (0, 0x0400_46ed, 3766, 0x576094cf25cb3289u64),
            (1, 0x0800_081c, 7279, 0x58d922a161c66dfa),
            (2, 0x0408_1558, 3794, 0xe9ba36de36291d4c),
            (3, 0x0011_2211, 73, 0x2d312095342a4adc),
            (4, 0x0020_02b7, 136, 0),
        ] {
            let mut slots = vec![0u8; LISTS * SLOT_BYTES];
            let mut segments = [0u32; LISTS];
            for (i, segment) in segments.iter_mut().enumerate() {
                let n = match sample {
                    0 => 64,
                    1 => 128,
                    2 => 48 + i * 19 % 32,
                    _ => 1 + usize::from(i == 0),
                };
                let mut values: Vec<_> = (0..n as u64)
                    .map(|j| (j * 0x9e37_79b9 + i as u64 * 587 + 1) & ((1u64 << 34) - 1))
                    .collect();
                if sample == 4 {
                    values = vec![1, (1 << 33) + 3];
                }
                values.sort_unstable();
                let input = entries(i, &values);
                *segment = unsafe {
                    encode(
                        &input,
                        input.len(),
                        i,
                        shapes,
                        cuts,
                        slots[i * SLOT_BYTES..].as_mut_ptr(),
                    )
                };
                assert_ne!(*segment, 0);
            }
            let mut header = [0; HEADER_SLOT];
            let token = unsafe {
                plan(
                    segments.as_mut_ptr(),
                    header.as_mut_ptr(),
                    slots[2..].as_ptr(),
                    shapes,
                    cuts,
                )
            };
            assert_eq!(token, expected);
            let mut bytes = vec![0x55; len + 2];
            let mut write = |lane, segments: &[u32]| unsafe {
                compact(
                    lane,
                    slots.as_ptr(),
                    &[0, len as u32],
                    segments,
                    &header,
                    bytes[1..].as_mut_ptr(),
                    len as u32,
                )
            };
            for lane in 0..LISTS * 32 {
                assert!(write(lane, &segments));
            }
            segments[1] ^= 1 << 16;
            assert!(!write(32, &segments));
            assert_eq!((bytes[0], bytes[len + 1]), (0x55, 0x55));
            let data = &bytes[1..=len];
            if sample == 4 {
                let expected = "ffff7d7dfcffff7f7fff7f7f7fff7f7f7fff7f7fff7f7f80".to_owned()
                    + &"00000600000001".repeat(16);
                assert_eq!(hex::encode(data), expected);
            } else {
                // Fixed checksums of independently encoded PageEncoder outputs.
                let actual = data.iter().fold(0u64, |c, &b| {
                    c.wrapping_mul(257).wrapping_add(u64::from(b) + 1)
                });
                assert_eq!(actual, checksum);
            }
        }
    }
    #[test]
    fn indexed_pages_fall_back_for_oversized_headers_or_bad_inputs() {
        let (shapes, cuts) = indexed_encoding_tables();
        let mut header = [0; HEADER_SLOT];
        let lead = [0; 4];
        for word in [
            0,
            1 << 16,
            129 << 16,
            (64 << 16) | (shapes[64] >> 16),
            2 << 16,
        ] {
            let mut segments = [128 << 16; LISTS];
            segments[..8].fill(word);
            assert_eq!(
                unsafe {
                    plan(
                        segments.as_mut_ptr(),
                        header.as_mut_ptr(),
                        lead.as_ptr(),
                        shapes,
                        cuts,
                    )
                },
                0
            );
        }
    }

    #[test]
    fn indexed_unsupported_lists_request_host_encoding() {
        let (shapes, cuts) = indexed_encoding_tables();
        let mut bytes = [0; SLOT_BYTES];
        for list in [vec![], vec![1], vec![9, 4], (0..129).collect()] {
            let input = entries(0, &list);
            assert_eq!(
                unsafe { encode(&input, input.len(), 0, shapes, cuts, bytes.as_mut_ptr()) },
                0
            );
        }
    }
}
