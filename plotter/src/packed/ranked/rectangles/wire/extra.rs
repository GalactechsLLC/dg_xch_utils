//! Sorted (left, right, edges) groups. The low 22 bits of each LE header
//! count records, then 4 bits give the edge surplus above minimum degree
//! two, followed by right minus three and left minus two (3 bits each).
//! Each group has its own byte-aligned Elias–Fano upper vector and body.
use super::super::{Pattern, Regions, codec::MAX_COUNT};
use super::{Fields, get, pair, put, tops, unpair};
use crate::invalid;
use dg_xch_pos2::compute::{allocate, check_cancelled};
use rayon::prelude::*;
use std::io::{Error, Result};
use std::sync::{
    LazyLock, Mutex,
    atomic::{AtomicBool, AtomicU8, Ordering},
};

fn limit(k: u32) -> Result<usize> {
    if !(18..=28).contains(&k) || !k.is_multiple_of(2) {
        return Err(invalid("invalid rectangle pattern k"));
    }
    Ok(1usize << (k - 4))
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Shape {
    left: usize,
    right: usize,
    edges: usize,
}

impl Shape {
    fn of(p: &Pattern) -> Self {
        Self {
            left: usize::from(p.left),
            right: usize::from(p.right),
            edges: p.mask.count_ones() as usize,
        }
    }

    fn valid(self) -> bool {
        self.left >= 2
            && self.right >= 3
            && self.left + self.right <= 10
            && (2 * self.left.max(self.right)..=self.left * self.right).contains(&self.edges)
    }

    const fn accepts(self, mask: u32) -> bool {
        if mask >> (self.left * self.right) != 0 || mask.count_ones() as usize != self.edges {
            return false;
        }
        let columns = (1u32 << self.right) - 1;
        let mut seen = 0;
        let mut twice = 0;
        let mut i = 0;
        while i < self.left {
            let bits = (mask >> (i * self.right)) & columns;
            if bits.count_ones() < 2 {
                return false;
            }
            twice |= seen & bits;
            seen |= bits;
            i += 1;
        }
        twice == columns
    }

    fn labels(self, labels: &[u32; 10], k: u32) -> bool {
        let end = self.right + self.left;
        let ordered =
            |side: &[u32]| side[side.len() - 1] < 1 << k && side.windows(2).all(|p| p[0] < p[1]);
        ordered(&labels[..self.right])
            && ordered(&labels[self.right..end])
            && labels[end..].iter().all(|&v| v == 0)
    }

    fn header(self, count: usize) -> [u8; 4] {
        let surplus = self.edges - 2 * self.left.max(self.right);
        let word = ((self.left - 2) << 29) | ((self.right - 3) << 26) | (surplus << 22) | count;
        (word as u32).to_le_bytes()
    }

    fn mask_bits(self) -> u32 {
        let cells = self.left * self.right;
        if cells == self.edges {
            0
        } else if cells == 9 {
            [3, 5, 4][self.edges - 6]
        } else {
            cells as u32
        }
    }
}

// The 3x3 shapes with six, seven or eight edges admit just 6, 18 or 9
// masks. Their ranks follow increasing mask order. Zero is never valid.
const SMALL: [[u32; 18]; 3] = {
    let mut masks = [[0; 18]; 3];
    let mut next = [0usize; 3];
    let mut mask = 0u32;
    while mask < 511 {
        let edges = mask.count_ones() as usize;
        let shape = Shape {
            left: 3,
            right: 3,
            edges,
        };
        if edges >= 6 && shape.accepts(mask) {
            let i = edges - 6;
            masks[i][next[i]] = mask;
            next[i] += 1;
        }
        mask += 1;
    }
    masks
};

// For k28 groups up to 4x4, the sorted key is just the low 24 bits of
// the first right label. That suffices for even the largest possible
// high vector. Encode the two nibble ranks and incidence mask together
// to avoid rounding each field up to a separate whole bit.
#[derive(Clone, Copy)]
struct Joint {
    masks: &'static [u16],
    bits: u32,
}

impl Joint {
    fn new(s: Shape) -> Option<Self> {
        if s.left > 4 || s.right > 4 {
            return None;
        }
        // Increasing mask order within each shape, including complete
        // rectangles. Build once, independently of file-provided counts.
        type Table = [Vec<u16>; 17];
        static TABLES: LazyLock<[Table; 6]> = LazyLock::new(|| {
            std::array::from_fn(|i| {
                let left = 2 + i / 2;
                let right = 3 + i % 2;
                let mut table = Table::default();
                for mask in 0u32..1 << (left * right) {
                    let edges = mask.count_ones() as usize;
                    let shape = Shape { left, right, edges };
                    if shape.accepts(mask) {
                        table[edges].push(mask as u16);
                    }
                }
                table
            })
        });
        let masks = &TABLES[2 * (s.left - 2) + s.right - 3][s.edges];
        let choices = tops::count(s.right) * tops::count(s.left) * masks.len() as u64;
        Some(Self {
            masks,
            bits: (choices - 1).ilog2() + 1,
        })
    }

    fn write(self, s: Shape, p: &Pattern, body: &mut [u8], pos: &mut usize) -> Result<()> {
        let (right, left) = p.labels[..s.right + s.left].split_at(s.right);
        let mut rank = tops::rank(right);
        if s.left != 2 {
            rank = rank * tops::count(s.left) + tops::rank(left);
        }
        let mask = self
            .masks
            .binary_search(&(p.mask as u16))
            .map_err(|_| invalid("invalid ranked rectangle mask"))?;
        put(
            body,
            pos,
            rank * self.masks.len() as u64 + mask as u64,
            self.bits,
        );
        tops::write(body, pos, &right[1..]);
        if s.left == 2 {
            put(body, pos, pair(28, left[0], left[1]), 55);
        } else {
            tops::write(body, pos, left);
        }
        Ok(())
    }

    fn read(self, s: Shape, key: u64, body: &[u8], pos: &mut usize) -> Result<([u32; 10], u32)> {
        let mut labels = [0; 10];
        let (right, left) = labels[..s.right + s.left].split_at_mut(s.right);
        let value = get(body, pos, self.bits);
        let mask = self.masks[(value % self.masks.len() as u64) as usize];
        let rank = value / self.masks.len() as u64;
        let radix = tops::count(s.left);
        tops::read(body, pos, right, rank / radix, Some(key as u32))?;
        if s.left == 2 {
            left.copy_from_slice(&unpair(28, get(body, pos, 55))?);
        } else {
            tops::read(body, pos, left, rank % radix, None)?;
        }
        Ok((labels, u32::from(mask)))
    }
}

#[derive(Clone, Copy)]
struct Group {
    shape: Shape,
    count: usize,
    low: u32,
    width: usize,
    upper_bits: usize,
    joint: Option<Joint>,
}

impl Group {
    // Call only after checking the shape and total edge bound. Even the
    // smallest shape has six edges, so its count fits in 22 bits at k28.
    fn new(k: u32, shape: Shape, count: usize, ranked: bool) -> Self {
        let high = count.ilog2();
        let joint = if ranked { Joint::new(shape) } else { None };
        let (low, width) = if let Some(j) = joint {
            let left = if shape.left == 2 { 55 } else { shape.left * 24 };
            (
                tops::LOW - high,
                j.bits as usize + shape.right * 24 + left - high as usize,
            )
        } else {
            let low = 2 * k - 1 - high;
            let width = (low + 2 * k - 1 + shape.mask_bits()) as usize
                + (shape.left + shape.right - 4) * k as usize;
            (low, width)
        };
        Self {
            shape,
            count,
            low,
            width,
            upper_bits: count + (1usize << high) - 1,
            joint,
        }
    }

    fn body_bits(self) -> usize {
        self.count * self.width
    }

    fn write(self, k: u32, p: &Pattern, body: &mut [u8], pos: &mut usize) -> Result<()> {
        let s = self.shape;
        if let Some(joint) = self.joint {
            return joint.write(s, p, body, pos);
        }
        let r = s.right;
        let labels = &p.labels;
        put(body, pos, pair(k, labels[r], labels[r + 1]), 2 * k - 1);
        for &v in labels[2..r].iter().chain(&labels[r + 2..r + s.left]) {
            put(body, pos, u64::from(v), k);
        }
        let width = s.mask_bits();
        if width != 0 {
            let code = if s.left * r == 9 {
                SMALL[s.edges - 6]
                    .iter()
                    .position(|&mask| mask == p.mask)
                    .ok_or_else(|| invalid("invalid 3x3 mask"))? as u32
            } else {
                p.mask
            };
            put(body, pos, u64::from(code), width);
        }
        Ok(())
    }

    fn read(self, k: u32, key: u64, body: &[u8], pos: &mut usize) -> Result<([u32; 10], u32)> {
        let s = self.shape;
        if let Some(joint) = self.joint {
            return joint.read(s, key, body, pos);
        }
        let r = s.right;
        let mut labels = [0; 10];
        labels[..2].copy_from_slice(&unpair(k, key)?);
        labels[r..r + 2].copy_from_slice(&unpair(k, get(body, pos, 2 * k - 1))?);
        // Both leading pairs are already validated by unpair. Each later
        // label has exactly k bits, and unused positions remain zero.
        for i in (2..r).chain(r + 2..r + s.left) {
            labels[i] = get(body, pos, k) as u32;
            if labels[i - 1] >= labels[i] {
                return Err(invalid("unordered rectangle pattern labels"));
            }
        }
        let mask = match s.mask_bits() {
            0 => (1 << s.edges) - 1,
            // SMALL contains only masks that passed Shape::accepts.
            width if s.left * r == 9 => SMALL[s.edges - 6]
                .get(get(body, pos, width) as usize)
                .copied()
                .filter(|&mask| mask != 0)
                .ok_or_else(|| invalid("invalid 3x3 mask rank"))?,
            width => {
                let mask = get(body, pos, width) as u32;
                if !s.accepts(mask) {
                    return Err(invalid("invalid rectangle pattern mask"));
                }
                mask
            }
        };
        Ok((labels, mask))
    }
}

pub(super) fn encode(
    k: u8,
    patterns: &mut [Pattern],
    ranked: bool,
    cancelled: &AtomicBool,
) -> Result<Vec<u8>> {
    check_cancelled(cancelled)?;
    let k = u32::from(k);
    let mut remaining = limit(k)?;
    for batch in patterns.chunks(4096) {
        check_cancelled(cancelled)?;
        for p in batch {
            let s = Shape::of(p);
            if !s.valid() || !s.labels(&p.labels, k) || !s.accepts(p.mask) || s.edges > remaining {
                return Err(invalid("invalid rectangle pattern or edge count"));
            }
            remaining -= s.edges;
        }
    }
    let key = |p: &Pattern| {
        if ranked && p.left <= 4 && p.right <= 4 {
            u64::from(p.labels[0] & tops::MASK)
        } else {
            pair(k, p.labels[0], p.labels[1])
        }
    };
    patterns.par_sort_unstable_by(|a, b| {
        Shape::of(a)
            .cmp(&Shape::of(b))
            .then_with(|| key(a).cmp(&key(b)))
            .then_with(|| a.labels.cmp(&b.labels))
            .then_with(|| a.mask.cmp(&b.mask))
    });
    check_cancelled(cancelled)?;
    let patterns: &[Pattern] = patterns;
    let groups = || patterns.chunk_by(|a, b| Shape::of(a) == Shape::of(b));
    let mut size = 0;
    for rows in groups() {
        let group = Group::new(k, Shape::of(&rows[0]), rows.len(), ranked);
        size += 4 + group.upper_bits.div_ceil(8) + group.body_bits().div_ceil(8);
    }
    if size > 1usize << (k - 2) {
        return Err(invalid("oversized rectangle patterns"));
    }
    let mut bytes = allocate(size)?;
    bytes.resize(size, 0u8);
    let mut rest = bytes.as_mut_slice();
    for rows in groups() {
        let group = Group::new(k, Shape::of(&rows[0]), rows.len(), ranked);
        rest[..4].copy_from_slice(&group.shape.header(group.count));
        let (upper, tail) = rest[4..].split_at_mut(group.upper_bits.div_ceil(8));
        let (body, tail) = tail.split_at_mut(group.body_bits().div_ceil(8));
        rest = tail;
        let mut pos = 0;
        for (i, p) in rows.iter().enumerate() {
            if i.is_multiple_of(4096) {
                check_cancelled(cancelled)?;
            }
            if i > 0 && rows[i - 1] == *p {
                return Err(invalid("duplicate rectangle pattern"));
            }
            let code = key(p);
            let bit = i + (code >> group.low) as usize;
            upper[bit / 8] |= 1 << (bit % 8);
            put(body, &mut pos, code & ((1 << group.low) - 1), group.low);
            group.write(k, p, body, &mut pos)?;
        }
    }
    check_cancelled(cancelled)?;
    Ok(bytes)
}

fn take(bytes: &[u8], bits: usize) -> Result<(&[u8], &[u8])> {
    let (part, tail) = bytes
        .split_at_checked(bits.div_ceil(8))
        .ok_or_else(|| invalid("truncated rectangle pattern section"))?;
    if !bits.is_multiple_of(8) && part[bits / 8] >> (bits % 8) != 0 {
        return Err(invalid("invalid rectangle pattern padding"));
    }
    Ok((part, tail))
}

fn walk<'a>(
    k: u32,
    mut bytes: &'a [u8],
    ranked: bool,
    mut visit: impl FnMut(Group, &'a [u8], &'a [u8]) -> Result<()>,
) -> Result<usize> {
    let cap = limit(k)?;
    if bytes.len() > 1usize << (k - 2) {
        return Err(invalid("oversized rectangle patterns"));
    }
    let mut total = 0;
    let mut previous = None;
    while !bytes.is_empty() {
        let (raw, tail) = bytes
            .split_first_chunk::<4>()
            .ok_or_else(|| invalid("short rectangle pattern header"))?;
        let word = u32::from_le_bytes(*raw) as usize;
        let count = word & ((1 << 22) - 1);
        let left = (word >> 29) + 2;
        let right = ((word >> 26) & 7) + 3;
        let edges = 2 * left.max(right) + ((word >> 22) & 15);
        let shape = Shape { left, right, edges };
        if !shape.valid()
            || previous.is_some_and(|s| s >= shape)
            || count == 0
            || count > (cap - total) / edges
        {
            return Err(invalid("invalid rectangle pattern group"));
        }
        previous = Some(shape);
        total += count * edges;
        let group = Group::new(k, shape, count, ranked);
        let (upper, tail) = take(tail, group.upper_bits)?;
        let (body, tail) = take(tail, group.body_bits())?;
        visit(group, upper, body)?;
        bytes = tail;
    }
    Ok(total)
}

