//! Components of rectangles sharing a directed edge. Index each rectangle
//! twice, once per column, and compare row labels only within that column.
use super::{Pattern, Rows};
use crate::invalid;
use dg_xch_pos2::compute::{allocate, check_cancelled};
use rayon::prelude::*;
use std::io::{Error, Result};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};

type Candidate = [u32; 4];
type Selection = (Rows, Vec<Pattern>, usize);
const BATCH: usize = 16_384;
// Bound the second selector's edge reservations to 2^23 keys while the
// original candidates and the compact component records are still live.
const RECOVERY_LIMIT: usize = 1 << 21;

fn token(label: u32, id: u32) -> u64 {
    (u64::from(label) << 32) | u64::from(id)
}

fn label(value: u64) -> u32 {
    (value >> 32) as u32
}

// Links only move towards smaller IDs. A concurrent union may change the
// smaller root, but attaching to it is still safe. Only the larger root
// needs to be checked at the instant of attachment.
fn root(parents: &[AtomicU32], mut id: u32) -> u32 {
    loop {
        let slot = &parents[id as usize];
        let parent = slot.load(Relaxed);
        if id == parent {
            return id;
        }
        let grand = parents[parent as usize].load(Relaxed);
        if grand == parent {
            return parent;
        }
        let _ = slot.compare_exchange_weak(parent, grand, Relaxed, Relaxed);
        id = grand;
    }
}

fn join(parents: &[AtomicU32], a: u32, b: u32) {
    let mut a = root(parents, a);
    let mut b = root(parents, b);
    while a != b {
        let (lo, hi) = (a.min(b), a.max(b));
        match parents[hi as usize].compare_exchange(hi, lo, Relaxed, Relaxed) {
            Ok(_) => return,
            Err(p) => {
                a = root(parents, lo);
                b = root(parents, p);
            }
        }
    }
}

fn join_column(
    column: &[u64],
    candidates: &[Candidate],
    parents: &[AtomicU32],
    scratch: &mut Vec<u64>,
    cancelled: &AtomicBool,
) -> Result<()> {
    // Most columns occur once or twice. Bound the quadratic shortcut even
    // if all candidates use the same column or repeat the same rectangle.
    if column.len() <= 12 {
        for (i, &entry) in column.iter().enumerate().skip(1) {
            let [a, c, _, _] = candidates[entry as u32 as usize];
            for &other in &column[..i] {
                let [x, y, _, _] = candidates[other as u32 as usize];
                if a == x || a == y || c == x || c == y {
                    join(parents, entry as u32, other as u32);
                }
            }
        }
        return Ok(());
    }
    scratch.clear();
    scratch
        .try_reserve_exact(2 * column.len())
        .map_err(Error::other)?;
    for part in column.chunks(BATCH) {
        check_cancelled(cancelled)?;
        for &entry in part {
            let id = entry as u32;
            let [a, c, _, _] = candidates[id as usize];
            scratch.extend([token(a, id), token(c, id)]);
        }
    }
    scratch.sort_unstable();
    let mut previous = scratch[0];
    for part in scratch[1..].chunks(BATCH) {
        check_cancelled(cancelled)?;
        for &entry in part {
            if label(entry) == label(previous) {
                join(parents, entry as u32, previous as u32);
            }
            previous = entry;
        }
    }
    Ok(())
}

