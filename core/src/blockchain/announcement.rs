use crate::blockchain::condition_with_args::Message;
use crate::blockchain::sized_bytes::Bytes32;
use crate::blockchain::unsized_bytes::UnsizedBytes;
use dg_xch_macros::ChiaSerial;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(ChiaSerial, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct Announcement {
    pub origin_info: Bytes32,
    pub message: Message,
    pub morph_bytes: Option<UnsizedBytes>,
}
impl Announcement {
    #[must_use]
    pub fn name(&self) -> Bytes32 {
        let mut hasher = Sha256::new();
        hasher.update(self.origin_info);
        match &self.morph_bytes {
            Some(m) => {
                let mut morph_hasher = Sha256::new();
                morph_hasher.update(&m.bytes);
                morph_hasher.update(self.message.data());
                hasher.update(morph_hasher.finalize());
            }
            None => hasher.update(self.message.data()),
        };
        let hash: [u8; 32] = hasher.finalize().into();
        hash.into()
    }
}
