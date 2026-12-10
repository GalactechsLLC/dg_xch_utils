use crate::error::SimError;
use crate::plots::PlotSigning;
use crate::pos2::PlotSet;
use crate::timelord::prove_vdf;
use dg_xch_core::blockchain::class_group_element::ClassgroupElement;
use dg_xch_core::blockchain::full_block::FullBlock;
use dg_xch_core::blockchain::pool_target::PoolTarget;
use dg_xch_core::blockchain::proof_of_space::{
    ProofBytes, ProofOfSpace, calculate_pos_challenge, calculate_prefix_bits_v2,
    passes_plot_filter, passes_plot_filter_v2, plot_filter_bits_v2,
};
use dg_xch_core::blockchain::unfinished_block::UnfinishedBlock;
use dg_xch_core::blockchain::{
    challenge_chain_subslot::ChallengeChainSubSlot,
    infused_challenge_chain_subslot::InfusedChallengeChainSubSlot,
    reward_chain_subslot::RewardChainSubSlot, sized_bytes::Bytes32, subslot_bundle::SubSlotBundle,
    subslot_proofs::SubSlotProofs,
};
use dg_xch_core::consensus::constants::ConsensusConstants;
use dg_xch_core::consensus::pot_iterations::{
    calculate_ip_iters, calculate_iterations_quality_for_proof_at_height,
    calculate_sp_interval_iters, calculate_sp_iters, is_overflow_block,
};
use dg_xch_core::consensus::producer::{
    FarmerSignatures, calculate_infusion_point_total_iters, create_unfinished_block_with_sigs,
    g2_infinity, unfinished_block_to_full_block_with_context,
};

/// The iters a farmed proof resolves to, and the total-iters anchors a block is finished against.
#[derive(Debug, Clone, Copy)]
pub struct FarmedIters {
    pub required_iters: u64,
    pub sp_iters: u64,
    pub ip_iters: u64,
    pub infusion_point_total_iters: u128,
}

/// One farmed proof of space against a fixed challenge: the winning plot, its proof, and the iters
/// it resolves to under the given constants.
#[derive(Debug, Clone)]
pub struct FarmedProof {
    pub plot_index: usize,
    pub proof_of_space: ProofOfSpace,
    pub iters: FarmedIters,
    pub finished_sub_slots: Vec<SubSlotBundle>,
}

