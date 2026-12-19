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
pub(in crate::packed::ranked) const WEIGHTS: [u32; 6] =
    [MID * MID, MID * HIGH, HIGH * HIGH, MID, HIGH, 1];
// Every nonempty interval gets at least one code point after normalization.
const _: () = assert!(HIGH * HIGH * SIZE as u32 <= 1 << 24);

pub(in crate::packed::ranked) struct Choices {
    sets: [u128; 6],
}

impl Choices {
    pub(in crate::packed::ranked) fn new(codec: &Fields, map: &[u8], prefix: u64) -> Self {
        debug_assert_eq!(prefix & 127, 0);
        #[cfg(target_arch = "x86_64")]
        if codec.k() == 28
            && std::is_x86_feature_detected!("avx2")
            && let Some(map) = map.first_chunk::<{ 1 << 26 }>()
        {
            // SAFETY: AVX2 and OS register support were checked at runtime.
            return unsafe { Self::vector(codec, map, prefix) };
        }
        Self::gather(codec, map, prefix)
    }
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    fn vector(codec: &Fields, map: &[u8; 1 << 26], prefix: u64) -> Self {
        use std::arch::x86_64::*;

        // The 28-bit labels address four two-bit classes per byte.
        let address = |x: u32| ((x & 0x0fff_ffff) >> 2) as usize;
        let mut labels = [0u32; SIZE * 2];
        let (a, b) = labels.split_at_mut(SIZE);
        // Start fetching both columns while later labels are computed.
        for start in (0..SIZE).step_by(16) {
            for j in start..start + 16 {
                (a[j], b[j]) = codec.k28(prefix | j as u64);
            }
            for j in start..start + 16 {
                _mm_prefetch::<_MM_HINT_T0>(std::ptr::from_ref(&map[address(a[j])]).cast());
                _mm_prefetch::<_MM_HINT_T0>(std::ptr::from_ref(&map[address(b[j])]).cast());
            }
        }
        let mut bytes = [0u8; SIZE * 2];
        for (byte, &label) in bytes.iter_mut().zip(&labels) {
            *byte = map[address(label)];
        }
        // Each eight-lane group contributes one byte to each bit plane.
        let mut masks = [[0u8; SIZE / 8]; 4];
        for i in 0..SIZE * 2 / 8 {
            let [a, b, c, d, e, f, g, h] = labels.as_chunks::<8>().0[i].map(|x| x as i32);
            let lanes = _mm256_setr_epi32(a, b, c, d, e, f, g, h);
            let shift = _mm256_and_si256(_mm256_slli_epi32::<1>(lanes), _mm256_set1_epi32(6));
            let data = i64::from_le_bytes(bytes.as_chunks::<8>().0[i]);
            let values = _mm256_cvtepu8_epi32(_mm_cvtsi64_si128(data));
            let classes = _mm256_srlv_epi32(values, shift);
            let signs = |v| _mm256_movemask_ps(_mm256_castsi256_ps(v)) as u8;
            let column = (i / (SIZE / 8)) * 2;
            let byte = i % (SIZE / 8);
            masks[column][byte] = signs(_mm256_slli_epi32::<31>(classes));
            masks[column + 1][byte] = signs(_mm256_slli_epi32::<30>(classes));
        }
        Self::from_masks(masks.map(u128::from_le_bytes))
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
        Self::from_masks(masks)
    }
    #[inline(always)]
    fn from_masks(masks: [u128; 4]) -> Self {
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

    pub(in crate::packed::ranked) fn total(&self) -> u32 {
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

#[test]
fn dispatched_k28_masks_match_scalar_on_nonuniform_classes() {
    use dg_xch_pos2::ProofParams;

    let params = ProofParams::for_group([79; 32].into(), 3, 1, 28, 2).unwrap();
    let codec = Fields::new(params).unwrap();
    let mut map = vec![0u8; 1 << 26];
    let max = (1u64 << 28) - 1;
    for pair in [
        0,
        max,
        max << 28,
        (max << 28) | max,
        3 << 28 | 4,
        63 << 28 | 64,
    ] {
        let prefix = codec.reference.encode_bits(pair) & !127;
        for suffix in 0..SIZE {
            let (a, b) = codec.k28(prefix | suffix as u64);
            for label in [a, b] {
                let byte = (label >> 2) as usize;
                map[byte] = [0x64, 0x19, 0x86, 0x24][byte & 3];
            }
        }
        assert_eq!(
            Choices::new(&codec, &map, prefix).sets,
            Choices::gather(&codec, &map, prefix).sets
        );
    }
}