pub(super) fn count(k: u32, bytes: &[u8], ranked: bool) -> Result<usize> {
    let mut patterns = 0;
    let edges = walk(k, bytes, ranked, |group, _, _| {
        patterns += group.count;
        Ok(())
    })?;
    if ranked != (k == 28 && patterns >= 8) {
        return Err(invalid("invalid DGXP rectangle pattern coding"));
    }
    Ok(edges)
}

type Key = (u64, [u32; 10], u32);

struct Block<'a> {
    section: usize,
    first_bit: usize,
    first_row: usize,
    upper: &'a [u8],
    bounds: Option<(Key, Key)>,
}

impl Block<'_> {
    fn expand(
        &mut self,
        k: u32,
        group: Group,
        body: &[u8],
        marks: &[AtomicU8],
        emit: &impl Fn(&mut [u64]) -> Result<()>,
    ) -> Result<()> {
        let mut buffer = [0u64; 1024];
        let mut used = 0;
        let mut row = self.first_row;
        let mut pos = row * group.width;
        let s = group.shape;
        let complete = s.edges == s.left * s.right;
        let columns = (1u32 << s.right) - 1;
        for (byte, &bits) in self.upper.iter().enumerate() {
            let mut ones = bits;
            while ones != 0 {
                let bit = self.first_bit + byte * 8 + ones.trailing_zeros() as usize;
                ones &= ones - 1;
                let key = (((bit - row) as u64) << group.low) | get(body, &mut pos, group.low);
                let (labels, mask) = group.read(k, key, body, &mut pos)?;
                let current = (key, labels, mask);
                if let Some((_, last)) = &mut self.bounds {
                    if *last >= current {
                        return Err(invalid("unordered rectangle patterns"));
                    }
                    *last = current;
                } else {
                    self.bounds = Some((current, current));
                }
                if !marks.is_empty() {
                    for &v in &labels[..s.left + s.right] {
                        marks[(v >> 3) as usize].fetch_or(1 << (v & 7), Ordering::Relaxed);
                    }
                }
                if used + s.edges > buffer.len() {
                    emit(&mut buffer[..used])?;
                    used = 0;
                }
                let (right, left) = labels[..s.left + s.right].split_at(s.right);
                if complete {
                    for &a in left {
                        let base = u64::from(a) << k;
                        for &b in right {
                            buffer[used] = base | u64::from(b);
                            used += 1;
                        }
                    }
                } else {
                    for (i, &a) in left.iter().enumerate() {
                        let base = u64::from(a) << k;
                        let mut present = (mask >> (i * s.right)) & columns;
                        while present != 0 {
                            let j = present.trailing_zeros() as usize;
                            present &= present - 1;
                            buffer[used] = base | u64::from(right[j]);
                            used += 1;
                        }
                    }
                }
                row += 1;
            }
        }
        emit(&mut buffer[..used])
    }
}

