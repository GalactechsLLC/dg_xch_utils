//! A fragment's high bits stay in challenge order. DGXT ranked and rectangles
//! rank six low bits. DGXP v1 uses a weighted seven-bit alphabet, with
//! two more weighted bits for bundled regions. Both ends
//! derive the alphabet from the public fragment codec and the same member-local map.
//! This is a lossless code, including when many values share a high prefix.
use super::layered::alphabet::{self, Choices};
use crate::invalid;
use crate::packed::indexed::{
    model::{MAX, MODEL},
    range::{Decoder, Encoder},
};
use dg_xch_pos2::{
    ProofCore, ProofFragmentCodec, ProofParams,
    compute::{allocate, check_cancelled},
    device::fragment_round_halves,
};
use rayon::prelude::*;
use std::io::Result;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub(super) const MAX_COUNT: usize = 8192;
// A DGXP bundle shares one arithmetic interval across eight adjacent
// ranked regions. The challenge set boundaries stay the same.
pub(super) const BUNDLE_BITS: u8 = 3;
pub(super) const BUNDLE: usize = 1 << BUNDLE_BITS;
const BAND_BITS: u32 = 2;
const BANDS: usize = 1 << BAND_BITS;
const BUNDLE_LOW: u32 = alphabet::LOW + BAND_BITS;
const LOW: u32 = 6;
const MASK: u64 = (1 << LOW) - 1;

pub(super) fn bitmap_len(k: u8) -> usize {
    1usize << (k - 3)
}

pub(super) struct Fields {
    pub(super) reference: ProofFragmentCodec,
    keys: [[u32; 4]; 4],
}
impl Fields {
    pub fn new(params: ProofParams) -> Result<Self> {
        let keys = dg_xch_pos2::compute::config(&params).fragment_keys;
        let reference = ProofCore::new(params)?.fragment_codec;
        Ok(Self { reference, keys })
    }
    pub fn k(&self) -> u32 {
        self.reference.k()
    }

    /// Apply the public codec to a whole batch. Specializing k28 as in the
    /// inverse below lets the compiler vectorize independent adjacent lanes.
    pub(super) fn encode_batch(&self, labels: &mut [u64]) {
        if self.k() == 28 {
            #[cfg(target_arch = "x86_64")]
            if std::is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 availability includes OS support for YMM state.
                // The accelerated body uses the same slice and integer rounds.
                unsafe { self.fast_k28(labels) };
                return;
            }
            self.basic_k28(labels);
        } else {
            for value in labels {
                *value = self.reference.encode_bits(*value);
            }
        }
    }
    // Inline the scalar loop under the feature attribute so LLVM can
    // process independent labels in wider lanes without changing targets
    // for the rest of the crate.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    fn fast_k28(&self, labels: &mut [u64]) {
        self.basic_k28(labels)
    }
    #[inline(always)]
    fn basic_k28(&self, labels: &mut [u64]) {
        for value in labels {
            let a = (*value >> 28) as u32;
            let b = *value as u32 & 0x0fff_ffff;
            let (a, b) = fragment_round_halves(28, a, b, self.keys[0]);
            let (a, b) = fragment_round_halves(28, a, b, self.keys[1]);
            let (a, b) = fragment_round_halves(28, a, b, self.keys[2]);
            let (a, b) = fragment_round_halves(28, a, b, self.keys[3]);
            *value = (u64::from(a) << 28) | u64::from(b);
        }
    }
    // Grouped k28 uses fixed-width arithmetic. Keeping the lanes separate
    // from the bitmap lookups lets LLVM vectorize the standard inverse rounds.
    #[inline(always)]
    pub(super) fn k28(&self, value: u64) -> (u32, u32) {
        let left = (value >> 28) as u32;
        let right = value as u32 & 0x0fff_ffff;
        let (right, left) = fragment_round_halves(28, right, left, self.keys[3]);
        let (right, left) = fragment_round_halves(28, right, left, self.keys[2]);
        let (right, left) = fragment_round_halves(28, right, left, self.keys[1]);
        let (right, left) = fragment_round_halves(28, right, left, self.keys[0]);
        (left, right)
    }
}

