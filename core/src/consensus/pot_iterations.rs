use crate::blockchain::proof_of_space::ProofOfSpace;
use crate::blockchain::sized_bytes::Bytes32;
use crate::consensus::constants::ConsensusConstants;
use crate::constants::TWO_POW_256;
use crate::utils::hash_256;
use num_bigint::BigUint;
use num_traits::ToPrimitive;
use std::cmp::max;
use std::io::{Error, ErrorKind};
use std::ops::Mul;

pub fn is_overflow_block(
    constants: &ConsensusConstants,
    signage_point_index: u8,
) -> Result<bool, Error> {
    if u32::from(signage_point_index) >= constants.num_sps_sub_slot {
        Err(Error::new(ErrorKind::InvalidData, "SP index too high"))
    } else {
        Ok(u64::from(signage_point_index)
            >= u64::from(constants.num_sps_sub_slot) - constants.num_sp_intervals_extra)
    }
}

pub fn calculate_sp_interval_iters(
    constants: &ConsensusConstants,
    sub_slot_iters: u64,
) -> Result<u64, Error> {
    if constants.num_sps_sub_slot == 0
        || sub_slot_iters == 0
        || !sub_slot_iters.is_multiple_of(u64::from(constants.num_sps_sub_slot))
    {
        Err(Error::new(
            ErrorKind::InvalidData,
            format!("Invalid SubSlot Iterations: {sub_slot_iters}"),
        ))
    } else {
        Ok(sub_slot_iters / u64::from(constants.num_sps_sub_slot))
    }
}

pub fn calculate_sp_iters(
    constants: &ConsensusConstants,
    sub_slot_iters: u64,
    signage_point_index: u8,
) -> Result<u64, Error> {
    if u32::from(signage_point_index) >= constants.num_sps_sub_slot {
        Err(Error::new(ErrorKind::InvalidData, "SP index too high"))
    } else {
        Ok(
            calculate_sp_interval_iters(constants, sub_slot_iters)?
                * u64::from(signage_point_index),
        )
    }
}

pub fn calculate_ip_iters(
    constants: &ConsensusConstants,
    sub_slot_iters: u64,
    signage_point_index: u8,
    required_iters: u64,
) -> Result<u64, Error> {
    let sp_iters = calculate_sp_iters(constants, sub_slot_iters, signage_point_index)?;
    let sp_interval_iters = calculate_sp_interval_iters(constants, sub_slot_iters)?;
    if sp_iters % sp_interval_iters != 0 || sp_iters >= sub_slot_iters {
        Err(Error::new(
            ErrorKind::InvalidData,
            format!("Invalid sp iters {sp_iters} for this ssi {sub_slot_iters}"),
        ))
    } else if required_iters >= sp_interval_iters || required_iters == 0 {
        Err(Error::new(
            ErrorKind::InvalidData,
            format!(
                "Required iters {required_iters} is not below the sp interval iters {sp_interval_iters}, {sub_slot_iters} or not > 0."
            ),
        ))
    } else {
        let infusion = u128::from(constants.num_sp_intervals_extra)
            .checked_mul(u128::from(sp_interval_iters))
            .and_then(|offset| offset.checked_add(u128::from(sp_iters)))
            .and_then(|offset| offset.checked_add(u128::from(required_iters)))
            .ok_or_else(|| Error::new(ErrorKind::InvalidData, "infusion iteration overflow"))?;
        u64::try_from(infusion % u128::from(sub_slot_iters)).map_err(Error::other)
    }
}

#[must_use]
pub fn expected_plot_size(k: u8) -> u64 {
    ((2 * u64::from(k)) + 1) * 2u64.pow(u32::from(k) - 1)
}

#[must_use]
pub fn calculate_iterations_quality(
    difficulty_constant_factor: u128,
    quality_string: Bytes32,
    size: u8,
    difficulty: u64,
    cc_sp_output_hash: Bytes32,
) -> u64 {
    iterations_for_expected_size(
        difficulty_constant_factor,
        quality_string,
        expected_plot_size(size),
        difficulty,
        cc_sp_output_hash,
    )
}

/// The quality lottery routed through the size model the proof's version uses: a v1 proof carries
/// its own k, a v2 proof plays at the network's fixed v2 plot size.
#[must_use]
pub fn calculate_iterations_quality_for_proof(
    constants: &ConsensusConstants,
    pos: &ProofOfSpace,
    quality_string: Bytes32,
    difficulty: u64,
    cc_sp_output_hash: Bytes32,
) -> u64 {
    if pos.version == 0 {
        calculate_iterations_quality(
            constants.difficulty_constant_factor,
            quality_string,
            pos.size,
            difficulty,
            cc_sp_output_hash,
        )
    } else {
        calculate_iterations_quality_v2(
            constants.difficulty_constant_factor,
            quality_string,
            constants.plot_size_v2,
            difficulty,
            cc_sp_output_hash,
        )
    }
}

