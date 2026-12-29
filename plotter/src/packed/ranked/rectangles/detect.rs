//! Find complete 2-by-2 sets in the two logical columns of a member and,
//! optionally, six-edge cycles among the remaining columns.
//! Results include overlapping sets. Selection and ordering belong to the writer.
use crate::invalid;
use dg_xch_pos2::{
    ProofFragmentCodec,
    compute::{allocate, check_cancelled},
};
use rayon::prelude::*;
use std::io::{Error, Result};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering::Relaxed},
};

const DEGREE: usize = 64;
const BLOCK: usize = 16_384;
const PATHS: usize = DEGREE * (DEGREE - 1);
const BATCH: usize = 256;
type Rectangle = [u32; 4];
type Cycle = [u32; 6];
const CYCLE_LIMIT: usize = 1 << 20;
const COLUMN_WORK: usize = 1 << 20;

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

struct Candidates<T = Rectangle> {
    entries: Mutex<Vec<T>>,
    limit: usize,
}

impl<T: Copy> Candidates<T> {
    fn append_if_room(&self, batch: &[T]) -> Result<bool> {
        if batch.is_empty() {
            return Ok(true);
        }
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| Error::other("rectangle lock poisoned"))?;
        if batch.len() > self.limit - entries.len() {
            return Ok(false);
        }
        entries.extend_from_slice(batch);
        Ok(true)
    }
}

impl Candidates {
    fn append(&self, batch: &[Rectangle]) -> Result<()> {
        if self.append_if_room(batch)? {
            Ok(())
        } else {
            Err(invalid("too many ranked rectangle candidates"))
        }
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

// Each contiguous partition starts and ends at a row boundary.
fn partitions(edges: &[u64], visit: impl Fn(&[u64]) -> Result<()> + Sync) -> Result<()> {
    let boundary = |mut pos: usize| {
        while pos > 0 && pos < edges.len() && row(edges[pos - 1]) == row(edges[pos]) {
            pos += 1;
        }
        pos
    };
    (0..edges.len().div_ceil(BLOCK))
        .into_par_iter()
        .try_for_each(|i| {
            let begin = boundary(i * BLOCK);
            let end = boundary(((i + 1) * BLOCK).min(edges.len()));
            visit(&edges[begin..end])
        })
}

// After rectangle detection the high bit of the first neighbor can mark a
// whole column. Labels use at most 28 bits. Sparse lookups only compare the
// high word, so marking a neighbor does not disturb their search order.
const EXCLUDED: u64 = 1 << 31;

struct Cycles<'a> {
    left: &'a [u64],
    rows: &'a [u32],
    right: &'a [u64],
    columns: &'a [u32],
    found: Candidates<Cycle>,
    overflow: AtomicBool,
}

impl Cycles<'_> {
    // The CUDA detector prunes the greatest neighbor from each row before
    // indexing the columns. Do the same on lookup while retaining full
    // row lengths for the work limit. Column d may have just one survivor.
    fn active<'a>(&'a self, links: &'a [u64]) -> impl Iterator<Item = &'a [u64]> {
        let links = if links.len() < 2 || links[0] & EXCLUDED != 0 {
            &[]
        } else {
            links
        };
        links.iter().filter_map(|&edge| {
            let list = column(self.left, self.rows, edge as u32);
            (list[list.len() - 1] as u32 > row(edge)).then_some(list)
        })
    }

    // Rows c and e can have at most one unmarked common neighbor. Two
    // common neighbors form a rectangle and both would have been marked.
    fn closing_column(&self, d: u32, center: &[u64], last: &[u64]) -> Option<u32> {
        let base = u64::from(row(center[0])) << 32;
        let f = last
            .iter()
            .rev()
            .map(|&edge| edge as u32)
            .take_while(|&f| f > d)
            .find(|&f| center.binary_search(&(base | u64::from(f))).is_ok())?;
        (column(self.right, self.columns, f)[0] & EXCLUDED == 0).then_some(f)
    }

