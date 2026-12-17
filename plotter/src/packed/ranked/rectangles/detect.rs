//! Find complete 2-by-2 sets in the two logical columns of a member.
//! Results include overlapping sets. Selection and ordering belong to the writer.
use crate::invalid;
use dg_xch_pos2::{
    ProofFragmentCodec,
    compute::{allocate, check_cancelled},
};
use rayon::prelude::*;
use std::io::{Error, Result};
use std::sync::{Mutex, atomic::AtomicBool};

const DEGREE: usize = 64;
const BLOCK: usize = 16_384;
const PATHS: usize = DEGREE * (DEGREE - 1);
const BATCH: usize = 256;
type Rectangle = [u32; 4];

// The two orientations use the same order: row in the high word, neighbor
// in the low word. Swapping the words reverses the orientation.
fn row(edge: u64) -> u32 {
    (edge >> 32) as u32
}

fn distinct(values: &[u64], k: u32, cancelled: &AtomicBool) -> Result<usize> {
    let limit = 1u64 << (2 * k);
    values
        .par_chunks(BLOCK)
        .enumerate()
        .map(|(i, block)| {
            check_cancelled(cancelled)?;
            let mut n = 0usize;
            let mut prev = if i == 0 { 0 } else { values[i * BLOCK - 1] };
            for (j, &v) in block.iter().enumerate() {
                if v < prev || v >= limit {
                    return Err(invalid("invalid ranked rectangle input"));
                }
                n += usize::from(v != prev || (i == 0 && j == 0));
                prev = v;
            }
            Ok(n)
        })
        .sum()
}

fn orientations(
    codec: &ProofFragmentCodec,
    values: &[u64],
    n: usize,
    cancelled: &AtomicBool,
) -> Result<(Vec<u64>, Vec<u64>)> {
    let mut left = allocate(n)?;
    let mut right = allocate(n)?;
    for chunk in values.chunks(BLOCK) {
        check_cancelled(cancelled)?;
        if n == values.len() {
            left.extend_from_slice(chunk);
        } else {
            for &v in chunk {
                if left.last() != Some(&v) {
                    left.push(v);
                }
            }
        }
        right.resize(left.len(), 0);
    }
    let k = codec.k();
    let mask = (1u64 << k) - 1;
    left.par_chunks_mut(BLOCK)
        .zip(right.par_chunks_mut(BLOCK))
        .try_for_each(|(left, right)| -> Result<()> {
            check_cancelled(cancelled)?;
            for (l, r) in left.iter_mut().zip(right) {
                let bits = codec.decode(*l);
                *l = ((bits >> k) << 32) | (bits & mask);
                *r = l.rotate_left(32);
            }
            Ok(())
        })?;
    // Unstable sorts are in place. The unique pairs require no tie breaking.
    check_cancelled(cancelled)?;
    rayon::join(|| left.par_sort_unstable(), || right.par_sort_unstable());
    check_cancelled(cancelled)?;
    for edges in [&left, &right] {
        if edges
            .par_windows(DEGREE + 1)
            .any(|w| row(w[0]) == row(w[DEGREE]))
        {
            return Err(invalid("ranked rectangle degree exceeds 64"));
        }
        check_cancelled(cancelled)?;
    }
    Ok((left, right))
}

// Dense input gets direct column offsets. For a sparse set, search the
// sorted edges directly instead of allocating an index for every possible key.
fn offsets(right: &[u64], slots: usize, cancelled: &AtomicBool) -> Result<Vec<u32>> {
    let mut starts = allocate(slots)?;
    starts.resize(slots, 0);
    starts
        .par_chunks_mut(BLOCK)
        .enumerate()
        .try_for_each(|(i, block)| -> Result<()> {
            check_cancelled(cancelled)?;
            let base = i * BLOCK;
            let mut at = right.partition_point(|&x| (row(x) as usize) < base);
            for (j, start) in block.iter_mut().enumerate() {
                *start = at as u32;
                while at < right.len() && row(right[at]) as usize == base + j {
                    at += 1;
                }
            }
            Ok(())
        })?;
    Ok(starts)
}

fn column<'a>(right: &'a [u64], starts: &[u32], b: u32) -> &'a [u64] {
    if starts.is_empty() {
        let start = right.partition_point(|&x| row(x) < b);
        let tail = &right[start..];
        return &tail[..tail.partition_point(|&x| row(x) == b)];
    }
    let i = b as usize;
    &right[starts[i] as usize..starts[i + 1] as usize]
}

