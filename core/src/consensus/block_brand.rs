//! An operator's brand on the blocks its node produces.
//!
//! `FoliageBlockData::extension_data` is 32 bytes the block producer chooses freely: consensus
//! commits to it only through the plot signature over the foliage block data, and no node reads it.
//! A brand fills it with a readable label and a marker tied to the block:
//!
//! ```text
//! bytes  0..16  the label, printable ASCII, padded on the right with spaces
//! bytes 16..32  the first 16 bytes of sha256(bytes 0..16 || unfinished_reward_block_hash)
//! ```
//!
//! Anyone can compute this for any label, so a brand says what the producer of a block chose to
//! write and nothing more. It is not proof of who farmed a block, and must not be used to confirm
//! farming or to pay for it.

use crate::blockchain::foliage_block_data::FoliageBlockData;
use crate::blockchain::sized_bytes::Bytes32;
use crate::utils::hash_256;
use std::fmt::{Display, Formatter};

/// The label a node writes when its operator has not chosen one.
pub const DEFAULT_BRAND_LABEL: &str = "Druid Garden/v1:";

/// The length of the label part of the extension data, and so the longest label.
pub const BRAND_LABEL_BYTES: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BlockBrand {
    prefix: [u8; BRAND_LABEL_BYTES],
}

impl BlockBrand {
    /// A brand from its label: 1 to 16 printable ASCII characters that neither start nor end with a
    /// space, for example `Druid Garden/v1:`.
    ///
    /// # Errors
    /// Returns what is wrong with the label.
    pub fn new(label: &str) -> Result<Self, String> {
        let bytes = label.as_bytes();
        if bytes.is_empty() || bytes.len() > BRAND_LABEL_BYTES {
            return Err(format!(
                "a block brand is 1 to {BRAND_LABEL_BYTES} characters, got {}",
                bytes.len()
            ));
        }
        if !bytes.iter().all(|byte| (0x20..=0x7E).contains(byte)) {
            return Err("a block brand is printable ASCII only".to_string());
        }
        if bytes[0] == b' ' || bytes[bytes.len() - 1] == b' ' {
            return Err("a block brand cannot start or end with a space".to_string());
        }
        let mut prefix = [b' '; BRAND_LABEL_BYTES];
        prefix[..bytes.len()].copy_from_slice(bytes);
        Ok(Self { prefix })
    }

    /// The brand a node writes when its operator has not chosen one: [`DEFAULT_BRAND_LABEL`].
    #[must_use]
    pub fn standard() -> Self {
        let mut prefix = [b' '; BRAND_LABEL_BYTES];
        prefix[..DEFAULT_BRAND_LABEL.len()].copy_from_slice(DEFAULT_BRAND_LABEL.as_bytes());
        Self { prefix }
    }

    /// The label, without its padding.
    #[must_use]
    pub fn label(&self) -> &str {
        // Only `new` builds a prefix, from printable ASCII.
        std::str::from_utf8(&self.prefix)
            .unwrap_or_default()
            .trim_end_matches(' ')
    }

    /// The extension data of this brand's block on `unfinished_reward_block_hash`.
    #[must_use]
    pub fn extension_data(&self, unfinished_reward_block_hash: Bytes32) -> Bytes32 {
        let mut input = Vec::with_capacity(BRAND_LABEL_BYTES + 32);
        input.extend_from_slice(&self.prefix);
        input.extend_from_slice(unfinished_reward_block_hash.as_ref());
        let digest = hash_256(input);
        let mut data = [0u8; 32];
        data[..BRAND_LABEL_BYTES].copy_from_slice(&self.prefix);
        data[BRAND_LABEL_BYTES..].copy_from_slice(&digest[..32 - BRAND_LABEL_BYTES]);
        Bytes32::from(data)
    }

    /// Brand a block that has not been signed yet. The farmer signs the foliage block data, so this
    /// is only for a candidate the node is assembling, never for a block it received.
    pub fn apply(&self, foliage_block_data: &mut FoliageBlockData) {
        foliage_block_data.extension_data =
            self.extension_data(foliage_block_data.unfinished_reward_block_hash);
    }

    /// Whether a block carries this brand.
    #[must_use]
    pub fn is_on(&self, foliage_block_data: &FoliageBlockData) -> bool {
        foliage_block_data.extension_data
            == self.extension_data(foliage_block_data.unfinished_reward_block_hash)
    }

