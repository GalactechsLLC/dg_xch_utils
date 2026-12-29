#![cfg(feature = "rocksdb")]

#[path = "common/mod.rs"]
mod fixtures;

mod common {
    pub use super::fixtures::{load_adds_rems, load_full_block, load_records};
    pub async fn new_store() -> dg_xch_stores::RocksDbStore {
        dg_xch_stores::RocksDbStore::open(
            &super::fixtures::unique_db_path().with_extension("rocksdb"),
        )
        .await
        .expect("open rocksdb")
    }
}

mod blocks {
    use super::common;
    include!("common/block_contract_cases.rs");
}
mod coins {
    use super::common;
    include!("common/coin_contract_cases.rs");
}

use dg_xch_core::blockchain::block_record::BlockRecord;
use dg_xch_core::blockchain::sized_bytes::Bytes32;
use dg_xch_stores::{BlockStatus, BlockStore, CoinStore, RocksDbStore, SqliteStore};

fn linked(template: &BlockRecord, tag: u8, h: u32, parent: Bytes32) -> BlockRecord {
    let mut record = template.clone();
    record.header_hash = Bytes32::from([tag; 32]);
    record.prev_hash = parent;
    record.height = h;
    record
}

#[tokio::test]
async fn reorg_replay_and_indexes_match_sqlite_and_survive_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let rock_path = dir.path().join("rocks");
    let rocks = RocksDbStore::open(&rock_path).await.unwrap();
    let sql = SqliteStore::open(&dir.path().join("sqlite.db"))
        .await
        .unwrap();
    let template = &fixtures::load_records()[0];
    let root = linked(template, 1, 1, Bytes32::from([0; 32]));
    let old = linked(template, 2, 2, root.header_hash);
    let old_top = linked(template, 3, 3, old.header_hash);
    let new = linked(template, 4, 2, root.header_hash);
    let records = [root.clone(), old, old_top.clone(), new.clone()];
    let (coins, _) = fixtures::load_adds_rems(5_000_000);
    for store in [&rocks as &dyn StorePair, &sql as &dyn StorePair] {
        store.add_block_records(&records).await.unwrap();
        store.apply_block(1, 100, &coins[..1], &[]).await.unwrap();
        store
            .apply_block(2, 200, &coins[1..2], &[coins[0].coin.name()])
            .await
            .unwrap();
        store.set_peak(&old_top.header_hash).await.unwrap();
        let mut batch = store.begin().await.unwrap();
        assert_eq!(store.rollback_to_in(&mut batch, 1).await.unwrap(), 2);
        store
            .apply_block_in(&mut batch, 2, 300, &coins[2..3], &[coins[0].coin.name()])
            .await
            .unwrap();
        store
            .set_status_in(&mut batch, &new.header_hash, BlockStatus::Validated)
            .await
            .unwrap();
        assert_eq!(
            store
                .set_peak_in(&mut batch, &new.header_hash)
                .await
                .unwrap(),
            1
        );
        store.commit(batch).await.unwrap();
    }
    let ids: Vec<_> = coins[..3].iter().map(|r| r.coin.name()).collect();
    assert_eq!(
        rocks.get_coin_records(&ids).await.unwrap(),
        sql.get_coin_records(&ids).await.unwrap()
    );
    assert_eq!(
        rocks.get_peak().await.unwrap(),
        sql.get_peak().await.unwrap()
    );
    for h in 0..=4 {
        assert_eq!(
            rocks.get_block_record_by_height(h).await.unwrap(),
            sql.get_block_record_by_height(h).await.unwrap()
        );
    }
    #[cfg(feature = "coin-index")]
    {
        assert_eq!(
            rocks.get_coins_added_at_height(2).await.unwrap(),
            sql.get_coins_added_at_height(2).await.unwrap()
        );
        assert_eq!(
            rocks.get_coins_removed_at_height(2).await.unwrap(),
            sql.get_coins_removed_at_height(2).await.unwrap()
        );
        // Height zero is the "unspent" marker, never a removal height.
        assert!(
            rocks
                .get_coins_removed_at_height(0)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(sql.get_coins_removed_at_height(0).await.unwrap().is_empty());
    }
    drop(rocks);
    let reopened = RocksDbStore::open(&rock_path).await.unwrap();
    assert_eq!(
        reopened.get_peak().await.unwrap(),
        Some((new.header_hash, 2))
    );
    assert_eq!(
        reopened.get_status(&new.header_hash).await.unwrap(),
        BlockStatus::Validated
    );
    assert_eq!(
        reopened.get_coin_records(&ids).await.unwrap(),
        sql.get_coin_records(&ids).await.unwrap()
    );
    assert!(
        reopened
            .get_block_record_by_height(3)
            .await
            .unwrap()
            .is_none()
    );
}