fn fields(codec: &Fields, fragment: u64) -> [usize; 2] {
    let v = codec.reference.decode(fragment);
    let k = codec.k();
    [(v >> k) as usize, (v & ((1 << k) - 1)) as usize]
}

pub(super) struct MapBuilder(Vec<AtomicU64>);
impl MapBuilder {
    pub fn new(k: u8) -> Result<Self> {
        let bytes = bitmap_len(k);
        let mut words = allocate(bytes / 8)?;
        words.resize_with(bytes / 8, AtomicU64::default);
        Ok(Self(words))
    }
    pub fn mark(&self, codec: &Fields, fragments: &[u64], cancelled: &AtomicBool) -> Result<()> {
        check_cancelled(cancelled)?;
        let words = &self.0;
        fragments
            .par_chunks(8192)
            .try_for_each(|part| -> Result<()> {
                check_cancelled(cancelled)?;
                for &v in part {
                    for j in fields(codec, v) {
                        words[j >> 6].fetch_or(1 << (j & 63), Ordering::Relaxed);
                    }
                }
                Ok(())
            })?;
        Ok(())
    }
    pub fn finish(self, cancelled: &AtomicBool) -> Result<Vec<u8>> {
        let mut map = allocate(self.0.len() * 8)?;
        for word in self.0 {
            map.extend_from_slice(&word.into_inner().to_le_bytes());
        }
        check_cancelled(cancelled)?;
        Ok(map)
    }
}

#[derive(Clone, Copy)]
pub(super) struct Alphabet<'a> {
    pub bundled: bool,
    pub codec: &'a Fields,
    pub map: &'a [u8],
}

impl Alphabet<'_> {
    fn coordinate_bits(self) -> u32 {
        self.codec.k()
            + if self.bundled {
                u32::from(BUNDLE_BITS)
            } else {
                0
            }
    }
    // Code the upper suffix bits by the total weight of each 128-symbol
    // band. Round up after dividing by four so even an all-high alphabet
    // fits the 24-bit normalized interval, with no zero-width band.
    fn bands(self, prefix: u64) -> ([Choices; BANDS], [u32; BANDS], u32) {
        let bands = std::array::from_fn(|j| {
            Choices::new(self.codec, self.map, prefix | ((j as u64) << alphabet::LOW))
        });
        let widths = bands.each_ref().map(|b| b.total().div_ceil(BANDS as u32));
        let total = widths.iter().sum();
        (bands, widths, total)
    }

    fn encode_layered(
        self,
        code: &mut Encoder,
        words: &[u64],
        cancelled: &AtomicBool,
    ) -> Result<()> {
        if self.bundled {
            encode_high::<BUNDLE_LOW>(code, words, self.coordinate_bits() - BAND_BITS);
            for (i, &v) in words.iter().enumerate() {
                if i.is_multiple_of(64) {
                    check_cancelled(cancelled)?;
                }
                let prefix = v >> BUNDLE_LOW << BUNDLE_LOW;
                let selected = (v >> alphabet::LOW) as usize & (BANDS - 1);
                let (bands, widths, total) = self.bands(prefix);
                code.interval(widths[..selected].iter().sum(), widths[selected], total);
                bands[selected].encode(code, v)?;
            }
        } else {
            encode_high::<{ alphabet::LOW }>(code, words, self.coordinate_bits());
            for &v in words {
                Choices::new(self.codec, self.map, v & !127).encode(code, v)?;
            }
        }
        Ok(())
    }

    fn decode_suffix(self, code: &mut Decoder<'_>, high: u64) -> Result<u64> {
        if !self.bundled {
            let prefix = high << alphabet::LOW;
            return Ok(prefix | Choices::new(self.codec, self.map, prefix).decode(code)?);
        }
        let prefix = high << BUNDLE_LOW;
        let (bands, widths, total) = self.bands(prefix);
        let point = code.point(total);
        let mut start = 0;
        for (j, width) in widths.into_iter().enumerate() {
            if point < start + width {
                code.interval(start, width, total);
                return Ok(prefix | (j as u64) << alphabet::LOW | bands[j].decode(code)?);
            }
            start += width;
        }
        Err(invalid("invalid layered suffix band"))
    }

    // The layout determines the decoded map size before constructing an
    // alphabet. DGXT ranked and rectangles use one bit per label, DGXP v1 two.
    pub(super) fn layered(self) -> bool {
        self.map.len() == 2 * bitmap_len(self.codec.k() as u8)
    }
    // Gather the requested bytes before shifting or combining the bits.
    // Keeping both columns together exposes more independent loads to the CPU.
    #[inline(always)]
    fn k28_symbols(self, prefix: u64) -> u64 {
        let mut labels = [0u32; 128];
        let (left, right) = labels.split_at_mut(64);
        for j in 0..64 {
            (left[j], right[j]) = self.codec.k28(prefix | j as u64);
        }
        let bytes = labels.map(|x| u32::from(self.map[(x >> 3) as usize]));
        let mut mask = 0;
        for j in 0..64 {
            let a = bytes[j] >> (labels[j] & 7);
            let b = bytes[j + 64] >> (labels[j + 64] & 7);
            mask |= u64::from(a & b & 1) << j;
        }
        mask
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    fn vector_symbols(self, prefix: u64) -> u64 {
        self.k28_symbols(prefix)
    }

    pub(super) fn symbols(self, prefix: u64) -> u64 {
        if self.codec.k() == 28 {
            #[cfg(target_arch = "x86_64")]
            if std::is_x86_feature_detected!("avx2") {
                // SAFETY: The runtime check includes OS support for YMM state.
                // All bitmap accesses use the same checked indexing as below.
                return unsafe { self.vector_symbols(prefix) };
            }
            return self.k28_symbols(prefix);
        }
        let test = |index: usize| (self.map[index >> 3] >> (index & 7)) & 1;
        let mut mask = 0;
        for j in 0..64 {
            let [a, b] = fields(self.codec, prefix | j);
            mask |= u64::from(test(a) & test(b)) << j;
        }
        mask
    }

    // Same intermediate word as the accelerator. The suffix and cardinality
    // each fit in six bits, including a completely occupied alphabet.
    pub(super) fn rank(self, value: u64) -> Result<u64> {
        let symbols = self.symbols(value & !MASK);
        let bit = 1u64 << (value & MASK);
        if symbols & bit == 0 {
            return Err(invalid("ranked bitmap omits a stored symbol"));
        }
        Ok((value >> LOW << 12)
            | (u64::from(symbols.count_ones() - 1) << LOW)
            | u64::from((symbols & (bit - 1)).count_ones()))
    }
}

