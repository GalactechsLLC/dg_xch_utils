use crate::blockchain::signage_point::SignagePoint;
use crate::blockchain::subslot_bundle::SubSlotBundle;
use dg_xch_macros::ChiaSerial;
use serde::{Deserialize, Serialize};

#[derive(ChiaSerial, Clone, PartialEq, Serialize, Deserialize, Debug)]
pub struct SignagePointOrEOS {
    pub signage_point: Option<SignagePoint>,
    pub eos: Option<SubSlotBundle>,
    pub time_received: f64,
    #[serde(default)]
    pub signage_point_index: Option<u8>,
    #[serde(default)]
    pub filter_challenge: Option<crate::blockchain::sized_bytes::Bytes32>,
    pub reverted: bool,
}
