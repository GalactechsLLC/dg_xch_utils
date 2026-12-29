//! Complete 2 × 2 subgraphs and optional chordless six-edge cycles in the
//! two public fields of a sorted k28 table.
//! Rows retain every distinct edge. Columns index only possible starting edges.
use crate::device;
use cuda_device::atomic::{AtomicOrdering, DeviceAtomicU32};
use cuda_device::{cuda_module, kernel, thread, warp};

pub(super) const LABELS: usize = 1 << 28;
pub(super) const DEGREE_LIMIT: u32 = 64;
pub(super) const CANDIDATE_LIMIT: u32 = 1 << 23;
pub(super) const CYCLE_LIMIT: u32 = 1 << 20;
// Used only after the rectangle pass, for tables with fewer than 2^31 edges.
pub(super) const MARKED: u32 = 1 << 31;
pub(super) const INVALID: u32 = 1;
pub(super) const DEGREE: u32 = 2;
pub(super) const FULL: u32 = 4;
pub(super) const BAD_SELECTION: u32 = 8;
pub(super) const MISSING: u32 = 16;
pub(super) const EMPTY_HALF: u32 = 32;
const HALF_BITS: u32 = 28 + 6;
pub(super) const HALVES: usize = 1 << (56 - HALF_BITS);

// Treat the label counts as 256 consecutive radix buckets. The radix
// kernels scan 1024 values per chunk, with four values per thread.
pub(super) const BINS: usize = 256;
pub(super) const PER_BIN: usize = LABELS / BINS;
pub(super) const CHUNK: usize = 1024;
pub(super) const CHUNKS: usize = PER_BIN / CHUNK;

/// The two public fields of ProofFragmentCodec::decode, in high, low order.
#[inline(always)]
pub(super) fn decode(value: u64, keys: &[[u32; 4]; 4]) -> (u32, u32) {
    const BITS: u32 = 28;
    let left = (value >> BITS) as u32;
    let right = value as u32 & ((1 << BITS) - 1);
    let (right, left) = device::fragment_round_halves(BITS, right, left, keys[3]);
    let (right, left) = device::fragment_round_halves(BITS, right, left, keys[2]);
    let (right, left) = device::fragment_round_halves(BITS, right, left, keys[1]);
    let (right, left) = device::fragment_round_halves(BITS, right, left, keys[0]);
    (left, right)
}

#[inline(always)]
fn fragment(item: [u32; 4]) -> u64 {
    u64::from(item[0]) | (u64::from(item[1]) << 32)
}

#[inline]
fn first_position(entries: &[[u32; 4]], value: u64) -> usize {
    let mut lo = 0;
    let mut hi = entries.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if fragment(entries[mid]) < value {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

#[inline(always)]
fn retained_before(i: usize, excluded: &[u32], prefixes: &[u32], sums: &[u32]) -> u32 {
    let word = i >> 5;
    let below = (1u32 << (i & 31)) - 1;
    sums[word / CHUNK] + prefixes[word] + (!excluded[word] & below).count_ones()
}

#[inline(always)]
fn adjacency<'a>(label: u32, offsets: &[u32], edges: &'a [u32]) -> Option<&'a [u32]> {
    let i = label as usize;
    if i >= LABELS {
        return None;
    }
    let first = offsets[i] as usize;
    let end = offsets[i + 1] as usize;
    if first > end || end > edges.len() || end - first > DEGREE_LIMIT as usize {
        return None;
    }
    Some(&edges[first..end])
}

#[inline(always)]
fn active_column<'a, const CYCLES: bool, const MIN: usize>(
    label: u32,
    cursors: &[u32],
    edges: &'a [u32],
) -> Option<&'a [u32]> {
    let i = label as usize;
    if i >= LABELS {
        return None;
    }
    // Each cursor advanced from the original column start by its active
    // count. Between adjacent cursors there can be a zero tail from the
    // preceding column, followed by this column's contiguous active prefix.
    let mut first = cursors[i] as usize;
    let end = cursors[i + 1] as usize;
    if CYCLES {
        if end & MARKED as usize != 0 {
            return Some(&[]);
        }
        // The preceding column's mark is unrelated to this column.
        first &= (!MARKED) as usize;
    }
    if first > end || end > edges.len() || end - first > 2 * DEGREE_LIMIT as usize {
        return None;
    }
    if end - first < MIN || edges[end - MIN] == 0 {
        return Some(&[]);
    }
    while first < end && edges[first] == 0 {
        first += 1;
    }
    if end - first > DEGREE_LIMIT as usize {
        return None;
    }
    Some(&edges[first..end])
}