pub(super) fn expand(
    codec: &Fields,
    bytes: &[u8],
    ranked: bool,
    marks: &[AtomicU8],
    focus: Option<Regions>,
    output: &mut Vec<u64>,
    cancelled: &AtomicBool,
) -> Result<()> {
    check_cancelled(cancelled)?;
    let k = codec.k();
    let bound = focus.map_or(limit(k)?, |f| MAX_COUNT * f.len());
    if output.len() > bound || (!marks.is_empty() && marks.len() != 1usize << (k - 3)) {
        return Err(invalid("invalid rectangle pattern output or marks"));
    }
    // The caller sorts all edges together. Only lock while appending a
    // batch, and skip the lock entirely for nonmatching challenge regions.
    let sink = Mutex::new(output);
    let emit = |words: &mut [u64]| -> Result<()> {
        check_cancelled(cancelled)?;
        codec.encode_batch(words);
        let mut n = words.len();
        if let Some(indexes) = focus {
            n = 0;
            for i in 0..words.len() {
                if indexes.contains(&((words[i] >> (k + 7)) as u32)) {
                    words[n] = words[i];
                    n += 1;
                }
            }
        }
        if n != 0 {
            let mut out = sink
                .lock()
                .map_err(|_| Error::other("rectangle output lock"))?;
            if n > bound.min(out.capacity()) - out.len() {
                return Err(invalid("too many rectangle pattern edges"));
            }
            out.extend_from_slice(&words[..n]);
        }
        Ok(())
    };
    // Schedule small shape groups alongside the common shapes. The total
    // edge bound limits the combined number of upper blocks as well.
    const BLOCK: usize = 512;
    let mut sections = Vec::new();
    let mut blocks = 0;
    walk(k, bytes, ranked, |group, upper, body| {
        check_cancelled(cancelled)?;
        blocks += upper.len().div_ceil(BLOCK);
        sections.try_reserve(1).map_err(Error::other)?;
        sections.push((group, upper, body));
        Ok(())
    })?;
    let mut jobs = allocate(blocks)?;
    for (section, &(group, upper, _)) in sections.iter().enumerate() {
        let mut row = 0;
        for (i, part) in upper.chunks(BLOCK).enumerate() {
            let ones = part.iter().map(|x| x.count_ones() as usize).sum::<usize>();
            if ones != 0 {
                jobs.push(Block {
                    section,
                    first_bit: i * BLOCK * 8,
                    first_row: row,
                    upper: part,
                    bounds: None,
                });
                row += ones;
            }
        }
        // Checking the one count first bounds all fixed-width body reads.
        if row != group.count {
            return Err(invalid("incorrect rectangle pattern count"));
        }
    }
    jobs.par_iter_mut().try_for_each(|job| {
        let (group, _, body) = sections[job.section];
        job.expand(k, group, body, marks, &emit)
    })?;
    let mut previous = None;
    for job in jobs {
        let (first, last) = job.bounds.ok_or_else(|| invalid("empty pattern block"))?;
        if job.first_row != 0 && previous.is_some_and(|key| key >= first) {
            return Err(invalid("unordered rectangle pattern blocks"));
        }
        previous = Some(last);
    }
    check_cancelled(cancelled)
}

