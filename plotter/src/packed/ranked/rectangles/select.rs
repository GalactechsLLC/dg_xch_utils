//! Select disjoint rectangles in the same priority order as a greedy scan
//! of column pairs (B,D), visiting wide pairs before single candidates.
use crate::invalid;
use dg_xch_pos2::compute::{allocate, check_cancelled};
use rayon::prelude::*;
use std::collections::HashSet;
use std::io::{Error, Result};
use std::sync::{Mutex, atomic::AtomicBool};

type Candidate = [u32; 4];
type Rows = [Vec<[u32; 10]>; 7];

struct Plan<'a> {
    // A same-band job contributes both column positions.
    columns: Vec<(&'a [Candidate], usize)>,
    edges: usize,
}

#[derive(Default)]
struct Edges {
    repeated: Vec<u64>,
    set: HashSet<u64>,
}

impl Edges {
    fn prepare(
        &mut self,
        plan: &Plan<'_>,
        shift: u8,
        limit: usize,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        check_cancelled(cancelled)?;
        let mut reserve = plan.edges.min(limit);
        if limit == usize::MAX && plan.edges >= 256 {
            // A column seen in just one (B,D) group cannot conflict. The
            // group itself deduplicates its left endpoints before any insert.
            // For sparse bands fold the bitmap to bound it by input size.
            // Aliases cause extra exact set lookups, never a missed conflict.
            let slots = (1usize << shift).min(16 * plan.edges.next_power_of_two());
            let words = slots.div_ceil(64);
            let mut seen = allocate(words)?;
            seen.resize(words, 0u64);
            let mut repeated = allocate(words)?;
            repeated.resize(words, 0u64);
            for &(pairs, side) in &plan.columns {
                check_cancelled(cancelled)?;
                let mut previous = None;
                for chunk in pairs.chunks(16384) {
                    check_cancelled(cancelled)?;
                    for pair in chunk {
                        let key = [pair[2], pair[3]];
                        if previous == Some(key) {
                            continue;
                        }
                        previous = Some(key);
                        let column = pair[side] as usize;
                        let i = (column >> 6) & (words - 1);
                        let bit = 1u64 << (column & 63);
                        repeated[i] |= seen[i] & bit;
                        seen[i] |= bit;
                    }
                }
            }
            let singles: usize = seen
                .iter()
                .zip(&repeated)
                .map(|(&all, &shared)| (all & !shared).count_ones() as usize)
                .sum();
            // Each single-use slot saves at least two reserved edge keys.
            // Drop the shortcut on concentrated or collision-heavy inputs.
            if 2 * singles >= words {
                reserve -= 2 * singles;
                self.repeated = repeated;
            }
        }
        self.set.try_reserve(reserve).map_err(Error::other)
    }

    fn tracks(&self, column: u32) -> bool {
        self.repeated.is_empty()
            || self.repeated[(column as usize >> 6) & (self.repeated.len() - 1)]
                & (1u64 << (column & 63))
                != 0
    }
}

#[derive(Default)]
struct Band {
    used: Edges,
    rows: Rows,
    count: usize,
}

fn edge(a: u32, b: u32) -> u64 {
    (u64::from(a) << 32) | u64::from(b)
}

