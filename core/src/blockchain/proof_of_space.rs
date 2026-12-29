pub mod feistel;
use crate::blockchain::sized_bytes::{Bytes32, Bytes48};
use crate::clvm::sexp::SExp;
use crate::consensus::constants::ConsensusConstants;
use crate::formatting::prep_hex_str;
#[cfg(feature = "bls")]
use crate::utils::hash_256;
#[cfg(feature = "bls")]
use blst::min_pk::{AggregatePublicKey, PublicKey, SecretKey};
use dg_xch_serialize::{ChiaProtocolVersion, ChiaSerialize};
use hex::{decode, encode};
use serde::de::Visitor;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use std::cmp::max;
use std::fmt;
use std::fmt::{Debug, Display, Formatter};
#[cfg(feature = "bls")]
use std::io::ErrorKind;
use std::io::{Cursor, Error};

pub const NUMBER_ZERO_BITS_PLOT_FILTER: i32 = 9;

#[derive(Clone, PartialEq, Eq)]
pub struct ProofBytes(Vec<u8>);

impl IntoIterator for ProofBytes {
    type Item = u8;
    type IntoIter = std::vec::IntoIter<Self::Item>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}
impl Display for ProofBytes {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "0x{}", encode(&self.0))
    }
}
impl Debug for ProofBytes {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "0x{}", encode(&self.0))
    }
}

impl ChiaSerialize for ProofBytes {
    fn append_bytes(
        &self,
        bytes: &mut Vec<u8>,
        _version: ChiaProtocolVersion,
    ) -> Result<(), Error> {
        bytes.extend_from_slice(&(self.0.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&self.0);
        Ok(())
    }
    fn to_bytes(&self, version: ChiaProtocolVersion) -> Result<Vec<u8>, Error>
    where
        Self: Sized,
    {
        let mut bytes = Vec::with_capacity(4 + self.0.len());
        self.append_bytes(&mut bytes, version)?;
        Ok(bytes)
    }

    fn from_bytes(bytes: &mut Cursor<&[u8]>, version: ChiaProtocolVersion) -> Result<Self, Error>
    where
        Self: Sized,
    {
        Ok(Self(ChiaSerialize::from_bytes(bytes, version)?))
    }
}

impl Serialize for ProofBytes {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&format!("0x{}", encode(&self.0)))
    }
}

struct ProofBytesVisitor;

impl Visitor<'_> for ProofBytesVisitor {
    type Value = ProofBytes;

    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "Expecting a hex String")
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(ProofBytes(
            decode(prep_hex_str(value)).map_err(|e| serde::de::Error::custom(e.to_string()))?,
        ))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
    where
        E: serde::de::Error,
    {
        Ok(ProofBytes(
            decode(prep_hex_str(&value)).map_err(|e| serde::de::Error::custom(e.to_string()))?,
        ))
    }
}

impl<'a> Deserialize<'a> for ProofBytes {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'a>,
    {
        match deserializer.deserialize_string(ProofBytesVisitor) {
            Ok(hex) => Ok(hex),
            Err(er) => Err(er),
        }
    }
}

impl AsRef<[u8]> for ProofBytes {
    fn as_ref(&self) -> &[u8] {
        self.0.as_ref()
    }
}

impl From<Vec<u8>> for ProofBytes {
    fn from(bytes: Vec<u8>) -> ProofBytes {
        ProofBytes(bytes)
    }
}

impl From<&ProofBytes> for SExp<'static> {
    fn from(bytes: &ProofBytes) -> SExp<'static> {
        SExp::from(bytes.0.clone())
    }
}