    fn scan(&self, edges: &[u64], cancelled: &AtomicBool) -> Result<()> {
        let mut batch = [[0; 6]; BATCH];
        let mut used = 0;
        // All rows adjacent to the smallest column b with a larger
        // neighbor. Preserve their full lists for the CUDA work bound.
        let mut neighbors = [&[][..]; DEGREE];
        for linked in edges.chunk_by(|&x, &y| row(x) == row(y)) {
            check_cancelled(cancelled)?;
            if self.overflow.load(Relaxed) {
                return Ok(());
            }
            let b = row(linked[0]);
            let mut count = 0;
            for list in self.active(linked) {
                neighbors[count] = list;
                count += 1;
            }
            if count < 2 {
                continue;
            }
            let mut work = COLUMN_WORK;
            for &first in &neighbors[..count] {
                let a = row(first[0]);
                for &edge in first.iter().rev() {
                    let d = edge as u32;
                    if d <= b {
                        break;
                    }
                    let middle = column(self.right, self.columns, d);
                    for last in self.active(middle) {
                        let e = row(last[0]);
                        if e == a {
                            continue;
                        }
                        check_cancelled(cancelled)?;
                        for &second in &neighbors[..count] {
                            let c = row(second[0]);
                            if c == a || c == e {
                                continue;
                            }
                            let Some(remaining) = work.checked_sub(last.len() * second.len())
                            else {
                                self.overflow.store(true, Relaxed);
                                return Ok(());
                            };
                            work = remaining;
                            let Some(f) = self.closing_column(d, second, last) else {
                                continue;
                            };
                            // Each chord would form a rectangle on two
                            // of b,d,f. All three are unmarked.
                            batch[used] = [a, c, e, b, d, f];
                            used += 1;
                            if used == BATCH {
                                if !self.found.append_if_room(&batch)? {
                                    self.overflow.store(true, Relaxed);
                                    return Ok(());
                                }
                                used = 0;
                            }
                        }
                    }
                }
            }
        }
        if !self.found.append_if_room(&batch[..used])? {
            self.overflow.store(true, Relaxed);
        }
        Ok(())
    }
}

fn cycles(
    left: &[u64],
    right: &mut [u64],
    columns: &[u32],
    rectangles: &[Rectangle],
    available: u64,
    cancelled: &AtomicBool,
) -> Result<Vec<Cycle>> {
    // Dense inputs get a second offset index, built only when it fits.
    // The cycle worker's scratch replaces the larger rectangle path array.
    const _: () = assert!(
        size_of::<[Cycle; BATCH]>() + size_of::<[&[u64]; DEGREE]>() <= size_of::<[u64; PATHS]>()
    );
    let available = available.saturating_sub(size_of_val(columns) as u64);
    let n = left.len();
    if n < 6 {
        return Ok(Vec::new());
    }
    // Three alternating edges, ordered by column, identify a cycle.
    let limit = CYCLE_LIMIT
        .min(n.saturating_mul(n - 1).saturating_mul(n - 2) / 6)
        .min((available / size_of::<Cycle>() as u64).min(usize::MAX as u64) as usize);
    if limit == 0 {
        return Ok(Vec::new());
    }
    let Ok(entries) = allocate(limit) else {
        return Ok(Vec::new());
    };
    let rows = match offsets(left, columns.len(), cancelled) {
        Ok(rows) => rows,
        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => return Err(error),
        Err(_) => return Ok(Vec::new()),
    };
    for chunk in rectangles.chunks(BLOCK) {
        check_cancelled(cancelled)?;
        for &[_, _, b, d] in chunk {
            for label in [b, d] {
                let i = if columns.is_empty() {
                    right.partition_point(|&v| row(v) < label)
                } else {
                    columns[label as usize] as usize
                };
                right[i] |= EXCLUDED;
            }
        }
    }
    let cycles = Cycles {
        left,
        rows: &rows,
        right,
        columns,
        found: Candidates {
            entries: Mutex::new(entries),
            limit,
        },
        overflow: AtomicBool::new(false),
    };
    partitions(right, |part| cycles.scan(part, cancelled))?;
    check_cancelled(cancelled)?;
    if cycles.overflow.into_inner() {
        return Ok(Vec::new());
    }
    cycles
        .found
        .entries
        .into_inner()
        .map_err(|_| Error::other("cycle lock poisoned"))
}