    /// The brand a block carries, whoever's it is, or `None` for an unbranded block: one whose
    /// extension data does not start with a valid label or whose marker does not match the block.
    #[must_use]
    pub fn detect(foliage_block_data: &FoliageBlockData) -> Option<Self> {
        let data: &[u8] = foliage_block_data.extension_data.as_ref();
        let label = std::str::from_utf8(&data[..BRAND_LABEL_BYTES]).ok()?;
        let brand = Self::new(label.trim_end_matches(' ')).ok()?;
        brand.is_on(foliage_block_data).then_some(brand)
    }
}

impl Display for BlockBrand {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

impl std::str::FromStr for BlockBrand {
    type Err = String;
    fn from_str(label: &str) -> Result<Self, Self::Err> {
        Self::new(label)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blockchain::pool_target::PoolTarget;

    fn data(reward: u8) -> FoliageBlockData {
        FoliageBlockData {
            unfinished_reward_block_hash: Bytes32::from([reward; 32]),
            pool_target: PoolTarget {
                puzzle_hash: Bytes32::from([2; 32]),
                max_height: 0,
            },
            pool_signature: None,
            farmer_reward_puzzle_hash: Bytes32::from([3; 32]),
            extension_data: Bytes32::from(hash_256(b"")),
        }
    }

    #[test]
    fn the_extension_data_is_the_label_then_a_marker_for_the_block() {
        let brand = BlockBrand::new("Druid Garden/v1:").unwrap();
        let extension = brand.extension_data(Bytes32::from([7; 32]));
        let bytes: &[u8] = extension.as_ref();
        assert_eq!(&bytes[..16], b"Druid Garden/v1:");
        let mut input = b"Druid Garden/v1:".to_vec();
        input.extend_from_slice(&[7; 32]);
        assert_eq!(&bytes[16..], &hash_256(input)[..16]);
        // a marker belongs to one block
        assert_ne!(extension, brand.extension_data(Bytes32::from([8; 32])));
    }

    #[test]
    fn the_standard_brand_is_a_valid_label() {
        assert_eq!(
            BlockBrand::standard(),
            BlockBrand::new(DEFAULT_BRAND_LABEL).unwrap()
        );
        assert_eq!(BlockBrand::standard().label(), "Druid Garden/v1:");
    }

    #[test]
    fn a_short_label_is_padded_with_spaces_and_read_back_without_them() {
        let brand: BlockBrand = "Acme".parse().unwrap();
        let extension = brand.extension_data(Bytes32::from([7; 32]));
        let bytes: &[u8] = extension.as_ref();
        assert_eq!(&bytes[..16], b"Acme            ");
        assert_eq!(brand.label(), "Acme");
        assert_eq!(brand.to_string(), "Acme");
    }

    #[test]
    fn labels_that_cannot_be_read_back_are_refused() {
        for label in [
            "",
            "seventeen chars!!",
            " leading",
            "trailing ",
            "tab\there",
            "caf\u{e9}",
            "nul\0",
        ] {
            assert!(BlockBrand::new(label).is_err(), "{label:?}");
        }
        assert!(BlockBrand::new("a").is_ok());
        assert!(BlockBrand::new("inner space ok").is_ok());
    }

    #[test]
    fn a_branded_block_is_detected_and_an_unbranded_one_is_not() {
        let brand = BlockBrand::new("Druid Garden/v1:").unwrap();
        let other = BlockBrand::new("Acme").unwrap();
        let mut block = data(7);
        // sha256("") is what an unbranded node writes
        assert_eq!(BlockBrand::detect(&block), None);
        assert!(!brand.is_on(&block));

        brand.apply(&mut block);
        assert!(brand.is_on(&block));
        assert!(!other.is_on(&block));
        assert_eq!(BlockBrand::detect(&block), Some(brand));
        // nothing else in the block changed
        assert_eq!(
            FoliageBlockData {
                extension_data: data(7).extension_data,
                ..block
            },
            data(7)
        );

        // the marker is tied to the block: copied onto another block it is not a brand
        let mut copied = data(8);
        copied.extension_data = block.extension_data;
        assert_eq!(BlockBrand::detect(&copied), None);
        assert!(!brand.is_on(&copied));
        // and a label alone, without its marker, is not a brand either
        let mut bare = [0u8; 32];
        bare[..16].copy_from_slice(b"Druid Garden/v1:");
        block.extension_data = Bytes32::from(bare);
        assert_eq!(BlockBrand::detect(&block), None);

        let mut theirs = data(7);
        other.apply(&mut theirs);
        assert_eq!(BlockBrand::detect(&theirs), Some(other));
    }
}
