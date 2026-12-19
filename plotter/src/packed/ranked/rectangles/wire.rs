//! Seven little-endian u32 counts, followed by one sorted section for
//! each nonempty row class. The upper bit vector and the fixed-width fields
//! are separately byte-aligned, LSB first. Bit 30 in a count selects Rice
//! gaps with a restart table instead of the original Elias–Fano upper vector.
//! The top bit of the first count flags a tail for unions of rectangles.
//! Bit 29 enables ranked endpoint nibbles for a three- or four-label
//! section, or for the union tail when set on the first count.
//! No ordinary count can use this bit under the per-member edge limit.
mod extra;
mod tops;
use super::codec::Fields;
use crate::invalid;
use dg_xch_pos2::compute::{allocate, check_cancelled};
use rayon::prelude::*;
use std::io::Result;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

const HEADER: usize = 7 * 4;
const UNION: u32 = 1 << 31;
const RICE: u32 = 1 << 30;
const TOPS: u32 = 1 << 29;
const BLOCK: usize = 128;
const BATCH: usize = 8192;
const _: () = assert!(BATCH > 0 && BATCH.is_multiple_of(8));

#[derive(Clone, Copy, Default)]
struct Section {
    low: u32,
    high_bytes: usize,
    body_bits: usize,
    rice: bool,
    ranked: bool,
}

impl Section {
    fn prefix(self) -> usize {
        self.high_bytes
            + if self.rice {
                4 + 2 * self.high_bytes.div_ceil(BLOCK)
            } else {
                0
            }
    }

    fn bytes(self) -> usize {
        self.prefix() + self.body_bits.div_ceil(8)
    }

    fn rank(&mut self, n: usize, count: usize) {
        // A pair followed by literal labels took 28n - 1 bits.
        self.body_bits -= count * (4 * n - 1 - tops::bits(n) as usize);
        self.ranked = true;
    }

    fn rice(self, count: usize, high_bytes: usize) -> Option<Self> {
        // Every row contributes one set bit. The sum of gap quotients is
        // at most the quotient of the largest representable key.
        if count == 0
            || !(count.div_ceil(8)..=(count + (2 << count.ilog2()) - 1).div_ceil(8))
                .contains(&high_bytes)
        {
            return None;
        }
        let section = Self {
            low: self.low - 1,
            high_bytes,
            body_bits: self.body_bits - count,
            rice: true,
            ranked: self.ranked,
        };
        (section.bytes() < self.bytes()).then_some(section)
    }
}

struct Plan {
    sections: [Section; 7],
    bytes: usize,
    fragments: usize,
}

impl Plan {
    fn new(k: u32, counts: [usize; 7]) -> Result<Self> {
        if !(18..=28).contains(&k) || !k.is_multiple_of(2) {
            return Err(invalid("invalid rectangle k"));
        }
        let mut sections = [Section::default(); 7];
        let mut fragments = 0;
        let mut bytes = HEADER;
        let pair_bits = 2 * k - 1;
        for (i, count) in counts.into_iter().enumerate() {
            if count == 0 {
                continue;
            }
            let n = i + 2;
            // Bound untrusted counts before multiplying, including on 32-bit hosts.
            if count > ((1usize << (k - 4)) - fragments) / (2 * n) {
                return Err(invalid("too many rectangle fragments"));
            }
            fragments += count * 2 * n;
            let high = count.ilog2();
            let low = pair_bits - high;
            // A one at i + high(key_i) represents the i-th sorted key.
            let high_bytes = (count + (1usize << high) - 1).div_ceil(8);
            let body_bits = count * ((low + pair_bits) as usize + i * k as usize);
            bytes += high_bytes + body_bits.div_ceil(8);
            sections[i] = Section {
                low,
                high_bytes,
                body_bits,
                rice: false,
                ranked: false,
            };
        }
        if bytes > 1usize << (k - 2) {
            return Err(invalid("rectangle data exceeds size bound"));
        }
        Ok(Self {
            sections,
            bytes,
            fragments,
        })
    }
}

// Walk the shorter forward arc on the k-bit circle. Diametrically opposite
// pairs start at their smaller endpoint, leaving the other orientation unused.
fn pair(k: u32, a: u32, b: u32) -> u64 {
    let span = 1u32 << k;
    let gap = b - a;
    let (start, distance) = if gap <= span / 2 {
        (a, gap)
    } else {
        (b, span - gap)
    };
    (u64::from(start) << (k - 1)) | u64::from(distance - 1)
}

fn unpair(k: u32, code: u64) -> Result<[u32; 2]> {
    let half = 1u32 << (k - 1);
    let start = (code >> (k - 1)) as u32;
    let distance = (code as u32 & (half - 1)) + 1;
    if code >> (2 * k - 1) != 0 || (distance == half && start >= half) {
        return Err(invalid("noncanonical rectangle pair"));
    }
    let end = (start + distance) & (2 * half - 1);
    Ok([start.min(end), start.max(end)])
}

// A field uses at most 55 bits, so it fits in one word at any byte offset.
fn put(body: &mut [u8], pos: &mut usize, value: u64, width: u32) {
    let offset = *pos % 8;
    let bytes = &mut body[*pos / 8..];
    let mut word = (value << offset).to_le_bytes();
    // Fields advance in order. Only the first byte can already contain bits.
    word[0] |= bytes[0];
    if let Some(out) = bytes.first_chunk_mut::<8>() {
        *out = word;
    } else {
        bytes.copy_from_slice(&word[..bytes.len()]);
    }
    *pos += width as usize;
}