trait StorePair: BlockStore + CoinStore + Send + Sync {}
impl<T: BlockStore + CoinStore + Send + Sync> StorePair for T {}

#[tokio::test]
#[ignore = "manual coin-window throughput measurement"]
async fn coin_window_throughput() {
    use dg_xch_stores::types::OwnedCoinChanges;
    let template = fixtures::load_adds_rems(5_000_000).0[0];
    let mut changes = Vec::new();
    let mut previous = Vec::new();
    for height in 1..=8u32 {
        let additions: Vec<_> = (0..4_000u32)
            .map(|i| {
                let mut record = template;
                let mut parent = [0u8; 32];
                parent[..4].copy_from_slice(&height.to_be_bytes());
                parent[4..8].copy_from_slice(&i.to_be_bytes());
                record.coin.parent_coin_info = Bytes32::from(parent);
                record
            })
            .collect();
        let removals = previous;
        previous = additions
            .iter()
            .take(2_000)
            .map(|c| c.coin.name())
            .collect();
        changes.push(OwnedCoinChanges {
            height,
            timestamp: u64::from(height) * 10,
            additions,
            removals,
            hints: Vec::new(),
        });
    }
    {
        let dir = tempfile::tempdir().unwrap();
        let store = RocksDbStore::open(&dir.path().join("rocks")).await.unwrap();
        let started = std::time::Instant::now();
        let prepared = store.prepare_coin_window(changes.clone()).await.unwrap();
        let preparation = started.elapsed();
        let mut batch = store.begin().await.unwrap();
        let started = std::time::Instant::now();
        store
            .apply_prepared_coin_window_in(&mut batch, prepared)
            .await
            .unwrap();
        let staging = started.elapsed();
        let started = std::time::Instant::now();
        store.commit(batch).await.unwrap();
        let commit = started.elapsed();
        let names: Vec<_> = changes
            .iter()
            .flat_map(|c| c.additions.iter().map(|r| r.coin.name()))
            .collect();
        assert_eq!(store.get_coin_records(&names).await.unwrap().len(), 32_000);
        println!(
            "preparation_ms={} staging_ms={} commit_ms={} total_ms={}",
            preparation.as_millis(),
            staging.as_millis(),
            commit.as_millis(),
            (preparation + staging + commit).as_millis()
        );
        let id = changes[0].additions[0].coin.name();
        assert_eq!(
            store
                .get_coin_record(&id)
                .await
                .unwrap()
                .unwrap()
                .spent_block_index,
            2
        );
    }
}

