//! DGXP v1 codes the last seven bits by predicted class pair, then by suffix
//! within that pair. No suffix is excluded, including at two rare labels.
use super::Fields;
use crate::invalid;
use crate::packed::indexed::range::{Decoder, Encoder};
use std::io::Result;

pub(in crate::packed::ranked) const LOW: u32 = 7;
const SIZE: usize = 1 << LOW;
const MID: u32 = 137;
const HIGH: u32 = 342;
const WEIGHTS: [u32; 6] = [MID * MID, MID * HIGH, HIGH * HIGH, MID, HIGH, 1];
// Every nonempty interval gets at least one code point after normalization.
const _: () = assert!(HIGH * HIGH * SIZE as u32 <= 1 << 24);

pub(in crate::packed::ranked) struct Choices {
    sets: [u128; 6],
}

impl Choices {
    pub(in crate::packed::ranked) fn new(codec: &Fields, map: &[u8], prefix: u64) -> Self {
        debug_assert_eq!(prefix & 127, 0);
        #[cfg(target_arch = "x86_64")]
        if codec.k() == 28 && std::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 and OS register support were checked at runtime.
            return unsafe { Self::vector(codec, map, prefix) };
        }
        Self::gather(codec, map, prefix)
    }
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    fn vector(codec: &Fields, map: &[u8], prefix: u64) -> Self {
        Self::gather(codec, map, prefix)
    }
    #[inline(always)]
    fn gather(codec: &Fields, map: &[u8], prefix: u64) -> Self {
        let mut labels = [0u32; SIZE * 2];
        let (a, b) = labels.split_at_mut(SIZE);
        if codec.k() == 28 {
            for j in 0..SIZE {
                (a[j], b[j]) = codec.k28(prefix | j as u64);
            }
        } else {
            let k = codec.k();
            for j in 0..SIZE {
                let both = codec.reference.decode(prefix | j as u64);
                a[j] = (both >> k) as u32;
                b[j] = both as u32 & ((1 << k) - 1);
            }
        }
        let data = labels.map(|x| u32::from(map[(x >> 2) as usize]));
        let mut masks = [0u128; 4];
        for group in 0..2 {
            let mut bits = [0u64; 4];
            for j in 0..64 {
                let i = group * 64 + j;
                let x = data[i] >> ((labels[i] & 3) * 2);
                let y = data[i + SIZE] >> ((labels[i + SIZE] & 3) * 2);
                bits[0] |= u64::from(x & 1) << j;
                bits[1] |= u64::from(x >> 1 & 1) << j;
                bits[2] |= u64::from(y & 1) << j;
                bits[3] |= u64::from(y >> 1 & 1) << j;
            }
            for (dst, half) in masks.iter_mut().zip(bits) {
                *dst |= u128::from(half) << (64 * group);
            }
        }
        let [am, ah, bm, bh] = masks;
        let al = !(am | ah);
        let bl = !(bm | bh);
        Self {
            sets: [
                am & bm,
                (am & bh) | (ah & bm),
                ah & bh,
                (al & bm) | (am & bl),
                (al & bh) | (ah & bl),
                al & bl,
            ],
        }
    }

    fn total(&self) -> u32 {
        self.sets
            .iter()
            .zip(WEIGHTS)
            .map(|(s, w)| s.count_ones() * w)
            .sum()
    }

    pub(in crate::packed::ranked) fn encode(&self, code: &mut Encoder, value: u64) -> Result<()> {
        let bit = 1u128 << (value & 127);
        let mut start = 0;
        for (mask, w) in self.sets.into_iter().zip(WEIGHTS) {
            if mask & bit != 0 {
                start += (mask & (bit - 1)).count_ones() * w;
                code.interval(start, w, self.total());
                return Ok(());
            }
            start += mask.count_ones() * w;
        }
        Err(invalid("invalid layered alphabet"))
    }

    pub(in crate::packed::ranked) fn decode(&self, code: &mut Decoder<'_>) -> Result<u64> {
        let total = self.total();
        let point = code.point(total);
        let mut start = 0;
        for (mut mask, w) in self.sets.into_iter().zip(WEIGHTS) {
            let end = start + mask.count_ones() * w;
            if point < end {
                let rank = (point - start) / w;
                code.interval(start + rank * w, w, total);
                for _ in 0..rank {
                    mask &= mask - 1;
                }
                return Ok(u64::from(mask.trailing_zeros()));
            }
            start = end;
        }
        Err(invalid("invalid layered suffix"))
    }
}