// Serialization is hand written: the wire format packs the proof version into bit 1 of the
// pool_contract_puzzle_hash Option prefix, which a per-field derive cannot express. A v1 proof
// writes prefix 0b00/0b01 and carries size; a v2 proof writes 0b10/0b11 and carries plot_index,
// meta_group and strength in its place.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct ProofOfSpace {
    pub challenge: Bytes32,
    pub pool_public_key: Option<Bytes48>,
    pub pool_contract_puzzle_hash: Option<Bytes32>,
    pub plot_public_key: Bytes48,
    /// 0 for a v1 proof, 1 for a v2 proof. The four v2 fields default on deserialize so JSON
    /// written before v2 proofs existed still reads as a v1 proof.
    #[serde(default)]
    pub version: u8,
    /// v2 only; zero on v1 proofs.
    #[serde(default)]
    pub plot_index: u16,
    /// v2 only; zero on v1 proofs.
    #[serde(default)]
    pub meta_group: u8,
    /// v2 only; zero on v1 proofs.
    #[serde(default)]
    pub strength: u8,
    /// v1 only; zero on v2 proofs, whose plot size is a network constant.
    pub size: u8,
    pub proof: ProofBytes,
}
impl ProofOfSpace {
    /// Derive the aggregate signing key and this farmer's optional taproot share.
    /// All public Chia v2 plots include the v2 taproot, including OG plots.
    #[cfg(feature = "bls")]
    pub fn signing_plot_keys(
        &self,
        constants: &ConsensusConstants,
        local: &PublicKey,
        farmer: &PublicKey,
    ) -> Result<(PublicKey, Option<SecretKey>), Error> {
        let taproot = if self.version == 1 && constants.uses_chia_hf2() {
            Some(generate_taproot_sk_v2(local, farmer)?)
        } else if self.pool_contract_puzzle_hash.is_some() {
            Some(generate_taproot_sk(local, farmer)?)
        } else {
            None
        };
        let mut keys = AggregatePublicKey::from_public_key(local);
        let to_io = |error| Error::new(ErrorKind::InvalidInput, format!("{error:?}"));
        keys.add_public_key(farmer, false).map_err(to_io)?;
        if let Some(key) = &taproot {
            keys.add_public_key(&key.sk_to_pk(), false).map_err(to_io)?;
        }
        Ok((keys.to_public_key(), taproot))
    }

    #[must_use]
    pub fn v1(
        challenge: Bytes32,
        pool_public_key: Option<Bytes48>,
        pool_contract_puzzle_hash: Option<Bytes32>,
        plot_public_key: Bytes48,
        size: u8,
        proof: ProofBytes,
    ) -> Self {
        Self {
            challenge,
            pool_public_key,
            pool_contract_puzzle_hash,
            plot_public_key,
            version: 0,
            plot_index: 0,
            meta_group: 0,
            strength: 0,
            size,
            proof,
        }
    }

    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn v2(
        challenge: Bytes32,
        pool_public_key: Option<Bytes48>,
        pool_contract_puzzle_hash: Option<Bytes32>,
        plot_public_key: Bytes48,
        plot_index: u16,
        meta_group: u8,
        strength: u8,
        proof: ProofBytes,
    ) -> Self {
        Self {
            challenge,
            pool_public_key,
            pool_contract_puzzle_hash,
            plot_public_key,
            version: 1,
            plot_index,
            meta_group,
            strength,
            size: 0,
            proof,
        }
    }

    /// The v2 block digest commits to the high halves of four x-values in each eight-x group.
    /// Deriving that commitment does not establish proof validity.
    pub fn quality_string_v2(&self) -> Option<Bytes32> {
        if self.version != 1 || self.strength < 2 {
            return None;
        }
        let proof = self.proof.as_ref();
        let k = u32::try_from(proof.len() / 16).ok()?;
        if !k.is_multiple_of(2) || proof.len() != 16 * k as usize {
            return None;
        }
        let cipher = feistel::FeistelCipher::for_group_plot(self.get_plot_id()?, k).ok()?;
        let mut digest = Sha256::new();
        digest.update([self.strength]);
        for group in proof.chunks_exact(k as usize) {
            let mut input = 0_u64;
            for x in [0, 2, 4, 6] {
                for bit in x * k..x * k + k / 2 {
                    input =
                        (input << 1) | u64::from((group[(bit / 8) as usize] >> (7 - bit % 8)) & 1);
                }
            }
            digest.update(cipher.encrypt(input).to_le_bytes());
        }
        Some(<[u8; 32]>::from(digest.finalize()).into())
    }