impl Band {
    fn visit(
        &mut self,
        mut other: Option<&mut Edges>,
        candidates: &[Candidate],
        wide: bool,
        limit: usize,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        let mut lefts = Vec::new();
        for (i, part) in candidates.chunk_by(|x, y| x[2..] == y[2..]).enumerate() {
            if i.is_multiple_of(4096) {
                check_cancelled(cancelled)?;
            }
            if (part.len() > 1) != wide {
                continue;
            }
            let [a, c, b, d] = part[0];
            let right = other.as_deref().unwrap_or(&self.used);
            let track_b = self.used.tracks(b);
            let track_d = right.tracks(d);
            let available = |x| {
                (!track_b || !self.used.set.contains(&edge(x, b)))
                    && (!track_d || !right.set.contains(&edge(x, d)))
            };
            let eligible = if wide {
                // At most C(64, 2) pairs can share these columns.
                if part.len() > 2016 {
                    return Err(invalid("oversized rectangle candidate group"));
                }
                lefts.clear();
                lefts.try_reserve(2 * part.len()).map_err(Error::other)?;
                for pair in part {
                    lefts.extend_from_slice(&pair[..2]);
                }
                lefts.sort_unstable();
                lefts.dedup();
                lefts.retain(|&x| available(x));
                lefts.as_slice()
            } else {
                if !available(a) || !available(c) {
                    continue;
                }
                &part[0][..2]
            };
            for entries in eligible.chunks(8) {
                // Only a single-band pass has a finite limit. As in the
                // original scan, a smaller later group may still fit.
                if entries.len() < 2 || self.count + entries.len() * 2 > limit {
                    break;
                }
                let mut record = [0; 10];
                record[..2].copy_from_slice(&[b, d]);
                record[2..2 + entries.len()].copy_from_slice(entries);
                let rows = &mut self.rows[entries.len() - 2];
                rows.try_reserve(1).map_err(Error::other)?;
                rows.push(record);
                self.count += 2 * entries.len();
                if track_b {
                    for &x in entries {
                        self.used.set.insert(edge(x, b));
                    }
                }
                if track_d {
                    let right = other.as_deref_mut().unwrap_or(&mut self.used);
                    for &x in entries {
                        right.set.insert(edge(x, d));
                    }
                }
            }
        }
        Ok(())
    }
}

struct Job<'a> {
    b: usize,
    d: usize,
    pairs: &'a [Candidate],
}

fn select(
    k: u8,
    candidates: &mut Vec<Candidate>,
    bits: u8,
    capacity: usize,
    cancelled: &AtomicBool,
) -> Result<Option<(Rows, usize)>> {
    check_cancelled(cancelled)?;
    let shift = k - bits;
    let bands = 1usize << bits;
    let band = |column: u32| (column >> shift) as usize;
    // For pairs sharing a column, lexicographic order increases the other
    // column, hence never decreases the sum of the two band IDs. Equal sums
    // either denote the same job (preserve B,D order) or disjoint jobs.
    // The sum fits in eight bits above the two 28-bit column keys.
    candidates.par_sort_unstable_by_key(|&[a, c, b, d]| {
        let wave = u64::from((b >> shift) + (d >> shift));
        ((wave << 56) | (u64::from(b) << 28) | u64::from(d), a, c)
    });
    check_cancelled(cancelled)?;
    // The same candidate can be reported more than once. Collapse it
    // before classifying wide pairs or applying the column degree cap.
    candidates.dedup();
    let mut jobs = allocate((bands * (bands + 1) / 2).min(candidates.len()))?;
    let mut plans = allocate(bands)?;
    for _ in 0..bands {
        plans.push(Plan {
            columns: allocate(bands + 1)?,
            edges: 0,
        });
    }
    for pairs in candidates.chunk_by(|x, y| band(x[2]) == band(y[2]) && band(x[3]) == band(y[3])) {
        let b = band(pairs[0][2]);
        let d = band(pairs[0][3]);
        if b > d || d >= bands {
            return Err(invalid("invalid rectangle column band"));
        }
        // Each candidate supplies at most two new edges per column.
        for (index, side) in [(b, 2), (d, 3)] {
            plans[index].edges += pairs.len() * 2;
            plans[index].columns.push((pairs, side));
        }
        jobs.push(Job { b, d, pairs });
    }
    let limit = if bits == 0 { capacity } else { usize::MAX };
    let mut state = allocate(bands)?;
    state.resize_with(bands, || Mutex::new(Band::default()));
    state
        .par_iter_mut()
        .zip(plans.into_par_iter())
        .try_for_each(|(bucket, plan)| {
            bucket
                .get_mut()
                .map_err(|_| Error::other("rectangle band lock poisoned"))?
                .used
                .prepare(&plan, shift, limit, cancelled)
        })?;
    for wide in [true, false] {
        for wave in jobs.chunk_by(|x, y| x.b + x.d == y.b + y.d) {
            check_cancelled(cancelled)?;
            wave.par_iter().try_for_each(|job| {
                let lock = |i: usize| {
                    state[i]
                        .lock()
                        .map_err(|_| Error::other("rectangle band lock poisoned"))
                };
                let mut first = lock(job.b)?;
                let mut second = (job.b != job.d).then(|| lock(job.d)).transpose()?;
                let right = second.as_mut().map(|band| &mut band.used);
                first.visit(right, job.pairs, wide, limit, cancelled)
            })?;
        }
    }
    check_cancelled(cancelled)?;
    let mut count = 0;
    let mut parts = allocate(bands)?;
    let mut lengths = [0usize; 7];
    for bucket in state {
        let band = bucket
            .into_inner()
            .map_err(|_| Error::other("rectangle band lock poisoned"))?;
        count += band.count;
        for (total, rows) in lengths.iter_mut().zip(&band.rows) {
            *total += rows.len();
        }
        parts.push(band.rows);
    }
    if count > capacity {
        return Ok(None);
    }
    // Release the edge sets before consolidating rows for the wire sort.
    let mut rows = parts.pop().unwrap_or_default();
    for (dest, total) in rows.iter_mut().zip(lengths) {
        dest.try_reserve_exact(total - dest.len())
            .map_err(Error::other)?;
    }
    for part in parts {
        check_cancelled(cancelled)?;
        for (dest, mut src) in rows.iter_mut().zip(part) {
            dest.append(&mut src);
        }
    }
    Ok(Some((rows, count)))
}