fn components(k: u8, candidates: &[Candidate], cancelled: &AtomicBool) -> Result<Vec<u32>> {
    let n = candidates.len();
    let mut columns = allocate(2 * n)?;
    columns.resize(2 * n, 0u64);
    columns
        .par_chunks_mut(2 * BATCH)
        .zip(candidates.par_chunks(BATCH))
        .enumerate()
        .try_for_each(|(batch, (out, entries))| -> Result<()> {
            check_cancelled(cancelled)?;
            let slots = out.as_chunks_mut::<2>().0;
            for (i, (slot, &[a, c, b, d])) in slots.iter_mut().zip(entries).enumerate() {
                if a >= c || b >= d || c >= 1 << k || d >= 1 << k {
                    return Err(invalid("invalid rectangle endpoints"));
                }
                let id = (batch * BATCH + i) as u32;
                *slot = [token(b, id), token(d, id)];
            }
            Ok(())
        })?;
    check_cancelled(cancelled)?;
    columns.par_sort_unstable();
    check_cancelled(cancelled)?;
    let mut parents = allocate(n)?;
    parents.extend((0..n as u32).map(AtomicU32::new));
    // A column that straddles a partition belongs to the first partition.
    // Binary search also bounds the work of skipping a very long run.
    let boundary = |at: usize| {
        if at == 0 || at == columns.len() || label(columns[at - 1]) != label(columns[at]) {
            at
        } else {
            let key = label(columns[at]);
            at + columns[at..].partition_point(|&x| label(x) == key)
        }
    };
    columns
        .par_chunks(BATCH)
        .enumerate()
        .try_for_each(|(i, chunk)| {
            check_cancelled(cancelled)?;
            let start = boundary(i * BATCH);
            let end = boundary(i * BATCH + chunk.len());
            let mut scratch = Vec::new();
            for column in columns[start..end].chunk_by(|&a, &b| label(a) == label(b)) {
                if column.len() > 1 {
                    join_column(column, candidates, &parents, &mut scratch, cancelled)?;
                }
            }
            Ok::<_, Error>(())
        })?;
    drop(columns);

    let mut links = allocate(n)?;
    links.resize(n, 0u32);
    links
        .par_chunks_mut(BATCH)
        .enumerate()
        .try_for_each(|(i, part)| {
            check_cancelled(cancelled)?;
            for (j, slot) in part.iter_mut().enumerate() {
                *slot = root(&parents, (i * BATCH + j) as u32);
            }
            Ok::<_, Error>(())
        })?;
    drop(parents);
    // Insert each non-root immediately after its root in a circular list.
    // Roots are minimum IDs, so only the root can point forward or to itself.
    for i in 0..links.len() {
        if i.is_multiple_of(BATCH) {
            check_cancelled(cancelled)?;
        }
        let r = links[i] as usize;
        if r != i {
            let previous = links[r];
            links[r] = i as u32;
            links[i] = previous;
        }
    }
    Ok(links)
}

#[derive(Default)]
struct Output {
    rows: Rows,
    patterns: Vec<Pattern>,
    oversized: Vec<Candidate>,
    edges: usize,
}

fn push<T>(out: &mut Vec<T>, value: T) -> Result<()> {
    out.try_reserve(1).map_err(Error::other)?;
    out.push(value);
    Ok(())
}

fn add(labels: &mut [u32; 8], count: &mut usize, value: u32) -> bool {
    if labels[..*count].contains(&value) {
        return true;
    }
    if *count == labels.len() {
        return false;
    }
    labels[*count] = value;
    *count += 1;
    true
}

fn emit(
    first: usize,
    links: &[u32],
    candidates: &[Candidate],
    out: &mut Output,
    cancelled: &AtomicBool,
) -> Result<()> {
    let mut left = [0; 8];
    let mut right = [0; 8];
    let (mut n, mut m) = (0, 0);
    let mut index = first;
    let mut seen = 0usize;
    loop {
        if seen.is_multiple_of(BATCH) {
            check_cancelled(cancelled)?;
        }
        let [a, c, b, d] = candidates[index];
        if !add(&mut left, &mut n, a)
            || !add(&mut left, &mut n, c)
            || !add(&mut right, &mut m, b)
            || !add(&mut right, &mut m, d)
            || n + m > 10
        {
            // Restart at the root. The label limit can be reached anywhere
            // in the cycle, and even the unvisited part can contain rows.
            index = first;
            loop {
                if out.oversized.len().is_multiple_of(BATCH) {
                    check_cancelled(cancelled)?;
                }
                push(&mut out.oversized, candidates[index])?;
                index = links[index] as usize;
                if index == first {
                    return Ok(());
                }
            }
        }
        index = links[index] as usize;
        seen += 1;
        if index == first {
            break;
        }
    }
    left[..n].sort_unstable();
    right[..m].sort_unstable();
    let mut labels = [0; 10];
    labels[..m].copy_from_slice(&right[..m]);
    labels[m..m + n].copy_from_slice(&left[..n]);
    if m == 2 {
        // Every row occurs in a rectangle with both of these columns.
        out.edges += 2 * n;
        return push(&mut out.rows[n - 2], labels);
    }
    let mut mask = 0u32;
    for i in 0..seen {
        if i.is_multiple_of(BATCH) {
            check_cancelled(cancelled)?;
        }
        let [a, c, b, d] = candidates[index];
        let column = |x| right[..m].partition_point(|&v| v < x);
        let row = |x| left[..n].partition_point(|&v| v < x);
        let pair = (1u32 << column(b)) | (1u32 << column(d));
        // n + m <= 10, so every occupied cell fits in the low 25 bits.
        mask |= (pair << (row(a) * m)) | (pair << (row(c) * m));
        index = links[index] as usize;
    }
    out.edges += mask.count_ones() as usize;
    push(
        &mut out.patterns,
        Pattern {
            left: n as u8,
            right: m as u8,
            labels,
            mask,
        },
    )
}