/// Farm the genesis challenge from a plot set, returning the first plot whose proof passes the plot
/// filter and resolves to a required-iters inside the infusion range.
///
/// Genesis fixes the challenge, so the only freedom is which plot wins: unlike a running chain there
/// is no signage point to vary. A plot set therefore has to be large enough, or its constants
/// loosened enough, that some plot lands a proof in range against the one genesis challenge.
pub fn farm_genesis<K: PlotSigning>(
    constants: &ConsensusConstants,
    plots: &PlotSet<K>,
    difficulty: u64,
    sub_slot_iters: u64,
) -> Result<FarmedProof, SimError> {
    let grouped = constants.uses_chia_pos2_at(0);
    if grouped && !constants.chia_hf2_active(0) {
        return Err(SimError::Invariant(
            "v2 plots are ineligible at genesis on this chain".into(),
        ));
    }
    let mut challenge_hash = constants.genesis_challenge;
    let mut rc_challenge = challenge_hash;
    let mut finished = Vec::new();
    let signage_point_index = 0;
    let prefix_bits = calculate_prefix_bits_v2(constants, 0);
    let sp_interval_iters =
        calculate_sp_interval_iters(constants, sub_slot_iters).map_err(SimError::Io)?;

    for _ in 0..if grouped { 32 } else { 1 } {
        let filter = if grouped {
            let (bundle, cc, rc, _) = build_empty_sub_slot(
                constants,
                constants.min_blocks_per_challenge_block,
                challenge_hash,
                rc_challenge,
                constants.genesis_challenge,
                sub_slot_iters,
            )?;
            finished.push(bundle);
            challenge_hash = cc;
            rc_challenge = rc;
            let Some(filter) =
                dg_xch_core::consensus::get_block_challenge::get_filter_challenge_from_chain(
                    constants,
                    &Default::default(),
                    &finished,
                    constants.genesis_challenge,
                    cc,
                    0,
                )?
            else {
                continue;
            };
            Some(filter)
        } else {
            None
        };
        let signage_point = challenge_hash;
        for (plot_index, plot) in plots.plots.iter().enumerate() {
            let (challenge_id, member) = if let Some(filter) = filter {
                let Some(group) = plot.keys.group_id(plots.strength) else {
                    continue;
                };
                let Some(bits) = plot_filter_bits_v2(constants, 0, plots.strength) else {
                    continue;
                };
                if !passes_plot_filter_v2(group, 0, bits, filter, 0, constants.filter_window_size) {
                    continue;
                }
                (group, 0)
            } else {
                if plot.keys.group_id(plots.strength).is_some()
                    || !passes_plot_filter(prefix_bits, plot.plot_id, challenge_hash, signage_point)
                {
                    continue;
                }
                (
                    plot.plot_id,
                    u16::try_from(plot_index)
                        .map_err(|_| SimError::Invariant("plot index exceeds u16".into()))?,
                )
            };
            let pos_challenge =
                calculate_pos_challenge(challenge_id, challenge_hash, signage_point);
            for chain in plots.qualities_for_plot(plot_index, pos_challenge)? {
                let proof_bytes = plots.solve(plot_index, &chain, pos_challenge)?;
                if proof_bytes.is_empty() {
                    continue;
                }
                let pos = ProofOfSpace::v2(
                    pos_challenge,
                    Some(plot.keys.pool_public_key()),
                    None,
                    plot.keys.plot_public_key(),
                    member,
                    0,
                    plots.strength,
                    ProofBytes::from(proof_bytes),
                );
                let quality = if let Some(filter) = filter {
                    dg_xch_pos::verify_and_get_quality_string_with_filter(
                        &pos,
                        constants,
                        challenge_hash,
                        signage_point,
                        0,
                        0,
                        filter,
                        0,
                    )
                } else {
                    dg_xch_pos::verify_and_get_quality_string_with_context(
                        &pos,
                        constants,
                        challenge_hash,
                        signage_point,
                        0,
                        0,
                    )
                };
                let Some(quality) = quality else { continue };
                let required_iters = calculate_iterations_quality_for_proof_at_height(
                    constants,
                    &pos,
                    quality,
                    difficulty,
                    signage_point,
                    0,
                );
                if required_iters == 0 || required_iters >= sp_interval_iters {
                    continue;
                }
                let sp_iters = calculate_sp_iters(constants, sub_slot_iters, signage_point_index)
                    .map_err(SimError::Io)?;
                let ip_iters = calculate_ip_iters(
                    constants,
                    sub_slot_iters,
                    signage_point_index,
                    required_iters,
                )
                .map_err(SimError::Io)?;
                let infusion_point_total_iters = calculate_infusion_point_total_iters(
                    finished.len() as u128 * u128::from(sub_slot_iters),
                    sp_iters,
                    ip_iters,
                    sub_slot_iters,
                );
                return Ok(FarmedProof {
                    plot_index,
                    proof_of_space: pos,
                    finished_sub_slots: finished,
                    iters: FarmedIters {
                        required_iters,
                        sp_iters,
                        ip_iters,
                        infusion_point_total_iters,
                    },
                });
            }
        }
    }
    Err(SimError::Invariant(
        "no plot produced a genesis proof in range; grow the plot set or loosen the constants"
            .to_string(),
    ))
}

/// Close an empty sub-slot on top of `prev_bundle`: every chain runs from the identity over
/// the whole slot, challenged by the previous bundle's hashes, and the deficit carries
/// unchanged — no block, no reset, no summary, no epoch values.
pub(crate) fn build_empty_sub_slot(
    c: &ConsensusConstants,
    deficit: u8,
    cc_challenge: Bytes32,
    rc_challenge: Bytes32,
    icc_challenge: Bytes32,
    ssi: u64,
) -> Result<(SubSlotBundle, Bytes32, Bytes32, Bytes32), SimError> {
    let disc = c.discriminant_size_bits;
    let identity = ClassgroupElement::get_default_element();
    let (cc_eos_vdf, cc_proof) = prove_vdf(cc_challenge, &identity, ssi, disc)?;
    // The infused chain keeps running through an empty slot only while a challenge period is
    // under way (deficit below the reset value).
    let (icc, icc_hash, icc_proof) = if deficit < c.min_blocks_per_challenge_block {
        let (icc_eos_vdf, icc_proof) = prove_vdf(icc_challenge, &identity, ssi, disc)?;
        let icc = InfusedChallengeChainSubSlot {
            infused_challenge_chain_end_of_slot_vdf: icc_eos_vdf,
        };
        let hash = icc.hash().map_err(SimError::Io)?;
        (Some(icc), Some(hash), Some(icc_proof))
    } else {
        (None, None, None)
    };
    let cc = ChallengeChainSubSlot {
        challenge_chain_end_of_slot_vdf: cc_eos_vdf,
        infused_challenge_chain_sub_slot_hash: None,
        subepoch_summary_hash: None,
        new_sub_slot_iters: None,
        new_difficulty: None,
    };
    let cc_hash = cc.hash().map_err(SimError::Io)?;
    let (rc_eos_vdf, rc_proof) = prove_vdf(rc_challenge, &identity, ssi, disc)?;
    let rc = RewardChainSubSlot {
        end_of_slot_vdf: rc_eos_vdf,
        challenge_chain_sub_slot_hash: cc_hash,
        infused_challenge_chain_sub_slot_hash: icc_hash,
        deficit,
    };
    let rc_hash = rc.hash().map_err(SimError::Io)?;
    let bundle = SubSlotBundle {
        challenge_chain: cc,
        infused_challenge_chain: icc,
        reward_chain: rc,
        proofs: SubSlotProofs {
            challenge_chain_slot_proof: cc_proof,
            infused_challenge_chain_slot_proof: icc_proof,
            reward_chain_slot_proof: rc_proof,
        },
    };
    Ok((bundle, cc_hash, rc_hash, icc_hash.unwrap_or(icc_challenge)))
}

