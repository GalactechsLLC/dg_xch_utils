use crate::blockchain::end_of_subslot_bundle::EndOfSubSlotBundle;
use crate::blockchain::foliage::Foliage;
use crate::blockchain::reward_chain_block::RewardChainBlock;
use crate::blockchain::reward_chain_block_unfinished::RewardChainBlockUnfinished;
use crate::blockchain::sized_bytes::Bytes32;
use crate::blockchain::sub_epoch_summary::SubEpochSummary;
use crate::blockchain::vdf_info::VdfInfo;
use crate::blockchain::vdf_proof::VdfProof;
use dg_xch_macros::ChiaSerial;
use serde::{Deserialize, Serialize};

pub type PreviousRewardChallenge = (Bytes32, u128);

pub type PreviousRewardChallenges = Vec<(Bytes32, u128)>;

#[derive(ChiaSerial, Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct NewGenesisTimelord {
    pub genesis_challenge: Bytes32,
    pub difficulty: u64,
    pub sub_slot_iters: u64,
    pub discriminant_size_bits: u64,
}

#[derive(ChiaSerial, Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct NewPeakTimelord {
    pub reward_chain_block: RewardChainBlock, //Min Version 0.0.34
    pub difficulty: u64,                      //Min Version 0.0.34
    pub deficit: u8,                          //Min Version 0.0.34
    pub sub_slot_iters: u64,                  //Min Version 0.0.34
    pub sub_epoch_summary: Option<SubEpochSummary>, //Min Version 0.0.34
    pub previous_reward_challenges: PreviousRewardChallenges, //Min Version 0.0.34
    pub last_challenge_sb_or_eos_total_iters: u128, //Min Version 0.0.34
    pub passes_ses_height_but_not_yet_included: bool, //Min Version 0.0.34
}

/// Chia 3 includes an option tag even when no pre-signage-point header exists.
/// Earlier DGX protocols omit the field entirely, before any Falcon authorization.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize, Debug)]
#[serde(untagged)]
pub enum TimelordMmrRoot {
    Chia(Option<Bytes32>),
    #[default]
    Legacy,
}

impl TimelordMmrRoot {
    fn is_legacy(&self) -> bool {
        matches!(self, Self::Legacy)
    }
}

impl dg_xch_serialize::ChiaSerialize for TimelordMmrRoot {
    fn to_bytes(&self, version: dg_xch_serialize::ChiaProtocolVersion) -> std::io::Result<Vec<u8>> {
        match self {
            Self::Legacy => Ok(Vec::new()),
            Self::Chia(root) => root.to_bytes(version),
        }
    }
    fn from_bytes(
        bytes: &mut std::io::Cursor<&[u8]>,
        version: dg_xch_serialize::ChiaProtocolVersion,
    ) -> std::io::Result<Self> {
        match bytes.get_ref().get(bytes.position() as usize) {
            None | Some(b'D') => Ok(Self::Legacy),
            _ => Option::from_bytes(bytes, version).map(Self::Chia),
        }
    }
}

#[derive(ChiaSerial, Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct NewUnfinishedBlockTimelord {
    pub reward_chain_block: RewardChainBlockUnfinished, //Min Version 0.0.34
    pub difficulty: u64,                                //Min Version 0.0.34
    pub sub_slot_iters: u64,                            //Min Version 0.0.34
    pub foliage: Foliage,                               //Min Version 0.0.34
    pub sub_epoch_summary: Option<SubEpochSummary>,     //Min Version 0.0.34
    pub rc_prev: Bytes32,                               //Min Version 0.0.34
    #[serde(default, skip_serializing_if = "TimelordMmrRoot::is_legacy")]
    #[chia_skip_sexp]
    pub header_mmr_root: TimelordMmrRoot,
    #[serde(
        default,
        skip_serializing_if = "crate::signatures::extension::AuthorizationExtension::is_none"
    )]
    #[chia_skip_sexp]
    pub authorization: crate::signatures::extension::AuthorizationExtension,
}

#[derive(ChiaSerial, Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct NewInfusionPointVDF {
    pub unfinished_reward_hash: Bytes32,    //Min Version 0.0.34
    pub challenge_chain_ip_vdf: VdfInfo,    //Min Version 0.0.34
    pub challenge_chain_ip_proof: VdfProof, //Min Version 0.0.34
    pub reward_chain_ip_vdf: VdfInfo,       //Min Version 0.0.34
    pub reward_chain_ip_proof: VdfProof,    //Min Version 0.0.34
    pub infused_challenge_chain_ip_vdf: Option<VdfInfo>, //Min Version 0.0.34
    pub infused_challenge_chain_ip_proof: Option<VdfProof>, //Min Version 0.0.34
}

#[derive(ChiaSerial, Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct NewSignagePointVDF {
    pub index_from_challenge: u8,           //Min Version 0.0.34
    pub challenge_chain_sp_vdf: VdfInfo,    //Min Version 0.0.34
    pub challenge_chain_sp_proof: VdfProof, //Min Version 0.0.34
    pub reward_chain_sp_vdf: VdfInfo,       //Min Version 0.0.34
    pub reward_chain_sp_proof: VdfProof,    //Min Version 0.0.34
}

#[derive(ChiaSerial, Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct NewEndOfSubSlotVDF {
    pub end_of_sub_slot_bundle: EndOfSubSlotBundle, //Min Version 0.0.34
}

#[derive(ChiaSerial, Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct RequestCompactProofOfTime {
    pub new_proof_of_time: VdfInfo, //Min Version 0.0.34
    pub header_hash: Bytes32,       //Min Version 0.0.34
    pub height: u32,                //Min Version 0.0.34
    pub field_vdf: u8,              //Min Version 0.0.34
}

#[derive(ChiaSerial, Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct RespondCompactProofOfTime {
    pub vdf_info: VdfInfo,    //Min Version 0.0.34
    pub vdf_proof: VdfProof,  //Min Version 0.0.34
    pub header_hash: Bytes32, //Min Version 0.0.34
    pub height: u32,          //Min Version 0.0.34
    pub field_vdf: u8,        //Min Version 0.0.34
}
