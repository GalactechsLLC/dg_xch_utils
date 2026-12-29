//! Bounded query contracts for gateways and explorers. Amount totals are decimal strings.
use crate::blockchain::{coin_record::CoinRecord, sized_bytes::Bytes32};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoinPageRequest {
    #[serde(default)]
    pub puzzle_hashes: Vec<Bytes32>,
    #[serde(default)]
    pub parent_ids: Vec<Bytes32>,
    pub peak_hash: Bytes32,
    pub offset: u32,
    pub limit: u32,
    pub spent: Option<bool>,
}
impl CoinPageRequest {
    pub fn validate(&self) -> Result<(), &'static str> {
        if (self.puzzle_hashes.is_empty() == self.parent_ids.is_empty())
            || self.puzzle_hashes.len() + self.parent_ids.len() > 8192
            || self.limit == 0
            || self.limit > 500
            || self.offset > 20_000
        {
            return Err(
                "Expected exactly one selector of 1..8192 puzzle hashes or parent ids, limit 1..500, and offset <=20000",
            );
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoinSummaryRequest {
    pub puzzle_hash: Bytes32,
    pub peak_hash: Bytes32,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CoinSummary {
    pub balance: String,
    pub received: String,
    pub spent: String,
    pub coin_count: u64,
    pub unspent_count: u64,
    pub first_seen: Option<u64>,
    pub last_received: Option<u64>,
    pub last_activity_height: Option<u32>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoinPageResponse {
    pub success: bool,
    pub peak_hash: Bytes32,
    pub height: u32,
    pub coin_records: Vec<CoinRecord>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoinSummaryResponse {
    pub success: bool,
    pub peak_hash: Bytes32,
    pub height: u32,
    pub summary: CoinSummary,
}

/// Chain-wide coin totals at a checkpoint.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoinCountsRequest {
    pub peak_hash: Bytes32,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoinCountsResponse {
    pub success: bool,
    pub peak_hash: Bytes32,
    pub height: u32,
    pub total_count: u64,
    pub spent_count: u64,
    pub unspent_count: u64,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoinListSort {
    #[default]
    ConfirmedHeight,
    Timestamp,
    SpentHeight,
    Amount,
    CoinId,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortDirection {
    Asc,
    #[default]
    Desc,
}
/// One page of every coin on the chain, optionally narrowed by spent state and by a
/// coin-id or puzzle-hash prefix.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoinListRequest {
    pub peak_hash: Bytes32,
    pub offset: u32,
    pub limit: u32,
    #[serde(default)]
    pub spent: Option<bool>,
    /// Lowercase hex without `0x`: the leading 8 to 64 digits of a coin id or puzzle hash.
    #[serde(default)]
    pub search: Option<String>,
    #[serde(default)]
    pub sort_by: CoinListSort,
    #[serde(default)]
    pub sort_dir: SortDirection,
}
impl CoinListRequest {
    pub const MAX_OFFSET: u32 = 20_000;
    pub const MAX_LIMIT: u32 = 200;
    pub const MIN_SEARCH: usize = 8;

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.limit == 0 || self.limit > Self::MAX_LIMIT || self.offset > Self::MAX_OFFSET {
            return Err("Expected limit 1..200 and offset <=20000");
        }
        if let Some(search) = &self.search
            && (search.len() < Self::MIN_SEARCH
                || search.len() > 64
                || !search
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        {
            return Err(
                "Expected search to be 8..64 lowercase hex digits without 0x: the start of a coin id or puzzle hash",
            );
        }
        Ok(())
    }

    /// The inclusive range of 32-byte values a search prefix covers.
    #[must_use]
    pub fn search_range(&self) -> Option<([u8; 32], [u8; 32])> {
        let search = self.search.as_deref()?;
        let nibble = |b: u8| {
            if b.is_ascii_digit() {
                b - b'0'
            } else {
                b - b'a' + 10
            }
        };
        let (mut low, mut high) = ([0u8; 32], [0xffu8; 32]);
        for (i, digit) in search.bytes().enumerate() {
            let (shift, mask) = if i % 2 == 0 { (4, 0x0f) } else { (0, 0xf0) };
            low[i / 2] = (low[i / 2] & mask) | (nibble(digit) << shift);
            high[i / 2] = (high[i / 2] & mask) | (nibble(digit) << shift);
        }
        Some((low, high))
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoinListResponse {
    pub success: bool,
    pub peak_hash: Bytes32,
    pub height: u32,
    pub total: u64,
    pub coin_records: Vec<CoinRecord>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(search: Option<&str>) -> CoinListRequest {
        CoinListRequest {
            peak_hash: Bytes32::default(),
            offset: 0,
            limit: 10,
            spent: None,
            search: search.map(str::to_owned),
            sort_by: CoinListSort::default(),
            sort_dir: SortDirection::default(),
        }
    }

    #[test]
    fn coin_list_bounds_and_search_shape_are_enforced() {
        assert!(request(None).validate().is_ok());
        assert!(request(Some("0123abcd")).validate().is_ok());
        for bad in ["0123abc", "0123ABCD", "0x0123abcd", "0123abcg"] {
            assert!(request(Some(bad)).validate().is_err(), "{bad}");
        }
        assert!(request(Some(&"a".repeat(65))).validate().is_err());
        let mut page = request(None);
        page.limit = 201;
        assert!(page.validate().is_err());
        page.limit = 200;
        page.offset = 20_001;
        assert!(page.validate().is_err());
    }

    #[test]
    fn a_search_prefix_covers_whole_and_half_bytes() {
        let (low, high) = request(Some("0123abcd")).search_range().unwrap();
        assert_eq!(&low[..5], &[0x01, 0x23, 0xab, 0xcd, 0x00]);
        assert_eq!(&high[..5], &[0x01, 0x23, 0xab, 0xcd, 0xff]);
        let (low, high) = request(Some("0123abcde")).search_range().unwrap();
        assert_eq!(&low[..6], &[0x01, 0x23, 0xab, 0xcd, 0xe0, 0x00]);
        assert_eq!(&high[..6], &[0x01, 0x23, 0xab, 0xcd, 0xef, 0xff]);
        assert!(request(None).search_range().is_none());
    }
}