    #[must_use]
    pub fn get_plot_id(&self) -> Option<Bytes32> {
        if let (Some(_), Some(_)) = (&self.pool_public_key, &self.pool_contract_puzzle_hash) {
            //Invalid, Both cant be Some
            None
        } else if let (None, None) = (&self.pool_public_key, &self.pool_contract_puzzle_hash) {
            //Invalid, Both cant be None
            None
        } else if self.version == 1 {
            Some(calculate_plot_id_v2(
                self.strength,
                self.plot_public_key,
                self.pool_public_key,
                self.pool_contract_puzzle_hash,
                self.plot_index,
                self.meta_group,
            ))
        } else if let Some(contract) = self.pool_contract_puzzle_hash {
            Some(calculate_plot_id_puzzle_hash(
                contract,
                self.plot_public_key,
            ))
        } else {
            self.pool_public_key
                .map(|pub_key| calculate_plot_id_public_key(pub_key, self.plot_public_key))
        }
    }
}

impl ChiaSerialize for ProofOfSpace {
    fn to_bytes(&self, version: ChiaProtocolVersion) -> Result<Vec<u8>, Error> {
        let mut bytes = Vec::new();
        self.append_bytes(&mut bytes, version)?;
        Ok(bytes)
    }
    fn append_bytes(&self, bytes: &mut Vec<u8>, version: ChiaProtocolVersion) -> Result<(), Error> {
        self.append_prefix(bytes, version)?;
        self.proof.append_bytes(bytes, version)
    }

    fn append_digest_bytes(
        &self,
        bytes: &mut Vec<u8>,
        version: ChiaProtocolVersion,
    ) -> Result<(), Error> {
        if self.version == 0 {
            return self.append_bytes(bytes, version);
        }
        self.append_prefix(bytes, version)?;
        self.quality_string_v2()
            .ok_or_else(|| Error::other("invalid v2 proof cannot be hashed"))?
            .append_bytes(bytes, version)
    }
    fn from_bytes(bytes: &mut Cursor<&[u8]>, version: ChiaProtocolVersion) -> Result<Self, Error> {
        let challenge = ChiaSerialize::from_bytes(bytes, version)?;
        let pool_public_key: Option<Bytes48> = ChiaSerialize::from_bytes(bytes, version)?;
        let prefix: u8 = ChiaSerialize::from_bytes(bytes, version)?;
        // Only the Option flag (bit 0) and the proof version (bit 1) carry meaning; anything above
        // is malformed, exactly as a plain Option prefix above 1 always was.
        if prefix > 0b11 {
            return Err(Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("invalid proof of space prefix: {prefix}"),
            ));
        }
        let proof_version = prefix >> 1;
        let pool_contract_puzzle_hash: Option<Bytes32> = if prefix & 1 != 0 {
            Some(ChiaSerialize::from_bytes(bytes, version)?)
        } else {
            None
        };
        let plot_public_key = ChiaSerialize::from_bytes(bytes, version)?;
        if proof_version == 0 {
            let size = ChiaSerialize::from_bytes(bytes, version)?;
            let proof = ChiaSerialize::from_bytes(bytes, version)?;
            Ok(Self::v1(
                challenge,
                pool_public_key,
                pool_contract_puzzle_hash,
                plot_public_key,
                size,
                proof,
            ))
        } else {
            let plot_index = ChiaSerialize::from_bytes(bytes, version)?;
            let meta_group = ChiaSerialize::from_bytes(bytes, version)?;
            let strength = ChiaSerialize::from_bytes(bytes, version)?;
            let proof = ChiaSerialize::from_bytes(bytes, version)?;
            if pool_public_key.is_some() == pool_contract_puzzle_hash.is_some() {
                return Err(Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "a v2 proof needs exactly one of pool_public_key and pool_contract_puzzle_hash",
                ));
            }
            Ok(Self::v2(
                challenge,
                pool_public_key,
                pool_contract_puzzle_hash,
                plot_public_key,
                plot_index,
                meta_group,
                strength,
                proof,
            ))
        }
    }
}