#[tokio::test]
async fn dropped_and_failed_batches_never_publish_and_wrong_instance_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let store = RocksDbStore::open(&dir.path().join("one")).await.unwrap();
    let other = RocksDbStore::open(&dir.path().join("two")).await.unwrap();
    let records = fixtures::load_records();
    let (coins, _) = fixtures::load_adds_rems(5_000_000);
    let mut batch = store.begin().await.unwrap();
    store
        .add_block_records_in(&mut batch, &records)
        .await
        .unwrap();
    store
        .apply_block_in(&mut batch, 10, 100, &coins[..1], &[])
        .await
        .unwrap();
    assert!(
        other
            .set_peak_in(&mut batch, &records[0].header_hash)
            .await
            .is_err()
    );
    assert!(
        store
            .get_block_record(&records[0].header_hash)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .get_coin_record(&coins[0].coin.name())
            .await
            .unwrap()
            .is_none()
    );
    drop(batch);
    let mut batch = store.begin().await.unwrap();
    store
        .apply_block_in(&mut batch, 10, 100, &coins[..1], &[])
        .await
        .unwrap();
    assert!(
        store
            .append_many(&mut batch, &[fixtures::load_full_block(5_000_000)])
            .await
            .is_err()
    );
    assert!(store.commit(batch).await.is_err());
    assert!(
        store
            .get_coin_record(&coins[0].coin.name())
            .await
            .unwrap()
            .is_none()
    );
    // Failure releases the writer and leaves the store usable.
    store.add_block_records(&records).await.unwrap();
}

#[tokio::test]
async fn prepared_windows_preserve_ephemeral_coins_and_record_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let store = RocksDbStore::open(&dir.path().join("rocks")).await.unwrap();
    let record = fixtures::load_records()[0].clone();
    let block = fixtures::load_full_block(5_000_000);
    let (coins, _) = fixtures::load_adds_rems(5_000_000);
    let id = coins[0].coin.name();
    let prepared = store
        .prepare_archive(vec![(record.clone(), BlockStatus::Validated)], vec![block])
        .await
        .unwrap();
    let changes = store
        .prepare_coin_window(vec![
            dg_xch_stores::types::OwnedCoinChanges {
                height: 10,
                timestamp: 100,
                additions: coins[..1].to_vec(),
                removals: vec![id],
                hints: vec![],
            },
            dg_xch_stores::types::OwnedCoinChanges {
                height: 11,
                timestamp: 110,
                additions: vec![],
                removals: vec![id],
                hints: vec![],
            },
        ])
        .await
        .unwrap();
    let mut batch = store.begin().await.unwrap();
    store
        .persist_prepared_archive_in(&mut batch, prepared)
        .await
        .unwrap();
    store
        .apply_prepared_coin_window_in(&mut batch, changes)
        .await
        .unwrap();
    store
        .set_peak_in(&mut batch, &record.header_hash)
        .await
        .unwrap();
    store.commit(batch).await.unwrap();
    store
        .add_block_records(std::slice::from_ref(&record))
        .await
        .unwrap();
    assert_eq!(
        store.get_status(&record.header_hash).await.unwrap(),
        BlockStatus::Validated
    );
    assert_eq!(
        store
            .get_block_record_by_height(record.height)
            .await
            .unwrap(),
        Some(record)
    );
    let coin = store.get_coin_record(&id).await.unwrap().unwrap();
    assert_eq!(
        (
            coin.confirmed_block_index,
            coin.spent_block_index,
            coin.spent
        ),
        (10, 11, true)
    );
}

#[tokio::test]
async fn segments_replace_and_survive_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rocks");
    let id = Bytes32::from([77; 32]);
    let store = RocksDbStore::open(&path).await.unwrap();
    assert!(store.get_sub_epoch_segments(&id).await.unwrap().is_none());
    store.persist_sub_epoch_segments(&id, b"old").await.unwrap();
    store.persist_sub_epoch_segments(&id, b"new").await.unwrap();
    drop(store);
    assert_eq!(
        RocksDbStore::open(&path)
            .await
            .unwrap()
            .get_sub_epoch_segments(&id)
            .await
            .unwrap(),
        Some(b"new".to_vec())
    );
}