/// The caller has verified the endpoint widths and order of each candidate.
pub(super) fn rows(
    k: u8,
    mut candidates: Vec<Candidate>,
    cancelled: &AtomicBool,
) -> Result<(Rows, usize)> {
    check_cancelled(cancelled)?;
    if !(18..=28).contains(&k) || !k.is_multiple_of(2) || candidates.len() > 1usize << (k - 5) {
        return Err(invalid("invalid rectangle candidate count or k"));
    }
    let capacity = 1usize << (k - 4);
    let n = candidates.len();
    // Reserve at most 5/4 of the edge cap in the speculative parallel pass.
    // If the accepted set actually exceeds the cap, replay the global order
    // with a single set. No worker can win the last slots by arriving first.
    if n > 2048 && n <= capacity / 4 + capacity / 16 {
        let bits = ((n.ilog2() - 7) / 2).min(7) as u8;
        if let Some(result) = select(k, &mut candidates, bits, capacity, cancelled)? {
            return Ok(result);
        }
    }
    select(k, &mut candidates, 0, capacity, cancelled)?
        .ok_or_else(|| invalid("rectangle selection exceeded capacity"))
}

#[cfg(test)]
mod tests {
    use super::super::wire;
    use super::*;
    use dg_xch_pos2::{ProofCore, ProofParams};
    use std::io::ErrorKind;

    static RUN: AtomicBool = AtomicBool::new(false);

    // Independent reference: scan the entire input in the original order,
    // with one shared set and a hard cap at each accepted row.
    fn reference(k: u8, mut candidates: Vec<Candidate>) -> (Rows, HashSet<(u32, u32)>) {
        candidates.sort_unstable_by_key(|&[a, c, b, d]| (b, d, a, c));
        let mut used = HashSet::new();
        let mut rows = Rows::default();
        for wide in [true, false] {
            for group in candidates.chunk_by(|x, y| x[2..] == y[2..]) {
                if (group.len() > 1) != wide {
                    continue;
                }
                let [_, _, b, d] = group[0];
                let mut left: Vec<_> = group.iter().flat_map(|r| [r[0], r[1]]).collect();
                left.sort_unstable();
                left.dedup();
                left.retain(|&a| !used.contains(&(a, b)) && !used.contains(&(a, d)));
                for chunk in left.chunks(8) {
                    if chunk.len() < 2 || used.len() + 2 * chunk.len() > 1usize << (k - 4) {
                        break;
                    }
                    let mut row = [0; 10];
                    row[..2].copy_from_slice(&[b, d]);
                    row[2..2 + chunk.len()].copy_from_slice(chunk);
                    rows[chunk.len() - 2].push(row);
                    for &a in chunk {
                        used.extend([(a, b), (a, d)]);
                    }
                }
            }
        }
        (rows, used)
    }

