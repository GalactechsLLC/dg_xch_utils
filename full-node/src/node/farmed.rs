//! The unfinished blocks this node's farmers signed, followed until they confirm.
//!
//! A farmed block cannot be recognised by its header hash: infusion rewrites the foliage
//! (`reward_block_hash`, `prev_block_hash`, and the transaction fields of a non-transaction block),
//! so the hash of the foliage the farmer signed is never the hash of the finished block. What does
//! survive infusion unchanged is the foliage block data the farmer signed, which names the
//! unfinished reward block. Those two values identify a candidate here.

use dg_xch_core::blockchain::sized_bytes::Bytes32;
use std::collections::VecDeque;

// How many signed candidates to remember. A candidate that never confirms ages out.
const CAPACITY: usize = 256;

/// One signed candidate: the unfinished reward block it was built on and the digest of the foliage
/// block data the farmer signed. Candidates that differ only in their transaction foliage share
/// both, and are one candidate.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FarmedKey {
    pub unfinished_reward_hash: Bytes32,
    pub foliage_block_data_hash: Bytes32,
}

/// A confirmation that a reorg took back.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Orphaned {
    pub key: FarmedKey,
    pub header_hash: Bytes32,
    pub height: u32,
}

struct Entry {
    key: FarmedKey,
    // The finished block that confirmed this candidate, while it is on the main chain.
    confirmed: Option<(Bytes32, u32)>,
}

#[derive(Default)]
pub struct FarmedBlocks {
    entries: VecDeque<Entry>,
}

impl FarmedBlocks {
    /// Remember a candidate a farmer just signed. Returns false if it was already known.
    pub fn signed(&mut self, key: FarmedKey) -> bool {
        if self.contains(&key) {
            return false;
        }
        self.entries.push_back(Entry {
            key,
            confirmed: None,
        });
        while self.entries.len() > CAPACITY {
            self.entries.pop_front();
        }
        true
    }

    #[must_use]
    pub fn contains(&self, key: &FarmedKey) -> bool {
        self.entries.iter().any(|entry| entry.key == *key)
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// A block joined the main chain. Returns true when it is one of ours and has not been counted:
    /// a block confirmed again, by the same header or by another variant of the same candidate, is
    /// not counted twice.
    pub fn confirmed(&mut self, key: &FarmedKey, header_hash: Bytes32, height: u32) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|entry| entry.key == *key) else {
            return false;
        };
        let first = entry.confirmed.is_none();
        entry.confirmed = Some((header_hash, height));
        first
    }

    /// The main chain was rolled back to `fork_height`. Every confirmation above it is taken back,
    /// and the candidate can be counted again if the winning branch carries it.
    pub fn rolled_back(&mut self, fork_height: u32) -> Vec<Orphaned> {
        let mut orphaned = Vec::new();
        for entry in &mut self.entries {
            if let Some((header_hash, height)) = entry.confirmed
                && height > fork_height
            {
                entry.confirmed = None;
                orphaned.push(Orphaned {
                    key: entry.key,
                    header_hash,
                    height,
                });
            }
        }
        orphaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(reward: u8, data: u8) -> FarmedKey {
        FarmedKey {
            unfinished_reward_hash: Bytes32::from([reward; 32]),
            foliage_block_data_hash: Bytes32::from([data; 32]),
        }
    }

    fn header(byte: u8) -> Bytes32 {
        Bytes32::from([byte; 32])
    }

    #[test]
    fn a_signed_candidate_is_counted_once_however_often_it_confirms() {
        let mut farmed = FarmedBlocks::default();
        assert!(farmed.signed(key(1, 1)));
        // a second variant of the same candidate is the same candidate
        assert!(!farmed.signed(key(1, 1)));
        assert!(farmed.confirmed(&key(1, 1), header(9), 100));
        assert!(!farmed.confirmed(&key(1, 1), header(9), 100));
        // the other variant, finished under another header
        assert!(!farmed.confirmed(&key(1, 1), header(8), 100));
    }

    #[test]
    fn another_farmers_block_is_never_ours() {
        let mut farmed = FarmedBlocks::default();
        farmed.signed(key(1, 1));
        // the same unfinished reward block under foliage we did not sign, and the reverse
        assert!(!farmed.confirmed(&key(1, 2), header(9), 100));
        assert!(!farmed.confirmed(&key(2, 1), header(9), 100));
        assert!(!farmed.contains(&key(1, 2)));
        assert!(farmed.confirmed(&key(1, 1), header(9), 100));
    }

    #[test]
    fn competing_candidates_are_each_followed() {
        let mut farmed = FarmedBlocks::default();
        farmed.signed(key(1, 1));
        farmed.signed(key(2, 2));
        assert!(farmed.confirmed(&key(2, 2), header(7), 100));
        assert!(farmed.rolled_back(100).is_empty());
        assert_eq!(
            farmed.rolled_back(99),
            vec![Orphaned {
                key: key(2, 2),
                header_hash: header(7),
                height: 100
            }]
        );
        // the branch that won carries the other candidate, and a later reorg brings the first back
        assert!(farmed.confirmed(&key(1, 1), header(6), 100));
        assert_eq!(farmed.rolled_back(99).len(), 1);
        assert!(farmed.confirmed(&key(2, 2), header(7), 100));
        // nothing is taken back twice
        assert_eq!(farmed.rolled_back(50).len(), 1);
        assert!(farmed.rolled_back(50).is_empty());
    }

    #[test]
    fn the_oldest_candidates_age_out() {
        let mut farmed = FarmedBlocks::default();
        for index in 0..=CAPACITY {
            let mut bytes = [0u8; 32];
            bytes[..8].copy_from_slice(&(index as u64).to_be_bytes());
            farmed.signed(FarmedKey {
                unfinished_reward_hash: Bytes32::from(bytes),
                foliage_block_data_hash: header(1),
            });
        }
        assert_eq!(farmed.entries.len(), CAPACITY);
        assert!(!farmed.contains(&FarmedKey {
            unfinished_reward_hash: header(0),
            foliage_block_data_hash: header(1),
        }));
    }
}
