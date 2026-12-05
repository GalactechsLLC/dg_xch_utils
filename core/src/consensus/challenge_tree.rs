//! Slot challenge commitments carried by post-HF2 sub-epoch summaries.
use crate::blockchain::block_record::BlockRecord;
use crate::blockchain::sized_bytes::Bytes32;
use crate::consensus::constants::ConsensusConstants;
use crate::consensus::{merkle_set::MerkleSet, missing};
use std::collections::HashMap;
use std::io::Error;

type Records = HashMap<Bytes32, BlockRecord>;

fn parent<'a>(blocks: &'a Records, curr: &BlockRecord) -> Result<&'a BlockRecord, Error> {
    let prev = blocks
        .get(&curr.prev_hash)
        .ok_or_else(|| missing(curr.prev_hash))?;
    if prev.height.checked_add(1) != Some(curr.height) {
        return Err(Error::other("discontinuous challenge-tree ancestry"));
    }
    Ok(prev)
}

/// Count consecutive blocks farming each challenge in [start, end) on the supplied branch.
fn challenge_runs<'a>(
    blocks: &'a Records,
    mut tip: &'a BlockRecord,
    start: u32,
    end: u32,
) -> Result<Vec<(Bytes32, u32)>, Error> {
    if start >= end || tip.height < end - 1 {
        return Err(Error::other("invalid challenge commitment range"));
    }
    while tip.height >= end {
        tip = parent(blocks, tip)?;
    }
    let mut records = vec![tip];
    while tip.height > start {
        tip = parent(blocks, tip)?;
        records.push(tip);
    }
    let needed = if tip.overflow { 2 } else { 1 };
    let mut hashes = Vec::new();
    loop {
        if let Some(slots) = &tip.finished_challenge_slot_hashes {
            hashes.extend(slots.iter().rev().copied().take(needed - hashes.len()));
        }
        if hashes.len() == needed {
            break;
        }
        tip = parent(blocks, tip)?;
    }
    let mut current = hashes[0];
    let mut previous = hashes.get(1).copied();
    let mut runs: Vec<(Bytes32, u32)> = Vec::new();
    for record in records.into_iter().rev() {
        if let Some(slots) = &record.finished_challenge_slot_hashes {
            let mut newest = slots.iter().rev();
            let last = newest
                .next()
                .ok_or_else(|| Error::other("empty finished challenge slot hashes"))?;
            previous = Some(newest.next().copied().unwrap_or(current));
            current = *last;
        }
        let challenge = if record.overflow {
            previous.ok_or_else(|| Error::other("missing previous slot challenge"))?
        } else {
            current
        };
        if let Some((_, count)) = runs.last_mut().filter(|(id, _)| *id == challenge) {
            *count += 1;
        } else {
            runs.push((challenge, 1));
        }
    }
    Ok(runs)
}

pub(super) fn challenge_start_height(
    constants: &ConsensusConstants,
    blocks: &Records,
    tip: &BlockRecord,
    expected: Option<Bytes32>,
) -> Result<u32, Error> {
    let end = tip
        .height
        .checked_add(1)
        .ok_or_else(|| Error::other("invalid tip height"))?;
    let max = constants.max_sub_slot_blocks.saturating_mul(2);
    let runs = challenge_runs(blocks, tip, end.saturating_sub(max.saturating_add(1)), end)?;
    let &(challenge, count) = runs
        .last()
        .ok_or_else(|| Error::other("no challenge runs"))?;
    if count > max {
        return Err(Error::other("challenge spans too many blocks"));
    }
    Ok(if expected.is_some_and(|hash| hash != challenge) {
        end
    } else {
        end - count
    })
}

pub(super) fn challenge_merkle_root(
    blocks: &Records,
    tip: &BlockRecord,
    start: u32,
    end: u32,
) -> Result<Bytes32, Error> {
    let mut leaves: Vec<_> = challenge_runs(blocks, tip, start, end)?
        .into_iter()
        .map(|(challenge, count)| {
            let mut leaf = [0; 36];
            leaf[..32].copy_from_slice(challenge.as_ref());
            leaf[32..].copy_from_slice(&count.to_be_bytes());
            crate::utils::hash_256(leaf)
        })
        .collect();
    Ok(MerkleSet::from_leafs(&mut leaves).get_root().into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dg_xch_serialize::{ChiaProtocolVersion, ChiaSerialize};

    #[test]
    fn beta_challenge_commitment_tracks_slot_runs_and_overflows() {
        let record = include_str!("../../tests/fixtures/block_record_mainnet_3000000.txt")
            .lines()
            .find_map(|s| s.strip_prefix("RECORD "))
            .unwrap();
        let template = BlockRecord::from_bytes_exact(
            &hex::decode(record).unwrap(),
            ChiaProtocolVersion::default(),
        )
        .unwrap();
        let mut blocks = Records::new();
        for height in 0..8 {
            let mut r = template.clone();
            r.height = height;
            r.header_hash = [height as u8; 32].into();
            r.prev_hash = [height.wrapping_sub(1) as u8; 32].into();
            r.finished_challenge_slot_hashes = match height {
                0 => Some(vec![[1; 32].into()]),
                4 => Some(vec![[2; 32].into()]),
                6 => Some(vec![[3; 32].into(), [4; 32].into()]),
                _ => None,
            };
            r.overflow = height == 4 || height == 6;
            blocks.insert(r.header_hash, r);
        }
        let tip = &blocks[&Bytes32::from([7; 32])];
        assert_eq!(
            challenge_runs(&blocks, tip, 0, 8).unwrap(),
            vec![
                ([1; 32].into(), 5),
                ([2; 32].into(), 1),
                ([3; 32].into(), 1),
                ([4; 32].into(), 1)
            ]
        );
        // chia 3.0.0-b1, test_build_challenge_merkle_tree, one slot with hash 01*32 and five blocks.
        assert_eq!(
            challenge_merkle_root(&blocks, tip, 0, 5).unwrap(),
            Bytes32::try_from("5da181400ef236fe1ca1320e1ee495e800be6381cb274516009de54ea33f8f20")
                .unwrap()
        );
    }
}