#[test]
fn crash_writer_child() {
    let Some(path) = std::env::var_os("DGX_ROCKSDB_TEST_CRASH_PATH") else {
        return;
    };
    let commit = std::env::var_os("DGX_ROCKSDB_TEST_CRASH_COMMIT").is_some();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let store = RocksDbStore::open(std::path::Path::new(&path))
            .await
            .unwrap();
        let records = fixtures::load_records();
        let (coins, _) = fixtures::load_adds_rems(5_000_000);
        let mut batch = store.begin().await.unwrap();
        store.rollback_to_in(&mut batch, 9).await.unwrap();
        store
            .apply_block_in(&mut batch, 11, 110, &coins[1..2], &[])
            .await
            .unwrap();
        store
            .set_status_in(&mut batch, &records[1].header_hash, BlockStatus::Validated)
            .await
            .unwrap();
        store
            .set_peak_in(&mut batch, &records[1].header_hash)
            .await
            .unwrap();
        if commit {
            store.commit(batch).await.unwrap();
        }
        // Exit without dropping handles or running RocksDB's graceful shutdown.
        std::process::exit(23);
    });
}

#[tokio::test]
async fn abrupt_process_exit_recovers_the_complete_old_or_new_reorg() {
    let dir = tempfile::tempdir().unwrap();
    let records = fixtures::load_records();
    let (coins, _) = fixtures::load_adds_rems(5_000_000);
    for commit in [false, true] {
        let path = dir
            .path()
            .join(if commit { "committed" } else { "uncommitted" });
        let store = RocksDbStore::open(&path).await.unwrap();
        store.add_block_records(&records).await.unwrap();
        store.apply_block(10, 100, &coins[..1], &[]).await.unwrap();
        store.set_peak(&records[0].header_hash).await.unwrap();
        drop(store);
        let mut child = std::process::Command::new(std::env::current_exe().unwrap());
        child
            .args(["--exact", "crash_writer_child", "--nocapture"])
            .env("DGX_ROCKSDB_TEST_CRASH_PATH", &path);
        if commit {
            child.env("DGX_ROCKSDB_TEST_CRASH_COMMIT", "1");
        }
        let status = child.status().unwrap();
        assert_eq!(status.code(), Some(23), "child must reach the crash point");
        let store = RocksDbStore::open(&path).await.unwrap();
        assert_eq!(
            store
                .get_coin_record(&coins[0].coin.name())
                .await
                .unwrap()
                .is_some(),
            !commit
        );
        assert_eq!(
            store
                .get_coin_record(&coins[1].coin.name())
                .await
                .unwrap()
                .is_some(),
            commit
        );
        let expected = &records[usize::from(commit)];
        assert_eq!(
            store.get_peak().await.unwrap(),
            Some((expected.header_hash, expected.height))
        );
        assert_eq!(
            store.get_status(&records[1].header_hash).await.unwrap(),
            if commit {
                BlockStatus::Validated
            } else {
                BlockStatus::Unvalidated
            }
        );
    }
}

#[cfg(feature = "coin-index")]
#[tokio::test]
async fn coin_replacement_removes_old_height_indexes() {
    let dir = tempfile::tempdir().unwrap();
    let store = RocksDbStore::open(&dir.path().join("rocks")).await.unwrap();
    let (coins, _) = fixtures::load_adds_rems(5_000_000);
    let id = coins[0].coin.name();
    store.apply_block(2, 20, &coins[..1], &[]).await.unwrap();
    store.apply_block(3, 30, &[], &[id]).await.unwrap();
    store.apply_block(4, 40, &coins[..1], &[]).await.unwrap();
    assert!(store.get_coins_added_at_height(2).await.unwrap().is_empty());
    assert!(
        store
            .get_coins_removed_at_height(3)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(store.get_coins_added_at_height(4).await.unwrap().len(), 1);
    assert!(!store.get_coin_record(&id).await.unwrap().unwrap().spent);
    #[cfg(feature = "hint")]
    {
        let hint = Bytes32::from([123; 32]);
        store.apply_hints(&[(hint, id), (hint, id)]).await.unwrap();
        assert_eq!(store.get_coins_for_hint(&hint, 10).await.unwrap(), vec![id]);
        store.rollback_to(3).await.unwrap();
        assert_eq!(store.get_coins_for_hint(&hint, 10).await.unwrap(), vec![id]);
        assert!(
            store
                .get_coin_records_by_hint(&hint, true)
                .await
                .unwrap()
                .is_empty()
        );
    }
}

const FAMILIES: [&str; 9] = [
    "default", "coin", "height", "puzzle", "parent", "hint", "block", "body", "amount",
];

fn raw(path: &std::path::Path) -> rocksdb::DB {
    rocksdb::DB::open_cf(&rocksdb::Options::default(), path, FAMILIES).unwrap()
}

#[tokio::test]
async fn schema_and_feature_mismatches_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rocks");
    drop(RocksDbStore::open(&path).await.unwrap());
    for other in [b"1".as_slice(), b"3", b"5", b"999"] {
        raw(&path).put(b"!schema", other).unwrap();
        assert!(RocksDbStore::open(&path).await.is_err());
    }
    {
        let raw = raw(&path);
        raw.put(b"!schema", b"2").unwrap();
        raw.put(
            b"!features",
            [
                u8::from(!cfg!(feature = "coin-index")),
                u8::from(!cfg!(feature = "hint")),
            ],
        )
        .unwrap();
    }
    assert!(RocksDbStore::open(&path).await.is_err());
}