fn genesis_slot_challenges(
    constants: &ConsensusConstants,
    farmed: &FarmedProof,
) -> Result<(Bytes32, Bytes32), SimError> {
    match farmed.finished_sub_slots.last() {
        Some(slot) => Ok((slot.challenge_chain.hash()?, slot.reward_chain.hash()?)),
        None => Ok((constants.genesis_challenge, constants.genesis_challenge)),
    }
}

pub fn build_genesis_unfinished(
    constants: &ConsensusConstants,
    farmed: &FarmedProof,
    keys: &impl PlotSigning,
    timestamp: u64,
) -> Result<UnfinishedBlock, SimError> {
    if keys.plot_public_key() != farmed.proof_of_space.plot_public_key {
        return Err(SimError::Invariant(
            "genesis signing key does not match the proof".to_string(),
        ));
    }
    let (cc, rc) = genesis_slot_challenges(constants, farmed)?;
    let placeholder = FarmerSignatures {
        challenge_chain_sp_signature: keys.sign(cc)?,
        reward_chain_sp_signature: keys.sign(rc)?,
        foliage_block_data_signature: g2_infinity(),
        foliage_transaction_block_signature: g2_infinity(),
    };
    let pool_target = PoolTarget {
        puzzle_hash: constants.genesis_pre_farm_pool_puzzle_hash,
        max_height: 0,
    };
    let mut unfinished = create_unfinished_block_with_sigs(
        &constants.proof_rules_at_height(0),
        farmed.iters.infusion_point_total_iters,
        0,
        farmed.proof_of_space.clone(),
        cc,
        None,
        None,
        None,
        None,
        farmed.finished_sub_slots.clone(),
        0,
        true,
        &[],
        None,
        constants.genesis_challenge,
        constants.genesis_challenge,
        pool_target,
        None,
        constants.genesis_pre_farm_farmer_puzzle_hash,
        timestamp,
        b"dg_xch_simulator/genesis",
        placeholder,
    )
    .map_err(SimError::Producer)?;
    if constants.chia_hf2_active(0) {
        unfinished.version = 1;
    }
    unfinished.foliage.foliage_block_data_signature =
        keys.sign(unfinished.foliage.foliage_block_data.hash()?)?;
    unfinished.foliage.foliage_transaction_block_signature = unfinished
        .foliage
        .foliage_transaction_block_hash
        .map(|hash| keys.sign(hash))
        .transpose()?;
    Ok(unfinished)
}

/// Finish the genesis unfinished block into a full block by running its two infusion-point VDFs.
///
/// At genesis both the challenge-chain and reward-chain infusion VDFs start from the identity
/// element, carry the genesis challenge, and run for `ip_iters`. They are proved at the network's
/// `discriminant_size_bits`, which a simulated chain sets small so the real prover and the real
/// validator both finish in microseconds without changing what they compute.
pub fn build_genesis_full(
    constants: &ConsensusConstants,
    unfinished: &UnfinishedBlock,
    farmed: &FarmedProof,
) -> Result<FullBlock, SimError> {
    let identity = ClassgroupElement::get_default_element();
    let ip_iters = farmed.iters.ip_iters;
    let disc = constants.discriminant_size_bits;
    let (cc, rc) = genesis_slot_challenges(constants, farmed)?;
    let (cc_ip_vdf, cc_ip_proof) = prove_vdf(cc, &identity, ip_iters, disc)?;
    let (rc_ip_vdf, rc_ip_proof) = prove_vdf(rc, &identity, ip_iters, disc)?;
    unfinished_block_to_full_block_with_context(
        unfinished,
        cc_ip_vdf,
        cc_ip_proof,
        rc_ip_vdf,
        rc_ip_proof,
        None,
        None,
        farmed.finished_sub_slots.clone(),
        None,
        true,
        constants.difficulty_starting,
        &constants.proof_rules_at_height(0),
        None,
    )
    .map_err(SimError::Producer)
}

/// Whether a farmed proof is a signage-point overflow, which the finishing step needs to know.
#[must_use]
pub fn farmed_is_overflow(constants: &ConsensusConstants, signage_point_index: u8) -> bool {
    is_overflow_block(constants, signage_point_index).unwrap_or(false)
}

#[cfg(test)]
#[path = "../tests/unit/factory/tests.rs"]
mod tests;
