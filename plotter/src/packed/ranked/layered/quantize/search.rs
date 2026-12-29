//! Bounded successive cancellation list search for the encoder. Each
//! subtree starts with the ordinary decision as a fallback. The V1 frozen
//! bits and the number of transmitted bits are identical for every path.
use super::{CORRECTION, LANES, Plane, allocate, conditional_scores, parity_scores};
use std::io::Result;

pub(super) const SIZE: usize = 1 << 14;
const WIDTH: usize = 128;
const SLOTS: usize = SIZE * WIDTH;

pub(super) struct Search {
    scores: Vec<i16>,
    bits: Vec<u8>,
    candidates: Vec<u8>,
}

impl Search {
    pub(super) fn new() -> Result<Self> {
        let mut scores = allocate(SLOTS)?;
        let mut bits = allocate(2 * SLOTS)?;
        let mut candidates = allocate(SLOTS)?;
        scores.resize(SLOTS, 0);
        bits.resize(2 * SLOTS, 0);
        candidates.resize(SLOTS, 0);
        Ok(Self {
            scores,
            bits,
            candidates,
        })
    }

    pub(super) fn improve(&mut self, plane: &Plane, index: usize, scores: &[i16], out: &mut [u8]) {
        let words = &plane.words[index / LANES..(index + SIZE) / LANES];
        // A frozen block has one legal assignment. With every bit free,
        // the inverse transform exists for any vector of hard decisions.
        if words.iter().all(|w| w.mask == 0) {
            return;
        }
        if words.iter().all(|w| w.mask == u64::MAX) {
            for (bit, &s) in out.iter_mut().zip(scores) {
                *bit = u8::from(s < 0);
            }
            return;
        }
        let mut paths = [Path::default(); WIDTH];
        let count = extend(
            plane,
            index,
            SIZE,
            scores,
            &[Path::default()],
            Rows {
                paths: &mut paths,
                bits: &mut self.candidates,
            },
            Work {
                scores: &mut self.scores,
                bits: &mut self.bits,
            },
        );
        // The search metric includes rounding at every level. Compare
        // finished candidates with the original subtree scores.
        let cost = |bits: &[u8]| -> i32 {
            bits.iter()
                .zip(scores)
                .map(|(&b, &s)| i32::from(b) * i32::from(s))
                .sum()
        };
        let mut best = cost(out);
        for candidate in &self.candidates.as_chunks::<SIZE>().0[..count] {
            let loss = cost(candidate);
            if loss < best {
                best = loss;
                out.copy_from_slice(candidate);
            }
        }
    }
}

// A path points to the incoming row that produced it. At most SIZE
// decisions each cost 640 + 22 in units of 1/32 nat, well within i32.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Path {
    cost: i32,
    parent: usize,
}

struct Rows<'a> {
    paths: &'a mut [Path; WIDTH],
    bits: &'a mut [u8],
}

struct Work<'a> {
    scores: &'a mut [i16],
    bits: &'a mut [u8],
}

fn branch(plane: &Plane, index: usize, scores: &[i16], incoming: &[Path], out: Rows<'_>) -> usize {
    let word = plane.words[index / LANES];
    let mask = 1 << (index % LANES);
    let mut choices = [Path::default(); 2 * WIDTH];
    let mut count = 0;
    for (row, (path, &s)) in incoming.iter().zip(scores).enumerate() {
        // The more likely bit costs log(1 + exp(-|s|)). Choosing the
        // other bit adds |s|. A frozen position still contributes cost.
        let cost = path.cost + i32::from(CORRECTION[s.unsigned_abs() as usize]);
        for bit in 0..=1 {
            if word.mask & mask == 0 && bit != usize::from(word.frozen & mask != 0) {
                continue;
            }
            let extra = if bit == 1 { s } else { -s };
            choices[count] = Path {
                cost: cost + i32::from(extra.max(0)),
                parent: 2 * row + bit,
            };
            count += 1;
        }
    }
    // Preserve parent and bit order across platforms. Selection on a
    // copy gives a unique cutoff even when many costs are identical.
    let cutoff = if count > WIDTH {
        let mut sorted = choices;
        Some(*sorted[..count].select_nth_unstable(WIDTH).1)
    } else {
        None
    };
    let mut kept = 0;
    for &p in &choices[..count] {
        if cutoff.is_some_and(|limit| p >= limit) {
            continue;
        }
        out.paths[kept] = Path {
            cost: p.cost,
            parent: p.parent / 2,
        };
        out.bits[kept] = (p.parent & 1) as u8;
        kept += 1;
    }
    kept
}

