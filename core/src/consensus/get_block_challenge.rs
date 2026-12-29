// Challenge-chain lookup and pre-signage-point transaction-block traversal.

use crate::blockchain::block_record::BlockRecord;
use crate::blockchain::sized_bytes::Bytes32;
use crate::consensus::constants::ConsensusConstants;
use crate::consensus::missing;
use crate::consensus::pot_iterations::is_overflow_block;
use std::collections::HashMap;
use std::io::{Error, ErrorKind};

/// Whether an earlier overflow block already included the final slot boundary.
/// Matches Chia's `final_eos_is_already_included` for unfinished blocks.
pub fn final_eos_is_already_included(
    finished_sub_slots: usize,
    prev_block_hash: Bytes32,
    total_iters: u128,
    sub_slot_iters: u64,
    blocks: &HashMap<Bytes32, BlockRecord>,
) -> Result<bool, Error> {
    if finished_sub_slots > 0 {
        return Ok(false);
    }
    let mut curr = blocks
        .get(&prev_block_hash)
        .ok_or_else(|| missing(prev_block_hash))?;
    let nearby_overflow = |record: &BlockRecord| {
        record.overflow
            && total_iters
                .checked_sub(record.total_iters)
                .is_some_and(|delta| delta < u128::from(sub_slot_iters / 2))
    };
    let mut seen_overflow = nearby_overflow(curr);
    while !curr.first_in_sub_slot() && curr.height != 0 {
        seen_overflow |= nearby_overflow(curr);
        curr = blocks
            .get(&curr.prev_hash)
            .ok_or_else(|| missing(curr.prev_hash))?;
    }
    Ok(curr.first_in_sub_slot() && seen_overflow)
}

pub fn get_block_challenge(
    constants: &ConsensusConstants,
    finished_sub_slots: &[crate::blockchain::subslot_bundle::SubSlotBundle],
    prev_block_hash: Bytes32,
    blocks: &HashMap<Bytes32, BlockRecord>,
    genesis_block: bool,
    overflow: bool,
    skip_overflow_last_ss_validation: bool,
) -> Result<Bytes32, Error> {
    let fss = finished_sub_slots;
    if !fss.is_empty() {
        let last = &fss[fss.len() - 1];
        let challenge = if overflow {
            if skip_overflow_last_ss_validation {
                last.challenge_chain.hash()?
            } else {
                last.challenge_chain
                    .challenge_chain_end_of_slot_vdf
                    .challenge
            }
        } else {
            last.challenge_chain.hash()?
        };
        return Ok(challenge);
    }
    if genesis_block {
        return Ok(constants.genesis_challenge);
    }
    let challenges_to_look_for: usize = if overflow && !skip_overflow_last_ss_validation {
        2
    } else {
        1
    };
    let mut reversed_challenge_hashes: Vec<Bytes32> = Vec::new();
    let mut curr = blocks
        .get(&prev_block_hash)
        .ok_or_else(|| missing(prev_block_hash))?;
    while reversed_challenge_hashes.len() < challenges_to_look_for {
        if curr.first_in_sub_slot() {
            let hashes = curr
                .finished_challenge_slot_hashes
                .as_ref()
                .ok_or_else(|| {
                    Error::new(ErrorKind::InvalidData, "no finished_challenge_slot_hashes")
                })?;
            reversed_challenge_hashes.extend(hashes.iter().rev().copied());
            if reversed_challenge_hashes.len() >= challenges_to_look_for {
                break;
            }
        }
        if curr.height == 0 {
            let hashes = curr
                .finished_challenge_slot_hashes
                .as_ref()
                .ok_or_else(|| {
                    Error::new(
                        ErrorKind::InvalidData,
                        "genesis no finished_challenge_slot_hashes",
                    )
                })?;
            if hashes.is_empty() {
                return Err(Error::new(
                    ErrorKind::InvalidData,
                    "genesis empty challenge hashes",
                ));
            }
            break;
        }
        curr = blocks
            .get(&curr.prev_hash)
            .ok_or_else(|| missing(curr.prev_hash))?;
    }
    reversed_challenge_hashes
        .get(challenges_to_look_for - 1)
        .copied()
        .ok_or_else(|| {
            Error::new(
                ErrorKind::InvalidData,
                "get_block_challenge: not enough challenges",
            )
        })
}

/// Resolve the older challenge used by the predictable v2 filter on this branch.
pub fn get_filter_challenge_from_chain(
    constants: &ConsensusConstants,
    blocks: &HashMap<Bytes32, BlockRecord>,
    finished_sub_slots: &[crate::blockchain::subslot_bundle::SubSlotBundle],
    prev_header_hash: Bytes32,
    current_challenge: Bytes32,
    signage_point_index: u8,
) -> Result<Option<Bytes32>, Error> {
    let distance = if signage_point_index < constants.filter_window_size {
        2
    } else {
        1
    };
    let mut hashes = finished_sub_slots
        .iter()
        .rev()
        .map(|slot| slot.challenge_chain.hash())
        .collect::<Result<Vec<_>, _>>()?;
    if prev_header_hash == constants.genesis_challenge {
        hashes.push(constants.genesis_challenge);
    } else {
        let mut next = prev_header_hash;
        loop {
            let record = blocks.get(&next).ok_or_else(|| missing(next))?;
            if let Some(finished) = &record.finished_challenge_slot_hashes {
                hashes.extend(finished.iter().rev().copied());
            }
            if record.height == 0 || hashes.len() > distance + 3 {
                break;
            }
            next = record.prev_hash;
        }
    }
    Ok(hashes
        .iter()
        .position(|hash| *hash == current_challenge)
        .and_then(|index| hashes.get(index + distance))
        .copied())
}

