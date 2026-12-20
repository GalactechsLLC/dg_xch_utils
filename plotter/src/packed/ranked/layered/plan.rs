//! Three polar source codes choose likelihoods for the residual alphabet.
//! The guide is approximate. Every suffix still has positive probability.
//! See Korada and Urbanke, https://arxiv.org/abs/0903.0307, for the source
//! coding construction. These integer masks, rates and labels define DGXP v1.
use std::sync::LazyLock;

pub(super) const LOG: u8 = 20;
pub(super) const LANES: usize = 64;

// round(32 * ln(1 + exp(-i/32))). Store the last index for each positive
// value so the encoder can share the same corrections without libm.
const fn corrections() -> [i16; 1281] {
    let ends = [
        132, 97, 80, 69, 60, 53, 47, 42, 38, 33, 30, 26, 23, 20, 17, 15, 12, 10, 7, 5, 3, 1,
    ];
    let mut table = [0; 1281];
    let mut n = 0;
    while n < ends.len() {
        let mut i = 0;
        while i <= ends[n] {
            table[i] += 1;
            i += 1;
        }
        n += 1;
    }
    table
}
pub(super) static CORRECTION: [i16; 1281] = corrections();

#[derive(Clone, Copy, Default)]
pub(super) struct Word {
    pub mask: u64,
    pub frozen: u64,
}

pub(super) struct Plane {
    pub words: Box<[Word]>,
    pub bytes: usize,
}

pub(super) struct Plan {
    pub labels: usize,
    pub planes: [Plane; 3],
    pub bytes: usize,
}

static SMALL: LazyLock<Plan> = LazyLock::new(|| Plan::new(18));
static LARGE: LazyLock<Plan> = LazyLock::new(|| Plan::new(LOG));

pub(super) fn plan(k: u8) -> &'static Plan {
    if k == 18 { &SMALL } else { &LARGE }
}

// Fixed dither for all blocks and members, generated once per plane. Only
// the high half of this SplitMix64 output is used, one bit per coordinate.
fn frozen(layer: usize, i: usize) -> u64 {
    let x = 999_994_252 + i as u64 + ((layer as u64) << 30);
    let z = x
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(2_311_458);
    let z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    ((z ^ (z >> 31)) >> 32) & 1
}

// Log odds for the two synthetic channels of a binary erasure model,
// scaled by 32. The comparison below is the only use of these scores.
// The magnitude fits in i32 at the maximum recursion depth of 20.
fn soft(x: i32) -> i32 {
    x.max(0)
        + i32::from(
            CORRECTION
                .get(x.unsigned_abs() as usize)
                .copied()
                .unwrap_or_default(),
        )
}

impl Plane {
    fn new(log: u8, layer: usize) -> Self {
        // At equal reliability the lower coordinate goes first. The cut
        // points fix each plane's transmitted size to a multiple of 64 bits.
        let (cut, tie) = if log == 18 {
            [(0, 248155), (3, 248128), (25, 180323)]
        } else {
            [(0, 910427), (5, 875436), (35, 234463)]
        }[layer];
        let mut words = vec![Word::default(); (1 << log) / LANES];
        let mut bits = 0;
        fn visit(score: i32, length: usize, base: usize, add: &mut impl FnMut(usize, i32)) {
            if length == 1 {
                add(base, score);
                return;
            }
            let n = length / 2;
            visit(score - 22 - soft(-score - 22), n, base, add);
            visit(score + 22 + soft(score - 22), n, base + n, add);
        }
        visit([-70, -55, 12][layer], 1 << log, 0, &mut |i, score| {
            let word = &mut words[i / LANES];
            if score > cut || (score == cut && i < tie) {
                word.mask |= 1 << (i % LANES);
                bits += 1;
            } else {
                word.frozen |= frozen(layer, i) << (i % LANES);
            }
        });
        debug_assert_eq!(bits, [106240, 159232, 619776][layer] >> (LOG - log));
        Self {
            words: words.into_boxed_slice(),
            bytes: bits / 8,
        }
    }
}

impl Plan {
    fn new(log: u8) -> Self {
        let planes = std::array::from_fn(|i| Plane::new(log, i));
        let bytes = planes.iter().map(|p| p.bytes).sum();
        Self {
            labels: 1 << log,
            planes,
            bytes,
        }
    }
}