impl ProofOfSpace {
    fn append_prefix(
        &self,
        bytes: &mut Vec<u8>,
        version: ChiaProtocolVersion,
    ) -> Result<(), Error> {
        self.challenge.append_bytes(bytes, version)?;
        self.pool_public_key.append_bytes(bytes, version)?;
        match self.version {
            0 => {
                self.pool_contract_puzzle_hash
                    .append_bytes(bytes, version)?;
                self.plot_public_key.append_bytes(bytes, version)?;
                self.size.append_bytes(bytes, version)?;
            }
            1 => {
                if let Some(contract) = &self.pool_contract_puzzle_hash {
                    bytes.push(0b11);
                    contract.append_bytes(bytes, version)?;
                } else {
                    bytes.push(0b10);
                }
                self.plot_public_key.append_bytes(bytes, version)?;
                self.plot_index.append_bytes(bytes, version)?;
                self.meta_group.append_bytes(bytes, version)?;
                self.strength.append_bytes(bytes, version)?;
            }
            other => {
                return Err(Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("unknown proof of space version: {other}"),
                ));
            }
        }
        Ok(())
    }
}

impl From<&ProofOfSpace> for SExp<'static> {
    fn from(val: &ProofOfSpace) -> SExp<'static> {
        (&[
            SExp::from(&val.challenge),
            SExp::from(&val.pool_public_key),
            SExp::from(&val.pool_contract_puzzle_hash),
            SExp::from(&val.plot_public_key),
            SExp::from(&val.version),
            SExp::from(&val.plot_index),
            SExp::from(&val.meta_group),
            SExp::from(&val.strength),
            SExp::from(&val.size),
            SExp::from(&val.proof),
        ])
            .into()
    }
}
impl From<ProofOfSpace> for SExp<'static> {
    fn from(val: ProofOfSpace) -> SExp<'static> {
        (&val).into()
    }
}

/// `plot_group_id = sha256(strength || plot_pk || (pool_pk | contract_ph))`. Every plot in a group
/// shares this; the per plot id folds the index and meta group on top.
#[must_use]
pub fn calculate_plot_group_id_v2(
    strength: u8,
    plot_public_key: Bytes48,
    pool_public_key: Option<Bytes48>,
    pool_contract_puzzle_hash: Option<Bytes32>,
) -> Bytes32 {
    let mut hasher: Sha256 = Sha256::new();
    hasher.update([strength]);
    hasher.update(plot_public_key);
    if let Some(pool) = pool_public_key {
        hasher.update(pool);
    } else if let Some(contract) = pool_contract_puzzle_hash {
        hasher.update(contract);
    }
    let mut buf = [0u8; 32];
    hasher.finalize_into((&mut buf).into());
    buf.into()
}

/// `plot_id = sha256(plot_group_id || plot_index || meta_group)`, the index big endian.
#[must_use]
pub fn calculate_plot_id_v2(
    strength: u8,
    plot_public_key: Bytes48,
    pool_public_key: Option<Bytes48>,
    pool_contract_puzzle_hash: Option<Bytes32>,
    plot_index: u16,
    meta_group: u8,
) -> Bytes32 {
    let group = calculate_plot_group_id_v2(
        strength,
        plot_public_key,
        pool_public_key,
        pool_contract_puzzle_hash,
    );
    plot_id_from_group(group, plot_index, meta_group)
}

#[must_use]
pub fn plot_id_from_group(group: Bytes32, plot_index: u16, meta_group: u8) -> Bytes32 {
    let mut hasher: Sha256 = Sha256::new();
    hasher.update(group);
    hasher.update(plot_index.to_be_bytes());
    hasher.update([meta_group]);
    let mut buf = [0u8; 32];
    hasher.finalize_into((&mut buf).into());
    buf.into()
}