fn select(mut symbols: u64, rank: u16) -> Result<u64> {
    for _ in 0..rank {
        symbols &= symbols.wrapping_sub(1);
    }
    if symbols == 0 {
        return Err(invalid("rank outside ranked alphabet"));
    }
    Ok(u64::from(symbols.trailing_zeros()))
}

// Each high coordinate has k+1 bits within a two-region block. Keep
// repeated high coordinates at the same leaf, including exact boundaries.
fn encode_high<const SHIFT: u32>(code: &mut Encoder, words: &[u64], bits: u32) {
    if words.is_empty() || bits == 0 {
        return;
    }
    if let [word] = words {
        let v = word >> SHIFT;
        if bits > 16 {
            code.uniform(
                ((v >> 16) & ((1 << (bits - 16)) - 1)) as u16,
                1 << (bits - 16),
            );
        }
        let width = bits.min(16);
        code.uniform((v & ((1 << width) - 1)) as u16, 1 << width);
        return;
    }
    let mask = 1u64 << (bits + SHIFT - 1);
    let left = words.partition_point(|&v| v & mask == 0);
    code.put(&MODEL.splits[words.len()], left);
    encode_high::<SHIFT>(code, &words[..left], bits - 1);
    encode_high::<SHIFT>(code, &words[left..], bits - 1);
}

