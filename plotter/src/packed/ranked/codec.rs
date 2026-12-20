//! A fragment's high bits stay in challenge order. DGXP v1 uses a weighted
//! seven-bit alphabet, with two more weighted bits for bundles. Both ends
//! derive the alphabet from the public fragment codec and the same member-local map.
//! This is a lossless code, including when many values share a high prefix.
use super::layered::alphabet::{self, Choices};
use crate::invalid;
use crate::packed::{
    model::{MAX, MODEL},
    range::{Decoder, Encoder},
};
use dg_xch_pos2::{
    ProofCore, ProofFragmentCodec, ProofParams,
    compute::{allocate, check_cancelled},
    device::fragment_round_halves,
};
use std::io::Result;
use std::sync::atomic::AtomicBool;

pub(super) const MAX_COUNT: usize = 8192;
// A DGXP bundle shares one arithmetic interval across eight adjacent
// ranked regions. The challenge set boundaries stay the same.
pub(super) const BUNDLE_BITS: u8 = 3;
pub(super) const BUNDLE: usize = 1 << BUNDLE_BITS;
const BAND_BITS: u32 = 2;
const BANDS: usize = 1 << BAND_BITS;
const BUNDLE_LOW: u32 = alphabet::LOW + BAND_BITS;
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

    pub fn encode(
        &mut self,
        k: u8,
        index: u64,
        values: &[u64],
        dict: Alphabet<'_>,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        check_cancelled(cancelled)?;
        self.words.clear();
        self.bytes.clear();
        let mut prev = None;
        for (i, &v) in values.iter().enumerate() {
            if i.is_multiple_of(1024) {
                check_cancelled(cancelled)?;
            }
            if prev == Some(v) {
                continue;
            }
            if self.words.len() >= MAX_COUNT || prev.is_some_and(|last| last > v) {
                return Err(invalid("invalid DGXP fragment sequence"));
            }
            prev = Some(v);
            if v >> (dict.coordinate_bits() + alphabet::LOW) != index {
                return Err(invalid("fragment outside DGXP region"));
            }
            self.words.push(v);
        }
        self.count = self.words.len();
        if dict.bundled {
            validate_bundle(&self.words, k)?;
        } else {
            validate_halves(&self.words, k + 6)?;
        }
        if self.count > MAX {
            for &word in &self.words {
                self.bytes.extend_from_slice(&word.to_le_bytes());
            }
        } else {
            self.code.start_directory();
            dict.encode_layered(&mut self.code, &self.words, cancelled)?;
            self.bytes.extend_from_slice(self.code.finish_aligned());
        }
        if !valid_region(self.count, self.bytes.len()) {
            return Err(invalid("invalid DGXP region dimensions"));
        }
        Ok(())
    }
}

// A ranked region contains two challenge sets. Each must be independently
// farmable and usable by the standard grouped writer.
pub(super) fn validate_halves(sorted: &[u64], bit: u8) -> Result<()> {
    let mid = sorted.partition_point(|&x| (x >> bit) & 1 == 0);
    if !(1..=4096).contains(&mid) || !(1..=4096).contains(&(sorted.len() - mid)) {
        return Err(invalid("invalid DGXP challenge set size"));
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
        return Err(invalid("invalid DGXP region length"));
    }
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