// Let x be a sorted pair key, b the number of low bits and p its
// predecessor (initially zero). The unary Rice quotient (x-p)>>b is
// high(x)-high(p) minus one whenever low(x)<low(p). Store absolute low
// fields, and count these wraps in each BLOCK bytes of the unary stream.
// A parallel worker only needs the preceding low field and the prefix
// sum of wrap counts to reconstruct its keys independently.
fn choose_section(
    k: u32,
    rows: &[[u32; 10]],
    section: Section,
    cancelled: &AtomicBool,
) -> Result<Section> {
    if k != 28 || rows.len() < BLOCK {
        return Ok(section);
    }
    let mut previous = 0;
    let mut bits = rows.len();
    for batch in rows.chunks(BATCH) {
        check_cancelled(cancelled)?;
        for row in batch {
            let code = pair(k, row[0], row[1]);
            bits += ((code - previous) >> (section.low - 1)) as usize;
            previous = code;
        }
    }
    Ok(section
        .rice(rows.len(), bits.div_ceil(8))
        .unwrap_or(section))
}

fn pack_section(
    k: u32,
    end: usize,
    rows: &[[u32; 10]],
    section: Section,
    prefix: &mut [u8],
    body: &mut [u8],
    cancelled: &AtomicBool,
) -> Result<()> {
    let prefix = if section.rice {
        prefix[..4].copy_from_slice(&(section.high_bytes as u32).to_le_bytes());
        &mut prefix[4..]
    } else {
        prefix
    };
    let (upper, wraps) = prefix.split_at_mut(section.high_bytes);
    let mask = (1u64 << section.low) - 1;
    let mut previous = 0;
    let mut skipped = 0;
    for (i, row) in rows.iter().enumerate() {
        if i.is_multiple_of(BATCH) {
            check_cancelled(cancelled)?;
        }
        let code = pair(k, row[0], row[1]);
        let wrap = section.rice && (code & mask) < previous;
        previous = code & mask;
        skipped += usize::from(wrap);
        let bit = i + (code >> section.low) as usize - skipped;
        upper[bit / 8] |= 1 << (bit % 8);
        if wrap {
            let slot = &mut wraps.as_chunks_mut::<2>().0[bit / 8 / BLOCK];
            *slot = (u16::from_le_bytes(*slot) + 1).to_le_bytes();
        }
    }

    let width = section.body_bits / rows.len();
    body.par_chunks_mut(BATCH / 8 * width)
        .enumerate()
        .try_for_each(|(i, body)| -> Result<()> {
            check_cancelled(cancelled)?;
            let first = i * BATCH;
            let mut pos = 0;
            for j in first..(first + BATCH).min(rows.len()) {
                let row = &rows[j];
                if j > 0 && rows[j - 1] == *row {
                    return Err(invalid("duplicate rectangle row"));
                }
                let code = pair(k, row[0], row[1]);
                put(body, &mut pos, code & mask, section.low);
                if section.ranked {
                    let left = &row[2..end];
                    put(body, &mut pos, tops::rank(left), tops::bits(left.len()));
                    tops::write(body, &mut pos, left);
                } else {
                    put(body, &mut pos, pair(k, row[2], row[3]), 2 * k - 1);
                    for &a in &row[4..end] {
                        put(body, &mut pos, u64::from(a), k);
                    }
                }
            }
            Ok(())
        })
}

pub(super) fn encode(
    k: u8,
    entries: &mut [Vec<[u32; 10]>; 7],
    layered: bool,
    cancelled: &AtomicBool,
) -> Result<Vec<u8>> {
    check_cancelled(cancelled)?;
    let k = u32::from(k);
    let counts = entries.each_ref().map(Vec::len);
    let plan = Plan::new(k, counts)?;
    let mut bytes = allocate(plan.bytes)?;
    rayon::iter::repeat_n(0u8, plan.bytes)
        .with_min_len(1 << 20)
        .collect_into_vec(&mut bytes);
    let (header, mut rest) = bytes.split_at_mut(HEADER);
    for (i, rows) in entries.iter_mut().enumerate() {
        if rows.is_empty() {
            continue;
        }
        let end = i + 4;
        rows.par_chunks(BATCH).try_for_each(|batch| -> Result<()> {
            check_cancelled(cancelled)?;
            for row in batch {
                if row[0] >= row[1]
                    || row[1] >= 1 << k
                    || row[end - 1] >= 1 << k
                    || row[2..end].windows(2).any(|p| p[0] >= p[1])
                    || row[end..].iter().any(|&v| v != 0)
                {
                    return Err(invalid("invalid rectangle endpoints or padding"));
                }
            }
            Ok(())
        })?;
        check_cancelled(cancelled)?;
        let key = |r: &[u32; 10]| pair(k, r[0], r[1]);
        rows.par_sort_unstable_by(|a, b| {
            key(a).cmp(&key(b)).then_with(|| a[2..end].cmp(&b[2..end]))
        });
        let mut section = plan.sections[i];
        if layered {
            if k == 28 && (1..=2).contains(&i) && rows.len() >= 8 {
                section.rank(i + 2, rows.len());
            }
            section = choose_section(k, rows, section, cancelled)?;
        }
        let count = counts[i] as u32
            | if section.rice { RICE } else { 0 }
            | if section.ranked { TOPS } else { 0 };
        header[4 * i..4 * i + 4].copy_from_slice(&count.to_le_bytes());
        let (prefix, tail) = rest.split_at_mut(section.prefix());
        let (body, tail) = tail.split_at_mut(section.body_bits.div_ceil(8));
        rest = tail;
        pack_section(k, end, rows, section, prefix, body, cancelled)?;
    }
    let written = plan.bytes - rest.len();
    bytes.truncate(written);
    check_cancelled(cancelled)?;
    Ok(bytes)
}

pub(in crate::packed::ranked) fn requires_layered(bytes: &[u8]) -> bool {
    // The same DGXT compatibility guard applies to both DGXP extensions.
    bytes[..HEADER]
        .as_chunks::<4>()
        .0
        .iter()
        .any(|word| u32::from_le_bytes(*word) & (RICE | TOPS) != 0)
}