#[cfg(test)]
mod tests {
    use super::*;

    static RUN: AtomicBool = AtomicBool::new(false);

    fn fields(k: u8) -> Fields {
        let params = dg_xch_pos2::ProofParams::for_group([87; 32].into(), 1, 0, k, 2).unwrap();
        Fields::new(params).unwrap()
    }

    fn pattern(left: u8, right: u8, base: u32, mask: u32) -> Pattern {
        let mut labels = [0; 10];
        for (i, label) in labels[..usize::from(left + right)].iter_mut().enumerate() {
            *label = base + i as u32;
        }
        Pattern {
            left,
            right,
            labels,
            mask,
        }
    }

    #[test]
    fn joint_codes_cover_every_mask_and_reject_unused_ranks() {
        for left in 2..=4 {
            for right in 3..=4 {
                for edges in 2 * left.max(right)..=left * right {
                    let shape = Shape { left, right, edges };
                    let joint = Joint::new(shape).unwrap();
                    let group = Group::new(28, shape, 1, true);
                    let literal = Group::new(28, shape, 1, false);
                    assert!(group.width < literal.width);
                    for &mask in joint.masks {
                        let mask = u32::from(mask);
                        assert!(shape.accepts(mask));
                        let mut p = pattern(left as u8, right as u8, 0, mask);
                        for (i, v) in p.labels[..left + right].iter_mut().enumerate() {
                            *v = ((i as u32 * 3 % 16) << tops::LOW) | (tops::MASK - i as u32);
                        }
                        p.labels[..right].sort_unstable();
                        p.labels[right..left + right].sort_unstable();
                        let key = u64::from(p.labels[0] & tops::MASK);
                        let mut body = [0; 32];
                        let mut pos = 5;
                        group.write(28, &p, &mut body, &mut pos).unwrap();
                        assert_eq!(pos, group.width - group.low as usize + 5);
                        let mut cursor = 5;
                        assert_eq!(
                            group.read(28, key, &body, &mut cursor).unwrap(),
                            (p.labels, mask)
                        );
                        assert_eq!(cursor, pos);
                    }
                    let unused = tops::count(left) * tops::count(right) * joint.masks.len() as u64;
                    assert!(unused < 1 << joint.bits);
                    let mut body = [0; 32];
                    put(&mut body, &mut 0, unused, joint.bits);
                    assert!(group.read(28, 0, &body, &mut 0).is_err());
                }
            }
        }
    }

