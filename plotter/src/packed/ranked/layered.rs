//! In DGXP v1 each layer predicts which alphabet entries will be common.
//! A prediction can be wrong without losing a symbol. A positive weight
//! for every suffix and an exact range code make decoding unambiguous.
pub(super) mod alphabet;
mod plan;
mod quantize;
#[cfg(test)]
mod tests;

use super::RectangleTable;
use super::codec::{self, Fields};
use crate::invalid;
use dg_xch_pos2::compute::{allocate, check_cancelled};
use plan::{Plan, plan};
use rayon::prelude::*;
use std::io::Result;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::Relaxed};

/// An encoded DGXP v1 guide and the exact two-bit classes used by a
/// device to weight the suffixes. This is specific to one group's member.
pub struct LayeredGuide {
    pub(super) table: RectangleTable,
    pub(super) wire: Vec<u8>,
    pub(super) map: Vec<u8>,
}

impl LayeredGuide {
    /// Four labels per byte, least significant pair first. The weights
    /// for classes 0, 1 and 2 are 1, 137 and 342.
    pub fn classes(&self) -> &[u8] {
        &self.map
    }
}

pub(super) fn shape(
    k: u8,
    strength: u8,
    mut counts: Vec<u8>,
    marks: &[AtomicU8],
    cancelled: &AtomicBool,
) -> Result<(Vec<u8>, Vec<u8>)> {
    check_cancelled(cancelled)?;
    let size = codec::bitmap_len(k);
    if counts.len() != size * 8 || marks.len() != size {
        return Err(invalid("incorrect layered label count or rectangle marks"));
    }
    let rules = plan(k);
    let mut wire = allocate(wire_bytes(k))?;
    wire.resize(wire_bytes(k), 0);
    // A worker uses 5 1/8 bytes per label of a single block. Assign
    // at least two blocks per worker to stay inside split's 4 bytes
    // per label for counts, wire and scratch. A single block needs
    // under 6 MiB of scratch and fits the fixed 16 MiB allowance.
    // At k28 each worker gets eight blocks. The optional list search
    // adds 10 MiB per worker, still within those 32 MiB.
    let blocks = counts.len() / rules.labels;
    let stride = blocks.div_ceil(32).max(2).min(blocks);
    counts
        .par_chunks_mut(stride * rules.labels)
        .zip(marks.par_chunks(stride * rules.labels / 8))
        .zip(wire.par_chunks_mut(stride * rules.bytes))
        .try_for_each(|((src, context), dest)| -> Result<()> {
            check_cancelled(cancelled)?;
            let mut scratch = quantize::Scratch::new(rules.labels, k, strength)?;
            for ((state, mark), chunk) in src
                .chunks_exact_mut(rules.labels)
                .zip(context.chunks_exact(rules.labels / 8))
                .zip(dest.chunks_exact_mut(rules.bytes))
            {
                for (group, hint) in state.as_chunks_mut::<8>().0.iter_mut().zip(mark) {
                    let bits = hint.load(Relaxed);
                    for (j, value) in group.iter_mut().enumerate() {
                        *value = (*value).min(27) | (((bits >> j) & 1) << 7);
                    }
                }
                let mut rest = chunk;
                for (i, plane) in rules.planes.iter().enumerate() {
                    check_cancelled(cancelled)?;
                    let (data, next) = rest.split_at_mut(plane.bytes);
                    scratch.encode(plane, i, state, data);
                    rest = next;
                }
            }
            Ok(())
        })?;
    drop(counts);
    // Apply the actual farmer decoder before ranking any fragments.
    let mut map = allocate(2 * size)?;
    map.resize(2 * size, 0);
    decode(k, &wire, marks, &mut map, cancelled)?;
    Ok((wire, map))
}

pub(super) fn wire_bytes(k: u8) -> usize {
    // Metadata inspection does not need to construct either mask.
    27_664usize << (k - 18)
}

// Count each distinct residual, including the two incidences of a loop.
// Both encoder tables use the last row for degrees of 27 and above.
pub(super) fn degrees(codec: &Fields, values: &[u64], cancelled: &AtomicBool) -> Result<Vec<u8>> {
    check_cancelled(cancelled)?;
    let labels = 1usize << codec.k();
    let mut counts = allocate(labels)?;
    (0..labels)
        .into_par_iter()
        .map(|_| AtomicU8::new(0))
        .collect_into_vec(&mut counts);
    values
        .par_chunks(8192)
        .enumerate()
        .try_for_each(|(batch, src)| -> Result<()> {
            check_cancelled(cancelled)?;
            for (i, &v) in src.iter().enumerate() {
                let j = batch * 8192 + i;
                if j > 0 && v == values[j - 1] {
                    continue;
                }
                let both = codec.reference.decode(v);
                for x in [(both >> codec.k()) as usize, both as usize & (labels - 1)] {
                    let _ = counts[x].try_update(Relaxed, Relaxed, |current| {
                        (current < 27).then(|| current + 1)
                    });
                }
            }
            Ok(())
        })?;
    let mut data = allocate(labels)?;
    counts
        .into_par_iter()
        .map(AtomicU8::into_inner)
        .collect_into_vec(&mut data);
    Ok(data)
}

// Convert eight pairs of low and high bits to sixteen interleaved bits.
fn spread(x: u8) -> u16 {
    let mut y = u16::from(x);
    y = (y | (y << 4)) & 0x0f0f;
    y = (y | (y << 2)) & 0x3333;
    (y | (y << 1)) & 0x5555
}

fn expand(rules: &Plan, wire: &[u8], marks: &[AtomicU8], map: &mut [u8]) {
    let [a, b, c] = &rules.planes;
    let (wa, rest) = wire.split_at(a.bytes);
    let (wb, wc) = rest.split_at(b.bytes);
    let words = map.as_chunks_mut::<16>().0;
    a.expand::<0>(wa, words);
    b.expand::<8>(wb, words);
    // A high class requires A and B, except at an existing rectangle
    // endpoint, where only A matters. Reuse B's lane to decode C.
    for (word, group) in words.iter_mut().zip(marks.as_chunks::<8>().0) {
        for j in 0..8 {
            word[j] &= word[8 + j] | group[j].load(Relaxed);
        }
    }
    c.expand::<8>(wc, words);
    for (word, group) in words.iter_mut().zip(marks.as_chunks::<8>().0) {
        let src = *word;
        for (j, dst) in word.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let marked = group[j].load(Relaxed);
            let mid = (src[8 + j] & !marked) | (!src[j] & marked);
            let high = src[j] & !mid;
            *dst = (spread(mid) | spread(high) << 1).to_le_bytes();
        }
    }
}

pub(super) fn decode(
    k: u8,
    wire: &[u8],
    marks: &[AtomicU8],
    map: &mut [u8],
    cancelled: &AtomicBool,
) -> Result<()> {
    check_cancelled(cancelled)?;
    let size = codec::bitmap_len(k);
    if wire.len() != wire_bytes(k) || marks.len() != size || map.len() != 2 * size {
        return Err(invalid("incorrect layered guide dimensions"));
    }
    let rules = plan(k);
    wire.par_chunks(rules.bytes)
        .zip(marks.par_chunks(rules.labels / 8))
        .zip(map.par_chunks_mut(rules.labels / 4))
        .try_for_each(|((src, mark), dst)| {
            check_cancelled(cancelled)?;
            expand(rules, src, mark, dst);
            Ok(())
        })
}
