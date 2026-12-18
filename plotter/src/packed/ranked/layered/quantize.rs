//! Successive cancellation chooses a guide close to the empirical label
//! distribution. Only the resulting bits are normative. Decoders never
//! estimate label counts or run this search.
use super::plan::{CORRECTION, LANES, Plane, butterfly};
use dg_xch_pos2::compute::allocate;
use std::io::Result;

// Approximate the label degrees by a three-component Poisson mixture.
// Let L, M and H be exp(-w) * w^degree with w = 0.013 * (1, 170, 412).
// The three decisions have class table L M L M L M H M, in binary order.
// Rows are 32 times the log odds of the following ratios, rounded and
// clipped to +/-640. Their common factor cancels. The columns correspond
// to A, B when A=1, C when AB!=11, and C when AB=11 respectively.
// (2L+2M)/(L+2M+H), (L+M)/(H+M), L/M, H/M.
// Endpoints already in a rectangle have just M and H, selected by A.
const ODDS: [[i16; 4]; 28] = [
    [19, 72, 70, -101],
    [-1, -2, -94, -72],
    [-4, -7, -258, -44],
    [-9, -15, -423, -16],
    [-18, -29, -587, 13],
    [-33, -49, -640, 41],
    [-54, -73, -640, 69],
    [-78, -99, -640, 98],
    [-105, -127, -640, 126],
    [-133, -155, -640, 154],
    [-161, -183, -640, 183],
    [-189, -211, -640, 211],
    [-217, -239, -640, 239],
    [-245, -268, -640, 268],
    [-274, -296, -640, 296],
    [-302, -324, -640, 324],
    [-330, -353, -640, 353],
    [-359, -381, -640, 381],
    [-387, -409, -640, 409],
    [-415, -438, -640, 438],
    [-444, -466, -640, 466],
    [-472, -494, -640, 494],
    [-500, -523, -640, 523],
    [-529, -551, -640, 551],
    [-557, -579, -640, 579],
    [-585, -608, -640, 608],
    [-614, -636, -640, 636],
    [-640, -640, -640, 640],
];

fn score(layer: usize, value: u8) -> i16 {
    let row = ODDS[usize::from((value & 31).min(27))];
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

fn choose(plane: &Plane, index: usize, score: &[i16], scratch: &mut [i16], out: &mut [u8]) {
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
    for i in 0..n {
        let (x, y) = (a[i], b[i]);
        let min = x.abs().min(y.abs());
        let mag = if (x ^ y) < 0 { -min } else { min };
        next[i] = mag + CORRECTION[(x + y).unsigned_abs() as usize]
            - CORRECTION[(x - y).unsigned_abs() as usize];
    }
    choose(plane, index, next, rest, left);
    for i in 0..n {
        let x = if left[i] == 0 { a[i] } else { -a[i] };
        next[i] = (b[i] + x).clamp(-640, 640);
    }
    choose(plane, index + n, next, rest, right);
    for (x, y) in left.iter_mut().zip(right) {
        *x ^= *y;
    }
}

fn extract(word: u64, mut mask: u64) -> u64 {
    if mask == u64::MAX {
        return word;
    }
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
    let mut next = wire.as_chunks_mut::<8>().0.iter_mut();
    let mut buffer = 0u128;
    let mut bits = 0;
    for (&w, p) in words.iter().zip(&plane.words) {
        debug_assert_eq!(w & !p.mask, p.frozen);
        if p.mask == 0 {
            continue;
        }
        buffer |= u128::from(extract(w, p.mask)) << bits;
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

pub(super) struct Scratch {
    scores: Vec<i16>,
    work: Vec<i16>,
    decisions: Vec<u8>,
    words: Vec<u64>,
}

impl Scratch {
    pub fn new(labels: usize) -> Result<Self> {
        let mut scores = allocate(labels)?;
        scores.resize(labels, 0);
        let mut work = allocate(labels)?;
        work.resize(labels, 0);
        let mut decisions = allocate(labels)?;
        decisions.resize(labels, 0);
        let mut words = allocate(labels / LANES)?;
        words.resize(labels / LANES, 0);
        Ok(Self {
            scores,
            work,
            decisions,
            words,
        })
    }
    pub fn encode(&mut self, plane: &Plane, layer: usize, state: &mut [u8], wire: &mut [u8]) {
        for (s, &value) in self.scores.iter_mut().zip(state.iter()) {
            *s = score(layer, value);
        }
        choose(plane, 0, &self.scores, &mut self.work, &mut self.decisions);
        compact(plane, &self.decisions, &mut self.words, wire);
        if layer < 2 {
            for (v, &bit) in state.iter_mut().zip(&self.decisions) {
                *v |= bit << (5 + layer);
            }
        }
    }
}