fn decode_high(code: &mut Decoder<'_>, high: &mut [u64], base: u64, bits: u32) {
    if high.is_empty() {
        return;
    }
    if bits == 0 {
        high.fill(base);
        return;
    }
    if let [v] = high {
        let hi = if bits > 16 {
            u64::from(code.uniform(1 << (bits - 16))) << 16
        } else {
            0
        };
        *v = base | hi | u64::from(code.uniform(1 << bits.min(16)));
        return;
    }
    let left = code.get(&MODEL.splits[high.len()]);
    let (a, b) = high.split_at_mut(left);
    decode_high(code, a, base, bits - 1);
    decode_high(code, b, base | (1 << (bits - 1)), bits - 1);
}

pub(super) fn valid_region(n: usize, bytes: usize) -> bool {
    (1..=MAX_COUNT).contains(&n)
        && if n > MAX {
            bytes == 8 * n
        } else {
            (1..=n * 8).contains(&bytes)
        }
}

#[derive(Default)]
pub(super) struct Region {
    code: Encoder,
    words: Vec<u64>,
    pub count: usize,
    pub bytes: Vec<u8>,
}

impl Region {
    pub fn encode_device_bundle(
        &mut self,
        k: u8,
        index: u64,
        words: &[u64],
        intervals: &[[u32; 4]],
        cancelled: &AtomicBool,
    ) -> Result<()> {
        check_cancelled(cancelled)?;
        let bits = u32::from(k + BUNDLE_BITS) - BAND_BITS;
        validate_bundle(words, k)?;
        if words.len() != intervals.len()
            || words.windows(2).any(|v| v[0] >= v[1])
            || words.iter().any(|v| v >> (bits + BUNDLE_LOW) != index)
        {
            return Err(invalid("invalid layered device values"));
        }
        self.count = words.len();
        self.bytes.clear();
        self.code.start_directory();
        encode_high::<BUNDLE_LOW>(&mut self.code, words, bits);
        for (&value, &[tag, total, start, sum]) in words.iter().zip(intervals) {
            let Some(&weight) = alphabet::WEIGHTS.get((tag >> 24) as usize) else {
                return Err(invalid("invalid layered device weight"));
            };
            let band = tag & 0xff_ffff;
            let width = sum.div_ceil(BANDS as u32);
            let selected = (value >> alphabet::LOW) as usize & (BANDS - 1);
            // Validate bounds before the range encoder multiplies or adds
            // device-provided coordinates. Unselected bands have positive mass.
            if !(128..=1 << 24).contains(&sum)
                || start > sum
                || weight > sum - start
                || total > 1 << 24
                || band > total
                || width > total - band
                || (selected == 0) != (band == 0)
                || (selected + 1 == BANDS) != (band + width == total)
            {
                return Err(invalid("invalid layered device interval"));
            }
            self.code.interval(band, width, total);
            self.code.interval(start, weight, sum);
        }
        self.bytes.extend_from_slice(self.code.finish_aligned());
        if !valid_region(self.count, self.bytes.len()) {
            return Err(invalid("invalid layered device bundle length"));
        }
        Ok(())
    }

    pub fn validate_halves(&self, k: u8, layered: bool) -> Result<()> {
        // A DGXT ranked or rectangles device word has six extra low bits.
        validate_halves(&self.words, k + if layered { 6 } else { 12 })
    }