// Index maintenance is not a phase: these calls exist for other backends and change nothing.
#[cfg(feature = "coin-index")]
#[tokio::test]
async fn wallet_indexes_follow_every_write_through_spend_rollback_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rocks");
    let store = RocksDbStore::open(&path).await.unwrap();
    let (coins, _) = fixtures::load_adds_rems(5_000_000);
    let ph = coins[0].coin.puzzle_hash;
    let parent = coins[0].coin.parent_coin_info;
    let id = coins[0].coin.name();
    store.apply_block(2, 20, &coins[..1], &[]).await.unwrap();
    store.shed_service_indexes().await.unwrap();
    store.build_indexes().await.unwrap();
    let unspent = store.get_unspent_by_puzzle_hash(&ph).await.unwrap();
    assert!(unspent.iter().any(|c| c.coin.name() == id));
    assert!(!store.get_coins_by_parent(&parent).await.unwrap().is_empty());

    store.apply_block(3, 30, &coins[1..2], &[id]).await.unwrap();
    let unspent = store.get_unspent_by_puzzle_hash(&ph).await.unwrap();
    assert!(unspent.iter().all(|c| c.coin.name() != id));
    assert_eq!(store.get_coins_removed_at_height(3).await.unwrap().len(), 1);

    assert_eq!(store.rollback_to(2).await.unwrap(), 2);
    drop(store);
    let store = RocksDbStore::open(&path).await.unwrap();
    let unspent = store.get_unspent_by_puzzle_hash(&ph).await.unwrap();
    assert!(unspent.iter().any(|c| c.coin.name() == id));
    assert!(!store.get_coin_record(&id).await.unwrap().unwrap().spent);
    assert!(
        store
            .get_coins_removed_at_height(3)
            .await
            .unwrap()
            .is_empty()
    );
    let telemetry = store.telemetry().unwrap();
    assert_eq!(
        telemetry
            .schema_active
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
}

#[cfg(feature = "hint")]
#[tokio::test]
async fn wallet_pages_walk_puzzle_hashes_and_hints_in_coin_id_order() {
    use dg_xch_core::protocols::wallet_sync::WalletCoinRecordsRequest;
    let dir = tempfile::tempdir().unwrap();
    let store = RocksDbStore::open(&dir.path().join("rocks")).await.unwrap();
    assert!(store.supports_wallet_sync());
    let (coins, _) = fixtures::load_adds_rems(5_000_000);
    let coins = &coins[..coins.len().min(40)];
    store.apply_block(2, 20, coins, &[]).await.unwrap();
    let hint = Bytes32::from([7; 32]);
    let hinted: Vec<_> = coins
        .iter()
        .take(5)
        .map(|c| (hint, c.coin.name()))
        .collect();
    store.apply_hints(&hinted).await.unwrap();
    let ph = coins[0].coin.puzzle_hash;
    let mut expected: Vec<_> = coins
        .iter()
        .filter(|c| c.coin.puzzle_hash == ph)
        .map(|c| c.coin.name())
        .chain(hinted.iter().map(|(_, id)| *id))
        .collect();
    expected.sort_unstable_by_key(dg_xch_core::traits::SizedBytes::bytes);
    expected.dedup();

    let mut request = WalletCoinRecordsRequest {
        puzzle_hashes: vec![ph],
        hints: vec![hint],
        peak_hash: Bytes32::default(),
        cursor: None,
        limit: 2,
    };
    let mut seen = Vec::new();
    loop {
        let page = store.wallet_coin_records(&request, 2).await.unwrap();
        assert!(page.coin_records.len() <= 2);
        seen.extend(page.coin_records.iter().map(|c| c.coin.name()));
        match page.next_cursor {
            Some(cursor) => request.cursor = Some(cursor),
            None => break,
        }
    }
    assert_eq!(seen, expected);
    // Nothing confirmed above the pinned height is visible.
    request.cursor = None;
    assert!(
        store
            .wallet_coin_records(&request, 1)
            .await
            .unwrap()
            .coin_records
            .is_empty()
    );
}

