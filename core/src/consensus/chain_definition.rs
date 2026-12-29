use crate::blockchain::sized_bytes::Bytes32;
use crate::consensus::block_rewards::RewardSchedule;
use crate::consensus::chain_baseline::DGX_V1_BASELINE;
use crate::consensus::constants::{ChiaNetwork, ConsensusConstants};
use crate::utils::hash_256;
use std::str::FromStr;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChainDefinition {
    #[serde(
        default,
        skip_serializing_if = "crate::signatures::SignatureProfile::is_bls"
    )]
    pub signature_profile: crate::signatures::SignatureProfile,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub falcon_aggregation: Option<crate::signatures::labrador::LabradorProfile>,
    pub network_id: String,
    pub genesis_seed: String,
    /// A coordinated consensus upgrade on an existing DGX network, independent of its genesis identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chia_hf2_activation_height: Option<u32>,
    pub rewards: RewardSchedule,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_network: Option<ChiaNetwork>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pos2_activation_height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consensus: Option<LaunchConsensus>,
}

impl Default for ChainDefinition {
    fn default() -> Self {
        Self {
            chia_hf2_activation_height: None,
            signature_profile: crate::signatures::SignatureProfile::Bls12381Aug,
            falcon_aggregation: None,
            network_id: "dgx".into(),
            genesis_seed: "dg_xch/dgx/no-prefarm/v1".into(),
            rewards: RewardSchedule::NO_PREFARM,
            consensus: None,
            base_network: None,
            pos2_activation_height: None,
        }
    }
}

impl ChainDefinition {
    /// Legacy testnet11 rules on an independent chain, with PoS2 enabled at genesis.
    #[must_use]
    pub fn dg_pos2_test() -> Self {
        Self {
            chia_hf2_activation_height: None,
            signature_profile: crate::signatures::SignatureProfile::Bls12381Aug,
            falcon_aggregation: None,
            network_id: "dg_pos2_test".into(),
            genesis_seed: "dg_xch/dg_pos2_test/testnet11/pos2/v1".into(),
            rewards: RewardSchedule::CHIA,
            base_network: Some(ChiaNetwork::Testnet11),
            pos2_activation_height: Some(0),
            consensus: None,
        }
    }

    #[must_use]
    pub fn dgx() -> Self {
        Self {
            genesis_seed: "dg_xch/dgx/no-prefarm/pos2/v2".into(),
            consensus: Some(LaunchConsensus::default()),
            ..Self::default()
        }
    }

    #[must_use]
    pub fn development(genesis_seed: String) -> Self {
        Self {
            network_id: "dgx-dev".into(),
            genesis_seed,
            consensus: Some(LaunchConsensus {
                development: true,
                difficulty_starting: 1,
                difficulty_constant_factor_bits: 38,
                sub_slot_iters_starting: 16_384,
                plot_filter_bits: 0,
                plot_filter_v2_bits: 0,
                ..LaunchConsensus::default()
            }),
            ..Self::default()
        }
    }

    /// Small native plots and VDFs for isolated integration testing only.
    #[must_use]
    pub fn falcon_development(genesis_seed: String) -> Self {
        let mut definition = Self::development(genesis_seed);
        definition.network_id = "dgx-falcon-dev-v2".into();
        definition.signature_profile = crate::signatures::SignatureProfile::FnDsa512V2;
        let parameters = definition
            .consensus
            .as_mut()
            .expect("development parameters");
        parameters.plot_size_v2 = 18;
        parameters.difficulty_constant_factor_bits = 1;
        parameters.sub_slot_iters_starting = 1024;
        parameters.development_discriminant_bits = Some(512);
        definition
    }