    pub fn encode(
        &mut self,
        k: u8,
        index: u64,
        values: &[u64],
        alphabet: Option<Alphabet<'_>>,
        joint: bool,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        check_cancelled(cancelled)?;
        self.words.clear();
        self.bytes.clear();
        let layered = alphabet.filter(|a| a.layered());
        let mut prev = None;
        for (i, &v) in values.iter().enumerate() {
            if i.is_multiple_of(1024) {
                check_cancelled(cancelled)?;
            }
            if prev == Some(v) {
                continue;
            }
            if self.words.len() >= MAX_COUNT || prev.is_some_and(|last| last > v) {
                return Err(invalid("invalid ranked fragment sequence"));
            }
            prev = Some(v);
            let word = if let Some(dict) = alphabet {
                if v >> (dict.coordinate_bits() + alphabet::LOW) != index {
                    return Err(invalid("fragment outside ranked region"));
                }
                if layered.is_some() {
                    self.words.push(v);
                    continue;
                }
                dict.rank(v)?
            } else {
                v
            };
            if word >> (k + 13) != index
                || (word & MASK) > ((word >> LOW) & MASK)
                || self
                    .words
                    .last()
                    .is_some_and(|&last| last >> 12 == word >> 12 && last >> LOW != word >> LOW)
            {
                return Err(invalid("invalid or inconsistent ranked symbol"));
            }
            self.words.push(word);
        }
        self.count = self.words.len();
        if layered.is_some_and(|a| a.bundled) {
            validate_bundle(&self.words, k)?;
        }
        if self.count > MAX {
            for &word in &self.words {
                self.bytes.extend_from_slice(&word.to_le_bytes());
            }
        } else {
            self.code.start_directory();
            if let Some(dict) = layered {
                dict.encode_layered(&mut self.code, &self.words, cancelled)?;
            } else {
                encode_high::<12>(&mut self.code, &self.words, u32::from(k) + 1);
                for &word in &self.words {
                    self.code
                        .uniform((word & MASK) as u16, ((word >> LOW) & MASK) as u32 + 1);
                }
            }
            let encoded = if joint {
                self.code.finish_aligned()
            } else {
                self.code.finish_short()
            };
            self.bytes.extend_from_slice(encoded);
        }
        if !valid_region(self.count, self.bytes.len()) {
            return Err(invalid("invalid ranked region dimensions"));
        }
        Ok(())
    }
}

// A ranked region contains two challenge sets. Each must be independently
// farmable and usable by the standard grouped writer.
pub(super) fn validate_halves(sorted: &[u64], bit: u8) -> Result<()> {
    let mid = sorted.partition_point(|&x| (x >> bit) & 1 == 0);
    if !(1..=4096).contains(&mid) || !(1..=4096).contains(&(sorted.len() - mid)) {
        return Err(invalid("invalid ranked challenge set size"));
    }
    Ok(())
}

// Bundles use only the coded path. Every original challenge set must
// still be present. The total cap also bounds each set below 4096.
fn validate_bundle(sorted: &[u64], k: u8) -> Result<()> {
    if sorted.len() > MAX
        || sorted.chunk_by(|a, b| a >> (k + 6) == b >> (k + 6)).count() != 2 * BUNDLE
    {
        return Err(invalid("invalid layered bundle coverage"));
    }
    Ok(())
}

pub(super) fn decode(
    dict: Alphabet<'_>,
    index: u64,
    n: usize,
    bytes: &[u8],
    terminal: Option<u8>,
    cancelled: &AtomicBool,
) -> Result<Vec<u64>> {
    check_cancelled(cancelled)?;
    if bytes.is_empty()
        || !valid_region(n, bytes.len() + usize::from(terminal.is_some()))
        || (n > MAX && terminal.is_some())
    {
        return Err(invalid("invalid ranked region length"));
    }
    if dict.layered() {
        return decode_layered(dict, index, n, bytes, terminal, cancelled);
    }
    let bits = dict.codec.k() + 1;
    let mut out = allocate(n)?;
    out.resize(n, 0);
    let mut reader = if n > MAX {
        for (v, word) in out.iter_mut().zip(bytes.as_chunks::<8>().0) {
            let w = u64::from_le_bytes(*word);
            *v = w >> 12;
            if *v >> bits != index {
                return Err(invalid("raw ranked coordinate out of range"));
            }
        }
        None
    } else {
        let mut code = Decoder::ranked(bytes, terminal)?;
        decode_high(&mut code, &mut out, index << bits, bits);
        Some(code)
    };
    let mut previous = None;
    for (i, v) in out.iter_mut().enumerate() {
        if i.is_multiple_of(128) {
            check_cancelled(cancelled)?;
        }
        let prefix = *v << LOW;
        let symbols = dict.symbols(prefix);
        let radix = symbols.count_ones();
        if radix == 0 {
            return Err(invalid("empty ranked alphabet"));
        }
        let rank = if let Some(code) = reader.as_mut() {
            code.uniform(radix)
        } else {
            let word = u64::from_le_bytes(bytes.as_chunks::<8>().0[i]);
            if (word >> LOW) & MASK != u64::from(radix - 1) {
                return Err(invalid("raw ranked cardinality mismatch"));
            }
            (word & MASK) as u16
        };
        *v = prefix | select(symbols, rank)?;
        if previous.is_some_and(|x| x >= *v) {
            return Err(invalid("unordered ranked fragments"));
        }
        previous = Some(*v);
    }
    if let Some(reader) = reader {
        reader.finish_short()?;
    }
    Ok(out)
}