pub(super) fn union(
    k: u8,
    rows: &mut super::Rows,
    patterns: &mut [super::Pattern],
    layered: bool,
    cancelled: &AtomicBool,
) -> Result<Option<Vec<u8>>> {
    let ranked = layered && k == 28 && patterns.len() >= 8;
    let (base, extra) = rayon::join(
        || encode(k, rows, layered, cancelled),
        || extra::encode(k, patterns, ranked, cancelled),
    );
    let (mut base, extra) = (base?, extra?);
    if extra.is_empty() || base.len() + extra.len() > 1usize << (k - 2) {
        return Ok(None);
    }
    base.try_reserve_exact(extra.len())
        .map_err(std::io::Error::other)?;
    base[3] |= ((UNION | if ranked { TOPS } else { 0 }) >> 24) as u8;
    base.extend_from_slice(&extra);
    Ok(Some(base))
}

// The section plan and the number of ones in each block are checked before
// reading the body. No individual field spans more than eight bytes.
#[inline]
fn get(body: &[u8], pos: &mut usize, width: u32) -> u64 {
    let offset = *pos & 7;
    let rest = &body[*pos >> 3..];
    let word = if let Some(bytes) = rest.first_chunk::<8>() {
        u64::from_le_bytes(*bytes)
    } else {
        let mut last = [0; 8];
        last[..rest.len()].copy_from_slice(rest);
        u64::from_le_bytes(last)
    };
    *pos += width as usize;
    (word >> offset) & ((1u64 << width) - 1)
}

type Key = (u64, [u32; 8]);

struct Span<'a> {
    first_row: usize,
    first_bit: usize,
    wraps: Option<u16>,
    upper: &'a [u8],
    words: usize,
    bounds: Option<(Key, Key)>,
}

struct Block<'a> {
    first_row: usize,
    first_bit: usize,
    wraps: Option<u16>,
    upper: &'a [u8],
    output: &'a mut [u64],
}

impl Block<'_> {
    fn expand(
        &mut self,
        codec: &Fields,
        n: usize,
        section: Section,
        body: &[u8],
        marks: &[AtomicU8],
        cancelled: &AtomicBool,
    ) -> Result<(Key, Key)> {
        check_cancelled(cancelled)?;
        let k = codec.k();
        let low = section.low;
        let width = low
            + if section.ranked {
                tops::bits(n) + n as u32 * tops::LOW
            } else {
                n as u32 * k - 1
            };
        let mut pos = self.first_row * width as usize;
        let mut previous_low = if self.wraps.is_some() && self.first_row > 0 {
            let mut before = pos - width as usize;
            get(body, &mut before, low)
        } else {
            0
        };
        let mut wraps = 0u16;
        let mut first = None;
        let mut previous = None;
        let mut rows = self.output.chunks_exact_mut(n * 2);
        let mut row = self.first_row;
        for (byte, &mask) in self.upper.iter().enumerate() {
            let mut ones = mask;
            while ones != 0 {
                let bit = self.first_bit + byte * 8 + ones.trailing_zeros() as usize;
                ones &= ones - 1;
                let value = get(body, &mut pos, low);
                if self.wraps.is_some() {
                    wraps += u16::from(value < previous_low);
                    previous_low = value;
                }
                let high = bit - row + usize::from(wraps);
                let key = ((high as u64) << low) | value;
                let [b, d] = unpair(k, key)?;
                let mut left = [0u32; 8];
                if section.ranked {
                    let rank = get(body, &mut pos, tops::bits(n));
                    tops::read(body, &mut pos, &mut left[..n], rank, None)?;
                } else {
                    left[..2].copy_from_slice(&unpair(k, get(body, &mut pos, 2 * k - 1))?);
                    for j in 2..n {
                        left[j] = get(body, &mut pos, k) as u32;
                        if left[j - 1] >= left[j] {
                            return Err(invalid("unordered rectangle endpoints"));
                        }
                    }
                }
                if previous.is_some_and(|prev| prev >= (key, left)) {
                    return Err(invalid("unordered rectangle rows"));
                }
                if first.is_none() {
                    first = Some((key, left));
                }
                previous = Some((key, left));
                let out = rows
                    .next()
                    .ok_or_else(|| invalid("invalid rectangle block"))?;
                for (pair, &a) in out.as_chunks_mut::<2>().0.iter_mut().zip(&left[..n]) {
                    let base = u64::from(a) << k;
                    *pair = [base | u64::from(b), base | u64::from(d)];
                }
                row += 1;
            }
        }
        if self.wraps.is_some_and(|count| count != wraps) {
            return Err(invalid("incorrect rectangle wrap count"));
        }
        if !marks.is_empty() {
            let mark = |x: usize| {
                marks[x >> 3].fetch_or(1 << (x & 7), Ordering::Relaxed);
            };
            if n == 2 && k == 28 {
                // Each 2x2 body emits (a,b), (a,d), (c,b), (c,d). Opposite
                // corners alone name all four labels. Fetch a small group
                // of cache lines before doing the contended atomic updates.
                let labels = |[x, _, _, y]: [u64; 4]| {
                    [
                        (x >> 28) as usize,
                        (x & 0x0fff_ffff) as usize,
                        (y >> 28) as usize,
                        (y & 0x0fff_ffff) as usize,
                    ]
                };
                for chunk in self.output.as_chunks::<4>().0.chunks(48) {
                    for &row in chunk {
                        for x in labels(row) {
                            let _ = marks[x >> 3].load(Ordering::Relaxed);
                        }
                    }
                    for &row in chunk {
                        for x in labels(row) {
                            mark(x);
                        }
                    }
                }
            } else {
                let mask = (1usize << k) - 1;
                for row in self.output.chunks_exact(2 * n) {
                    mark(row[0] as usize & mask);
                    mark(row[1] as usize & mask);
                    for pair in row.as_chunks::<2>().0 {
                        mark((pair[0] >> k) as usize);
                    }
                }
            }
        }
        codec.encode_batch(self.output);
        first
            .zip(previous)
            .ok_or_else(|| invalid("empty rectangle block"))
    }
}

#[cfg(test)]
pub(super) fn decode(codec: &Fields, bytes: &[u8], cancelled: &AtomicBool) -> Result<Vec<u64>> {
    scan(codec, bytes, None, &[], cancelled)
}

