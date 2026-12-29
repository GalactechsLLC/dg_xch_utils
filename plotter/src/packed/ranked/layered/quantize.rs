//! Successive cancellation chooses a guide close to the empirical label
//! distribution. Only the resulting bits are normative. Decoders never
//! estimate label counts or run this search.
mod search;

use super::plan::{CORRECTION, LANES, Plane, butterfly};
use dg_xch_pos2::compute::allocate;
use std::io::Result;

type Odds = [[i16; 4]; 28];

// Approximate the label degrees by a three-component Poisson mixture.
// Let L, M and H be exp(-w) * w^degree with w = (0.015, 2.24, 5.60).
// The three decisions have class table L M L M L M H M, in binary order.
// Rows are 32 times the log odds of the following ratios, rounded and
// clipped to +/-640. Their common factor cancels. The columns correspond
// to A, B when A=1, C when AB!=11, and C when AB=11 respectively.
// (2L+2M)/(L+2M+H), (L+M)/(H+M), L/M, H/M.
// Endpoints already in a rectangle have just M and H, selected by A.
const ODDS: Odds = [
    [19, 73, 71, -108],
    [0, -1, -89, -78],
    [-3, -6, -249, -49],
    [-8, -14, -409, -20],
    [-17, -27, -570, 10],
    [-32, -47, -640, 39],
    [-53, -72, -640, 68],
    [-78, -99, -640, 98],
    [-106, -128, -640, 127],
    [-135, -157, -640, 156],
    [-164, -186, -640, 186],
    [-193, -215, -640, 215],
    [-222, -244, -640, 244],
    [-251, -274, -640, 274],
    [-281, -303, -640, 303],
    [-310, -332, -640, 332],
    [-339, -362, -640, 362],
    [-369, -391, -640, 391],
    [-398, -420, -640, 420],
    [-427, -450, -640, 450],
    [-457, -479, -640, 479],
    [-486, -508, -640, 508],
    [-515, -538, -640, 538],
    [-545, -567, -640, 567],
    [-574, -596, -640, 596],
    [-603, -626, -640, 626],
    [-633, -640, -640, 640],
    [-640, -640, -640, 640],
];

// Fewer rectangle edges at k28 strengths 3 and 4 leave more incidences
// per label. Fit the residual degree penalty to the unchanged decoder
// weights (1, 137, 342). The first and last planes use slightly different
// scales to account for their fixed bit budgets. For degree d, let
// l = .96 * (.01725 * 136 - d * ln(137))
// h = .96 * (d * ln(342/137) - .01725 * 205)
// u = (1 + exp(l))^(1/.96), v = (1 + exp(h))^(1/.96).
// Round 32 * [1.10 * ln(2u/(u+v)), ln(u/v), l, h] and clip to +/-640.
// Only the encoder uses these scores. No floating-point math is needed.
const K28_S3_S4: Odds = [
    [21, 77, 72, -109],
    [0, 0, -79, -81],
    [-3, -6, -230, -52],
    [-8, -13, -381, -24],
    [-16, -25, -532, 4],
    [-32, -44, -640, 32],
    [-54, -67, -640, 60],
    [-81, -94, -640, 88],
    [-110, -122, -640, 116],
    [-142, -151, -640, 144],
    [-173, -180, -640, 172],
    [-205, -209, -640, 201],
    [-238, -238, -640, 229],
    [-270, -267, -640, 257],
    [-302, -297, -640, 285],
    [-334, -326, -640, 313],
    [-366, -355, -640, 341],
    [-399, -385, -640, 369],
    [-431, -414, -640, 397],
    [-463, -443, -640, 425],
    [-495, -472, -640, 453],
    [-527, -502, -640, 482],
    [-560, -531, -640, 510],
    [-592, -560, -640, 538],
    [-624, -589, -640, 566],
    [-640, -619, -640, 594],
    [-640, -640, -640, 622],
    [-640, -640, -640, 640],
];

fn odds(k: u8, strength: u8) -> &'static Odds {
    match (k, strength) {
        (28, 3 | 4) => &K28_S3_S4,
        _ => &ODDS,
    }
}