// Involutory XOR transform. Lane zero is the low bit of the first byte.
// At higher levels the left half of each span is XORed with the right.
#[inline]
pub(super) fn butterfly(mut x: u64) -> u64 {
    x ^= (x >> 1) & 0x5555_5555_5555_5555;
    x ^= (x >> 2) & 0x3333_3333_3333_3333;
    x ^= (x >> 4) & 0x0f0f_0f0f_0f0f_0f0f;
    x ^= (x >> 8) & 0x00ff_00ff_00ff_00ff;
    x ^= (x >> 16) & 0x0000_ffff_0000_ffff;
    x ^= x >> 32;
    x
}

#[cfg(target_arch = "x86_64")]
pub(super) fn has_bit_ops() -> bool {
    std::is_x86_feature_detected!("bmi2") && std::is_x86_feature_detected!("popcnt")
}

fn deposit(mut x: u64, mut mask: u64) -> u64 {
    let mut bits = 0;
    while mask != 0 {
        bits |= 0u64.wrapping_sub(x & 1) & mask & mask.wrapping_neg();
        x >>= 1;
        mask &= mask - 1;
    }
    bits
}

// Allocate no additional decoding buffers. Each 16-byte lane contains
// two bit planes for 64 labels. One plane is left intact on each pass.
impl Plane {
    #[inline(always)]
    fn scatter<const START: usize>(
        &self,
        wire: &[u8],
        dst: &mut [[u8; 16]],
        put: impl Fn(u64, u64) -> u64,
    ) {
        let words = wire.as_chunks::<8>().0;
        let mut bit = 0;
        for (slot, word) in dst.iter_mut().zip(&self.words) {
            let mut x = word.frozen;
            if word.mask != 0 {
                let offset = bit / 64;
                let shift = bit % 64;
                let count = word.mask.count_ones() as usize;
                let mut bits = u64::from_le_bytes(words[offset]) >> shift;
                if shift + count > 64 {
                    bits |= u64::from_le_bytes(words[offset + 1]) << (64 - shift);
                }
                // Most masks are empty or full. Keep these cheap even on
                // processors with a slow implementation of PDEP.
                x |= if word.mask == u64::MAX {
                    bits
                } else {
                    put(bits, word.mask)
                };
                bit += count;
            }
            slot[START..START + 8].copy_from_slice(&butterfly(x).to_le_bytes());
        }
        debug_assert_eq!(bit, wire.len() * 8);
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "bmi2,popcnt")]
    fn scatter_bmi2<const START: usize>(&self, wire: &[u8], dst: &mut [[u8; 16]]) {
        self.scatter::<START>(wire, dst, |bits, mask| {
            std::arch::x86_64::_pdep_u64(bits, mask)
        });
    }

    fn load<const START: usize>(&self, wire: &[u8], dst: &mut [[u8; 16]]) {
        #[cfg(target_arch = "x86_64")]
        if has_bit_ops() {
            // SAFETY: Both target features were checked once for this plane.
            return unsafe { self.scatter_bmi2::<START>(wire, dst) };
        }
        self.scatter::<START>(wire, dst, deposit);
    }

    pub fn expand<const START: usize>(&self, wire: &[u8], dst: &mut [[u8; 16]]) {
        self.load::<START>(wire, dst);
        let mut step = 1;
        while step < dst.len() {
            for pair in dst.chunks_exact_mut(2 * step) {
                let (lo, hi) = pair.split_at_mut(step);
                for (a, b) in lo.iter_mut().zip(hi) {
                    for j in START..START + 8 {
                        a[j] ^= b[j];
                    }
                }
            }
            step *= 2;
        }
    }
}

#[test]
fn dispatched_plane_load_matches_portable_in_both_lanes() {
    for k in [18, 28] {
        for plane in &plan(k).planes {
            let wire: Vec<_> = (0..plane.bytes)
                .map(|j| (j as u32).wrapping_mul(0x9e37_79b9).to_be_bytes()[0])
                .collect();
            let mut expected = vec![[0xa5; 16]; plane.words.len()];
            let mut actual = expected.clone();
            plane.scatter::<0>(&wire, &mut expected, deposit);
            plane.load::<0>(&wire, &mut actual);
            assert_eq!(actual, expected);
            plane.scatter::<8>(&wire, &mut expected, deposit);
            plane.load::<8>(&wire, &mut actual);
            assert_eq!(actual, expected);
        }
    }
}