// A farmer handling one challenge can discard unrelated regions immediately.
// The whole table still passes the length, order, padding and CRC checks.
// Like the ranked residual, duplicate checks apply to the requested regions.
// Full reads and both conversion directions check all reconstructed edges.
pub(super) fn scan(
    codec: &Fields,
    bytes: &[u8],
    focus: Option<super::Regions>,
    marks: &[AtomicU8],
    cancelled: &AtomicBool,
) -> Result<Vec<u64>> {
    check_cancelled(cancelled)?;
    let header = bytes
        .get(..HEADER)
        .ok_or_else(|| invalid("short rectangle header"))?;
    let words = header.as_chunks::<4>().0;
    let mut counts: [usize; 7] = std::array::from_fn(|i| u32::from_le_bytes(words[i]) as usize);
    let extended = counts[0] & UNION as usize != 0;
    counts[0] &= !(UNION as usize);
    let rice = counts.map(|n| n & RICE as usize != 0);
    let ranked = counts.map(|n| n & TOPS as usize != 0);
    counts = counts.map(|n| n & !((RICE | TOPS) as usize));
    if (ranked[0] && !extended) || (codec.k() != 28 && ranked.contains(&true)) {
        return Err(invalid("invalid ranked rectangle header"));
    }
    let mut plan = Plan::new(codec.k(), counts)?;
    let mut offset = HEADER;
    for (i, section) in plan.sections.iter_mut().enumerate() {
        if i > 0 && ranked[i] {
            if i > 2 || counts[i] == 0 {
                return Err(invalid("invalid ranked rectangle class"));
            }
            section.rank(i + 2, counts[i]);
        }
        if rice[i] {
            let raw = bytes
                .get(offset..)
                .and_then(|tail| tail.first_chunk::<4>())
                .ok_or_else(|| invalid("short rectangle Rice header"))?;
            let length = u32::from_le_bytes(*raw) as usize;
            *section = section
                .rice(counts[i], length)
                .ok_or_else(|| invalid("invalid rectangle Rice length"))?;
        }
        offset += section.bytes();
    }
    plan.bytes = offset;
    if bytes.len() < plan.bytes || bytes.len() > 1usize << (codec.k() - 2) {
        return Err(invalid("incorrect rectangle data length"));
    }
    let (bytes, tail) = bytes.split_at(plan.bytes);
    if extended == tail.is_empty() {
        return Err(invalid("missing or unexpected rectangle extension"));
    }
    let added = if extended {
        extra::count(codec.k(), tail, ranked[0])?
    } else {
        0
    };
    if (extended && added == 0) || added > (1usize << (codec.k() - 4)) - plan.fragments {
        return Err(invalid("invalid rectangle extension size"));
    }
    let total = plan.fragments + added;
    let limit = focus.map_or(0, |f| super::codec::MAX_COUNT * f.len());
    let mut selected = allocate(limit.min(total))?;
    let words = if focus.is_some() {
        plan.fragments.min(1 << 21)
    } else {
        plan.fragments
    };
    let mut scratch = allocate(if focus.is_some() { words } else { total })?;
    rayon::iter::repeat_n(0u64, words)
        .with_min_len(1 << 16)
        .collect_into_vec(&mut scratch);
    let mut written = 0;
    let mut rest = &bytes[HEADER..];
    for (i, count) in counts.into_iter().enumerate() {
        if count == 0 {
            continue;
        }
        let n = i + 2;
        let section = plan.sections[i];
        let (prefix, tail) = rest.split_at(section.prefix());
        let (upper, wraps) =
            prefix[if section.rice { 4 } else { 0 }..].split_at(section.high_bytes);
        if section.rice && upper.last() == Some(&0) {
            return Err(invalid("noncanonical rectangle Rice padding"));
        }
        let (body, tail) = tail.split_at(section.body_bits.div_ceil(8));
        rest = tail;
        if !section.body_bits.is_multiple_of(8)
            && body[body.len() - 1] >> (section.body_bits % 8) != 0
        {
            return Err(invalid("invalid rectangle body padding"));
        }
        // Count the upper bits once. Every body and output slice below
        // follows from these counts, even for a malformed all-ones block.
        let block_size = if focus.is_some() || section.rice {
            BLOCK
        } else {
            512
        };
        let mut blocks = allocate(upper.len().div_ceil(block_size))?;
        let mut first_row = 0;
        let mut prior_wraps = 0;
        for (j, mask) in upper.chunks(block_size).enumerate() {
            let ones = mask.iter().map(|x| x.count_ones() as usize).sum::<usize>();
            let wraps = section
                .rice
                .then(|| u16::from_le_bytes(wraps.as_chunks::<2>().0[j]));
            let count = usize::from(wraps.unwrap_or(0));
            if count > ones {
                return Err(invalid("excess rectangle wraps"));
            }
            if ones > 0 {
                blocks.push(Span {
                    first_row,
                    first_bit: j * block_size * 8 + prior_wraps,
                    wraps,
                    upper: mask,
                    words: ones * 2 * n,
                    bounds: None,
                });
                first_row += ones;
                prior_wraps += count;
            }
        }
        if first_row != count {
            return Err(invalid("incorrect rectangle row count"));
        }

        // Give each worker a disjoint slice. During a full read every
        // block owns its final output. For a challenge, each worker can
        // reuse one slice for many blocks and retain only matching values.
        // Cap the number of jobs by the scratch budget, regardless of
        // thread count. No large arrays live on worker stacks.
        let largest = (block_size * 8 * 2 * n).min(words);
        let per_job = if focus.is_some() {
            blocks.len().div_ceil(words / largest)
        } else {
            1
        };
        let mut jobs = allocate(blocks.len().div_ceil(per_job))?;
        let mut remaining = &mut scratch[written..];
        for group in blocks.chunks_mut(per_job) {
            let len = if focus.is_some() {
                largest
            } else {
                group[0].words
            };
            let (output, next) = remaining.split_at_mut(len);
            remaining = next;
            jobs.push((group, output));
        }
        if focus.is_none() {
            written += count * 2 * n;
        }

        let collected = std::sync::Mutex::new(&mut selected);
        jobs.into_par_iter()
            .try_for_each(|(group, output)| -> Result<()> {
                for span in group {
                    let mut block = Block {
                        first_row: span.first_row,
                        first_bit: span.first_bit,
                        wraps: span.wraps,
                        upper: span.upper,
                        output: &mut output[..span.words],
                    };
                    span.bounds = Some(block.expand(codec, n, section, body, marks, cancelled)?);
                    if let Some(indexes) = focus {
                        let shift = codec.k() + 7;
                        for &v in block.output.iter() {
                            if indexes.contains(&((v >> shift) as u32)) {
                                let mut out = collected
                                    .lock()
                                    .map_err(|_| std::io::Error::other("rectangle output lock"))?;
                                if out.len() >= limit {
                                    return Err(invalid("oversized rectangle challenge"));
                                }
                                out.push(v);
                            }
                        }
                    }
                }
                Ok(())
            })?;
        let mut previous = None;
        for span in blocks {
            let (first, last) = span
                .bounds
                .ok_or_else(|| invalid("missing rectangle row"))?;
            if previous.is_some_and(|end| end >= first) {
                return Err(invalid("unordered rectangle blocks"));
            }
            previous = Some(last);
        }
    }
    check_cancelled(cancelled)?;
    let mut fragments = if focus.is_some() { selected } else { scratch };
    if extended {
        extra::expand(
            codec,
            tail,
            ranked[0],
            marks,
            focus,
            &mut fragments,
            cancelled,
        )?;
        if (focus.is_none() && fragments.len() != total)
            || (focus.is_some() && fragments.len() > limit)
        {
            return Err(invalid("invalid rectangle extension output"));
        }
    }
    fragments.par_sort_unstable();
    check_cancelled(cancelled)?;
    if fragments
        .par_windows(2)
        .with_min_len(8192)
        .any(|w| w[0] == w[1])
    {
        return Err(invalid("duplicate rectangle edge"));
    }
    Ok(fragments)
}

