use super::funding;
use dg_xch_core::blockchain::{coin::Coin, coin_record::CoinRecord};
use dg_xch_wallet::falcon::WalletSnapshot;

fn record(tag: u8, amount: u64, spent: bool) -> CoinRecord {
    CoinRecord {
        coin: Coin {
            parent_coin_info: [tag; 32].into(),
            puzzle_hash: [0; 32].into(),
            amount,
        },
        confirmed_block_index: 1,
        spent_block_index: u32::from(spent) * 2,
        coinbase: false,
        timestamp: 100,
        spent,
    }
}

#[test]
fn funding_preserves_amount_coin_id_order_and_excludes_spent_records() {
    let mut equal = [record(1, 5, false), record(2, 5, false)];
    equal.sort_by_key(|r| r.coin.name().const_bytes());
    let small = record(3, 2, false);
    let large = record(4, 100, false);
    let snapshot = WalletSnapshot {
        height: 2,
        native: vec![large, equal[1], record(5, 1, true), small, equal[0]],
        assets: Vec::new(),
    };
    let before = snapshot.native.clone();
    assert_eq!(funding(&snapshot, 0).unwrap(), vec![]);
    assert_eq!(funding(&snapshot, 7).unwrap(), vec![small, equal[0]]);
    assert_eq!(
        funding(&snapshot, 8).unwrap(),
        vec![small, equal[0], equal[1]]
    );
    assert_eq!(
        funding(&snapshot, 113).unwrap_err().to_string(),
        "wallet scenario has insufficient funds"
    );
    assert_eq!(snapshot.native, before);
}

#[test]
fn funding_retains_duplicate_order_and_accumulates_without_u64_overflow() {
    let first = record(1, u64::MAX - 1, false);
    let second = CoinRecord {
        timestamp: 101,
        ..first
    };
    let snapshot = WalletSnapshot {
        height: 2,
        native: vec![first, second],
        assets: Vec::new(),
    };
    assert_eq!(funding(&snapshot, u64::MAX).unwrap(), vec![first, second]);
}
