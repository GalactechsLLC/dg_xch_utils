use crate::blockchain::foliage::Foliage;
use crate::blockchain::foliage_transaction_block::FoliageTransactionBlock;
use crate::blockchain::reward_chain_block_unfinished::RewardChainBlockUnfinished;
use crate::blockchain::sized_bytes::Bytes32;
use crate::blockchain::subslot_bundle::SubSlotBundle;
use crate::blockchain::transactions_info::TransactionsInfo;
use crate::blockchain::vdf_proof::VdfProof;
use crate::clvm::program::SerializedProgram;
use crate::utils::hash_256;
use dg_xch_macros::ChiaSerial;
use dg_xch_serialize::{ChiaProtocolVersion, ChiaSerialize};
use serde::{Deserialize, Serialize};
use std::io::Error;

#[derive(ChiaSerial, Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct UnfinishedBlock {
    pub finished_sub_slots: Vec<SubSlotBundle>,
    pub reward_chain_block: RewardChainBlockUnfinished,
    pub challenge_chain_sp_proof: Option<VdfProof>,
    pub reward_chain_sp_proof: Option<VdfProof>,
    pub foliage: Foliage,
    pub foliage_transaction_block: Option<FoliageTransactionBlock>,
    pub transactions_info: Option<TransactionsInfo>,
    #[chia_generator_fields]
    pub transactions_generator: Option<SerializedProgram>,
    pub transactions_generator_ref_list: Vec<u32>,
    #[serde(default)]
    #[chia_skip_sexp]
    pub transactions_generator_buffer: Option<SerializedProgram>,
    #[serde(default)]
    #[chia_skip_sexp]
    pub version: u8,
    #[serde(
        default,
        skip_serializing_if = "crate::signatures::extension::AuthorizationExtension::is_none"
    )]
    #[chia_skip_sexp]
    pub authorization: crate::signatures::extension::AuthorizationExtension,
}

impl UnfinishedBlock {
    #[must_use]
    pub fn generator_program(&self) -> Option<&SerializedProgram> {
        if self.version == 1 {
            self.transactions_generator_buffer.as_ref()
        } else {
            self.transactions_generator.as_ref()
        }
    }
    #[must_use]
    pub fn has_valid_generator_fields(&self) -> bool {
        match self.version {
            0 => self.transactions_generator_buffer.is_none(),
            1 => {
                self.transactions_generator.is_none()
                    && self.transactions_generator_ref_list.is_empty()
            }
            _ => false,
        }
    }

    pub fn hash_for_constants(
        &self,
        constants: &crate::consensus::constants::ConsensusConstants,
    ) -> Result<Bytes32, Error> {
        if !constants.uses_chia_hf2()
            || (constants.chia_hf2_activation_height.is_some() && self.version == 0)
        {
            return self.hash();
        }
        let mut bytes = Vec::new();
        let mut projection = self.clone();
        projection.authorization = Default::default();
        projection.append_digest_bytes(&mut bytes, ChiaProtocolVersion::default())?;
        Ok(hash_256(bytes).into())
    }

    pub fn hash(&self) -> Result<Bytes32, Error> {
        let mut projection = self.clone();
        projection.authorization = Default::default();
        Ok(Bytes32::from(hash_256(
            projection.to_bytes(ChiaProtocolVersion::default())?,
        )))
    }
}
