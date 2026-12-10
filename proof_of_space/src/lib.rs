use dg_xch_core::blockchain::proof_of_space::{
    ProofOfSpace, calculate_plot_filter_input, calculate_plot_group_id_v2, calculate_prefix_bits,
    calculate_prefix_bits_v2, is_proof_eligible, passes_plot_filter_input, passes_plot_filter_v2,
    plot_filter_bits_v2,
};
use dg_xch_core::blockchain::sized_bytes::Bytes32;
use dg_xch_core::consensus::constants::ConsensusConstants;
use dg_xch_core::traits::SizedBytes;
use log::warn;

pub use dg_xch_pos_common as pos_common;
pub use dg_xch_pos1 as pos1;
pub use dg_xch_pos1::*;
pub use dg_xch_pos2 as pos2;

fn _version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
fn _pkg_name() -> &'static str {
    env!("CARGO_PKG_NAME")
}

#[must_use]
pub fn version() -> String {
    format!("{}: {}", _pkg_name(), _version())
}

#[test]
fn test_version() {
    println!("{}", version());
}

#[must_use]
pub fn verify_and_get_quality_string(
    pos: &ProofOfSpace,
    constants: &ConsensusConstants,
    original_challenge_hash: Bytes32,
    signage_point: Bytes32,
    height: u32,
) -> Option<Bytes32> {
    verify_and_get_quality_string_with_context(
        pos,
        constants,
        original_challenge_hash,
        signage_point,
        height,
        height,
    )
}

#[must_use]
pub fn verify_and_get_quality_string_with_context(
    pos: &ProofOfSpace,
    constants: &ConsensusConstants,
    original_challenge_hash: Bytes32,
    signage_point: Bytes32,
    height: u32,
    previous_transaction_height: u32,
) -> Option<Bytes32> {
    verify_with_context(
        pos,
        constants,
        original_challenge_hash,
        signage_point,
        height,
        Some(previous_transaction_height),
        None,
    )
}

#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn verify_and_get_quality_string_with_filter(
    pos: &ProofOfSpace,
    constants: &ConsensusConstants,
    original_challenge_hash: Bytes32,
    signage_point: Bytes32,
    height: u32,
    previous_transaction_height: u32,
    filter_challenge: Bytes32,
    signage_point_index: u8,
) -> Option<Bytes32> {
    verify_with_context(
        pos,
        constants,
        original_challenge_hash,
        signage_point,
        height,
        Some(previous_transaction_height),
        Some((filter_challenge, signage_point_index)),
    )
}

#[must_use]
pub fn verify_at_signage_point(
    pos: &ProofOfSpace,
    constants: &ConsensusConstants,
    sp: &dg_xch_core::protocols::farmer::NewSignagePoint,
) -> Option<Bytes32> {
    verify_with_context(
        pos,
        constants,
        sp.challenge_hash,
        sp.challenge_chain_sp,
        sp.peak_height,
        Some(sp.last_tx_height),
        sp.filter_challenge
            .map(|challenge| (challenge, sp.signage_point_index)),
    )
}

#[must_use]
pub fn verify_and_get_quality_string_without_activation(
    pos: &ProofOfSpace,
    constants: &ConsensusConstants,
    original_challenge_hash: Bytes32,
    signage_point: Bytes32,
    height: u32,
) -> Option<Bytes32> {
    verify_with_context(
        pos,
        constants,
        original_challenge_hash,
        signage_point,
        height,
        None,
        None,
    )
}

fn verify_with_context(
    pos: &ProofOfSpace,
    constants: &ConsensusConstants,
    original_challenge_hash: Bytes32,
    signage_point: Bytes32,
    height: u32,
    previous_transaction_height: Option<u32>,
    filter: Option<(Bytes32, u8)>,
) -> Option<Bytes32> {
    let rules = constants.proof_rules_at_height(previous_transaction_height.unwrap_or(height));
    let constants = &rules;
    if previous_transaction_height
        .is_some_and(|prev_height| !is_proof_eligible(pos, prev_height, constants))
    {
        return None;
    }
    let plot_id = pos.get_plot_id()?;
    let chia_hf2 = constants.uses_chia_hf2();
    match pos.version {
        0 => {
            if !(constants.min_plot_size..=constants.max_plot_size).contains(&pos.size)
                || (chia_hf2
                    && previous_transaction_height
                        .is_some_and(|h| h >= constants.soft_fork9_height)
                    && pos.proof.as_ref().len() >= 2000)
            {
                return None;
            }
        }
        1 if (constants.min_plot_strength..=constants.max_plot_strength)
            .contains(&pos.strength) => {}
        _ => return None,
    }
    let grouped = chia_hf2 && pos.version == 1;
    let challenge_id = if grouped {
        calculate_plot_group_id_v2(
            pos.strength,
            pos.plot_public_key,
            pos.pool_public_key,
            pos.pool_contract_puzzle_hash,
        )
    } else {
        plot_id
    };
    let input = calculate_plot_filter_input(challenge_id, original_challenge_hash, signage_point);
    if pos.challenge != Bytes32::new(dg_xch_core::utils::hash_256(input)) {
        return None;
    }
    if grouped {
        if let Some(prev_height) = previous_transaction_height {
            let (challenge, index) = filter?;
            let bits = plot_filter_bits_v2(constants, prev_height, pos.strength)?;
            if !passes_plot_filter_v2(
                challenge_id,
                pos.meta_group,
                bits,
                challenge,
                index,
                constants.filter_window_size,
            ) {
                return None;
            }
        }
    } else {
        let bits = if pos.version == 0 {
            calculate_prefix_bits(constants, height)
        } else {
            calculate_prefix_bits_v2(constants, height)
        };
        if !passes_plot_filter_input(bits, input) {
            return None;
        }
    }
    if pos.version == 0 {
        get_quality_string(pos, &plot_id)
    } else {
        get_quality_string_v2(pos, plot_id, constants)
    }
}

/// Validate a v2 proof and return its quality string: the hash of the quality chain commitment the
/// proof is a witness to.
#[must_use]
pub fn get_quality_string_v2(
    pos: &ProofOfSpace,
    plot_id: Bytes32,
    constants: &ConsensusConstants,
) -> Option<Bytes32> {
    let params = if constants.uses_chia_hf2() {
        let group = calculate_plot_group_id_v2(
            pos.strength,
            pos.plot_public_key,
            pos.pool_public_key,
            pos.pool_contract_puzzle_hash,
        );
        pos2::params::ProofParams::for_group(
            group,
            pos.plot_index,
            pos.meta_group,
            constants.plot_size_v2,
            pos.strength,
        )
    } else {
        pos2::params::ProofParams::new(
            plot_id,
            constants.plot_size_v2,
            pos.strength,
            constants.is_testnet,
        )
    };
    let params = match params {
        Ok(p) => p,
        Err(e) => {
            warn!("Failed to Verify ProofOfSpace: {e}");
            return None;
        }
    };
    let validator = match pos2::validator::ProofValidator::new(params) {
        Ok(v) => v,
        Err(e) => {
            warn!("Failed to Verify ProofOfSpace: {e}");
            return None;
        }
    };
    let fragments = validator.validate_packed_proof(pos.proof.as_ref(), pos.challenge)?;
    Some(pos2::quality::quality_hash(&fragments, pos.strength))
}