/// Required iterations for the proof at the transaction height preceding its signage point.
#[must_use]
pub fn calculate_iterations_quality_for_proof_at_height(
    constants: &ConsensusConstants,
    pos: &ProofOfSpace,
    quality_string: Bytes32,
    difficulty: u64,
    cc_sp_output_hash: Bytes32,
    pre_sp_tx_height: u32,
) -> u64 {
    if pos.version == 0 || !constants.uses_chia_pos2_at(pre_sp_tx_height) {
        return calculate_iterations_quality_for_proof(
            constants,
            pos,
            quality_string,
            difficulty,
            cc_sp_output_hash,
        );
    }
    calculate_iterations_quality_v2_at_height(
        constants,
        pos.strength,
        quality_string,
        difficulty,
        cc_sp_output_hash,
        pre_sp_tx_height,
    )
}

#[must_use]
pub fn calculate_iterations_quality_v2_at_height(
    constants: &ConsensusConstants,
    strength: u8,
    quality_string: Bytes32,
    difficulty: u64,
    cc_sp_output_hash: Bytes32,
    pre_sp_tx_height: u32,
) -> u64 {
    if !constants.uses_chia_pos2_at(pre_sp_tx_height) {
        return calculate_iterations_quality_v2(
            constants.difficulty_constant_factor,
            quality_string,
            constants.plot_size_v2,
            difficulty,
            cc_sp_output_hash,
        );
    }
    use crate::blockchain::proof_of_space::base_plot_filter_bits_v2;
    let base = base_plot_filter_bits_v2(constants, pre_sp_tx_height);
    let Some(delta) = strength.checked_sub(constants.min_plot_strength) else {
        return u64::MAX;
    };
    let effective = base
        .saturating_add(delta)
        .min(constants.max_effective_plot_filter_bits);
    // Reference sizes for groups of 256 v2 plots (Chia 3.0.0-b1 pos_quality.py).
    let expected: u64 = match constants.plot_size_v2 {
        18 => 637_173,
        20 => 2_810_836,
        22 => 12_291_922,
        24 => 53_361_993,
        26 => 230_225_189,
        28 => 988_009_621,
        _ => return u64::MAX,
    };
    let Some(scaled) = expected.checked_mul(
        1u64.checked_shl(u32::from(effective.saturating_sub(base)))
            .unwrap_or(0),
    ) else {
        return u64::MAX;
    };
    if scaled == 0 {
        return u64::MAX;
    }
    iterations_for_expected_size(
        constants.difficulty_constant_factor,
        quality_string,
        scaled,
        difficulty,
        cc_sp_output_hash,
    )
}

/// The expected size of a v2 plot: `(2^k) * (k + 1.46) / 8`, computed in f64 and truncated. All v2
/// plots share one k, the network's `plot_size_v2`.
#[allow(clippy::cast_possible_truncation)]
#[allow(clippy::cast_sign_loss)]
#[must_use]
pub fn expected_plot_size_v2(k: u8) -> u64 {
    ((1u64 << k) as f64 * (f64::from(k) + 1.46) / 8.0) as u64
}

/// [`calculate_iterations_quality`] for a v2 proof: the same quality lottery over the v2 plot
/// size model.
#[must_use]
pub fn calculate_iterations_quality_v2(
    difficulty_constant_factor: u128,
    quality_string: Bytes32,
    plot_size_v2: u8,
    difficulty: u64,
    cc_sp_output_hash: Bytes32,
) -> u64 {
    iterations_for_expected_size(
        difficulty_constant_factor,
        quality_string,
        expected_plot_size_v2(plot_size_v2),
        difficulty,
        cc_sp_output_hash,
    )
}

fn iterations_for_expected_size(
    difficulty_constant_factor: u128,
    quality_string: Bytes32,
    expected_size: u64,
    difficulty: u64,
    cc_sp_output_hash: Bytes32,
) -> u64 {
    let mut to_hash: Vec<u8> = Vec::new();
    to_hash.extend(quality_string);
    to_hash.extend(cc_sp_output_hash);
    let hashed = hash_256(to_hash);
    let quality_int = BigUint::from_bytes_be(hashed.as_slice());
    let top: BigUint =
        BigUint::from(difficulty) * BigUint::from(difficulty_constant_factor) * quality_int;
    let bottom: BigUint = (*TWO_POW_256).clone().mul(expected_size);
    let bigint: BigUint = top / bottom;
    if bigint.gt(&u64::MAX.into()) {
        return u64::MAX;
    }
    max(1, bigint.to_u64().unwrap_or(0))
}

#[cfg(test)]
#[path = "../../tests/unit/consensus/pot_iterations/tests.rs"]
mod tests;