// The two children share score scratch. Keep their decisions separately
// until each surviving right row has been matched to its left parent.
fn extend(
    plane: &Plane,
    index: usize,
    size: usize,
    scores: &[i16],
    incoming: &[Path],
    out: Rows<'_>,
    work: Work<'_>,
) -> usize {
    if size == 1 {
        return branch(plane, index, scores, incoming, out);
    }
    let half = size / 2;
    let span = half * WIDTH;
    let (next, rest) = work.scores.split_at_mut(span);
    let (left, tail) = work.bits.split_at_mut(span);
    let (right, deeper) = tail.split_at_mut(span);
    let mut parities = [Path::default(); WIDTH];
    let mut values = [Path::default(); WIDTH];
    for (src, dst) in scores
        .chunks_exact(size)
        .zip(next.chunks_exact_mut(half))
        .take(incoming.len())
    {
        let (a, b) = src.split_at(half);
        parity_scores(a, b, dst);
    }
    let count = extend(
        plane,
        index,
        half,
        next,
        incoming,
        Rows {
            paths: &mut parities,
            bits: left,
        },
        Work {
            scores: rest,
            bits: deeper,
        },
    );
    for ((path, parity), dst) in parities[..count]
        .iter()
        .zip(left.chunks_exact(half))
        .zip(next.chunks_exact_mut(half))
    {
        let start = path.parent * size;
        let (a, b) = scores[start..start + size].split_at(half);
        conditional_scores(a, b, parity, dst);
    }
    let kept = extend(
        plane,
        index + half,
        half,
        next,
        &parities[..count],
        Rows {
            paths: &mut values,
            bits: right,
        },
        Work {
            scores: rest,
            bits: deeper,
        },
    );
    for (i, path) in values[..kept].iter().enumerate() {
        out.paths[i] = Path {
            cost: path.cost,
            parent: parities[path.parent].parent,
        };
        let start = path.parent * half;
        let parity = &left[start..start + half];
        let (a, b) = out.bits[i * size..(i + 1) * size].split_at_mut(half);
        b.copy_from_slice(&right[i * half..(i + 1) * half]);
        for j in 0..half {
            a[j] = parity[j] ^ b[j];
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packed::ranked::layered::plan::{Word, plan};

    fn transform(bits: &mut [u8]) {
        let mut stride = 1;
        while stride < bits.len() {
            for i in 0..bits.len() {
                if i & stride == 0 {
                    bits[i] ^= bits[i + stride];
                }
            }
            stride *= 2;
        }
    }

    #[test]
    fn pruning_equal_costs_keeps_parent_then_bit_order() {
        let plane = Plane {
            words: Box::new([Word { mask: 1, frozen: 0 }]),
            bytes: 0,
        };
        let mut paths = [Path::default(); WIDTH];
        let mut bits = [0; WIDTH];
        let count = branch(
            &plane,
            0,
            &[0; WIDTH],
            &[Path::default(); WIDTH],
            Rows {
                paths: &mut paths,
                bits: &mut bits,
            },
        );
        assert_eq!(count, WIDTH);
        for (i, path) in paths.iter().enumerate() {
            assert_eq!(path.cost, i32::from(CORRECTION[0]));
            assert_eq!(path.parent, i / 2);
            assert_eq!(bits[i], (i & 1) as u8);
        }
    }

    #[test]
    fn small_list_contains_each_legal_codeword_once() {
        let plane = Plane {
            words: Box::new([Word {
                mask: 0b1110_1011,
                frozen: 4,
            }]),
            bytes: 0,
        };
        let mut paths = [Path::default(); WIDTH];
        let mut candidates = vec![0; 8 * WIDTH];
        let count = extend(
            &plane,
            0,
            8,
            &[0, -640, 20, 0, 33, -127, 640, 1],
            &[Path::default()],
            Rows {
                paths: &mut paths,
                bits: &mut candidates,
            },
            Work {
                scores: &mut vec![0; 8 * WIDTH],
                bits: &mut vec![0; 16 * WIDTH],
            },
        );
        assert_eq!(count, 64);
        let mut seen = [false; 256];
        for row in &mut candidates.as_chunks_mut::<8>().0[..count] {
            transform(row);
            let word = row
                .iter()
                .rev()
                .fold(0usize, |v, &b| 2 * v + usize::from(b));
            assert_eq!(word & 0x14, 4);
            assert!(!seen[word]);
            seen[word] = true;
        }
    }

    #[test]
    fn mixed_subtree_preserves_frozen_bits_and_never_raises_local_cost() {
        let plane = &plan(28).planes[2];
        let first = plane
            .words
            .as_chunks::<{ SIZE / LANES }>()
            .0
            .iter()
            .enumerate()
            .min_by_key(|(_, words)| {
                let free: usize = words.iter().map(|w| w.mask.count_ones() as usize).sum();
                free.abs_diff(SIZE / 2)
            })
            .unwrap()
            .0
            * SIZE;
        let scores: Vec<_> = (0..SIZE)
            .map(|i| {
                let x = (i as u32).wrapping_mul(0x9e37_79b9);
                (x >> 25) as i16 - 64
            })
            .collect();
        let mut scratch = vec![0; SIZE];
        let mut original = vec![0; SIZE];
        super::super::choose(
            plane,
            first,
            &scores,
            &mut scratch,
            &mut original,
            &mut None,
        );
        let mut search = Some(Search::new().unwrap());
        let mut actual = vec![0; SIZE];
        super::super::choose(
            plane,
            first,
            &scores,
            &mut scratch,
            &mut actual,
            &mut search,
        );
        let cost = |bits: &[u8]| -> i32 {
            bits.iter()
                .zip(&scores)
                .map(|(&bit, &s)| i32::from(bit) * i32::from(s))
                .sum()
        };
        assert!(cost(&actual) < cost(&original));
        let mut repeated = original;
        search
            .unwrap()
            .improve(plane, first, &scores, &mut repeated);
        assert_eq!(actual, repeated);
        transform(&mut actual);
        for (i, bit) in actual.into_iter().enumerate() {
            let word = plane.words[(first + i) / LANES];
            if (word.mask >> (i % LANES)) & 1 == 0 {
                assert_eq!(u64::from(bit), word.frozen >> (i % LANES) & 1);
            }
        }
    }
}
