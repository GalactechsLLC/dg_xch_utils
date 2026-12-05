use super::*;
use dg_xch_core::blockchain::coin::Coin;
use dg_xch_core::blockchain::coin_record::CoinRecord;
use dg_xch_core::blockchain::coin_spend::CoinSpend;
use dg_xch_core::blockchain::condition_with_args::ConditionWithArgs;
use dg_xch_core::clvm::program::Program;
use dg_xch_core::clvm::sexp::SExp;
use dg_xch_core::consensus::constants::MAINNET;
use dg_xch_stores::SqliteStore;

#[tokio::test]
async fn rejected_parsed_conditions_leave_admission_ready_for_a_valid_bundle() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("chain.sqlite"))
        .await
        .unwrap();
    let mempool = Mutex::new(Mempool::new(&MAINNET));
    mempool.lock().await.set_peak(0, 0);
    let announcements = Mutex::new(Vec::new());
    let puzzle = Program::to(1_u8);
    let coin = Coin {
        parent_coin_info: Bytes32::from([1; 32]),
        puzzle_hash: puzzle.tree_hash(),
        amount: 1000,
    };
    let record = CoinRecord {
        coin,
        confirmed_block_index: 0,
        spent_block_index: 0,
        coinbase: false,
        timestamp: 0,
        spent: false,
    };
    store.apply_block(0, 0, &[record], &[]).await.unwrap();
    let fee_bundle = |fee| SpendBundle {
        coin_spends: vec![CoinSpend {
            coin,
            puzzle_reveal: puzzle.serialized().unwrap(),
            solution: Program::to(vec![
                SExp::from(&ConditionWithArgs::ReserveFee(fee)).to_owned(),
            ])
            .serialized()
            .unwrap(),
        }],
        ..SpendBundle::default()
    };

    let first = fee_bundle(10);
    let first_id = first.name().unwrap();
    let mut parsed = conditions_from_spend_bundle(&first, 0, &MAINNET).unwrap();
    // Supply the failure at the parsed-conditions boundary of normal fee-spend admission.
    parsed.spends[0]
        .assert_coin_announcements
        .push(Bytes32::from([2; 32]));
    let result = admit_parsed_bundle(
        &store,
        &mempool,
        &MAINNET,
        &announcements,
        first,
        first_id,
        Ok(parsed),
    )
    .await;
    assert!(matches!(
        result,
        Err(TxAdmissionError::Validation(
            ChiaError::AssertAnnounceConsumedFailed
        ))
    ));
    {
        let pool = mempool.lock().await;
        assert!(pool.is_empty());
        assert!(pool.seen(&first_id));
    }
    assert!(announcements.lock().await.is_empty());

    let next = fee_bundle(11);
    let next_id = next.name().unwrap();
    assert_eq!(
        admit_spend_bundle(&store, &mempool, &MAINNET, &announcements, next)
            .await
            .unwrap(),
        next_id
    );
    assert!(mempool.lock().await.get(&next_id).is_some());
    let announced = announcements.lock().await;
    assert_eq!(announced.len(), 1);
    assert_eq!(announced[0].transaction_id, next_id);
}