fn score(odds: &Odds, layer: usize, value: u8) -> i16 {
    let row = odds[usize::from((value & 31).min(27))];
    let a = value & 32 != 0;
    let b = value & 64 != 0;
    if value & 128 != 0 {
        if layer == 0 { -row[3] } else { 0 }
    } else {
        match layer {
            0 => row[0],
            1 if a => row[1],
            1 => 0,
            _ => row[2 + usize::from(a && b)],
        }
    }
}

#[test]
fn adjusted_scores_are_limited_to_k28_strengths_three_and_four() {
    for k in (18..=28).step_by(2) {
        for strength in 0..=u8::MAX {
            if k == 28 && (3..=4).contains(&strength) {
                assert_eq!(odds(k, strength), &K28_S3_S4);
            } else {
                assert_eq!(odds(k, strength), &ODDS);
            }
        }
    }
    let table = odds(28, 3);
    assert_eq!(score(table, 0, 0), 21);
    assert_eq!(score(table, 0, 128 | 4), -4);
    assert_eq!(score(table, 1, 128 | 32 | 4), 0);
    assert_eq!(score(table, 2, 96 | 4), 4);
    for layer in 0..3 {
        for flags in (0..=224).step_by(32) {
            assert_eq!(
                score(table, layer, flags | 31),
                score(table, layer, flags | 27)
            );
        }
    }
}

fn parity_scores(a: &[i16], b: &[i16], next: &mut [i16]) {
    for i in 0..next.len() {
        let (x, y) = (a[i], b[i]);
        let min = x.abs().min(y.abs());
        let mag = if (x ^ y) < 0 { -min } else { min };
        next[i] = mag + CORRECTION[(x + y).unsigned_abs() as usize]
            - CORRECTION[(x - y).unsigned_abs() as usize];
    }
}

fn conditional_scores(a: &[i16], b: &[i16], parity: &[u8], next: &mut [i16]) {
    for i in 0..next.len() {
        let x = if parity[i] == 0 { a[i] } else { -a[i] };
        next[i] = (b[i] + x).clamp(-640, 640);
    }
}

fn choose(
    plane: &Plane,
    index: usize,
    score: &[i16],
    scratch: &mut [i16],
    out: &mut [u8],
    search: &mut Option<search::Search>,
) {
    if score.len() == 1 {
        let word = plane.words[index / LANES];
        let bit = 1u64 << (index % LANES);
        out[0] = u8::from(if word.mask & bit != 0 {
            score[0] < 0
        } else {
            word.frozen & bit != 0
        });
        return;
    }
    let n = score.len() / 2;
    let (a, b) = score.split_at(n);
    let (next, rest) = scratch.split_at_mut(n);
    let (left, right) = out.split_at_mut(n);
    // The two branches first choose the parity, then the right value
    // conditioned on that parity. The correction terms keep weak evidence
    // from being exaggerated over many levels of the tree.
    parity_scores(a, b, next);
    choose(plane, index, next, rest, left, search);
    conditional_scores(a, b, left, next);
    choose(plane, index + n, next, rest, right, search);
    for (x, y) in left.iter_mut().zip(right) {
        *x ^= *y;
    }
    if score.len() == search::SIZE
        && let Some(list) = search
    {
        list.improve(plane, index, score, out);
    }
}

fn extract(word: u64, mut mask: u64) -> u64 {
    let mut value = 0;
    let mut bit = 1;
    while mask != 0 {
        if word & mask & mask.wrapping_neg() != 0 {
            value |= bit;
        }
        bit <<= 1;
        mask &= mask - 1;
    }
    value
}

fn compact(plane: &Plane, values: &[u8], words: &mut [u64], wire: &mut [u8]) {
    for (w, group) in words.iter_mut().zip(values.as_chunks::<LANES>().0) {
        let mut x = 0;
        for (j, &v) in group.iter().enumerate() {
            x |= u64::from(v) << j;
        }
        *w = butterfly(x);
    }
    let mut step = 1;
    while step < words.len() {
        for pair in words.chunks_exact_mut(2 * step) {
            let (a, b) = pair.split_at_mut(step);
            for (x, y) in a.iter_mut().zip(b) {
                *x ^= *y;
            }
        }
        step *= 2;
    }
    write_plane(plane, words, wire);
}