    #[test]
    fn ranked_pattern_groups_preserve_larger_literal_shapes_and_marks() {
        let codec = fields(28);
        let mut patterns = Vec::new();
        for left in 2..=7 {
            for right in 3..=10 - left {
                let mask = (1 << (left * right)) - 1;
                patterns.push(pattern(left, right, 16 * patterns.len() as u32, mask));
            }
        }
        let edges: usize = patterns.iter().map(|p| Shape::of(p).edges).sum();
        let expected = super::super::tests::expected_edges(&codec, &Default::default(), &patterns);
        let mut actual = Vec::with_capacity(edges);
        let ranked = encode(28, &mut patterns, true, &RUN).unwrap();
        assert_eq!(count(28, &ranked, true).unwrap(), edges);
        let wrong_mode = encode(28, &mut patterns, false, &RUN).unwrap();
        assert!(count(28, &wrong_mode, false).is_err());
        let marks = super::super::super::hints(1 << 25).unwrap();
        expand(&codec, &ranked, true, &marks, None, &mut actual, &RUN).unwrap();
        actual.sort_unstable();
        assert_eq!(actual, expected);
        for p in patterns {
            for &x in &p.labels[..usize::from(p.left + p.right)] {
                assert_ne!(
                    marks[x as usize / 8].load(Ordering::Relaxed) & (1 << (x % 8)),
                    0
                );
            }
        }
    }

