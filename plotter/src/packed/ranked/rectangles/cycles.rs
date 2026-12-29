//! Six-edge cycles fit the existing 3 × 3 mask format. A column bitmap
//! makes the choice disjoint from every rectangle and every earlier cycle,
//! independent of candidate order on the device.
use super::{Pattern, invalid};
use dg_xch_pos2::compute::{allocate, check_cancelled};
use rayon::prelude::*;
use std::io::{Error, Result};
use std::sync::atomic::AtomicBool;

pub(super) fn append(
    k: u8,
    rectangles: &[[u32; 4]],
    mut cycles: Vec<[u32; 6]>,
    patterns: &mut Vec<Pattern>,
    count: &mut usize,
    cancelled: &AtomicBool,
) -> Result<()> {
    check_cancelled(cancelled)?;
    let limit = 1usize << (k - 4);
    let mut used = allocate(1usize << (k - 3))?;
    used.resize(1usize << (k - 3), 0u8);
    let mark = |used: &mut [u8], b: u32| used[(b >> 3) as usize] |= 1 << (b & 7);
    for batch in rectangles.chunks(16384) {
        check_cancelled(cancelled)?;
        for &[_, _, b, d] in batch {
            mark(&mut used, b);
            mark(&mut used, d);
        }
    }
    cycles.par_sort_unstable();
    patterns
        .try_reserve_exact(cycles.len().min((limit - *count) / 6))
        .map_err(Error::other)?;
    for batch in cycles.chunks(16384) {
        check_cancelled(cancelled)?;
        for &[a, c, e, b, d, f] in batch {
            if a == c || c == e || e == a || b >= d || d >= f || a.max(c).max(e).max(f) >= 1 << k {
                return Err(invalid("invalid six-edge cycle"));
            }
            if *count + 6 > limit {
                return Ok(());
            }
            let columns = [b, d, f];
            if columns
                .iter()
                .any(|&x| used[(x >> 3) as usize] & (1 << (x & 7)) != 0)
            {
                continue;
            }
            for x in columns {
                mark(&mut used, x);
            }
            let mut rows = [(a, 0b011), (c, 0b101), (e, 0b110)];
            rows.sort_unstable();
            let [(x, i), (y, j), (z, l)] = rows;
            patterns.push(Pattern {
                left: 3,
                right: 3,
                labels: [b, d, f, x, y, z, 0, 0, 0, 0],
                mask: i | (j << 3) | (l << 6),
            });
            *count += 6;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packed::RectangleTable;
    use dg_xch_pos2::{ProofCore, ProofParams};

    #[test]
    fn cycles_reuse_union_masks_without_duplicating_or_inventing_edges() {
        let run = AtomicBool::new(false);
        let params = ProofParams::for_group([31; 32].into(), 0, 0, 28, 2).unwrap();
        let build =
            |cycles| RectangleTable::from_layered_cycles(&params, vec![[1, 2, 4, 8]], cycles, &run);
        let cycle = [9, 3, 6, 1, 2, 5];
        let mut candidates = vec![
            cycle,
            [10, 9, 8, 1, 6, 7],
            [10, 9, 8, 4, 5, 6],
            cycle,
            [3, 2, 1, 8, 10, 11],
        ];
        let table = build(candidates.clone()).unwrap();
        candidates.reverse();
        assert_eq!(table.bytes, build(candidates).unwrap().bytes);
        let codec = ProofCore::new(params.clone()).unwrap().fragment_codec;
        let mut want = [
            (1, 4),
            (1, 8),
            (2, 4),
            (2, 8),
            (9, 1),
            (9, 2),
            (3, 1),
            (3, 5),
            (6, 2),
            (6, 5),
        ]
        .map(|(x, y)| codec.encode_bits((x << 28) | y));
        want.sort_unstable();
        assert_eq!(table.fragments(), want);
        assert!(build(vec![[3, 3, 4, 1, 2, 5]]).is_err());
        assert!(build(vec![[3, 6, 4, 2, 1, 5]]).is_err());
        assert!(build(vec![[3, 6, 4, 1, 2, 1 << 28]]).is_err());
    }
}