pub(super) fn detect(
    codec: &ProofFragmentCodec,
    values: &[u64],
    memory_bytes: u64,
    cancelled: &AtomicBool,
) -> Result<Vec<Rectangle>> {
    Ok(detect_graph(codec, values, memory_bytes, cancelled, false)?.0)
}

/// The caller selects strength 2. The public fragment codec only stores k.
pub(super) fn detect_layered(
    codec: &ProofFragmentCodec,
    values: &[u64],
    memory_bytes: u64,
    cancelled: &AtomicBool,
) -> Result<(Vec<Rectangle>, Vec<Cycle>)> {
    detect_graph(codec, values, memory_bytes, cancelled, codec.k() == 28)
}

fn detect_graph(
    codec: &ProofFragmentCodec,
    values: &[u64],
    memory_bytes: u64,
    cancelled: &AtomicBool,
    find_cycles: bool,
) -> Result<(Vec<Rectangle>, Vec<Cycle>)> {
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
        return Ok((Vec::new(), Vec::new()));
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

    let (left, mut right) = orientations(codec, values, n, cancelled)?;
    let starts = offsets(&right, slots, cancelled)?;
    let candidates = Candidates {
        entries: Mutex::new(allocate(limit)?),
        limit,
    };
    partitions(&left, |part| {
        scan(part, &right, &starts, &candidates, cancelled)
    })?;
    check_cancelled(cancelled)?;
    let rectangles = candidates
        .entries
        .into_inner()
        .map_err(|_| Error::other("rectangle lock poisoned"))?;
    let found = if find_cycles {
        cycles(
            &left,
            &mut right,
            &starts,
            &rectangles,
            remaining,
            cancelled,
        )?
    } else {
        Vec::new()
    };
    Ok((rectangles, found))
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

    fn layered_codec() -> ProofFragmentCodec {
        let params = ProofParams::for_group([13; 32].into(), 0, 0, 28, 2).unwrap();
        ProofCore::new(params).unwrap().fragment_codec
    }

    // Independent exhaustive search over every row triple and column triple.
    fn compare<const N: usize>(codec: &ProofFragmentCodec, graph: [[bool; N]; N]) {
        let mut pairs = Vec::new();
        let mut excluded = [false; N];
        let mut rectangles = Vec::new();
        for a in 0..N {
            for b in 0..N {
                if !graph[a][b] {
                    continue;
                }
                pairs.extend([(a as u32, b as u32); 2]);
                for c in a + 1..N {
                    for d in b + 1..N {
                        if graph[c][b] && graph[a][d] && graph[c][d] {
                            rectangles.push([a, c, b, d].map(|v| v as u32));
                            excluded[b] = true;
                            excluded[d] = true;
                        }
                    }
                }
            }
        }
        let mut cycles = Vec::new();
        for b in 0..N {
            for d in b + 1..N {
                for f in d + 1..N {
                    if excluded[b] || excluded[d] || excluded[f] {
                        continue;
                    }
                    let mask = |r: usize| [graph[r][b], graph[r][d], graph[r][f]];
                    for a in (0..N).filter(|&r| mask(r) == [true, true, false]) {
                        for c in (0..N).filter(|&r| mask(r) == [true, false, true]) {
                            for e in (0..N).filter(|&r| mask(r) == [false, true, true]) {
                                cycles.push([a, c, e, b, d, f].map(|v| v as u32));
                            }
                        }
                    }
                }
            }
        }
        let (mut found, mut found_cycles) =
            detect_layered(codec, &encode(codec, &pairs), MEMORY, &RUN).unwrap();
        rectangles.sort_unstable();
        cycles.sort_unstable();
        found.sort_unstable();
        found_cycles.sort_unstable();
        assert_eq!(found, rectangles, "{graph:?}");
        assert_eq!(found_cycles, cycles, "{graph:?}");
    }

    #[test]
    fn cycles_match_brute_force_with_chords_duplicates_and_excluded_columns() {
        let codec = layered_codec();
        for mask in 0..512 {
            compare::<3>(
                &codec,
                std::array::from_fn(|i| std::array::from_fn(|j| mask & (1 << (3 * i + j)) != 0)),
            );
        }
        use rand::{Rng, SeedableRng, rngs::StdRng};
        let mut rng = StdRng::seed_from_u64(148);
        for _ in 0..192 {
            let bits = rng.next_u64();
            compare::<6>(
                &codec,
                std::array::from_fn(|i| std::array::from_fn(|j| bits & (1 << (6 * i + j)) != 0)),
            );
        }
    }

    fn cycle([a, c, e, b, d, f]: Cycle) -> [(u32, u32); 6] {
        [(a, b), (a, d), (c, b), (c, f), (e, d), (e, f)]
    }

    #[test]
    fn cycle_memory_limit_discards_all_or_none_and_keeps_rectangles() {
        let codec = layered_codec();
        let max = (1 << 28) - 1;
        let first = [7, 9, 2, 0, 3, max];
        let second = [max, 1, 4, 1, 2, 4];
        let mut pairs = cycle(first).to_vec();
        pairs.extend(cycle(second));
        pairs.extend([(6, 5), (6, 6), (8, 5), (8, 6)]);
        let values = encode(&codec, &pairs);
        let n = values.len();
        let base = 3 * n * 8
            + n * (n - 1) / 4 * size_of::<Rectangle>()
            + size_of::<[u64; PATHS]>()
            + size_of::<[Rectangle; BATCH]>();
        for extra in 0..=2 {
            let memory = (base + extra * size_of::<Cycle>()) as u64;
            let (rectangles, mut found) = detect_layered(&codec, &values, memory, &RUN).unwrap();
            assert_eq!(rectangles, [[6, 8, 5, 6]]);
            if extra < 2 {
                assert!(found.is_empty());
            } else {
                found.sort_unstable();
                assert_eq!(found, [first, second]);
            }
        }
        let stop = AtomicBool::new(true);
        assert_eq!(
            detect_layered(&codec, &values, MEMORY, &stop)
                .unwrap_err()
                .kind(),
            ErrorKind::Interrupted
        );
    }

    #[test]
    fn indexed_cycle_lookup_handles_partition_boundaries_and_non_k28_is_unchanged() {
        let codec = codec();
        let b = BLOCK as u32 - 1;
        let candidate = [80_000, 80_001, 80_002, b, b + 2, b + 3];
        let mut pairs: Vec<_> = (0..4 * BLOCK as u32).map(|i| (i, i)).collect();
        pairs.extend(cycle(candidate));
        let values = encode(&codec, &pairs);
        assert!(
            detect_layered(&codec, &values, MEMORY, &RUN)
                .unwrap()
                .1
                .is_empty()
        );
        assert_eq!(
            detect_graph(&codec, &values, MEMORY, &RUN, true).unwrap().1,
            [candidate]
        );
    }

    #[test]
    fn excessive_per_column_work_falls_back_without_publishing_earlier_cycles() {
        let codec = layered_codec();
        let mut pairs = cycle([0, 1, 2, 0, 1, 2]).to_vec();
        pairs.extend([(3, 3), (3, 4), (4, 3), (4, 4)]);
        // No repeated pair of columns, but 63*62 full degree products
        // of 5*64 at column 5 exceed the same bound as the CUDA scan.
        for a in 0..63 {
            pairs.extend([(a + 5, 5), (a + 5, 6 + a), (100, 6 + a)]);
            pairs.extend((0..3).map(|j| (a + 5, 70 + 3 * a + j)));
        }
        pairs.push((100, 69));
        let (rectangles, found) =
            detect_layered(&codec, &encode(&codec, &pairs), MEMORY, &RUN).unwrap();
        assert_eq!(rectangles, [[3, 4, 3, 4]]);
        assert!(found.is_empty());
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