    pub fn constants(&self) -> Result<ConsensusConstants, String> {
        if self.falcon_aggregation.is_some() && self.signature_profile.is_bls() {
            return Err("LaBRADOR requires a Falcon development chain".into());
        }
        if !self.signature_profile.is_bls()
            && (self.base_network.is_some()
                || !self.consensus.as_ref().is_some_and(|c| c.development))
        {
            return Err("Falcon is currently available only on explicit development chains".into());
        }
        if self.network_id.is_empty()
            || self.network_id.len() > 64
            || !self.network_id.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
            })
            || ChiaNetwork::from_str(&self.network_id).is_ok()
        {
            return Err("custom network id must be 1..64 lowercase letters, digits, hyphens or underscores and cannot name a Chia network".into());
        }
        if self.genesis_seed.is_empty() || self.genesis_seed.len() > 1024 {
            return Err("genesis_seed must contain 1..1024 bytes".into());
        }
        self.rewards.validate(DGX_V1_BASELINE.max_coin_amount)?;
        if self.base_network.is_none()
            && (self.rewards.genesis_pool != 0 || self.rewards.genesis_farmer != 0)
        {
            return Err("this fork definition requires zero genesis rewards".into());
        }
        if self.base_network.is_some() && self.consensus.is_some() {
            return Err(
                "base_network and launch consensus parameters are mutually exclusive".into(),
            );
        }
        if self.base_network.is_none() && self.pos2_activation_height.is_some() {
            return Err("pos2_activation_height requires base_network".into());
        }
        let mut constants = if let Some(network) = self.base_network {
            ConsensusConstants {
                rewards: self.rewards,
                ..match network {
                    // These constants are part of the persisted v3 chain identity.
                    ChiaNetwork::Mainnet => super::constants::LEGACY_MAINNET,
                    ChiaNetwork::Testnet0 => super::constants::LEGACY_TESTNET_0,
                    ChiaNetwork::Testnet7 => super::constants::LEGACY_TESTNET_7,
                    ChiaNetwork::Testnet11 => super::constants::LEGACY_TESTNET_11,
                    _ => ConsensusConstants::from(network),
                }
            }
        } else {
            ConsensusConstants {
                rewards: self.rewards,
                genesis_challenge: Bytes32::default(),
                agg_sig_me_additional_data: Bytes32::default(),
                genesis_pre_farm_pool_puzzle_hash: Bytes32::default(),
                genesis_pre_farm_farmer_puzzle_hash: Bytes32::default(),
                bech32_prefix: "dgx",
                ..DGX_V1_BASELINE
            }
        };
        if let Some(height) = self.pos2_activation_height {
            constants.hard_fork2_height = height;
        }
        constants.signature_profile = self.signature_profile;
        constants.falcon_aggregation = self.falcon_aggregation;
        let mut genesis_definition = self.clone();
        genesis_definition.chia_hf2_activation_height = None;
        let identity = if self.base_network.is_some() {
            let mut identity = b"dg_xch/chain-definition/v3\0".to_vec();
            identity.extend(
                serde_json::to_vec(&(&genesis_definition, constants))
                    .map_err(|error| error.to_string())?,
            );
            identity
        } else if let Some(parameters) = &self.consensus {
            parameters.apply(&mut constants)?;
            let mut identity = b"dg_xch/chain-definition/v2\0".to_vec();
            identity.extend(
                serde_json::to_vec(&genesis_definition).map_err(|error| error.to_string())?,
            );
            identity
        } else {
            let mut identity = b"dg_xch/chain-definition/v1\0".to_vec();
            identity.extend(
                serde_json::to_vec(&(&genesis_definition, constants))
                    .map_err(|error| error.to_string())?,
            );
            identity
        };
        constants.genesis_challenge = Bytes32::const_new(hash_256(identity));
        let mut signature_domain = b"dg_xch/agg-sig/v1\0".to_vec();
        signature_domain.extend_from_slice(constants.genesis_challenge.as_ref());
        constants.agg_sig_me_additional_data = Bytes32::const_new(hash_256(signature_domain));
        if let Some(height) = self.chia_hf2_activation_height {
            constants.chia_hf2_activation_height = Some(height);
            constants.filter_window_size = super::constants::TESTNET_11.filter_window_size;
            constants.max_effective_plot_filter_bits =
                super::constants::TESTNET_11.max_effective_plot_filter_bits;
            constants.plot_filter_v2_relative_height =
                super::constants::TESTNET_11.plot_filter_v2_relative_height;
            // The initial base filter reduces the maximum eligible strength.
            // At least one grouped strength must be usable at activation.
            let rules = constants.proof_rules_at_height(height);
            if constants.simulated
                || height < constants.hard_fork2_height
                || !matches!(constants.plot_size_v2, 18 | 20 | 22 | 24 | 26 | 28)
                || rules.number_zero_bits_plot_filter_v2 > rules.max_effective_plot_filter_bits
                || crate::blockchain::proof_of_space::plot_filter_bits_v2(
                    &rules,
                    height,
                    rules.min_plot_strength,
                )
                .is_none()
            {
                return Err(
                    "Chia HF2 requires an eligible PoS2 activation, plot size, strength and filter width"
                        .into(),
                );
            }
        }
        Ok(constants)
    }

    pub fn handshake_network_id(&self) -> Result<String, String> {
        Ok(format!(
            "{}-{}",
            self.network_id,
            hex::encode(self.constants()?.genesis_challenge)
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LaunchConsensus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub development_discriminant_bits: Option<u16>,
    pub version: u16,
    pub development: bool,
    pub pos2_activation_height: u32,
    pub difficulty_starting: u64,
    pub difficulty_constant_factor_bits: u8,
    pub sub_slot_iters_starting: u64,
    pub sub_slot_time_target: u64,
    pub plot_filter_bits: u8,
    pub plot_filter_v2_bits: u8,
    pub plot_size_v2: u8,
    pub min_plot_strength: u8,
    pub max_plot_strength: u8,
}

impl Default for LaunchConsensus {
    fn default() -> Self {
        Self {
            development_discriminant_bits: None,
            version: 2,
            development: false,
            pos2_activation_height: 0,
            difficulty_starting: 7,
            difficulty_constant_factor_bits: 67,
            sub_slot_iters_starting: 1 << 27,
            sub_slot_time_target: 600,
            plot_filter_bits: 9,
            plot_filter_v2_bits: 5,
            plot_size_v2: 28,
            min_plot_strength: 2,
            max_plot_strength: 32,
        }
    }
}

impl LaunchConsensus {
    fn apply(&self, constants: &mut ConsensusConstants) -> Result<(), String> {
        if let Some(bits) = self.development_discriminant_bits {
            if !self.development || !(128..=1024).contains(&bits) || !bits.is_multiple_of(8) {
                return Err(
                    "custom VDF discriminants require development mode and 128..1024 bits".into(),
                );
            }
            constants.discriminant_size_bits = u64::from(bits);
        }
        if self.version != 2
            || self.difficulty_starting == 0
            || !(1..=96).contains(&self.difficulty_constant_factor_bits)
            || !(128..=1 << 48).contains(&self.sub_slot_iters_starting)
            || !self
                .sub_slot_iters_starting
                .is_multiple_of(u64::from(constants.num_sps_sub_slot))
            || !(30..=86_400).contains(&self.sub_slot_time_target)
            || self.plot_filter_bits > 32
            || self.plot_filter_v2_bits > 32
            || !(18..=32).contains(&self.plot_size_v2)
            || !self.plot_size_v2.is_multiple_of(2)
            || self.min_plot_strength < 2
            || self.max_plot_strength > 32
            || self.min_plot_strength > self.max_plot_strength
            || self.min_plot_strength > self.plot_size_v2.min(28).saturating_sub(3)
        {
            return Err("invalid versioned chain consensus parameters".into());
        }
        if !self.development && self.plot_size_v2 < 28 {
            return Err("production chains require PoS2 k28 or larger".into());
        }
        constants.difficulty_starting = self.difficulty_starting;
        constants.difficulty_constant_factor = 1u128 << self.difficulty_constant_factor_bits;
        constants.sub_slot_iters_starting = self.sub_slot_iters_starting;
        constants.sub_slot_time_target = self.sub_slot_time_target;
        constants.number_zero_bits_plot_filter = self.plot_filter_bits;
        constants.number_zero_bits_plot_filter_v2 = self.plot_filter_v2_bits;
        constants.plot_size_v2 = self.plot_size_v2;
        constants.min_plot_strength = self.min_plot_strength;
        constants.max_plot_strength = self.max_plot_strength;
        constants.soft_fork2_height = 0;
        constants.soft_fork3_height = 0;
        constants.soft_fork8_height = 0;
        constants.soft_fork9_height = 0;
        constants.hard_fork_height = 0;
        constants.hard_fork_fix_height = 0;
        constants.hard_fork2_height = self.pos2_activation_height;
        constants.plot_filter_128_height = u32::MAX;
        constants.plot_filter_64_height = u32::MAX;
        constants.plot_filter_32_height = u32::MAX;
        constants.plot_filter_v2_first_adjustment_height = u32::MAX;
        constants.plot_filter_v2_second_adjustment_height = u32::MAX;
        constants.plot_filter_v2_third_adjustment_height = u32::MAX;
        constants.is_testnet = self.development;
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChainSelection {
    Chia(ChiaNetwork),
    Dgx,
    Custom(ChainDefinition),
}

impl Default for ChainSelection {
    fn default() -> Self {
        Self::Chia(ChiaNetwork::Mainnet)
    }
}

impl serde::Serialize for ChainSelection {
    fn serialize<Serializer>(
        &self,
        serializer: Serializer,
    ) -> Result<Serializer::Ok, Serializer::Error>
    where
        Serializer: serde::Serializer,
    {
        match self {
            Self::Chia(network) => serde::Serialize::serialize(network, serializer),
            Self::Dgx => serializer.serialize_str("dgx"),
            Self::Custom(definition) => serde::Serialize::serialize(definition, serializer),
        }
    }
}

impl<'de> serde::Deserialize<'de> for ChainSelection {
    fn deserialize<Deserializer>(deserializer: Deserializer) -> Result<Self, Deserializer::Error>
    where
        Deserializer: serde::Deserializer<'de>,
    {
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Selection {
            Network(String),
            Custom(ChainDefinition),
        }
        match Selection::deserialize(deserializer)? {
            Selection::Network(network) => {
                Self::from_config(&network, None).map_err(serde::de::Error::custom)
            }
            Selection::Custom(definition) => {
                definition.constants().map_err(serde::de::Error::custom)?;
                Ok(Self::Custom(definition))
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedChain {
    pub constants: ConsensusConstants,
    pub network_id: String,
    pub handshake_network_id: String,
    pub allows_bootstrap: bool,
}

impl ChainSelection {
    pub fn from_config(
        network: &str,
        definition: Option<&ChainDefinition>,
    ) -> Result<Self, String> {
        if let Some(definition) = definition {
            if network != definition.network_id {
                return Err("network id does not match chain definition".into());
            }
            definition.constants()?;
            Ok(Self::Custom(definition.clone()))
        } else if network == "dg_pos2_test" {
            Ok(Self::Custom(ChainDefinition::dg_pos2_test()))
        } else if network == "dgx" {
            Ok(Self::Dgx)
        } else {
            ChiaNetwork::from_str(network).map(Self::Chia)
        }
    }

    pub fn resolve(&self) -> Result<ResolvedChain, String> {
        match self {
            Self::Chia(network) => {
                let value = serde_json::to_value(network).map_err(|error| error.to_string())?;
                let network_id = value
                    .as_str()
                    .ok_or("invalid Chia network name")?
                    .to_owned();
                Ok(ResolvedChain {
                    constants: ConsensusConstants::from(*network),
                    handshake_network_id: network_id.clone(),
                    network_id,
                    allows_bootstrap: false,
                })
            }
            Self::Dgx => Self::Custom(ChainDefinition::dgx()).resolve(),
            Self::Custom(definition) => {
                let constants = definition.constants()?;
                Ok(ResolvedChain {
                    handshake_network_id: format!(
                        "{}-{}",
                        definition.network_id,
                        hex::encode(constants.genesis_challenge)
                    ),
                    network_id: definition.network_id.clone(),
                    constants,
                    allows_bootstrap: true,
                })
            }
        }
    }

    pub fn constants(&self) -> Result<ConsensusConstants, String> {
        self.resolve().map(|chain| chain.constants)
    }

    pub fn handshake_network_id(&self) -> Result<String, String> {
        self.resolve().map(|chain| chain.handshake_network_id)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/consensus/chain_definition.rs"]
mod tests;