#[cfg(test)]
mod tests {
    use super::*;

    static RUN: AtomicBool = AtomicBool::new(false);
    type Rows = [Vec<[u32; 10]>; 7];

    #[test]
    fn ranked_endpoints_combine_with_rice_and_mixed_union_masks() {
        let params = dg_xch_pos2::ProofParams::for_group([48; 32].into(), 1, 2, 28, 2).unwrap();
        let codec = Fields::new(params).unwrap();
        let mut rows = Rows::default();
        let mut patterns = Vec::new();
        for i in 0..=8192u32 {
            let a = i * 16;
            let b = i << 14;
            rows[1].push([b, b + 1, a, a + 1, a + 2, 0, 0, 0, 0, 0]);
            rows[2].push([b, b + 1, a + 3, a + 4, a + 5, (1 << 27) + a, 0, 0, 0, 0]);
            patterns.push(super::super::Pattern {
                left: 3,
                right: 3,
                labels: [
                    1 << 24 | a,
                    1 << 25 | a,
                    1 << 26 | a,
                    a + 6,
                    a + 7,
                    (1 << 28) - 1 - a,
                    0,
                    0,
                    0,
                    0,
                ],
                mask: 511 ^ 1 ^ 16,
            });
        }
        let legacy = union(28, &mut rows, &mut patterns, false, &RUN)
            .unwrap()
            .unwrap();
        let bytes = union(28, &mut rows, &mut patterns, true, &RUN)
            .unwrap()
            .unwrap();
        assert_eq!(
            u32::from_le_bytes(bytes[..4].try_into().unwrap()),
            UNION | TOPS
        );
        for start in [4, 8] {
            let count = u32::from_le_bytes(bytes[start..start + 4].try_into().unwrap());
            assert_eq!(count, RICE | TOPS | 8193);
        }
        assert!(bytes.len() + 7 * 1024 < legacy.len());
        let expected = decode(&codec, &legacy, &RUN).unwrap();
        assert_eq!(decode(&codec, &bytes, &RUN).unwrap(), expected);
        rows[1].reverse();
        patterns.reverse();
        assert_eq!(
            union(28, &mut rows, &mut patterns, true, &RUN)
                .unwrap()
                .unwrap(),
            bytes
        );
        let focus = [0, 1, 2, 3].map(|i| (expected[i * 32768] >> 35) as u32);
        let selected = scan(&codec, &bytes, Some(focus), &[], &RUN).unwrap();
        assert!(
            selected.iter().eq(expected
                .iter()
                .filter(|&&v| focus.contains(&((v >> 35) as u32))))
        );
        for i in [0, 1, 2, 3] {
            let mut bad = bytes.clone();
            bad[4 * i + 3] ^= (TOPS >> 24) as u8;
            assert!(scan(&codec, &bad, Some([0; 4]), &[], &RUN).is_err());
        }
        let mut header = [0; HEADER];
        header[3] = (TOPS >> 24) as u8;
        assert!(decode(&codec, &header, &RUN).is_err());
        let smaller =
            Fields::new(dg_xch_pos2::ProofParams::for_group([48; 32].into(), 1, 2, 26, 2).unwrap())
                .unwrap();
        assert!(decode(&smaller, &bytes, &RUN).is_err());
    }