    fn compare(k: u8, mut input: Vec<Candidate>) {
        let (mut expected, edges) = reference(k, input.clone());
        input.reverse();
        let (mut actual, count) = rows(k, input, &RUN).unwrap();
        assert_eq!(count, edges.len());
        let bytes = wire::encode(k, &mut actual, false, &RUN).unwrap();
        assert_eq!(bytes, wire::encode(k, &mut expected, false, &RUN).unwrap());
        let params = ProofParams::for_group([21; 32].into(), 1, 2, k, 2).unwrap();
        let codec = ProofCore::new(params.clone()).unwrap().fragment_codec;
        let decoder = super::super::codec::Fields::new(params).unwrap();
        let mut fragments: Vec<_> = edges
            .into_iter()
            .map(|(a, b)| codec.encode_bits((u64::from(a) << k) | u64::from(b)))
            .collect();
        fragments.sort_unstable();
        assert_eq!(wire::decode(&decoder, &bytes, &RUN).unwrap(), fragments);
    }

    #[test]
    fn band_waves_match_greedy_bytes_for_overlapping_columns_and_wide_rows() {
        for k in [18, 22, 28] {
            let span = 1u32 << (k - 2);
            let mut candidates = Vec::new();
            for i in 0..300 {
                let b = 2 * i;
                let c = span + i;
                let d = 2 * span + i;
                let e = 3 * span + i;
                candidates.extend([
                    [0, 1, b, b + 1],
                    [0, 1, b, d],
                    [1, 2, b, d],
                    [1, 2, c, d],
                    [2, 3, c, d],
                    [3, 4, d, e],
                    [4, 5, d, e],
                    [6, 7, b + 1, c],
                    [6, 7, b + 1, e],
                    [6, 7, c, e],
                ]);
            }
            for x in 1..19 {
                candidates.push([0, x, 0, (1 << k) - 1]);
            }
            compare(k, candidates);
        }
    }

    #[test]
    fn folded_column_aliases_and_role_changes_preserve_exact_greedy_edges() {
        let stride = 1 << 22;
        let mut input: Vec<_> = (0..3000).map(|i| [0, 1, i * 2, i * 2 + 1]).collect();
        input.extend([
            [2, 3, 200, 201],                   // a second row in the same group
            [0, 1, stride, stride + 1],         // aliases columns 0 and 1, but disjoint
            [0, 1, stride + 1, 2 * stride + 3], // reuses D as B
            [0, 1, 4, 1 << 27],                 // same B, different band pair
        ]);
        input.sort_unstable_by_key(|r| (r[2], r[3]));
        let mut edges = Edges::default();
        let plan = Plan {
            columns: vec![(&input, 2), (&input, 3)],
            edges: input.len() * 4,
        };
        edges.prepare(&plan, 28, usize::MAX, &RUN).unwrap();
        assert!(!edges.tracks(100));
        assert!(!edges.tracks(200));
        assert!(edges.tracks(0) && edges.tracks(stride));
        assert!(edges.tracks(stride + 1) && edges.tracks(4));
        compare(28, input);
    }

    #[test]
    fn capped_selection_replays_global_order_only_when_required() {
        let mut input: Vec<_> = (0..4100)
            .map(|i| [0, 1, (i % 4) * (1 << 15) + i, (1 << 18) - 1 - i])
            .collect();
        // Four extra pairs force the parallel pass over the k18 cap.
        compare(18, input.clone());
        // A similar input count with shared columns fits without replay.
        for pair in &mut input[4000..] {
            pair[2] = 0;
        }
        compare(18, input);
        // A later narrow group can still fit after rejecting a wide one.
        let mut wide = Vec::new();
        for i in 0..2731 {
            wide.extend([[0, 1, i * 2, i * 2 + 1], [1, 2, i * 2, i * 2 + 1]]);
        }
        wide.push([0, 1, 6000, 6001]);
        compare(18, wide);
    }

    #[test]
    fn selection_checks_group_bound_and_cancellation() {
        assert_eq!(rows(18, vec![[0, 1, 2, 3]; 2017], &RUN).unwrap().1, 4);
        let oversized = (1..=2017).map(|i| [0, i, 2, 3]).collect();
        assert!(rows(18, oversized, &RUN).is_err());
        assert!(rows(18, vec![[0, 1, 2, 3]; 8193], &RUN).is_err());
        assert_eq!(rows(18, Vec::new(), &RUN).unwrap().1, 0);
        let err = rows(18, Vec::new(), &AtomicBool::new(true)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Interrupted);
    }
}