/// At k28 there are at most 2^23 candidates (128 MiB), two u64 column
/// tokens per candidate (128 MiB), one u32 parent (32 MiB) and up to four
/// u64 scratch tokens per candidate across all active partitions (256 MiB).
/// Release the column workspace before building the row and pattern vectors.
pub(super) fn collect(
    k: u8,
    candidates: &[Candidate],
    cancelled: &AtomicBool,
) -> Result<Option<Selection>> {
    check_cancelled(cancelled)?;
    if !(18..=28).contains(&k) || !k.is_multiple_of(2) || candidates.len() > 1usize << (k - 5) {
        return Err(invalid("invalid rectangle component input"));
    }
    let links = components(k, candidates, cancelled)?;
    let mut parts = allocate(candidates.len().div_ceil(BATCH))?;
    parts.resize_with(candidates.len().div_ceil(BATCH), Output::default);
    parts.par_iter_mut().enumerate().try_for_each(|(i, out)| {
        check_cancelled(cancelled)?;
        let first = i * BATCH;
        let end = (first + BATCH).min(links.len());
        for j in first..end {
            let next = links[j] as usize;
            if next == j {
                let [a, c, b, d] = candidates[j];
                push(&mut out.rows[0], [b, d, a, c, 0, 0, 0, 0, 0, 0])?;
                out.edges += 4;
            } else if next > j {
                emit(j, &links, candidates, out, cancelled)?;
            }
        }
        Ok::<_, Error>(())
    })?;
    drop(links);
    check_cancelled(cancelled)?;
    let mut count = parts.iter().map(|p| p.edges).sum::<usize>();
    if count > 1usize << (k - 4) {
        return Ok(None);
    }
    let mut rows = Rows::default();
    for (i, dest) in rows.iter_mut().enumerate() {
        *dest = allocate(parts.iter().map(|p| p.rows[i].len()).sum())?;
    }
    let mut patterns = allocate(parts.iter().map(|p| p.patterns.len()).sum())?;
    let mut oversized = allocate(parts.iter().map(|p| p.oversized.len()).sum())?;
    for mut part in parts {
        check_cancelled(cancelled)?;
        for (dest, mut src) in rows.iter_mut().zip(part.rows) {
            dest.append(&mut src);
        }
        patterns.append(&mut part.patterns);
        oversized.append(&mut part.oversized);
    }
    if !oversized.is_empty() {
        // Duplicate candidates must neither turn a single pair into a wide
        // group nor exhaust the selector's per-column-pair degree bound.
        check_cancelled(cancelled)?;
        oversized.par_sort_unstable_by_key(|&[a, c, b, d]| (b, d, a, c));
        check_cancelled(cancelled)?;
        oversized.dedup();
        check_cancelled(cancelled)?;
        if oversized.len() > RECOVERY_LIMIT {
            return Ok(None);
        }
        // Components share no edges, even when a pair of column labels
        // appears in both sets. Only the global edge budget is shared.
        let (extra, edges) = super::select::rows(k, oversized, cancelled)?;
        count += edges;
        if count > 1usize << (k - 4) {
            return Ok(None);
        }
        for (dest, mut src) in rows.iter_mut().zip(extra) {
            check_cancelled(cancelled)?;
            dest.try_reserve_exact(src.len()).map_err(Error::other)?;
            dest.append(&mut src);
        }
    }
    Ok(Some((rows, patterns, count)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    static RUN: AtomicBool = AtomicBool::new(false);

    // Expand the actual masks independently, rejecting overlapping records.
    fn verify(candidates: &[Candidate]) -> Selection {
        verify_selected(candidates, candidates)
    }

    fn verify_selected(candidates: &[Candidate], selected: &[Candidate]) -> Selection {
        let (mut rows, mut patterns, count) = collect(20, candidates, &RUN).unwrap().unwrap();
        let expected: BTreeSet<_> = selected
            .iter()
            .flat_map(|&[a, c, b, d]| [(a, b), (a, d), (c, b), (c, d)])
            .collect();
        let mut actual = BTreeSet::new();
        let mut expand = |labels: &[u32; 10], n: usize, m: usize, mask: u32| {
            assert!(n >= 2 && m >= 2 && n + m <= 10);
            assert_eq!(mask >> (n * m), 0);
            let left = &labels[m..m + n];
            let right = &labels[..m];
            assert!(left.windows(2).all(|p| p[0] < p[1]));
            assert!(right.windows(2).all(|p| p[0] < p[1]));
            assert!(labels[m + n..].iter().all(|&v| v == 0));
            for (i, &a) in left.iter().enumerate() {
                for (j, &b) in right.iter().enumerate() {
                    if mask & (1 << (i * m + j)) != 0 {
                        assert!(actual.insert((a, b)));
                    }
                }
            }
        };
        for (i, bucket) in rows.iter_mut().enumerate() {
            bucket.sort_unstable();
            for labels in bucket {
                expand(labels, i + 2, 2, (1 << (2 * i + 4)) - 1);
            }
        }
        patterns.sort_unstable_by_key(|p| (p.left, p.right, p.labels, p.mask));
        for p in &patterns {
            assert!(p.right >= 3);
            expand(&p.labels, p.left as usize, p.right as usize, p.mask);
        }
        assert_eq!(actual.len(), count);
        assert_eq!(actual, expected);
        (rows, patterns, count)
    }

    #[test]
    fn transitive_union_preserves_holes_and_directed_edges() {
        let mut input = [
            [1, 2, 10, 11],
            [3, 4, 12, 13],
            [1, 2, 10, 11],
            [2, 3, 11, 12],
            [1, 2, 20, 21],
            [10, 11, 1, 2],
            [6, 7, 10, 11],
        ];
        let result = verify(&input);
        assert_eq!(result.0[0].len(), 3);
        assert_eq!(result.1.len(), 1);
        assert_eq!(result.1[0].labels, [10, 11, 12, 13, 1, 2, 3, 4, 0, 0]);
        assert_eq!(result.1[0].mask, 0xce73);
        assert_eq!(result.2, 22);
        input.reverse();
        assert_eq!(result, verify(&input));
    }

    #[test]
    fn ten_labels_fit_and_larger_components_contribute_disjoint_rows() {
        let mut input = Vec::new();
        for i in 1..8 {
            input.push([0, i, 100, 101]);
            input.push([20, 21, 200, 200 + i]);
        }
        let result = verify(&input);
        assert_eq!(result.0[6].len(), 1);
        assert_eq!(result.1[0].mask, 0xffff);
        assert_eq!(result.2, 32);
        for i in 0..9 {
            // The first group has the same columns as the earlier 8x2.
            input.push([30, 31 + i, 100, 101]);
            input.push([40, 41, 300 + i, 301 + i]);
        }
        let combined = verify(&input);
        assert_eq!(combined.0[6].len(), 2);
        assert_eq!(combined.0[0].len(), 6);
        assert_eq!(combined.1, result.1);
        assert_eq!(combined.2, 72);
    }

    #[test]
    fn long_chain_recovers_every_other_row_alongside_an_independent_union() {
        let mut input: Vec<_> = (0..4097)
            .map(|i| [i, i + 1, 50000 + i, 50001 + i])
            .collect();
        let mut selected: Vec<_> = input.iter().step_by(2).copied().collect();
        let independent = [[50, 51, 10, 11], [50, 51, 11, 12]];
        input.extend(independent);
        selected.extend(independent);
        let expected = verify_selected(&input, &selected);
        assert_eq!(expected.0[0].len(), 2049);
        assert_eq!(expected.1.len(), 1);
        assert_eq!(expected.2, 2049 * 4 + 6);

        // Repeating a rejected rectangle must not give it priority.
        input.extend(std::iter::repeat_n(input[1], 2100));
        input.reverse();
        assert_eq!(verify_selected(&input, &selected), expected);
    }

    #[test]
    fn dense_columns_across_partitions_are_order_independent() {
        let mut input = vec![[0, 1, 7, 8]; BATCH + 1];
        input.push([1, 2, 8, 9]);
        // Every other component fits inside its own five by five grid.
        for i in 0u32..1024 {
            let base = 10 + 5 * (i % 32);
            let a = base + (i / 32) % 4;
            let b = base + (i / 128) % 4;
            input.push([a, a + 1, b, b + 1]);
        }
        let result = verify(&input);
        assert_eq!(result.2, 7 + 32 * 25);
        input.reverse();
        assert_eq!(verify(&input), result);
    }

    #[test]
    fn coverage_cap_invalid_inputs_and_cancellation() {
        let mut input: Vec<_> = (0..4096).map(|i| [0, 1, 2 * i, 2 * i + 1]).collect();
        assert_eq!(collect(18, &input, &RUN).unwrap().unwrap().2, 1 << 14);
        let mut combined = input.clone();
        combined.extend((0..8).map(|i| [2, 3, 9000 + i, 9001 + i]));
        assert!(collect(18, &combined, &RUN).unwrap().is_none());
        input.push([0, 1, 8192, 8193]);
        assert!(collect(18, &input, &RUN).unwrap().is_none());
        assert!(collect(18, &vec![[0, 1, 2, 3]; 8193], &RUN).is_err());
        assert!(collect(18, &[[0, 0, 1, 2]], &RUN).is_err());
        assert!(collect(18, &[[0, 1, 2, 1 << 18]], &RUN).is_err());
        assert!(collect(17, &[], &RUN).is_err());
        assert!(collect(18, &[], &AtomicBool::new(true)).is_err());
        assert_eq!(verify(&[]).2, 0);
    }
}