    #[test]
    fn all_shapes_and_small_masks_preserve_edges_and_mark_unselected_labels() {
        let codec = fields(18);
        let mut rows = Vec::new();
        for left in 2..=7 {
            for right in 3..=10 - left {
                let mask = (1 << (left * right)) - 1;
                rows.push(pattern(left, right, rows.len() as u32 * 16, mask));
            }
        }
        for mask in SMALL.into_iter().flatten().filter(|&m| m != 0) {
            rows.push(pattern(3, 3, rows.len() as u32 * 16, mask));
        }
        rows.push(pattern(4, 4, 2000, 0b1100_0110_0011_1001));
        rows.push(pattern(5, 5, 2100, (1 << 25) - 2));
        rows.push(pattern(2, 3, 2200, 63));
        rows.last_mut().unwrap().labels[4] = (1 << 18) - 1;
        let mut expected = Vec::new();
        let mut bitmap = vec![0u8; 1 << 15];
        for p in &rows {
            for i in 0..p.left {
                for j in 0..p.right {
                    if p.mask & (1 << (i * p.right + j)) != 0 {
                        let a = p.labels[usize::from(p.right + i)];
                        let b = p.labels[usize::from(j)];
                        for x in [a, b] {
                            bitmap[(x / 8) as usize] |= 1 << (x % 8);
                        }
                        expected.push(
                            codec
                                .reference
                                .encode_bits((u64::from(a) << 18) | u64::from(b)),
                        );
                    }
                }
            }
        }
        expected.sort_unstable();
        let bytes = encode(18, &mut rows, false, &RUN).unwrap();
        assert_eq!(count(18, &bytes, false).unwrap(), expected.len());
        rows.reverse();
        assert_eq!(encode(18, &mut rows, false, &RUN).unwrap(), bytes);
        let focus = [0usize, 1, 2, 3].map(|i| (expected[i] >> 25) as u32);
        for selected in [None, Some(focus)] {
            let mut output = Vec::with_capacity(expected.len() + 1);
            output.push(u64::MAX);
            let marks: Vec<_> = bitmap.iter().map(|_| AtomicU8::new(0)).collect();
            expand(&codec, &bytes, false, &marks, selected, &mut output, &RUN).unwrap();
            assert_eq!(output[0], u64::MAX);
            output[1..].sort_unstable();
            assert!(
                output[1..].iter().eq(expected.iter().filter(|&&v| {
                    selected.is_none_or(|ids| ids.contains(&((v >> 25) as u32)))
                }))
            );
            assert!(
                marks
                    .into_iter()
                    .map(AtomicU8::into_inner)
                    .eq(bitmap.iter().copied())
            );
        }
        let mut full = vec![0; MAX_COUNT * focus.len()];
        full.reserve(expected.len());
        assert!(expand(&codec, &bytes, false, &[], Some(focus), &mut full, &RUN).is_err());
    }