    #[test]
    fn rice_wraps_cross_restart_and_empty_blocks_in_mixed_tables() {
        let params = dg_xch_pos2::ProofParams::for_group([5; 32].into(), 0, 0, 28, 2).unwrap();
        let codec = Fields::new(params).unwrap();
        let mut rows = Rows::default();
        // With b=42, the low fields alternate between zero and 1<<27.
        // The gap before row 1024 leaves multiple restart blocks empty.
        for i in (0..=4096u32).rev() {
            let high = if i < 1024 { i } else { i + 3072 };
            let x = (high << 15) | (i & 1);
            rows[0].push([x, x + 1, 2 * i, 2 * i + 1, 0, 0, 0, 0, 0, 0]);
        }
        rows[1].push([2, 3, 9000, 9001, 9002, 0, 0, 0, 0, 0]);
        let tail = super::super::Pattern {
            left: 2,
            right: 3,
            labels: [0, 1, 2, 9010, 9011, 0, 0, 0, 0, 0],
            mask: 63,
        };
        let encode_table = |rows: &mut Rows, layered| {
            union(28, rows, &mut [tail], layered, &RUN)
                .unwrap()
                .unwrap()
        };
        let old = encode_table(&mut rows, false);
        let bytes = encode_table(&mut rows, true);
        assert!(!requires_layered(&old));
        assert!(requires_layered(&bytes));
        assert_eq!(&bytes[..4], &(UNION | RICE | 4097).to_le_bytes());
        assert_eq!(&bytes[4..8], &1u32.to_le_bytes());
        // 4097 rows + 7168 high increments - 2048 wraps = 9217 bits.
        assert_eq!(&bytes[HEADER..HEADER + 4], &1153u32.to_le_bytes());
        assert_eq!(bytes.len() + 359, old.len());
        let expected = decode(&codec, &old, &RUN).unwrap();
        assert_eq!(decode(&codec, &bytes, &RUN).unwrap(), expected);
        let focus = [0, 1, 2, 3].map(|i| (expected[4000 * i] >> 35) as u32);
        let matching = scan(&codec, &bytes, Some(focus), &[], &RUN).unwrap();
        assert!(
            matching.iter().eq(expected
                .iter()
                .filter(|&&v| focus.contains(&((v >> 35) as u32))))
        );

        let wraps = HEADER + 4 + 1153;
        for offset in [wraps, wraps + 6, wraps + 18] {
            let mut bad = bytes.clone();
            bad[offset] ^= 1;
            assert!(scan(&codec, &bad, Some([0; 4]), &[], &RUN).is_err());
        }
        for length in [0u32, u32::MAX] {
            let mut bad = bytes.clone();
            bad[HEADER..HEADER + 4].copy_from_slice(&length.to_le_bytes());
            assert!(decode(&codec, &bad, &RUN).is_err());
        }
        assert!(decode(&codec, &bytes[..HEADER + 3], &RUN).is_err());
    }

    #[test]
    fn rice_falls_back_when_restart_bytes_erase_the_gain() {
        let mut rows = Rows::default();
        for i in 0..1024u32 {
            let x = (2 * i + 1) << 17;
            rows[0].push([x, x + 1, 2 * i, 2 * i + 1, 0, 0, 0, 0, 0, 0]);
        }
        let old = encode(28, &mut rows, false, &RUN).unwrap();
        assert!(!requires_layered(&old));
        assert_eq!(encode(28, &mut rows, true, &RUN).unwrap(), old);
    }

    #[test]
    fn only_layered_candidates_can_emit_rice_and_dgxt_rejects_them() {
        use super::super::RectangleTable;
        let params = dg_xch_pos2::ProofParams::for_group([8; 32].into(), 0, 0, 28, 2).unwrap();
        let candidates: Vec<_> = (0..4097u32)
            .map(|i| [2 * i, 2 * i + 1, i << 15, (i << 15) + 1])
            .collect();
        let old = RectangleTable::from_candidates(&params, candidates.clone(), &RUN).unwrap();
        assert!(!requires_layered(&old.bytes));
        let expected = old.fragments().to_vec();
        drop(old);
        let layered = RectangleTable::from_layered_candidates(&params, candidates, &RUN).unwrap();
        assert!(requires_layered(&layered.bytes));
        assert_eq!(layered.fragments(), expected);
        let mut output = Vec::new();
        assert!(
            layered
                .write(&mut output, &params, &vec![0; 1 << 25], &RUN)
                .is_err()
        );
        assert!(output.is_empty());
    }

    #[test]
    fn overlapping_components_preserve_edges_in_full_and_focused_reads() {
        use super::super::{RectangleTable, hints};
        let k = 20;
        let params = dg_xch_pos2::ProofParams::for_group([37; 32].into(), 1, 8, k, 2).unwrap();
        let codec = Fields::new(params.clone()).unwrap();
        // One regular row, two squares sharing exactly one edge, and a
        // complete 2 × 3. The absent cells of the two squares must stay absent.
        let mut input = vec![
            [0, 1, 2, 3],
            [10, 11, 12, 13],
            [11, 15, 13, 17],
            [21, 22, 23, 24],
            [21, 22, 23, 25],
            [21, 22, 24, 25],
        ];
        let mut expected = Vec::new();
        for &[a, c, b, d] in &input {
            for x in [a, c] {
                for y in [b, d] {
                    expected.push(
                        codec
                            .reference
                            .encode_bits((u64::from(x) << k) | u64::from(y)),
                    );
                }
            }
        }
        expected.sort_unstable();
        expected.dedup();
        assert_eq!(expected.len(), 17);
        let table = RectangleTable::from_candidates(&params, input.clone(), &RUN).unwrap();
        assert_eq!(table.fragments(), expected);
        assert_ne!(table.bytes[3] & 128, 0);
        input.reverse();
        let other = RectangleTable::from_candidates(&params, input, &RUN).unwrap();
        assert_eq!(other.bytes, table.bytes);
        let mask = hints(1 << (k - 3)).unwrap();
        for &v in &expected {
            let focus = [(v >> (k + 7)) as u32; 4];
            let actual = scan(&codec, &table.bytes, Some(focus), &mask, &RUN).unwrap();
            let matching: Vec<_> = expected
                .iter()
                .copied()
                .filter(|&w| (w >> (k + 7)) == (v >> (k + 7)))
                .collect();
            assert_eq!(actual, matching);
        }
        for label in [0, 1, 2, 3, 10, 11, 12, 13, 15, 17, 21, 22, 23, 24, 25] {
            assert_ne!(
                mask[label / 8].load(Ordering::Relaxed) & (1 << (label % 8)),
                0
            );
        }
        let mut missing = table.bytes.clone();
        missing[3] &= 127;
        assert!(decode(&codec, &missing, &RUN).is_err());
        let mut rows = Rows::default();
        rows[0].push([2, 3, 0, 1, 0, 0, 0, 0, 0, 0]);
        let plain = encode(k, &mut rows, false, &RUN).unwrap();
        assert!(decode(&codec, &table.bytes[..plain.len()], &RUN).is_err());
        assert_eq!(decode(&codec, &plain, &RUN).unwrap().len(), 4);
    }