#[must_use]
pub fn calculate_plot_id_public_key(pool_public_key: Bytes48, plot_public_key: Bytes48) -> Bytes32 {
    let mut hasher: Sha256 = Sha256::new();
    hasher.update(pool_public_key);
    hasher.update(plot_public_key);
    let mut buf = [0u8; 32];
    hasher.finalize_into((&mut buf).into());
    buf.into()
}

#[must_use]
pub fn calculate_plot_id_puzzle_hash(
    pool_contract_puzzle_hash: Bytes32,
    plot_public_key: Bytes48,
) -> Bytes32 {
    let mut hasher: Sha256 = Sha256::new();
    hasher.update(pool_contract_puzzle_hash);
    hasher.update(plot_public_key);
    let mut buf = [0u8; 32];
    hasher.finalize_into((&mut buf).into());
    buf.into()
}

/// The length of the v1 proof retirement schedule in epochs.
#[must_use]
pub fn num_phase_out_epochs(constants: &ConsensusConstants) -> u32 {
    (1u32 << constants.plot_v1_phase_out_epoch_bits) - u32::from(!constants.uses_chia_hf2())
}

#[must_use]
pub fn is_proof_version_active(
    version: u8,
    previous_transaction_height: u32,
    constants: &ConsensusConstants,
) -> bool {
    match version {
        0 => true,
        1 => previous_transaction_height >= constants.hard_fork2_height,
        _ => false,
    }
}

/// Apply the same activation and retirement rules to blocks, farmers and pool partials.
#[must_use]
pub fn is_proof_eligible(
    proof: &ProofOfSpace,
    previous_transaction_height: u32,
    constants: &ConsensusConstants,
) -> bool {
    is_proof_version_active(proof.version, previous_transaction_height, constants)
        && (proof.version != 0
            || !is_v1_phased_out(proof.proof.as_ref(), previous_transaction_height, constants))
}

/// The height at which v1 proofs stop being valid: a block whose previous transaction block is at
/// or above this may not carry one.
#[must_use]
pub fn v1_cut_off_height(constants: &ConsensusConstants) -> u64 {
    u64::from(constants.hard_fork2_height)
        + u64::from(num_phase_out_epochs(constants)) * u64::from(constants.epoch_blocks)
}

/// Whether a v1 proof has been phased out.
///
/// Before hard fork 2 nothing is phased out. After it, each proof is retired at a randomly assigned
/// epoch: the phase-out byte of `hash(proof || tag)` is compared against a counter that ticks down
/// to the cut-off height, so the surviving fraction of v1 plots shrinks epoch by epoch until none
/// remain.
#[must_use]
pub fn is_v1_phased_out(
    proof: &[u8],
    prev_transaction_block_height: u32,
    constants: &ConsensusConstants,
) -> bool {
    let rules = constants.proof_rules_at_height(prev_transaction_block_height);
    let constants = &rules;
    if prev_transaction_block_height < constants.hard_fork2_height {
        return false;
    }
    let mask = (1u32 << constants.plot_v1_phase_out_epoch_bits) - 1;
    debug_assert!(mask < 256, "phase-out mask must fit one byte");

    let remaining =
        v1_cut_off_height(constants).saturating_sub(u64::from(prev_transaction_block_height));
    if remaining == 0 {
        return true;
    }
    let epoch = u64::from(constants.epoch_blocks);
    let epoch_counter = if constants.uses_chia_hf2() {
        remaining.div_ceil(epoch)
    } else {
        remaining / epoch
    };

    let mut hasher = Sha256::new();
    hasher.update(proof);
    hasher.update(b"chia proof-of-space v1 phase-out");
    let mut digest = [0u8; 32];
    hasher.finalize_into((&mut digest).into());
    let proof_value = u64::from(digest[0] & mask as u8);
    proof_value >= epoch_counter
}