fn decode_layered(
    dict: Alphabet<'_>,
    index: u64,
    n: usize,
    bytes: &[u8],
    terminal: Option<u8>,
    cancelled: &AtomicBool,
) -> Result<Vec<u64>> {
    let k = dict.coordinate_bits();
    let mut out = allocate(n)?;
    if n > MAX {
        for word in bytes.as_chunks::<8>().0 {
            let value = u64::from_le_bytes(*word);
            if value >> (k + alphabet::LOW) != index {
                return Err(invalid("raw layered fragment out of range"));
            }
            out.push(value);
        }
    } else {
        if terminal.is_none() {
            return Err(invalid("missing layered terminal"));
        }
        let mut code = Decoder::ranked(bytes, terminal)?;
        out.resize(n, 0);
        let bits = if dict.bundled { k - BAND_BITS } else { k };
        decode_high(&mut code, &mut out, index << bits, bits);
        for (i, v) in out.iter_mut().enumerate() {
            if i.is_multiple_of(64) {
                check_cancelled(cancelled)?;
            }
            *v = dict.decode_suffix(&mut code, *v)?;
        }
        code.finish_short()?;
    }
    if out.windows(2).any(|w| w[0] >= w[1]) {
        return Err(invalid("unordered layered fragments"));
    }
    if dict.bundled {
        validate_bundle(&out, dict.codec.k() as u8)?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn k28_symbol_masks_match_public_decoder_at_dictionary_boundaries() {
        let params = ProofParams::for_group([21; 32].into(), 13, 3, 28, 2).unwrap();
        let codec = Fields::new(params).unwrap();
        let mut map = vec![0u8; bitmap_len(28)];
        let last = (1u64 << 28) - 1;
        for labels in [
            0,
            1,
            last,
            last << 28,
            (last << 28) | last,
            7 << 28 | 8,
            31 << 28 | 32,
        ] {
            let v = codec.reference.encode_bits(labels);
            let prefix = v & !MASK;
            let a = (labels >> 28) as usize;
            let b = (labels & last) as usize;
            for i in [a, b] {
                map[i >> 3] |= 1 << (i & 7);
                let dict = Alphabet {
                    bundled: false,
                    codec: &codec,
                    map: &map,
                };
                let mut expected = 0;
                for j in 0..64 {
                    let [x, y] = fields(&codec, prefix | j);
                    expected |=
                        u64::from((map[x >> 3] >> (x & 7)) & (map[y >> 3] >> (y & 7)) & 1) << j;
                }
                assert_eq!(dict.k28_symbols(prefix), expected);
                assert_eq!(dict.symbols(prefix), expected);
            }
            let dict = Alphabet {
                bundled: false,
                codec: &codec,
                map: &map,
            };
            assert_ne!(dict.symbols(prefix) & (1 << (v & MASK)), 0);
        }
    }
    #[test]
    fn dispatched_and_portable_k28_batches_match_reference_including_tails() {
        let params = ProofParams::for_group([90; 32].into(), 23, 8, 28, 2).unwrap();
        let codec = Fields::new(params).unwrap();
        let mask = (1u64 << 56) - 1;
        let mut words = vec![0, mask, 1 << 28, (1 << 28) - 1];
        words.extend((0..=4096u64).map(|i| i.wrapping_mul(0xd134_2543_de82_ef95) & mask));
        let expected: Vec<_> = words
            .iter()
            .map(|&x| codec.reference.encode_bits(x))
            .collect();
        for n in (0..=33).chain([255, 256, 257, 1023, 1024, 1025, words.len()]) {
            let mut portable = words[..n].to_vec();
            let mut dispatched = portable.clone();
            codec.basic_k28(&mut portable);
            codec.encode_batch(&mut dispatched);
            assert_eq!(portable, expected[..n]);
            assert_eq!(dispatched, expected[..n]);
        }
    }
}