    #[test]
    fn rejects_invalid_shapes_masks_padding_and_unbounded_counts() {
        let codec = fields(18);
        let row = pattern(3, 3, 0, 511 ^ 1 ^ 16);
        let bytes = encode(18, &mut [row], false, &RUN).unwrap();
        assert_eq!(bytes.len(), 4 + 1 + 14);
        assert_eq!(count(18, &bytes, false).unwrap(), 7);
        let complete = encode(18, &mut [pattern(2, 3, 0, 63)], false, &RUN).unwrap();
        assert_eq!(complete.len(), 4 + 1 + 11);
        for end in 1..bytes.len() {
            assert!(count(18, &bytes[..end], false).is_err());
        }
        assert!(count(18, &[bytes.as_slice(), bytes.as_slice()].concat(), false).is_err());
        assert!(count(18, &Shape::of(&row).header((1 << 22) - 1), false).is_err());
        assert!(count(17, &bytes, false).is_err());
        let mut out = Vec::with_capacity(8);
        for (i, v) in [(3, 255), (4, 0), (4, 3), (18, 0x7c), (18, 0x80)] {
            let mut bad = bytes.clone();
            bad[i] = v;
            assert!(expand(&codec, &bad, false, &[], None, &mut out, &RUN).is_err());
            out.clear();
        }
        // After the two 35-bit pairs, set the third right label to zero.
        let mut unordered = complete;
        unordered[5 + 8] &= 0x3f;
        unordered[5 + 9..].fill(0);
        assert!(expand(&codec, &unordered, false, &[], None, &mut out, &RUN).is_err());
        // Preserve the literal mask's popcount but leave two empty rows.
        let mut literal = encode(18, &mut [pattern(4, 4, 0, 0xc639)], false, &RUN).unwrap();
        let mut pos = 70 + 4 * 18;
        put(&mut literal[5..], &mut pos, 0xff, 16);
        assert!(expand(&codec, &literal, false, &[], None, &mut out, &RUN).is_err());
        for mask in [511 ^ 3, 511 ^ 9, 512 | row.mask] {
            assert!(encode(18, &mut [Pattern { mask, ..row }], false, &RUN).is_err());
        }
        for (i, value) in [(1, 0), (4, 3), (5, 1 << 18), (9, 1)] {
            let mut bad = row;
            bad.labels[i] = value;
            assert!(encode(18, &mut [bad], false, &RUN).is_err());
        }
        assert!(encode(18, &mut [row, row], false, &RUN).is_err());
        assert!(expand(&codec, &bytes, false, &[], None, &mut Vec::new(), &RUN).is_err());
        let stop = AtomicBool::new(true);
        assert!(encode(18, &mut [row], false, &stop).is_err());
        assert!(expand(&codec, &bytes, false, &[], None, &mut out, &stop).is_err());
    }