// Anchor on the least column b, with d and f ordered by d < f. Both
// a and c must remain in b's pruned list, and e in d's. The rows retain
// every edge. A chord would form a rectangle on two of the three columns,
// all of which must pass the global rectangle exclusion.
#[inline(always)]
fn cycles_at(
    b: u32,
    rows: &[u32],
    columns: &[u32],
    row_edges: &[u32],
    column_edges: &[u32],
    mut emit: impl FnMut([u32; 6]) -> bool,
) -> u32 {
    let Some(starts) = active_column::<true, 2>(b, columns, column_edges) else {
        return INVALID;
    };
    let mut remaining = 1usize << 20;
    for &first in starts {
        let a = first.wrapping_sub(1);
        let Some(left) = adjacency(a, rows, row_edges) else {
            return INVALID;
        };
        for &d in left {
            if d <= b {
                continue;
            }
            // d can have just one active row when d is a's last neighbor.
            let Some(middle) = active_column::<true, 1>(d, columns, column_edges) else {
                return INVALID;
            };
            for &next in middle {
                if next == first {
                    continue;
                }
                let e = next.wrapping_sub(1);
                let Some(right) = adjacency(e, rows, row_edges) else {
                    return INVALID;
                };
                for &other in starts {
                    if other == first || other == next {
                        continue;
                    }
                    let c = other.wrapping_sub(1);
                    let Some(center) = adjacency(c, rows, row_edges) else {
                        return INVALID;
                    };
                    // Bound work even for dense inputs with no cycles.
                    // Charge full lengths independently of scatter order.
                    let cost = center.len() * right.len();
                    if cost > remaining {
                        return FULL;
                    }
                    remaining -= cost;
                    for &f in right {
                        if f <= d {
                            continue;
                        }
                        for &value in center {
                            if value == f {
                                if f as usize >= LABELS {
                                    return INVALID;
                                }
                                if columns[f as usize + 1] & MARKED == 0
                                    && !emit([a, c, e, b, d, f])
                                {
                                    return FULL;
                                }
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
    0
}

#[test]
fn cycles_cover_every_chordless_three_by_three_pattern_once() {
    // Exercise the device's exact search on the host, with reversed
    // scatter order, and independent rectangle marks from all row pairs.
    let mut accepted = 0;
    for mask in 0u32..512 {
        let bits = [mask & 7, (mask >> 3) & 7, mask >> 6];
        let mut banned = 0;
        let mut rows = vec![0];
        let mut row_edges = Vec::new();
        for (i, &row) in bits.iter().enumerate() {
            for &other in &bits[..i] {
                let common = row & other;
                if common.count_ones() >= 2 {
                    banned |= common;
                }
            }
            row_edges.extend((0..3).rev().filter(|b| row & (1 << b) != 0));
            rows.push(row_edges.len() as u32);
        }
        let mut columns = vec![0];
        let mut column_edges = Vec::new();
        for b in 0..3 {
            let mut pruned = 0;
            for (i, &row) in bits.iter().enumerate().rev() {
                if row & (1 << b) != 0 {
                    if row >> (b + 1) != 0 {
                        column_edges.push(i as u32 + 1);
                    } else {
                        pruned += 1;
                    }
                }
            }
            let mark = if banned & (1 << b) == 0 { 0 } else { MARKED };
            columns.push(column_edges.len() as u32 | mark);
            column_edges.extend(std::iter::repeat_n(0, pruned));
        }
        let mut found = Vec::new();
        for b in 0..3 {
            let status = cycles_at(b, &rows, &columns, &row_edges, &column_edges, |cycle| {
                found.push(cycle);
                true
            });
            assert_eq!(status, 0);
        }
        let labels = [3, 5, 6].map(|wanted| bits.iter().position(|&row| row == wanted));
        if let [Some(a), Some(c), Some(e)] = labels {
            accepted += 1;
            assert_eq!(found, [[a as u32, c as u32, e as u32, 0, 1, 2]]);
            assert_eq!(
                cycles_at(0, &rows, &columns, &row_edges, &column_edges, |_| false),
                FULL
            );
        } else {
            assert!(found.is_empty());
        }
    }
    assert_eq!(accepted, 6);
}

#[cuda_module]
pub mod kernels {
    use super::*;

    #[kernel]
    pub fn residual_duplicates(
        entries: &[[u32; 4]],
        count: u32,
        excluded: *mut u32,
        starts: *mut u32,
        status: *mut u32,
    ) {
        let i = thread::index_1d().get();
        let mut omit = true;
        if i < count as usize {
            let value = fragment(entries[i]);
            let prev = if i == 0 { 0 } else { fragment(entries[i - 1]) };
            if value >> 56 != 0 || value < prev {
                unsafe { DeviceAtomicU32::from_ptr(status) }
                    .fetch_or(INVALID, AtomicOrdering::Relaxed);
            } else if count as usize >= HALVES
                && (i == 0 || value >> HALF_BITS != prev >> HALF_BITS)
            {
                // One-based starts distinguish a missing half from offset zero.
                // Atomics also keep malformed, unsorted input race free.
                let half = (value >> HALF_BITS) as usize;
                unsafe { DeviceAtomicU32::from_ptr(starts.add(half)) }
                    .fetch_or(i as u32 + 1, AtomicOrdering::Relaxed);
            }
            omit = i != 0 && value == prev;
        }
        // Every lane participates. Tail bits are set so the popcount of the
        // inverted mask counts only valid first occurrences.
        let mask = warp::ballot_sync(u32::MAX, omit);
        if i < count as usize && i & 31 == 0 {
            unsafe { excluded.add(i >> 5).write(mask) };
        }
    }

    #[kernel]
    pub fn residual_exclude(
        entries: &[[u32; 4]],
        count: u32,
        selected: &[u64],
        starts: &[u32],
        excluded: *mut u32,
        status: *mut u32,
    ) {
        let i = thread::index_1d().get();
        if i >= selected.len() {
            return;
        }
        let value = selected[i];
        if value >> 56 != 0 || (i != 0 && selected[i - 1] >= value) {
            unsafe { DeviceAtomicU32::from_ptr(status) }
                .fetch_or(BAD_SELECTION, AtomicOrdering::Relaxed);
            return;
        }
        // A populated k28 challenge set spans about 64 entries. Missing
        // boundaries fall back to the full search on the corresponding side.
        let mut lo = 0;
        let mut hi = count as usize;
        if starts.len() == HALVES {
            let half = (value >> HALF_BITS) as usize;
            let first = starts[half];
            if first != 0 && first <= count {
                lo = (first - 1) as usize;
            }
            if half + 1 < HALVES {
                let next = starts[half + 1];
                if next > first && next <= count {
                    hi = (next - 1) as usize;
                }
            }
        }
        let pos = lo + first_position(&entries[lo..hi], value);
        if pos == hi || fragment(entries[pos]) != value {
            unsafe { DeviceAtomicU32::from_ptr(status) }.fetch_or(MISSING, AtomicOrdering::Relaxed);
            return;
        }
        let word = unsafe { DeviceAtomicU32::from_ptr(excluded.add(pos >> 5)) };
        word.fetch_or(1 << (pos & 31), AtomicOrdering::Relaxed);
    }

    #[kernel]
    pub fn residual_counts(excluded: &[u32], prefixes: *mut u32) {
        let i = thread::index_1d().get();
        if i < excluded.len() {
            unsafe { prefixes.add(i).write((!excluded[i]).count_ones()) };
        }
    }

    #[kernel]
    #[allow(clippy::too_many_arguments)]
    pub fn residual_halves(
        starts: &[u32],
        entries: &[[u32; 4]],
        count: u32,
        excluded: &[u32],
        prefixes: &[u32],
        sums: &[u32],
        retained: u32,
        status: *mut u32,
    ) {
        let half = thread::index_1d().get();
        if half >= HALVES {
            return;
        }
        // The input is now validated. Compare the surviving ranks at the two
        // boundaries, including the implicit end of the very last half.
        let first = starts[half];
        let next = if half + 1 < HALVES {
            starts[half + 1]
        } else {
            0
        };
        if first != 0 && (half + 1 == HALVES || next != 0) {
            // Match the CPU writer's bound before removal. A normal half
            // has about 64 records. Only a longer than 4096-record span
            // needs a scan to distinguish copies from distinct fragments.
            let stop = if next == 0 { count } else { next - 1 };
            if stop - (first - 1) > 4096 {
                let mut distinct = 0;
                let mut previous = u64::MAX;
                for pos in (first - 1)..stop {
                    let value = fragment(entries[pos as usize]);
                    if value != previous {
                        distinct += 1;
                        if distinct > 4096 {
                            unsafe { DeviceAtomicU32::from_ptr(status) }
                                .fetch_or(INVALID, AtomicOrdering::Relaxed);
                            return;
                        }
                        previous = value;
                    }
                }
            }
            let begin = retained_before((first - 1) as usize, excluded, prefixes, sums);
            let end = if next == 0 {
                retained
            } else {
                retained_before((next - 1) as usize, excluded, prefixes, sums)
            };
            if begin < end {
                return;
            }
        }
        unsafe { DeviceAtomicU32::from_ptr(status) }.fetch_or(EMPTY_HALF, AtomicOrdering::Relaxed);
    }

    #[kernel]
    #[allow(clippy::too_many_arguments)]
    pub fn residual_copy(
        entries: &[[u32; 4]],
        count: u32,
        excluded: &[u32],
        prefixes: &[u32],
        sums: &[u32],
        output: *mut [u32; 4],
        capacity: u32,
        status: *mut u32,
    ) {
        let i = thread::index_1d().get();
        if i >= count as usize {
            return;
        }
        let word = i >> 5;
        let bit = 1u32 << (i & 31);
        let keep = !excluded[word];
        if keep & bit == 0 {
            return;
        }
        // The three disjoint prefixes count surviving records in earlier
        // chunks, earlier words of this chunk and earlier lanes of this word.
        let pos = retained_before(i, excluded, prefixes, sums);
        if pos >= capacity {
            unsafe { DeviceAtomicU32::from_ptr(status) }.fetch_or(INVALID, AtomicOrdering::Relaxed);
            return;
        }
        unsafe { output.add(pos as usize).write(entries[i]) };
    }

    #[kernel]
    pub fn rectangle_degrees(
        entries: &[[u32; 4]],
        count: u32,
        keys: [[u32; 4]; 4],
        rows: *mut u32,
        columns: *mut u32,
        status: *mut u32,
    ) {
        let i = thread::index_1d().get();
        if i >= count as usize {
            return;
        }
        let v = fragment(entries[i]);
        let prev = if i == 0 { 0 } else { fragment(entries[i - 1]) };
        if v >> 56 != 0 || v < prev {
            unsafe { DeviceAtomicU32::from_ptr(status) }.fetch_or(INVALID, AtomicOrdering::Relaxed);
            return;
        }
        if i != 0 && v == prev {
            return;
        }
        let (a, b) = decode(v, &keys);
        // Index zero stays zero. The exclusive scan of [1..] yields one
        // insertion cursor per label, at its own position plus one.
        let row = unsafe { DeviceAtomicU32::from_ptr(rows.add(a as usize + 1)) };
        let col = unsafe { DeviceAtomicU32::from_ptr(columns.add(b as usize + 1)) };
        let nr = row.fetch_add(1, AtomicOrdering::Relaxed);
        let nc = col.fetch_add(1, AtomicOrdering::Relaxed);
        if nr >= DEGREE_LIMIT || nc >= DEGREE_LIMIT {
            unsafe { DeviceAtomicU32::from_ptr(status) }.fetch_or(DEGREE, AtomicOrdering::Relaxed);
        }
    }

    #[kernel]
    pub fn rectangle_offsets(offsets: *mut u32, chunks: &[u32], bins: &[u32]) {
        let i = thread::index_1d().get();
        if i < LABELS {
            // The three nonoverlapping prefixes sum to at most count.
            let p = unsafe { offsets.add(i + 1) };
            let start = unsafe { p.read() } + chunks[i / CHUNK] + bins[i / PER_BIN];
            unsafe { p.write(start) };
        }
    }

    #[kernel]
    pub fn rectangle_rows(
        entries: &[[u32; 4]],
        count: u32,
        keys: [[u32; 4]; 4],
        rows: *mut u32,
        row_edges: *mut u32,
        status: *mut u32,
    ) {
        let i = thread::index_1d().get();
        if i >= count as usize {
            return;
        }
        let v = fragment(entries[i]);
        if i != 0 && v == fragment(entries[i - 1]) {
            return;
        }
        let (a, b) = decode(v, &keys);
        let row = unsafe { DeviceAtomicU32::from_ptr(rows.add(a as usize + 1)) };
        let r = row.fetch_add(1, AtomicOrdering::Relaxed);
        if r >= count {
            unsafe { DeviceAtomicU32::from_ptr(status) }.fetch_or(INVALID, AtomicOrdering::Relaxed);
            return;
        }
        // Scanning and scattering the same distinct records assigns each
        // lane a unique slot. Each cursor now advances to its row's end.
        unsafe { row_edges.add(r as usize).write(b) };
    }

    #[kernel]
    pub fn rectangle_columns(
        rows: &[u32],
        row_edges: &[u32],
        columns: *mut u32,
        column_edges: *mut u32,
        status: *mut u32,
    ) {
        let a = thread::index_1d().get() as u32;
        let errors = unsafe { DeviceAtomicU32::from_ptr(status) };
        let Some(neighbors) = adjacency(a, rows, row_edges) else {
            errors.fetch_or(INVALID, AtomicOrdering::Relaxed);
            return;
        };
        if neighbors.len() < 2 {
            return;
        }
        // In a rectangle with b1 < b2, neither endpoint of b1 can have
        // b1 as its greatest neighbor. Keep every b2 in the complete rows.
        let mut greatest = 0u32;
        for &b in neighbors {
            greatest = greatest.max(b);
        }
        if greatest as usize >= LABELS {
            errors.fetch_or(INVALID, AtomicOrdering::Relaxed);
            return;
        }
        for &b in neighbors {
            if b == greatest {
                continue;
            }
            let col = unsafe { DeviceAtomicU32::from_ptr(columns.add(b as usize + 1)) };
            let slot = col.fetch_add(1, AtomicOrdering::Relaxed) as usize;
            if slot >= row_edges.len() {
                errors.fetch_or(INVALID, AtomicOrdering::Relaxed);
                return;
            }
            // The unpruned degree bounds all writes. Row zero must remain
            // distinguishable from the zeroed, unused tail of each column.
            unsafe { column_edges.add(slot).write(a + 1) };
        }
    }

    #[kernel]
    #[allow(clippy::too_many_arguments)]
    pub fn rectangle_find(
        start: u32,
        rows: &[u32],
        columns: &[u32],
        row_edges: &[u32],
        column_edges: &[u32],
        output: *mut [u32; 4],
        capacity: u32,
        status: *mut u32,
    ) {
        let b1 = start + thread::index_1d().get() as u32;
        let errors = unsafe { DeviceAtomicU32::from_ptr(status) };
        let Some(group) = active_column::<false, 2>(b1, columns, column_edges) else {
            errors.fetch_or(INVALID, AtomicOrdering::Relaxed);
            return;
        };
        if group.len() < 2 {
            return;
        }
        // One lane owns the smaller column. Each unordered pair of rows
        // appears once in that column, regardless of atomic scatter order.
        for i in 0..group.len() - 1 {
            let a = group[i].wrapping_sub(1);
            let Some(left) = adjacency(a, rows, row_edges) else {
                errors.fetch_or(INVALID, AtomicOrdering::Relaxed);
                return;
            };
            if left.len() < 2 {
                continue;
            }
            for &encoded in &group[i + 1..] {
                let other = encoded.wrapping_sub(1);
                let Some(right) = adjacency(other, rows, row_edges) else {
                    errors.fetch_or(INVALID, AtomicOrdering::Relaxed);
                    return;
                };
                if right.len() < 2 {
                    continue;
                }
                for &b2 in left {
                    if b2 <= b1 {
                        continue;
                    }
                    for &b in right {
                        if b != b2 {
                            continue;
                        }
                        let counter = unsafe { DeviceAtomicU32::from_ptr(status.add(1)) };
                        let slot = counter.fetch_add(1, AtomicOrdering::Relaxed);
                        if slot >= capacity {
                            // Every lane exits on its first failed reservation.
                            // Thus the counter is bounded by capacity + LABELS.
                            errors.fetch_or(FULL, AtomicOrdering::Relaxed);
                            return;
                        }
                        let rectangle = [a.min(other), a.max(other), b1, b2];
                        unsafe { output.add(slot as usize).write(rectangle) };
                        break;
                    }
                }
            }
        }
    }

    #[kernel]
    pub fn rectangle_mark_columns(rectangles: &[[u32; 4]], count: u32, columns: *mut u32) {
        let i = thread::index_1d().get();
        if i < count as usize {
            let [_, _, b, d] = rectangles[i];
            for column in [b, d] {
                unsafe { DeviceAtomicU32::from_ptr(columns.add(column as usize + 1)) }
                    .fetch_or(MARKED, AtomicOrdering::Relaxed);
            }
        }
    }

    #[kernel]
    #[allow(clippy::too_many_arguments)]
    pub fn rectangle_find_cycles(
        start: u32,
        rows: &[u32],
        columns: &[u32],
        row_edges: &[u32],
        column_edges: &[u32],
        output: *mut [u32; 6],
        capacity: u32,
        status: *mut u32,
    ) {
        let b = start + thread::index_1d().get() as u32;
        let error = cycles_at(b, rows, columns, row_edges, column_edges, |cycle| {
            // Each lane stops on its first overflow, as in rectangle_find.
            let count = unsafe { DeviceAtomicU32::from_ptr(status.add(1)) };
            let slot = count.fetch_add(1, AtomicOrdering::Relaxed);
            if slot >= capacity {
                return false;
            }
            unsafe { output.add(slot as usize).write(cycle) };
            true
        });
        if error != 0 {
            unsafe { DeviceAtomicU32::from_ptr(status) }.fetch_or(error, AtomicOrdering::Relaxed);
        }
    }
}
