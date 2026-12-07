use super::*;
use dg_xch_core::blockchain::coin::Coin;
use std::cell::Cell;
use std::future::{Future, ready};
use std::task::{Context, Poll, Waker};

fn coin_spend(puzzle_hash: Bytes32) -> CoinSpend {
    CoinSpend {
        coin: Coin {
            parent_coin_info: Bytes32::default(),
            puzzle_hash,
            amount: 1,
        },
        puzzle_reveal: Default::default(),
        solution: Default::default(),
    }
}

#[test]
fn coinspend_keys_preserve_derivation_order_duplicates_and_limits() {
    let master = SecretKey::key_gen_v3(&[7; 32], &[]).unwrap();
    let keys: Vec<_> = (0..8)
        .map(|index| master_sk_to_wallet_sk(&master, index).unwrap())
        .collect();
    let hashes: Vec<_> = keys
        .iter()
        .map(|key| puzzle_hash_for_pk(key.sk_to_pk().into()).unwrap())
        .collect();
    for (puzzles, limit, expected_count) in [
        (vec![], 8, 0),
        (vec![hashes[0]], 0, 0),
        (vec![hashes[0]], 8, 1),
        (vec![hashes[3], hashes[1], hashes[3], hashes[5]], 8, 6),
        (vec![hashes[7], hashes[1], hashes[7]], 4, 4),
        (vec![Bytes32::default(); 16], 8, 8),
    ] {
        let spends: Vec<_> = puzzles.into_iter().map(coin_spend).collect();
        let actual = keys_for_coinspends(&spends, &master, limit).unwrap();
        assert_eq!(actual.len(), expected_count);
        for key in &keys[..expected_count] {
            let expected =
                calculate_synthetic_secret_key(key, DEFAULT_HIDDEN_PUZZLE_TREE_HASH).unwrap();
            assert_eq!(
                actual[&Bytes48::from(key.sk_to_pk())].to_bytes(),
                expected.to_bytes()
            );
        }
    }
}

#[tokio::test]
async fn block_wait_yields_after_errors_missing_peaks_and_initial_height() {
    for response in [Err(Error::other("unavailable")), Ok(None), Ok(Some(10))] {
        let mut response = Some(response);
        let calls = Cell::new(0);
        let operation =
            wait_for_num_blocks_with(20, Duration::from_secs(60), Duration::from_secs(10), || {
                calls.set(calls.get() + 1);
                ready(response.take().expect("polled again without yielding"))
            });
        let mut operation = std::pin::pin!(operation);
        assert!(
            operation
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        assert_eq!(calls.get(), 1);
    }
}

#[tokio::test]
async fn block_wait_retains_height_target_across_missing_peaks_and_errors() {
    let mut responses = [
        Ok(Some(10)),
        Err(Error::other("unavailable")),
        Ok(None),
        Ok(Some(30)),
        Ok(Some(31)),
    ]
    .into_iter();
    wait_for_num_blocks_with(
        20,
        Duration::from_secs(10),
        Duration::from_millis(1),
        || ready(responses.next().expect("polled after reaching target")),
    )
    .await;
    assert!(responses.next().is_none());
}

#[tokio::test]
async fn block_wait_does_not_poll_after_timeout() {
    wait_for_num_blocks_with(20, Duration::ZERO, Duration::from_secs(10), || {
        panic!("polled after timeout");
        #[allow(unreachable_code)]
        ready(Ok(None))
    })
    .await;
}

#[tokio::test]
async fn available_peak_and_errors_return_without_a_timer_delay() {
    let mut peak = std::pin::pin!(wait_for_peak_height(|| ready(Ok(Some(123)))));
    assert!(matches!(
        peak.as_mut().poll(&mut Context::from_waker(Waker::noop())),
        Poll::Ready(Ok(123))
    ));
    let mut failure = std::pin::pin!(wait_for_peak_height(|| ready(Err(Error::new(
        ErrorKind::ConnectionRefused,
        "unavailable"
    )))));
    match failure
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(Err(error)) => assert_eq!(error.kind(), ErrorKind::ConnectionRefused),
        result => panic!("expected immediate request failure, got {result:?}"),
    }
}

#[tokio::test]
async fn missing_peak_yields_before_the_next_request() {
    let calls = Cell::new(0);
    let mut operation = std::pin::pin!(wait_for_peak_height(|| {
        calls.set(calls.get() + 1);
        assert_eq!(calls.get(), 1, "polled again without yielding");
        ready(Ok(None))
    }));
    assert!(
        operation
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert_eq!(calls.get(), 1);
}
