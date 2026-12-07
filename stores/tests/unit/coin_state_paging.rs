use super::{coin_state_height, merge_coin_states_bounded, page_coin_states};
use dg_xch_core::blockchain::{coin::Coin, sized_bytes::Bytes32};
use dg_xch_core::protocols::wallet::CoinState;
use dg_xch_core::traits::SizedBytes;
use std::collections::HashMap;

fn states() -> Vec<CoinState> {
    (0..173_u64)
        .map(|amount| CoinState {
            coin: Coin {
                parent_coin_info: [19; 32].into(),
                puzzle_hash: [23; 32].into(),
                amount,
            },
            created_height: Some((amount % 13) as u32),
            spent_height: (amount % 3 == 0).then_some((amount % 17) as u32),
        })
        .collect()
}

fn ordered(map: &HashMap<Bytes32, CoinState>) -> Vec<CoinState> {
    let mut result: Vec<_> = map.values().cloned().collect();
    result.sort_unstable_by_key(|cs| (coin_state_height(cs), cs.coin.name().bytes()));
    result
}

#[test]
fn bounded_merge_matches_full_sort_for_repeated_overlapping_probes() {
    let all = states();
    for cap in [0, 1, 17, 89, 173, 250] {
        let mut merged = HashMap::new();
        let mut reference = HashMap::new();
        for offset in (0..all.len()).step_by(11) {
            let probe: Vec<_> = (0..29)
                .map(|index| all[(offset + index * 7) % all.len()].clone())
                .collect();
            for state in &probe {
                reference.insert(state.coin.name(), state.clone());
            }
            merge_coin_states_bounded(&mut merged, probe, cap);
            let mut expected = ordered(&reference);
            expected.truncate(cap);
            assert_eq!(ordered(&merged), expected);
            assert!(merged.len() <= cap);
        }
    }
}

#[test]
fn pages_preserve_coin_id_ties_and_never_split_activity_heights() {
    let map: HashMap<_, _> = states()
        .into_iter()
        .map(|cs| (cs.coin.name(), cs))
        .collect();
    for cap in [0, 1, 17, 89, 173, 250, usize::MAX] {
        let mut expected = ordered(&map);
        expected.truncate(cap.saturating_add(1));
        let next = if expected.len() > cap {
            let height = coin_state_height(&expected.pop().unwrap());
            expected.retain(|state| coin_state_height(state) < height);
            Some(height)
        } else {
            None
        };
        assert_eq!(page_coin_states(map.clone(), cap), (expected, next));
    }
    assert_eq!(page_coin_states(HashMap::new(), 0), (Vec::new(), None));
}