    #[test]
    fn focused_decode_checks_order_across_upper_blocks_even_with_no_matches() {
        let codec = fields(20);
        let mut rows = Vec::new();
        for i in 0..=4096 {
            let mut p = pattern(2, 3, 0, 63);
            p.labels[3] += 2 * i;
            p.labels[4] += 2 * i;
            rows.push(p);
        }
        let mut bytes = encode(20, &mut rows, false, &RUN).unwrap();
        let mut out = Vec::with_capacity(6 * rows.len());
        expand(&codec, &bytes, false, &[], None, &mut out, &RUN).unwrap();
        assert_eq!(out.len(), 6 * rows.len());
        out.clear();
        // The 4097th one begins a new block. Replace its body with row
        // zero, including the next row's two zero low bits as padding.
        let group = Group::new(20, Shape::of(&rows[0]), rows.len(), false);
        let body = 4 + group.upper_bits.div_ceil(8);
        let last = body + 4096 * group.width / 8;
        bytes.copy_within(body..body + group.width.div_ceil(8), last);
        assert_eq!(count(20, &bytes, false).unwrap(), 6 * rows.len());
        let focus = Some([u32::MAX; 4]);
        assert!(expand(&codec, &bytes, false, &[], focus, &mut out, &RUN).is_err());
    }
}