/// Compare the candidate infusion with a signage point, including both overflow adjustments.
pub fn is_infused_before_sp(
    constants: &ConsensusConstants,
    candidate_sp_index: u8,
    sp_index: u8,
    slots_crossed: usize,
    overflow: bool,
) -> Result<bool, Error> {
    let slots = i128::try_from(slots_crossed).map_err(Error::other)?
        + i128::from(is_overflow_block(constants, candidate_sp_index)?)
        - i128::from(overflow);
    let distance = i128::from(sp_index) - i128::from(candidate_sp_index)
        + slots * i128::from(constants.num_sps_sub_slot);
    Ok(distance > i128::from(constants.num_sp_intervals_extra))
}

/// Return the transaction block preceding the signage point.
pub fn pre_sp_tx_block<'a>(
    constants: &ConsensusConstants,
    blocks: &'a HashMap<Bytes32, BlockRecord>,
    prev_b_hash: Bytes32,
    sp_index: u8,
    finished_sub_slots: usize,
) -> Result<Option<&'a BlockRecord>, Error> {
    if prev_b_hash == constants.genesis_challenge {
        return Ok(None);
    }
    let mut curr = blocks
        .get(&prev_b_hash)
        .ok_or_else(|| missing(prev_b_hash))?;
    let use_chia_traversal = constants.uses_chia_pos2_at(curr.height.saturating_add(1));
    let overflow = is_overflow_block(constants, sp_index)?;
    let mut slots_crossed = finished_sub_slots;
    while curr.height > 0 {
        let before_sp = if use_chia_traversal {
            is_infused_before_sp(
                constants,
                curr.signage_point_index,
                sp_index,
                slots_crossed,
                overflow,
            )?
        } else if overflow {
            slots_crossed >= 2 || (slots_crossed == 1 && curr.signage_point_index < sp_index)
        } else {
            curr.signage_point_index < sp_index || slots_crossed > 0
        };
        if curr.is_transaction_block() && before_sp {
            break;
        }
        if curr.first_in_sub_slot() {
            slots_crossed += 1;
        }
        curr = blocks
            .get(&curr.prev_hash)
            .ok_or_else(|| missing(curr.prev_hash))?;
    }
    Ok(Some(curr))
}

pub fn pre_sp_tx_block_height(
    constants: &ConsensusConstants,
    blocks: &HashMap<Bytes32, BlockRecord>,
    prev_b_hash: Bytes32,
    sp_index: u8,
    finished_sub_slots: usize,
) -> Result<u32, Error> {
    Ok(
        pre_sp_tx_block(constants, blocks, prev_b_hash, sp_index, finished_sub_slots)?
            .map_or(0, |b| b.height),
    )
}

/// Sub-slots crossed since the parent infusion, including an unfinished overflow's missing final slot.
pub fn unfinished_pre_sp_height(
    constants: &ConsensusConstants,
    blocks: &HashMap<Bytes32, BlockRecord>,
    block: &crate::blockchain::unfinished_block::UnfinishedBlock,
    ssi: u64,
) -> Result<u32, Error> {
    let rcb = &block.reward_chain_block;
    let prev = block.foliage.prev_block_hash;
    let missing_slot = is_overflow_block(constants, rcb.signage_point_index)?
        && (prev == constants.genesis_challenge
            || !final_eos_is_already_included(
                block.finished_sub_slots.len(),
                prev,
                rcb.total_iters,
                ssi,
                blocks,
            )?);
    pre_sp_tx_block_height(
        constants,
        blocks,
        prev,
        rcb.signage_point_index,
        block.finished_sub_slots.len() + usize::from(missing_slot),
    )
}

/// Activation for a prospective block, measured at its signage point.
pub fn post_hard_fork2(
    constants: &ConsensusConstants,
    blocks: &HashMap<Bytes32, BlockRecord>,
    prev_b_hash: Bytes32,
    sp_index: u8,
    finished_sub_slots: usize,
) -> Result<bool, Error> {
    if !constants.uses_chia_hf2() {
        return Ok(false);
    }
    let Some(prev) = blocks.get(&prev_b_hash) else {
        if prev_b_hash == constants.genesis_challenge {
            return Ok(constants.chia_hf2_height() == 0);
        }
        return Err(missing(prev_b_hash));
    };
    let next = u64::from(prev.height) + 1;
    let activation = u64::from(constants.chia_hf2_height());
    if next < activation {
        return Ok(false);
    }
    if next >= activation + u64::from(constants.sub_epoch_blocks) {
        return Ok(true);
    }
    Ok(
        pre_sp_tx_block_height(constants, blocks, prev_b_hash, sp_index, finished_sub_slots)?
            >= constants.chia_hf2_height(),
    )
}