    #[test]
    fn reject_duplicated_edges_and_combined_overflow_across_sections() {
        let k = 18;
        let codec =
            Fields::new(dg_xch_pos2::ProofParams::for_group([55; 32].into(), 0, 0, k, 2).unwrap())
                .unwrap();
        let extension = super::super::Pattern {
            left: 2,
            right: 3,
            labels: [2, 3, 4, 0, 1, 0, 0, 0, 0, 0],
            mask: 63,
        };
        let mut rows = Rows::default();
        rows[0].push([2, 5, 0, 1, 0, 0, 0, 0, 0, 0]);
        let bytes = union(k, &mut rows, &mut [extension], false, &RUN)
            .unwrap()
            .unwrap();
        assert!(decode(&codec, &bytes, &RUN).is_err());
        rows[0] = (0..4096)
            .map(|i| [2 * i + 6, 2 * i + 7, 0, 1, 0, 0, 0, 0, 0, 0])
            .collect();
        let bytes = union(k, &mut rows, &mut [extension], false, &RUN)
            .unwrap()
            .unwrap();
        assert!(decode(&codec, &bytes, &RUN).is_err());
    }

    #[test]
    fn circular_pairs_include_wrap_and_only_one_tie_orientation() {
        for k in (18..=28).step_by(2) {
            let half = 1u32 << (k - 1);
            let last = 2 * half - 1;
            for [a, b] in [
                [0, 1],
                [0, last],
                [last - 1, last],
                [0, half - 1],
                [0, half],
                [0, half + 1],
                [half - 1, last],
            ] {
                let code = pair(k, a, b);
                assert!(code < 1 << (2 * k - 1));
                assert_eq!(unpair(k, code).unwrap(), [a, b]);
            }
            let alternate = (u64::from(half) << (k - 1)) | u64::from(half - 1);
            assert!(unpair(k, alternate).is_err());
            assert!(unpair(k, 1 << (2 * k - 1)).is_err());
        }
    }

    #[test]
    fn all_classes_and_equal_right_pairs_roundtrip_in_canonical_order() {
        for k in (18u8..=28).step_by(2) {
            let codec = Fields::new(
                dg_xch_pos2::ProofParams::for_group([9; 32].into(), 1, 0, k, 2).unwrap(),
            )
            .unwrap();
            let mut entries: Rows = Default::default();
            let empty = encode(k, &mut entries, false, &RUN).unwrap();
            assert!(decode(&codec, &empty, &RUN).unwrap().is_empty());
            let last = (1 << k) - 1;
            let half = 1 << (k - 1);
            entries[0].push([0, half, 1, 2, 0, 0, 0, 0, 0, 0]);
            entries[0].push([0, half, 0, last, 0, 0, 0, 0, 0, 0]);
            entries[0].push([3, last, 0, half, 0, 0, 0, 0, 0, 0]);
            for (i, rows) in entries.iter_mut().enumerate() {
                for j in (0..(1 << i)).rev() {
                    let mut row = [0; 10];
                    row[0] = 1000 * (i as u32 + 1) + j * 2;
                    row[1] = row[0] + 1;
                    for (a, v) in row[2..i + 4].iter_mut().enumerate() {
                        *v = (a as u32 + 1) * 29;
                    }
                    rows.push(row);
                }
            }
            let mut expected = Vec::new();
            for (i, rows) in entries.iter().enumerate() {
                for row in rows {
                    for &a in &row[2..i + 4] {
                        for &b in &row[..2] {
                            expected.push(
                                codec
                                    .reference
                                    .encode_bits((u64::from(a) << k) | u64::from(b)),
                            );
                        }
                    }
                }
            }
            expected.sort_unstable();
            let bytes = encode(k, &mut entries, false, &RUN).unwrap();
            assert_eq!(decode(&codec, &bytes, &RUN).unwrap(), expected);
            for rows in &mut entries {
                rows.reverse();
            }
            assert_eq!(encode(k, &mut entries, false, &RUN).unwrap(), bytes);
        }
    }

    #[test]
    fn parallel_sections_match_scalar_bits_and_reject_boundary_duplicates() {
        let k = 22u32;
        let count = 2 * BATCH + 3;
        let mut entries: Rows = Default::default();
        for j in (0..count).rev() {
            // Each split shares an upper byte, with three and seven bits
            // respectively belonging to the preceding batch.
            let high = if j <= BATCH { 3u32 } else { 7 };
            let b = (high << (k - count.ilog2())) + 17;
            let a = j as u32 * 3;
            entries[1].push([b, b + 7, a, a + 1, a + 2, 0, 0, 0, 0, 0]);
        }
        let plan = Plan::new(k, entries.each_ref().map(Vec::len)).unwrap();
        let section = plan.sections[1];
        let mut expected = vec![0u8; plan.bytes];
        expected[4..8].copy_from_slice(&(count as u32).to_le_bytes());
        let mut pos = (HEADER + section.high_bytes) * 8;
        for (j, row) in entries[1].iter().rev().enumerate() {
            let key = pair(k, row[0], row[1]);
            let bit = j + (key >> section.low) as usize;
            expected[HEADER + bit / 8] |= 1 << (bit % 8);
            for (word, width) in [
                (key, section.low),
                (pair(k, row[2], row[3]), 2 * k - 1),
                (u64::from(row[4]), k),
            ] {
                for shift in 0..width {
                    expected[pos / 8] |= (((word >> shift) & 1) as u8) << (pos % 8);
                    pos += 1;
                }
            }
        }
        assert!(encode(k as u8, &mut entries, false, &RUN).unwrap() == expected);
        // Encoding sorted the rows, so this duplicate straddles the split.
        entries[1][BATCH] = entries[1][BATCH - 1];
        assert!(encode(k as u8, &mut entries, false, &RUN).is_err());
    }

