use crate::blockchain::coin_spend::CoinSpend;
use crate::blockchain::sized_bytes::{Bytes32, Bytes48};
use crate::clvm::program::Program;
use crate::constants::{DELAY_PUZZLEHASH_IDENTIFIER, DELAY_TIME_IDENTIFIER, POOL_STATE_IDENTIFIER};
use crate::errors::ClvmError;
use crate::traits::SizedBytes;
use dg_xch_macros::ChiaSerial;
use dg_xch_serialize::{ChiaProtocolVersion, ChiaSerialize};
use num_traits::ToPrimitive;
use serde::{Deserialize, Serialize};
use std::io::Cursor;
use std::string::String;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PoolVersion {
    #[default]
    V1,
    V2,
    Falcon,
}

impl PoolVersion {
    pub const fn protocol_number(self) -> u8 {
        match self {
            Self::V1 => 1,
            Self::V2 => 2,
            Self::Falcon => 3,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Farmer {
    pub launcher_id: Bytes32,
    pub p2_singleton_puzzle_hash: Bytes32,
    pub delay_time: u64,
    pub delay_puzzle_hash: Bytes32,
    pub authentication_public_key: Bytes48,
    pub singleton_tip: CoinSpend,
    pub singleton_tip_state: PoolState,
    pub balance: u64,
    pub points: u64,
    pub difficulty: u64,
    pub payout_instructions: String,
    pub is_pool_member: bool,
    pub joined: u64,
    pub modified: u64,
}

#[derive(ChiaSerial, Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct PoolState {
    pub version: u8,
    pub state: u8,
    pub target_puzzle_hash: Bytes32,
    pub owner_pubkey: Bytes48,
    pub pool_url: Option<String>,
    pub relative_lock_height: u32,
}

impl PoolState {
    pub fn from_extra_data_program(program: &Program) -> Result<Self, ClvmError> {
        let extra_data_cons_boxes: Vec<Program> = program
            .as_list()
            .into_iter()
            .filter(|p| {
                if let Ok(f) = p.first()
                    && let Ok(ai) = f.as_int()
                    && let Some(au) = ai.to_u8()
                {
                    return char::from(au) == POOL_STATE_IDENTIFIER;
                }
                false
            })
            .collect();
        if extra_data_cons_boxes.is_empty() || extra_data_cons_boxes.len() > 1 {
            return Err(ClvmError::InvalidSyntax("Invalid PlotNFT".to_string()));
        }
        let data = extra_data_cons_boxes[0]
            .rest()?
            .as_vec()
            .unwrap_or_default();
        let mut cursor = Cursor::new(data.as_slice());
        Self::from_bytes(&mut cursor, ChiaProtocolVersion::default()).map_err(ClvmError::IoError)
    }
}

pub struct PlotNftExtraData {
    pub pool_state: PoolState,
    pub delay_time: i32,
    pub delay_puzzle_hash: Bytes32,
}
impl PlotNftExtraData {
    pub fn from_program(program: &Program) -> Result<Self, ClvmError> {
        let pool_state = PoolState::from_extra_data_program(program)?;
        let extra_data_program_list = program.as_list();
        let delay_time_programs: Vec<&Program> = extra_data_program_list
            .iter()
            .filter(|p| {
                if let Ok(f) = p.first()
                    && let Ok(ai) = f.as_int()
                    && let Some(au) = ai.to_u8()
                {
                    return char::from(au) == DELAY_TIME_IDENTIFIER;
                }
                false
            })
            .collect();
        if delay_time_programs.is_empty() || delay_time_programs.len() > 1 {
            return Err(ClvmError::InvalidInput("Invalid PlotNFT".to_string()));
        }
        let delay_time = delay_time_programs[0].rest()?.as_int()?;
        let extra_data_programs: Vec<&Program> = extra_data_program_list
            .iter()
            .filter(|p| {
                if let Ok(f) = p.first()
                    && let Ok(ai) = f.as_int()
                    && let Some(au) = ai.to_u8()
                {
                    return char::from(au) == DELAY_PUZZLEHASH_IDENTIFIER;
                }
                false
            })
            .collect();
        if extra_data_programs.is_empty() || extra_data_programs.len() > 1 {
            return Err(ClvmError::InvalidInput("Invalid PlotNFT".to_string()));
        }
        Ok(PlotNftExtraData {
            pool_state,
            delay_time: delay_time.to_i32().unwrap_or_default(),
            delay_puzzle_hash: Bytes32::parse(
                &extra_data_programs[0].rest()?.as_vec().unwrap_or_default(),
            )?,
        })
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct SingletonState {
    pub saved_solution: CoinSpend,
    pub saved_state: PoolState,
    pub last_not_none_state: PoolState,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct ValidatedSingletonState {
    pub saved_solution: CoinSpend,
    pub saved_state: PoolState,
    pub is_pool_member: bool,
}