struct Candidates {
    entries: Mutex<Vec<Rectangle>>,
    limit: usize,
}

impl Candidates {
    fn append(&self, batch: &[Rectangle]) -> Result<()> {
        if batch.is_empty() {
            return Ok(());
        }
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| Error::other("rectangle lock poisoned"))?;
        if batch.len() > self.limit - entries.len() {
            return Err(invalid("too many ranked rectangle candidates"));
        }
        entries.extend_from_slice(batch);
        Ok(())
    }
}

fn scan(
    left: &[u64],
    right: &[u64],
    starts: &[u32],
    candidates: &Candidates,
    cancelled: &AtomicBool,
) -> Result<()> {
    let mut paths = [0u64; PATHS];
    let mut batch = [[0u32; 4]; BATCH];
    let mut used = 0;
    for edges in left.chunk_by(|&x, &y| row(x) == row(y)) {
        check_cancelled(cancelled)?;
        if edges.len() < 2 {
            continue;
        }
        let a = row(edges[0]);
        let mut count = 0;
        // Each b has at most 63 other endpoints. Only a < c can emit the
        // rectangle, so the same four edges cannot be reported from c.
        for &edge in edges {
            for &other in column(right, starts, edge as u32).iter().rev() {
                if other as u32 <= a {
                    break;
                }
                paths[count] = other.rotate_left(32);
                count += 1;
            }
        }
        let paths = &mut paths[..count];
        paths.sort_unstable();
        for group in paths.chunk_by(|&x, &y| row(x) == row(y)) {
            // Sorted (c, b) paths with this c give every unordered pair b < d.
            for (i, &path) in group.iter().enumerate() {
                for &other in &group[i + 1..] {
                    batch[used] = [a, row(path), path as u32, other as u32];
                    used += 1;
                    if used == BATCH {
                        candidates.append(&batch)?;
                        check_cancelled(cancelled)?;
                        used = 0;
                    }
                }
            }
        }
    }
    candidates.append(&batch[..used])
}