#[tokio::test]
async fn prepared_coin_changes_use_the_current_batch_after_rollback() {
    use dg_xch_stores::types::OwnedCoinChanges;
    let dir = tempfile::tempdir().unwrap();
    let store = RocksDbStore::open(&dir.path().join("rocks")).await.unwrap();
    let (coins, _) = fixtures::load_adds_rems(5_000_000);
    let old = coins[0].coin.name();
    let ephemeral = coins[1].coin.name();
    store.apply_block(10, 100, &coins[..1], &[]).await.unwrap();
    let prepared = store
        .prepare_coin_window(vec![
            OwnedCoinChanges {
                height: 11,
                timestamp: 110,
                additions: coins[1..2].to_vec(),
                removals: vec![old, ephemeral],
                hints: Vec::new(),
            },
            OwnedCoinChanges {
                height: 12,
                timestamp: 120,
                additions: coins[1..2].to_vec(),
                removals: Vec::new(),
                hints: Vec::new(),
            },
            OwnedCoinChanges {
                height: 13,
                timestamp: 130,
                additions: Vec::new(),
                removals: vec![ephemeral, ephemeral],
                hints: Vec::new(),
            },
        ])
        .await
        .unwrap();
    let mut batch = store.begin().await.unwrap();
    store.rollback_to_in(&mut batch, 9).await.unwrap();
    store
        .apply_prepared_coin_window_in(&mut batch, prepared)
        .await
        .unwrap();
    store.commit(batch).await.unwrap();
    assert!(store.get_coin_record(&old).await.unwrap().is_none());
    let record = store.get_coin_record(&ephemeral).await.unwrap().unwrap();
    assert_eq!(
        (
            record.confirmed_block_index,
            record.spent_block_index,
            record.timestamp
        ),
        (12, 13, 120)
    );
    #[cfg(feature = "coin-index")]
    {
        assert!(
            store
                .get_coins_added_at_height(11)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .get_coins_removed_at_height(11)
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(store.get_coins_added_at_height(12).await.unwrap().len(), 1);
        assert_eq!(
            store.get_coins_removed_at_height(13).await.unwrap().len(),
            1
        );
    }
}

#[tokio::test]
async fn a_directory_in_another_layout_is_refused_and_left_unchanged() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("old");
    {
        let mut options = rocksdb::Options::default();
        options.create_if_missing(true);
        let db = rocksdb::DB::open(&options, &path).unwrap();
        db.put(b"!schema", b"1").unwrap();
        db.put(b"c-some-coin", b"value").unwrap();
    }
    assert!(RocksDbStore::open(&path).await.is_err());
    // The build that wrote it opens only the default family, which must still work.
    let families = rocksdb::DB::list_cf(&rocksdb::Options::default(), &path).unwrap();
    assert_eq!(families, vec!["default".to_owned()]);
    let db = rocksdb::DB::open(&rocksdb::Options::default(), &path).unwrap();
    assert_eq!(
        db.get(b"c-some-coin").unwrap().as_deref(),
        Some(&b"value"[..])
    );
}