    #[test]
    fn rejects_bad_lengths_order_padding_and_cross_class_duplicates() {
        let codec =
            Fields::new(dg_xch_pos2::ProofParams::for_group([4; 32].into(), 1, 0, 18, 2).unwrap())
                .unwrap();
        let mut entries: Rows = Default::default();
        let row = [1, 2, 3, 4, 0, 0, 0, 0, 0, 0];
        for (index, value) in [(0, 2), (1, 1 << 18), (3, 3), (4, 1)] {
            let mut bad = row;
            bad[index] = value;
            entries[0] = vec![bad];
            assert!(encode(18, &mut entries, false, &RUN).is_err());
        }
        entries[0] = vec![row];
        let bytes = encode(18, &mut entries, false, &RUN).unwrap();
        for end in 0..bytes.len() {
            assert!(decode(&codec, &bytes[..end], &RUN).is_err());
        }
        let mut extra = bytes.clone();
        extra.push(0);
        assert!(decode(&codec, &extra, &RUN).is_err());
        assert!(decode(&codec, &[255; HEADER], &RUN).is_err());
        for mask in [0, 2, 3] {
            let mut bad = bytes.clone();
            bad[HEADER] = mask;
            assert!(decode(&codec, &bad, &RUN).is_err());
        }
        let mut bad = bytes.clone();
        *bad.last_mut().unwrap() |= 0x80;
        assert!(decode(&codec, &bad, &RUN).is_err());
        entries[1].push([1, 5, 3, 6, 9, 0, 0, 0, 0, 0]);
        let overlapping = encode(18, &mut entries, false, &RUN).unwrap();
        assert!(decode(&codec, &overlapping, &RUN).is_err());
        let stop = AtomicBool::new(true);
        assert!(encode(18, &mut entries, false, &stop).is_err());
        assert!(decode(&codec, &bytes, &stop).is_err());
    }

    #[test]
    fn focused_scan_matches_full_across_scratch_and_order_boundaries() {
        // All right pairs have the same upper key. The first 2^19 rows
        // fill exactly 16 MiB, forcing a focused job to reuse its slice.
        let k = 26;
        let codec =
            Fields::new(dg_xch_pos2::ProofParams::for_group([73; 32].into(), 0, 0, k, 2).unwrap())
                .unwrap();
        let mut entries: Rows = Default::default();
        let split = 1usize << 19;
        for i in 0..split + 1 {
            let a = 2 * i as u32;
            entries[0].push([0, 1, a, a + 1, 0, 0, 0, 0, 0, 0]);
        }
        let mut bytes = encode(k, &mut entries, false, &RUN).unwrap();
        let all = decode(&codec, &bytes, &RUN).unwrap();
        assert_eq!(all.len(), 4 * (split + 1));
        let shift = k + 7;
        let indexes = [0, 1, 2, 3].map(|i| {
            (codec
                .reference
                .encode_bits(((2 * split) as u64 + i / 2) << k | (i & 1))
                >> shift) as u32
        });
        let selected = scan(&codec, &bytes, Some(indexes), &[], &RUN).unwrap();
        assert!(selected.len() >= 4);
        assert!(
            selected.iter().copied().eq(all
                .into_iter()
                .filter(|v| indexes.contains(&((*v >> shift) as u32))))
        );
        assert!(selected.capacity() <= super::super::codec::MAX_COUNT * indexes.len());
        let section = Plan::new(u32::from(k), entries.each_ref().map(Vec::len))
            .unwrap()
            .sections[0];
        let width = section.low as usize + 2 * k as usize - 1;
        assert!((split * width).is_multiple_of(8));
        let start = HEADER + section.high_bytes + split * width / 8;
        // Repeat the first row in the final block. The
        // disorder must be detected even on a disjoint challenge.
        bytes[start..].fill(0);
        assert!(scan(&codec, &bytes, Some([0; 4]), &[], &RUN).is_err());
        assert!(decode(&codec, &bytes, &RUN).is_err());
    }

    #[test]
    fn focused_k28_scans_mark_all_endpoints_even_for_unrequested_rows() {
        let params = dg_xch_pos2::ProofParams::for_group([81; 32].into(), 3, 0, 28, 2).unwrap();
        let codec = Fields::new(params).unwrap();
        let mut rows: Rows = Default::default();
        let mut expected = vec![0u8; 1 << 25];
        let top = (1u32 << 28) - 1;
        // Include a short batch, shared bytes and both extremes of the map.
        for i in 0..4097u32 {
            let a = i * 2;
            let b = top - a;
            let pair = [b - 1, b, a, a + 1, 0, 0, 0, 0, 0, 0];
            for label in &pair[..4] {
                expected[(*label >> 3) as usize] |= 1 << (*label & 7);
            }
            rows[0].push(pair);
        }
        let bytes = encode(28, &mut rows, false, &RUN).unwrap();
        let marks = super::super::hints(expected.len()).unwrap();
        let selected = (codec.reference.encode_bits(u64::from(top)) >> 35) as u32;
        let values = scan(&codec, &bytes, Some([selected; 4]), &marks, &RUN).unwrap();
        assert!(values.contains(&codec.reference.encode_bits(u64::from(top))));
        assert!(
            marks
                .iter()
                .zip(expected)
                .all(|(v, b)| v.load(Ordering::Relaxed) == b)
        );
    }

    #[test]
    fn count_bounds_precede_allocation() {
        for k in [0, 16, 19, 30, 32, u32::MAX] {
            assert!(Plan::new(k, [0; 7]).is_err());
        }
        let mut counts = [0; 7];
        counts[0] = 1 << 22;
        let plan = Plan::new(28, counts).unwrap();
        assert_eq!(plan.fragments, 1 << 24);
        assert!(plan.bytes <= 1 << 26);
        counts[6] = 1;
        assert!(Plan::new(28, counts).is_err());
    }
}
