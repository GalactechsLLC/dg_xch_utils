use crate::blockchain::{coin::Coin, sized_bytes::Bytes32};
use crate::consensus::merkle_set::MerkleSet;
use crate::utils::hash_256;
use std::collections::HashMap;
use std::io::{Error, ErrorKind};

fn pair(left: Bytes32, right: Bytes32) -> Bytes32 {
    let mut data = [0_u8; 64];
    data[..32].copy_from_slice(left.as_ref());
    data[32..].copy_from_slice(right.as_ref());
    hash_256(data).into()
}

/// Each spend commits to the set of coin IDs it creates. Rewards are excluded by the caller.
pub fn coin_commitments_root(
    removals: &[Bytes32],
    additions: impl IntoIterator<Item = Coin>,
) -> Result<Bytes32, Error> {
    let mut outputs = HashMap::<Bytes32, Vec<[u8; 32]>>::new();
    for coin in additions {
        outputs
            .entry(coin.parent_coin_info)
            .or_default()
            .push(coin.name().const_bytes());
    }
    let mut leaves = removals
        .iter()
        .map(|id| {
            pair(
                *id,
                MerkleSet::from_leafs(&mut outputs.remove(id).unwrap_or_default())
                    .get_root()
                    .into(),
            )
        })
        .map(|hash| hash.const_bytes())
        .collect::<Vec<_>>();
    if !outputs.is_empty() {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "MMR output has no matching spend",
        ));
    }
    Ok(MerkleSet::from_leafs(&mut leaves).get_root().into())
}

/// Peaks in order from the highest mountain to the lowest one. The leaf count determines their heights.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeaderMmr {
    leaves: u64,
    peaks: Vec<Bytes32>,
}

impl HeaderMmr {
    pub fn append(&mut self, header_hash: Bytes32, commitments: Bytes32) {
        let mut hash = pair(header_hash, commitments);
        for _ in 0..self.leaves.trailing_ones() {
            hash = pair(
                self.peaks
                    .pop()
                    .expect("one peak for each set leaf-count bit"),
                hash,
            );
        }
        self.peaks.push(hash);
        self.leaves += 1;
    }
    #[must_use]
    pub fn root(&self) -> Option<Bytes32> {
        self.peaks
            .iter()
            .rev()
            .copied()
            .reduce(|right, left| pair(left, right))
    }
    #[must_use]
    pub fn checkpoint(&self) -> Vec<u8> {
        self.peaks
            .iter()
            .flat_map(|hash| hash.const_bytes())
            .collect()
    }
    pub fn restore(leaves: u64, data: &[u8]) -> Result<Self, Error> {
        if data.len() != leaves.count_ones() as usize * 32 {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "inconsistent MMR checkpoint",
            ));
        }
        Ok(Self {
            leaves,
            peaks: data
                .as_chunks::<32>()
                .0
                .iter()
                .copied()
                .map(Bytes32::const_new)
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commitments_peaks_and_checkpoint_agree_with_chia_beta() {
        let hash = |byte| Bytes32::const_new([byte; 32]);
        let coin = Coin {
            parent_coin_info: hash(1),
            puzzle_hash: hash(5),
            amount: 42,
        };
        let root = coin_commitments_root(&[hash(1), hash(2)], [coin]).unwrap();
        assert_eq!(
            root,
            Bytes32::const_hex("d3c3e87d3d909a71bc4fec404a55c413eb8ae32631d579765af85670c0aa8820")
        );
        let mut state = HeaderMmr::default();
        assert_eq!(state.root(), None);
        for i in 0..7 {
            state.append(hash(i), root);
        }
        assert_eq!(
            state.root(),
            Some(Bytes32::const_hex(
                "a028af46df2292961a62ea5518e142cf71d859a4ff7e0348f92eb45456c35399"
            ))
        );
        let mut restored = HeaderMmr::restore(7, &state.checkpoint()).unwrap();
        state.append(hash(7), root);
        restored.append(hash(7), root);
        assert_eq!(restored, state);
        assert!(HeaderMmr::restore(7, &state.checkpoint()).is_err());
    }
}