fn write_plane(plane: &Plane, words: &[u64], wire: &mut [u8]) {
    #[cfg(target_arch = "x86_64")]
    if super::plan::has_bit_ops() {
        // SAFETY: Both target features were checked once for this plane.
        return unsafe { write_bmi2(plane, words, wire) };
    }
    gather(plane, words, wire, extract);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "bmi2,popcnt")]
fn write_bmi2(plane: &Plane, words: &[u64], wire: &mut [u8]) {
    gather(plane, words, wire, |word, mask| {
        std::arch::x86_64::_pext_u64(word, mask)
    });
}

#[inline(always)]
fn gather(plane: &Plane, words: &[u64], wire: &mut [u8], take: impl Fn(u64, u64) -> u64) {
    let mut next = wire.as_chunks_mut::<8>().0.iter_mut();
    let mut buffer = 0u128;
    let mut bits = 0;
    for (&w, p) in words.iter().zip(&plane.words) {
        debug_assert_eq!(w & !p.mask, p.frozen);
        if p.mask == 0 {
            continue;
        }
        let payload = if p.mask == u64::MAX {
            w
        } else {
            take(w, p.mask)
        };
        buffer |= u128::from(payload) << bits;
        bits += p.mask.count_ones();
        if bits >= 64 {
            if let Some(dst) = next.next() {
                *dst = (buffer as u64).to_le_bytes();
            }
            bits -= 64;
            buffer >>= 64;
        }
    }
    debug_assert!(next.next().is_none() && bits == 0);
}

#[test]
fn dispatched_plane_write_matches_portable_for_all_masks() {
    for k in [18, 28] {
        for plane in &super::plan::plan(k).planes {
            let words: Vec<_> = plane
                .words
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let bits = (i as u64).wrapping_mul(0xd134_2543_de82_ef95);
                    p.frozen | (bits & p.mask)
                })
                .collect();
            let mut expected = vec![0; plane.bytes];
            let mut actual = vec![0xff; plane.bytes];
            gather(plane, &words, &mut expected, extract);
            write_plane(plane, &words, &mut actual);
            assert_eq!(actual, expected);
        }
    }
}

pub(super) struct Scratch {
    odds: &'static Odds,
    search: Option<search::Search>,
    scores: Vec<i16>,
    work: Vec<i16>,
    decisions: Vec<u8>,
    words: Vec<u64>,
}

#[test]
fn list_search_is_opt_in_and_specific_to_k28_strength_two() {
    for (k, strength) in [(18, 2), (26, 2), (28, 1), (28, 2), (28, 3), (28, 4)] {
        let scratch = Scratch::new(search::SIZE, k, strength).unwrap();
        assert_eq!(
            scratch.search.is_some(),
            cfg!(feature = "dgxp-search") && (k, strength) == (28, 2)
        );
    }
}

impl Scratch {
    pub fn new(labels: usize, k: u8, strength: u8) -> Result<Self> {
        let mut scores = allocate(labels)?;
        scores.resize(labels, 0);
        let mut work = allocate(labels)?;
        work.resize(labels, 0);
        let mut decisions = allocate(labels)?;
        decisions.resize(labels, 0);
        let mut words = allocate(labels / LANES)?;
        words.resize(labels / LANES, 0);
        Ok(Self {
            odds: odds(k, strength),
            search: if cfg!(feature = "dgxp-search") && (k, strength) == (28, 2) {
                Some(search::Search::new()?)
            } else {
                None
            },
            scores,
            work,
            decisions,
            words,
        })
    }
    pub fn encode(&mut self, plane: &Plane, layer: usize, state: &mut [u8], wire: &mut [u8]) {
        for (s, &value) in self.scores.iter_mut().zip(state.iter()) {
            *s = score(self.odds, layer, value);
        }
        choose(
            plane,
            0,
            &self.scores,
            &mut self.work,
            &mut self.decisions,
            &mut self.search,
        );
        compact(plane, &self.decisions, &mut self.words, wire);
        if layer < 2 {
            for (v, &bit) in state.iter_mut().zip(&self.decisions) {
                *v |= bit << (5 + layer);
            }
        }
    }
}