#[must_use]
pub fn base_plot_filter_bits_v2(constants: &ConsensusConstants, pre_sp_tx_height: u32) -> u8 {
    let relative = pre_sp_tx_height.saturating_sub(constants.chia_hf2_height());
    let schedule = &constants.plot_filter_v2_relative_height;
    let reductions = schedule
        .iter()
        .position(|&offset| relative > 0 && relative >= offset)
        .map_or(0, |i| (schedule.len() - i) as u8);
    constants
        .number_zero_bits_plot_filter_v2
        .saturating_sub(reductions)
}

/// Effective filter width for an eligible public-network v2 plot at the pre-SP transaction height.
#[must_use]
pub fn plot_filter_bits_v2(
    constants: &ConsensusConstants,
    pre_sp_tx_height: u32,
    strength: u8,
) -> Option<u8> {
    let base = base_plot_filter_bits_v2(constants, pre_sp_tx_height);
    if strength > constants.max_plot_strength.checked_sub(base)? {
        return None;
    }
    let delta = strength.checked_sub(constants.min_plot_strength)?;
    Some(
        base.saturating_add(delta)
            .min(constants.max_effective_plot_filter_bits),
    )
}

#[must_use]
pub fn passes_plot_filter_v2(
    group_id: Bytes32,
    meta_group: u8,
    bits: u8,
    filter_challenge: Bytes32,
    signage_point_index: u8,
    window_size: u8,
) -> bool {
    if bits > 32 || window_size == 0 {
        return false;
    }
    let mut hasher = Sha256::new();
    hasher.update(group_id);
    hasher.update(filter_challenge);
    let digest = hasher.finalize();
    let value = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
    let mask = u32::MAX.checked_shr(32 - u32::from(bits)).unwrap_or(0);
    let target = u32::from((signage_point_index % window_size) ^ meta_group);
    (value & mask) == (target & mask)
}

/// The legacy v2 plot filter, on its own schedule: v2 plots start at five zero bits and relax by one at
/// each adjustment height, against v1's nine.
#[allow(clippy::cast_possible_wrap)]
#[must_use]
pub fn calculate_prefix_bits_v2(constants: &ConsensusConstants, height: u32) -> i8 {
    let mut prefix_bits = constants.number_zero_bits_plot_filter_v2 as i8;
    if height >= constants.plot_filter_v2_third_adjustment_height {
        prefix_bits -= 3;
    } else if height >= constants.plot_filter_v2_second_adjustment_height {
        prefix_bits -= 2;
    } else if height >= constants.plot_filter_v2_first_adjustment_height {
        prefix_bits -= 1;
    }
    max(0, prefix_bits)
}

#[allow(clippy::cast_possible_wrap)]
#[must_use]
pub fn calculate_prefix_bits(constants: &ConsensusConstants, height: u32) -> i8 {
    let mut prefix_bits = constants.number_zero_bits_plot_filter as i8;
    if height >= constants.plot_filter_32_height {
        prefix_bits -= 4;
    } else if height >= constants.plot_filter_64_height {
        prefix_bits -= 3;
    } else if height >= constants.plot_filter_128_height {
        prefix_bits -= 2;
    } else if height >= constants.hard_fork_height {
        prefix_bits -= 1;
    }
    max(0, prefix_bits)
}

#[allow(clippy::cast_sign_loss)]
#[must_use]
pub fn passes_plot_filter(
    prefix_bits: i8,
    plot_id: Bytes32,
    challenge_hash: Bytes32,
    signage_point: Bytes32,
) -> bool {
    if prefix_bits == 0 {
        true
    } else {
        passes_plot_filter_input(
            prefix_bits,
            calculate_plot_filter_input(plot_id, challenge_hash, signage_point),
        )
    }
}

#[must_use]
pub fn passes_plot_filter_input(prefix_bits: i8, input: Bytes32) -> bool {
    let prefix_bits = (prefix_bits as usize).min(256);
    let full_bytes = prefix_bits / 8;
    let remaining_bits = prefix_bits % 8;
    input[0..full_bytes].iter().all(|byte| *byte == 0)
        && (remaining_bits == 0 || input[full_bytes] >> (8 - remaining_bits) == 0)
}