pub(super) fn detect(
    codec: &ProofFragmentCodec,
    values: &[u64],
    memory_bytes: u64,
    cancelled: &AtomicBool,
) -> Result<Vec<[u32; 4]>> {
    check_cancelled(cancelled)?;
    let k = u32::from(super::checked_k(codec)?);
    let mut remaining = memory_bytes;
    let mut reserve = |n: usize, width: usize| -> Result<()> {
        remaining = (n as u64)
            .checked_mul(width as u64)
            .and_then(|bytes| remaining.checked_sub(bytes))
            .ok_or_else(|| invalid("insufficient ranked rectangle memory"))?;
        Ok(())
    };
    reserve(values.len(), size_of::<u64>())?;
    let n = distinct(values, k, cancelled)?;
    if n < 4 {
        return Ok(Vec::new());
    }
    let rows = 1usize << k;
    // The final index entry stores n. A larger set uses the search path.
    let slots = if n >= rows / 4 && u32::try_from(n).is_ok() {
        rows + 1
    } else {
        0
    };
    let blocks = n.div_ceil(BLOCK);
    let workers = blocks.min(rayon::current_num_threads());
    // Each rectangle owns two unique unordered pairs of opposite edges.
    let limit = (1usize << (k - 5)).min(n.saturating_mul(n - 1) / 4);
    reserve(n, 2 * size_of::<u64>())?;
    reserve(slots, size_of::<u32>())?;
    reserve(limit, size_of::<Rectangle>())?;
    reserve(
        workers,
        size_of::<[u64; PATHS]>() + size_of::<[Rectangle; BATCH]>(),
    )?;

    let (left, right) = orientations(codec, values, n, cancelled)?;
    let starts = offsets(&right, slots, cancelled)?;
    let candidates = Candidates {
        entries: Mutex::new(allocate(limit)?),
        limit,
    };
    // Align both sides of each parallel partition to the end of a row.
    let boundary = |mut pos: usize| {
        while pos > 0 && pos < n && row(left[pos - 1]) == row(left[pos]) {
            pos += 1;
        }
        pos
    };
    (0..blocks).into_par_iter().try_for_each(|i| {
        let begin = boundary(i * BLOCK);
        let end = boundary(((i + 1) * BLOCK).min(n));
        scan(&left[begin..end], &right, &starts, &candidates, cancelled)
    })?;
    check_cancelled(cancelled)?;
    candidates
        .entries
        .into_inner()
        .map_err(|_| Error::other("rectangle lock poisoned"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use dg_xch_pos2::{ProofCore, ProofParams};
    use std::io::ErrorKind;

    static RUN: AtomicBool = AtomicBool::new(false);
    const MEMORY: u64 = 16 << 20;

    fn codec() -> ProofFragmentCodec {
        let params = ProofParams::for_group([91; 32].into(), 1, 2, 18, 2).unwrap();
        ProofCore::new(params).unwrap().fragment_codec
    }

    fn encode(codec: &ProofFragmentCodec, pairs: &[(u32, u32)]) -> Vec<u64> {
        let mut values: Vec<_> = pairs
            .iter()
            .map(|&(a, b)| codec.encode_bits((u64::from(a) << codec.k()) | u64::from(b)))
            .collect();
        values.sort_unstable();
        values
    }

    #[test]
    fn overlapping_rectangles_keep_all_pairs_once_despite_duplicate_edges() {
        let codec = codec();
        let max = (1 << 18) - 1;
        let mut pairs = vec![(3, 5), (3, 0), (7, 9)];
        for a in [0, 7, max] {
            for b in [0, 1, max] {
                pairs.extend([(a, b), (a, b)]);
            }
        }
        let mut found = detect(&codec, &encode(&codec, &pairs), MEMORY, &RUN).unwrap();
        found.sort_unstable();
        let mut expected = Vec::new();
        for (a, c) in [(0, 7), (0, max), (7, max)] {
            for (b, d) in [(0, 1), (0, max), (1, max)] {
                expected.push([a, c, b, d]);
            }
        }
        assert_eq!(found, expected);
    }

    #[test]
    fn dense_index_and_parallel_boundaries_preserve_complete_rows() {
        let codec = codec();
        let b = BLOCK as u32;
        let mut pairs: Vec<_> = (0..4 * b).map(|i| (i, i)).collect();
        pairs.extend([(b - 1, b), (b, b - 1), (b - 1, (1 << 18) - 1)]);
        let mut values = encode(&codec, &pairs);
        values.insert(BLOCK, values[BLOCK - 1]);
        assert_eq!(
            detect(&codec, &values, MEMORY, &RUN).unwrap(),
            [[b - 1, b, b - 1, b]]
        );
    }

    #[test]
    fn rectangle_limits_are_inclusive_in_both_orientations() {
        let codec = codec();
        let mut pairs = Vec::new();
        // Four disjoint 2x64 sets give 8064 candidates. Add 128 isolated
        // 2x2 sets to reach exactly 2^(18-5).
        for block in 0..4 {
            for a in 0..2 {
                for b in 0..64 {
                    let base = block * 64;
                    let (x, y) = if block % 2 == 0 { (a, b) } else { (b, a) };
                    pairs.push((base + x, base + y));
                }
            }
        }
        for i in 0..128 {
            let v = 256 + i * 2;
            pairs.extend([(v, v), (v, v + 1), (v + 1, v), (v + 1, v + 1)]);
        }
        let result = detect(&codec, &encode(&codec, &pairs), MEMORY, &RUN).unwrap();
        assert_eq!(result.len(), 8192);
        pairs.extend([(512, 512), (512, 513), (513, 512), (513, 513)]);
        assert!(detect(&codec, &encode(&codec, &pairs), MEMORY, &RUN).is_err());

        for transpose in [false, true] {
            let pairs: Vec<_> = (0..65)
                .map(|i| if transpose { (i, 0) } else { (0, i) })
                .collect();
            assert!(detect(&codec, &encode(&codec, &pairs), MEMORY, &RUN).is_err());
        }
    }

    #[test]
    fn rectangle_detection_validates_order_width_budget_and_cancellation() {
        let codec = codec();
        assert!(detect(&codec, &[], 0, &RUN).unwrap().is_empty());
        assert!(
            detect(&codec, &[0, 0, 1, 2], MEMORY, &RUN)
                .unwrap()
                .is_empty()
        );
        assert!(detect(&codec, &[1, 0], MEMORY, &RUN).is_err());
        assert!(detect(&codec, &[1 << 36], MEMORY, &RUN).is_err());
        assert!(detect(&codec, &[0, 1, 2, 3], 32, &RUN).is_err());
        assert!(detect(&codec, &[0, 0, 0], 23, &RUN).is_err());
        let err = detect(&codec, &[], MEMORY, &AtomicBool::new(true)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Interrupted);
    }
}