#[must_use]
pub fn calculate_plot_filter_input(
    plot_id: Bytes32,
    challenge_hash: Bytes32,
    signage_point: Bytes32,
) -> Bytes32 {
    let mut hasher: Sha256 = Sha256::new();
    hasher.update(plot_id);
    hasher.update(challenge_hash);
    hasher.update(signage_point);
    let mut buf = [0u8; 32];
    hasher.finalize_into((&mut buf).into());
    buf.into()
}

#[must_use]
pub fn calculate_pos_challenge(
    plot_id: Bytes32,
    challenge_hash: Bytes32,
    signage_point: Bytes32,
) -> Bytes32 {
    let mut hasher: Sha256 = Sha256::new();
    hasher.update(calculate_plot_filter_input(
        plot_id,
        challenge_hash,
        signage_point,
    ));
    let mut buf = [0u8; 32];
    hasher.finalize_into((&mut buf).into());
    buf.into()
}

#[cfg(feature = "bls")]
pub fn generate_taproot_sk(
    local_pk: &PublicKey,
    farmer_pk: &PublicKey,
) -> Result<SecretKey, Error> {
    taproot_sk(local_pk, farmer_pk, false)
}

#[cfg(feature = "bls")]
pub fn generate_taproot_sk_v2(
    local_pk: &PublicKey,
    farmer_pk: &PublicKey,
) -> Result<SecretKey, Error> {
    taproot_sk(local_pk, farmer_pk, true)
}

#[cfg(feature = "bls")]
fn taproot_sk(local_pk: &PublicKey, farmer_pk: &PublicKey, v2: bool) -> Result<SecretKey, Error> {
    let mut taproot_message = vec![];
    let mut agg = AggregatePublicKey::from_public_key(local_pk);
    agg.add_public_key(farmer_pk, false)
        .map_err(|e| Error::new(ErrorKind::InvalidInput, format!("{e:?}")))?;
    taproot_message.extend(agg.to_public_key().to_bytes());
    if !v2 {
        taproot_message.extend(local_pk.to_bytes());
    }
    taproot_message.extend(farmer_pk.to_bytes());
    let taproot_hash = hash_256(&taproot_message);
    SecretKey::key_gen_v3(&taproot_hash, &[])
        .map_err(|e| Error::new(ErrorKind::InvalidInput, format!("{e:?}")))
}

#[cfg(feature = "bls")]
pub fn generate_plot_public_key(
    local_pk: &PublicKey,
    farmer_pk: &PublicKey,
    include_taproot: bool,
) -> Result<PublicKey, Error> {
    plot_public_key(
        local_pk,
        farmer_pk,
        include_taproot
            .then(|| generate_taproot_sk(local_pk, farmer_pk))
            .transpose()?,
    )
}

#[cfg(feature = "bls")]
pub fn generate_plot_public_key_v2(
    local_pk: &PublicKey,
    farmer_pk: &PublicKey,
) -> Result<PublicKey, Error> {
    plot_public_key(
        local_pk,
        farmer_pk,
        Some(generate_taproot_sk_v2(local_pk, farmer_pk)?),
    )
}

#[cfg(feature = "bls")]
fn plot_public_key(
    local_pk: &PublicKey,
    farmer_pk: &PublicKey,
    taproot: Option<SecretKey>,
) -> Result<PublicKey, Error> {
    let mut agg = AggregatePublicKey::from_public_key(local_pk);
    agg.add_public_key(farmer_pk, false)
        .map_err(|e| Error::new(ErrorKind::InvalidInput, format!("{e:?}")))?;
    if let Some(sk) = taproot {
        agg.add_public_key(&sk.sk_to_pk(), false)
            .map_err(|e| Error::new(ErrorKind::InvalidInput, format!("{e:?}")))?;
    }
    Ok(agg.to_public_key())
}

#[cfg(test)]
#[path = "../../tests/unit/blockchain/proof_of_space/tests.rs"]
mod tests;
