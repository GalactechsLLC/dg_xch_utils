#![cfg(all(feature = "rocksdb", feature = "coin-index"))]
//! Chain-wide coin counts, the coin list, block counts, and their build for a database
//! written before they existed.

#[path = "common/mod.rs"]
mod fixtures;

use dg_xch_core::blockchain::coin::Coin;
use dg_xch_core::blockchain::coin_record::CoinRecord;
use dg_xch_core::blockchain::sized_bytes::Bytes32;
use dg_xch_core::protocols::explorer::{CoinListRequest, CoinListSort, SortDirection};
use dg_xch_core::protocols::full_node::BlockCountMetrics;
use dg_xch_core::traits::SizedBytes;
use dg_xch_stores::types::CoinChanges;
use dg_xch_stores::{BlockStore, CoinStore, RocksDbStore};
use std::collections::BTreeMap;
use std::time::Duration;

// Deterministic coins: few puzzle hashes and few amounts, so every order has ties.
fn coin(n: u32) -> CoinRecord {
    let mut parent = [0u8; 32];
    parent[..4].copy_from_slice(&n.wrapping_mul(2_654_435_761).to_be_bytes());
    parent[4..8].copy_from_slice(&n.to_be_bytes());
    let mut puzzle = [0u8; 32];
    puzzle[0] = (n % 7) as u8 * 31;
    puzzle[1] = 0xab;
    CoinRecord {
        coin: Coin {
            parent_coin_info: Bytes32::from(parent),
            puzzle_hash: Bytes32::from(puzzle),
            amount: u64::from(n % 5) * 1_000,
        },
        confirmed_block_index: 0,
        spent_block_index: 0,
        coinbase: false,
        timestamp: 0,
        spent: false,
    }
}

/// What the store should hold, kept beside every write.
#[derive(Default)]
struct Model(BTreeMap<[u8; 32], CoinRecord>);

impl Model {
    fn block(&mut self, height: u32, added: &[CoinRecord], removed: &[Bytes32]) {
        for record in added {
            let mut record = *record;
            record.confirmed_block_index = height;
            record.timestamp = u64::from(height) * 10;
            self.0.insert(record.coin.name().bytes(), record);
        }
        for id in removed {
            let record = self.0.get_mut(&id.bytes()).expect("spent coin exists");
            record.spent_block_index = height;
            record.spent = true;
        }
    }

    fn rollback(&mut self, fork: u32) {
        self.0
            .retain(|_, record| record.confirmed_block_index <= fork);
        for record in self.0.values_mut() {
            if record.spent_block_index > fork {
                record.spent_block_index = 0;
                record.spent = false;
            }
        }
    }

    fn counts(&self) -> (u64, u64) {
        (
            self.0.len() as u64,
            self.0.values().filter(|r| r.spent).count() as u64,
        )
    }

    fn list(&self, request: &CoinListRequest) -> (u64, Vec<CoinRecord>) {
        let mut rows: Vec<_> = self
            .0
            .iter()
            .filter(|(id, r)| {
                request.spent.is_none_or(|wanted| wanted == r.spent)
                    && request.search.as_ref().is_none_or(|search| {
                        hex(&Bytes32::from(**id)).starts_with(search)
                            || hex(&r.coin.puzzle_hash).starts_with(search)
                    })
            })
            .map(|(id, r)| {
                let rank = match request.sort_by {
                    CoinListSort::ConfirmedHeight => u64::from(r.confirmed_block_index),
                    CoinListSort::Timestamp => r.timestamp,
                    CoinListSort::SpentHeight => u64::from(r.spent_block_index),
                    CoinListSort::Amount => r.coin.amount,
                    CoinListSort::CoinId => 0,
                };
                ((rank, *id), *r)
            })
            .collect();
        rows.sort_by_key(|(rank, _)| *rank);
        if request.sort_dir == SortDirection::Desc {
            rows.reverse();
        }
        let total = rows.len() as u64;
        let page = rows
            .into_iter()
            .skip(request.offset as usize)
            .take(request.limit as usize)
            .map(|(_, r)| r)
            .collect();
        (total, page)
    }
}

async fn apply(
    store: &RocksDbStore,
    model: &mut Model,
    height: u32,
    added: &[CoinRecord],
    removed: &[Bytes32],
) {
    store
        .apply_block(height, u64::from(height) * 10, added, removed)
        .await
        .unwrap();
    model.block(height, added, removed);
}

fn hex(bytes: &Bytes32) -> String {
    bytes.bytes().iter().map(|b| format!("{b:02x}")).collect()
}

fn ids(records: &[CoinRecord]) -> Vec<Bytes32> {
    records.iter().map(|r| r.coin.name()).collect()
}

// A small chain: 240 coins over eight blocks, a third of them spent later.
async fn seeded(store: &RocksDbStore) -> Model {
    let mut model = Model::default();
    let all: Vec<_> = (0..240).map(coin).collect();
    for block in 0..8u32 {
        let added = &all[(block * 30) as usize..((block + 1) * 30) as usize];
        let removed = if block == 0 {
            Vec::new()
        } else {
            ids(&all[((block - 1) * 30) as usize..((block - 1) * 30 + 10) as usize])
        };
        apply(store, &mut model, block + 1, added, &removed).await;
    }
    model
}

fn request(sort_by: CoinListSort, sort_dir: SortDirection, spent: Option<bool>) -> CoinListRequest {
    CoinListRequest {
        peak_hash: Bytes32::default(),
        offset: 0,
        limit: 200,
        spent,
        search: None,
        sort_by,
        sort_dir,
    }
}

const SORTS: [CoinListSort; 5] = [
    CoinListSort::ConfirmedHeight,
    CoinListSort::Timestamp,
    CoinListSort::SpentHeight,
    CoinListSort::Amount,
    CoinListSort::CoinId,
];

async fn assert_lists_match(store: &RocksDbStore, model: &Model, height: u32) {
    for sort_by in SORTS {
        for sort_dir in [SortDirection::Asc, SortDirection::Desc] {
            for spent in [None, Some(true), Some(false)] {
                for (offset, limit) in [(0, 200), (0, 7), (13, 7), (95, 40), (230, 50), (500, 5)] {
                    let mut req = request(sort_by, sort_dir, spent);
                    (req.offset, req.limit) = (offset, limit);
                    let got = store.coin_list(&req, height).await.unwrap();
                    assert_eq!(got, model.list(&req), "{req:?}");
                }
            }
        }
    }
}

#[tokio::test]
async fn coin_counts_follow_every_write_through_rollback_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rocks");
    let store = RocksDbStore::open(&path).await.unwrap();
    assert!(store.supports_coin_browse());
    assert_eq!(store.coin_counts().await.unwrap(), (0, 0));
    let mut model = seeded(&store).await;
    assert_eq!(store.coin_counts().await.unwrap(), (240, 70));
    assert_eq!(store.coin_counts().await.unwrap(), model.counts());

    // The windowed path the sync pipeline uses, with a coin made and spent in one window.
    let fresh: Vec<_> = (1_000..1_040).map(coin).collect();
    let spent_same_window = ids(&fresh[..5]);
    let older = ids(&[coin(200), coin(201)]);
    let windows = [
        CoinChanges {
            height: 9,
            timestamp: 90,
            additions: &fresh[..20],
            removals: &older,
            hints: &[],
        },
        CoinChanges {
            height: 10,
            timestamp: 100,
            additions: &fresh[20..],
            removals: &spent_same_window,
            hints: &[],
        },
    ];
    let mut batch = store.begin().await.unwrap();
    store
        .apply_coin_window_in(&mut batch, &windows)
        .await
        .unwrap();
    store.commit(batch).await.unwrap();
    model.block(9, &fresh[..20], &older);
    model.block(10, &fresh[20..], &spent_same_window);
    assert_eq!(store.coin_counts().await.unwrap(), (280, 77));
    assert_eq!(store.coin_counts().await.unwrap(), model.counts());

    // A batch that is dropped changes nothing.
    let mut batch = store.begin().await.unwrap();
    store.rollback_to_in(&mut batch, 2).await.unwrap();
    drop(batch);
    assert_eq!(store.coin_counts().await.unwrap(), model.counts());

    store.rollback_to(4).await.unwrap();
    model.rollback(4);
    assert_eq!(store.coin_counts().await.unwrap(), (120, 30));
    assert_eq!(store.coin_counts().await.unwrap(), model.counts());
    drop(store);
    let store = RocksDbStore::open(&path).await.unwrap();
    assert_eq!(store.coin_counts().await.unwrap(), model.counts());
    assert_lists_match(&store, &model, 4).await;
}

#[tokio::test]
async fn the_coin_list_pages_every_order_with_coin_id_ties() {
    let dir = tempfile::tempdir().unwrap();
    let store = RocksDbStore::open(&dir.path().join("rocks")).await.unwrap();
    let model = seeded(&store).await;
    assert_lists_match(&store, &model, 8).await;

    // Ties fall in coin-id order, and the descending page is the ascending one reversed.
    let asc = store
        .coin_list(&request(CoinListSort::Amount, SortDirection::Asc, None), 8)
        .await
        .unwrap()
        .1;
    for pair in asc.windows(2) {
        assert!(
            (pair[0].coin.amount, pair[0].coin.name().bytes())
                < (pair[1].coin.amount, pair[1].coin.name().bytes())
        );
    }
    let mut all_desc = request(CoinListSort::Amount, SortDirection::Desc, None);
    all_desc.offset = 40;
    let desc = store.coin_list(&all_desc, 8).await.unwrap().1;
    assert_eq!(desc.len(), 200);
    assert!(
        (desc[0].coin.amount, desc[0].coin.name().bytes())
            > (desc[1].coin.amount, desc[1].coin.name().bytes())
    );

    for bad in [
        CoinListRequest {
            limit: 201,
            ..request(CoinListSort::CoinId, SortDirection::Asc, None)
        },
        CoinListRequest {
            limit: 0,
            ..request(CoinListSort::CoinId, SortDirection::Asc, None)
        },
        CoinListRequest {
            offset: 20_001,
            ..request(CoinListSort::CoinId, SortDirection::Asc, None)
        },
        CoinListRequest {
            search: Some("abc".into()),
            ..request(CoinListSort::CoinId, SortDirection::Asc, None)
        },
    ] {
        assert!(store.coin_list(&bad, 8).await.is_err(), "{bad:?}");
    }
}

#[tokio::test]
async fn a_search_matches_the_start_of_coin_ids_and_puzzle_hashes() {
    let dir = tempfile::tempdir().unwrap();
    let store = RocksDbStore::open(&dir.path().join("rocks")).await.unwrap();
    let model = seeded(&store).await;
    let some_coin = Bytes32::from(*model.0.keys().nth(17).unwrap());
    let id_hex = hex(&some_coin);
    // Puzzle hashes start 0x1fab…, 0x3eab… and so on: one prefix selects a seventh of the coins.
    let puzzle_hex = hex(&coin(1).coin.puzzle_hash);
    for search in [
        id_hex.clone(),
        id_hex[..8].to_owned(),
        id_hex[..9].to_owned(),
        puzzle_hex.clone(),
        puzzle_hex[..8].to_owned(),
        "ffffffff".to_owned(),
    ] {
        for sort_by in SORTS {
            for sort_dir in [SortDirection::Asc, SortDirection::Desc] {
                for spent in [None, Some(true), Some(false)] {
                    for (offset, limit) in [(0, 200), (3, 4), (30, 10)] {
                        let mut req = request(sort_by, sort_dir, spent);
                        (req.offset, req.limit, req.search) = (offset, limit, Some(search.clone()));
                        let got = store.coin_list(&req, 8).await.unwrap();
                        assert_eq!(got, model.list(&req), "{req:?}");
                    }
                }
            }
        }
    }
    let mut by_id = request(CoinListSort::CoinId, SortDirection::Asc, None);
    by_id.search = Some(id_hex);
    let (total, found) = store.coin_list(&by_id, 8).await.unwrap();
    assert_eq!((total, found.len()), (1, 1));
    assert_eq!(found[0].coin.name(), some_coin);
    let mut by_puzzle = request(CoinListSort::CoinId, SortDirection::Asc, Some(false));
    by_puzzle.search = Some(puzzle_hex[..8].to_owned());
    let (total, found) = store.coin_list(&by_puzzle, 8).await.unwrap();
    assert!(total > 20 && total as usize == found.len());
    assert!(
        found
            .iter()
            .all(|r| !r.spent && r.coin.puzzle_hash == coin(1).coin.puzzle_hash)
    );
}

#[tokio::test]
async fn the_summary_reads_the_same_totals_from_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let store = RocksDbStore::open(&dir.path().join("rocks")).await.unwrap();
    let model = seeded(&store).await;
    for n in 0..7 {
        let ph = coin(n).coin.puzzle_hash;
        let mine: Vec<_> = model
            .0
            .values()
            .filter(|r| r.coin.puzzle_hash == ph)
            .collect();
        let summary = store.coin_summary(&ph, 8).await.unwrap();
        let sum = |spent: bool| -> u128 {
            mine.iter()
                .filter(|r| r.spent == spent)
                .map(|r| u128::from(r.coin.amount))
                .sum()
        };
        assert_eq!(summary.balance, sum(false).to_string());
        assert_eq!(summary.spent, sum(true).to_string());
        assert_eq!(summary.received, (sum(false) + sum(true)).to_string());
        assert_eq!(summary.coin_count, mine.len() as u64);
        assert_eq!(
            summary.unspent_count,
            mine.iter().filter(|r| !r.spent).count() as u64
        );
        assert_eq!(summary.first_seen, mine.iter().map(|r| r.timestamp).min());
        assert_eq!(
            summary.last_received,
            mine.iter().map(|r| r.timestamp).max()
        );
        assert_eq!(
            summary.last_activity_height,
            mine.iter()
                .map(|r| r.confirmed_block_index.max(r.spent_block_index))
                .max()
        );
    }
    let nobody = store
        .coin_summary(&Bytes32::from([9; 32]), 8)
        .await
        .unwrap();
    assert_eq!((nobody.coin_count, nobody.first_seen), (0, None));
}

fn header_at(
    records: &[dg_xch_core::blockchain::block_record::BlockRecord],
    height: u32,
) -> Bytes32 {
    records
        .iter()
        .find(|r| r.height == height)
        .unwrap()
        .header_hash
}

fn metrics(compact_blocks: u64, uncompact_blocks: u64, hint_count: u64) -> BlockCountMetrics {
    BlockCountMetrics {
        compact_blocks,
        uncompact_blocks,
        hint_count,
    }
}

// The fixture block at 5,000,000 carries a bulky signage-point proof; the one at 5,000,004
// is fully compact.
async fn seeded_blocks(
    store: &RocksDbStore,
) -> Vec<dg_xch_core::blockchain::block_record::BlockRecord> {
    let records = fixtures::load_records();
    store.add_block_records(&records).await.unwrap();
    let bulky = fixtures::load_full_block(5_000_000);
    let compact = fixtures::load_full_block(5_000_004);
    assert!(!bulky.is_fully_compactified() && compact.is_fully_compactified());
    let mut batch = store.begin().await.unwrap();
    store
        .append_many(&mut batch, &[bulky, compact])
        .await
        .unwrap();
    store.commit(batch).await.unwrap();
    records
}

#[tokio::test]
async fn block_and_hint_counts_follow_bodies_the_main_chain_and_reorgs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rocks");
    let store = RocksDbStore::open(&path).await.unwrap();
    assert_eq!(store.block_count_metrics().await.unwrap(), metrics(0, 0, 0));
    let records = seeded_blocks(&store).await;
    // Bodies off the main chain are not counted.
    assert_eq!(store.block_count_metrics().await.unwrap(), metrics(0, 0, 0));
    store
        .set_peak(&header_at(&records, 5_000_003))
        .await
        .unwrap();
    assert_eq!(store.block_count_metrics().await.unwrap(), metrics(0, 1, 0));
    store
        .set_peak(&header_at(&records, 5_000_006))
        .await
        .unwrap();
    assert_eq!(store.block_count_metrics().await.unwrap(), metrics(1, 1, 0));

    // A compact proof replaces the bulky one: the block changes class, not count.
    let mut compacted = fixtures::load_full_block(5_000_000);
    let proof = compacted.challenge_chain_sp_proof.as_mut().unwrap();
    (proof.witness_type, proof.normalized_to_identity) = (0, true);
    assert!(compacted.is_fully_compactified());
    let mut batch = store.begin().await.unwrap();
    store
        .append_many(&mut batch, std::slice::from_ref(&compacted))
        .await
        .unwrap();
    store.commit(batch).await.unwrap();
    assert_eq!(store.block_count_metrics().await.unwrap(), metrics(2, 0, 0));
    // Writing the same body again changes nothing.
    let mut batch = store.begin().await.unwrap();
    store.append_many(&mut batch, &[compacted]).await.unwrap();
    store.commit(batch).await.unwrap();
    assert_eq!(store.block_count_metrics().await.unwrap(), metrics(2, 0, 0));

    // A reorg below a counted block takes it off the main chain, and back on.
    store
        .set_peak(&header_at(&records, 5_000_002))
        .await
        .unwrap();
    assert_eq!(store.block_count_metrics().await.unwrap(), metrics(1, 0, 0));
    let savepoint = store.savepoint().await.unwrap();
    store
        .set_peak(&header_at(&records, 5_000_010))
        .await
        .unwrap();
    assert_eq!(store.block_count_metrics().await.unwrap(), metrics(2, 0, 0));
    store.rollback(savepoint).await.unwrap();
    assert_eq!(store.block_count_metrics().await.unwrap(), metrics(1, 0, 0));

    #[cfg(feature = "hint")]
    {
        let pair = |hint: u8, id: u8| (Bytes32::from([hint; 32]), Bytes32::from([id; 32]));
        store
            .apply_hints(&[pair(1, 1), pair(1, 2), pair(1, 1)])
            .await
            .unwrap();
        assert_eq!(store.block_count_metrics().await.unwrap().hint_count, 2);
        store.apply_hints(&[pair(1, 2), pair(2, 2)]).await.unwrap();
        assert_eq!(store.block_count_metrics().await.unwrap().hint_count, 3);
    }
    let before = store.block_count_metrics().await.unwrap();
    drop(store);
    let store = RocksDbStore::open(&path).await.unwrap();
    assert_eq!(store.block_count_metrics().await.unwrap(), before);
}

const SCHEMA_2_FAMILIES: [&str; 8] = [
    "default", "coin", "height", "puzzle", "parent", "hint", "block", "body",
];

// Take a database back to what the previous schema wrote: no amount family, no counters,
// no proof-form markers.
fn downgrade(path: &std::path::Path) {
    let mut all = SCHEMA_2_FAMILIES.to_vec();
    all.push("amount");
    let mut db = rocksdb::DB::open_cf(&rocksdb::Options::default(), path, all).unwrap();
    db.drop_cf("amount").unwrap();
    for key in ["!coins", "!blocks", "!hints", "!coin-build", "!block-scan"] {
        db.delete(key).unwrap();
    }
    let blocks = db.cf_handle("block").unwrap();
    let markers: Vec<_> = db
        .prefix_iterator_cf(blocks, b"u")
        .map(|entry| entry.unwrap().0)
        .take_while(|key| key[0] == b'u')
        .collect();
    assert!(!markers.is_empty());
    for key in markers {
        db.delete_cf(blocks, key).unwrap();
    }
    db.put("!schema", "2").unwrap();
    db.flush().unwrap();
}

async fn built(store: &RocksDbStore) {
    for _ in 0..600 {
        if store.coin_counts().await.is_ok() && store.block_count_metrics().await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the schema upgrade did not finish");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_schema_2_database_is_upgraded_in_place_while_blocks_keep_arriving() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rocks");
    let store = RocksDbStore::open(&path).await.unwrap();
    let mut model = seeded(&store).await;
    // Enough coins for the background pass to take several chunks.
    let bulk: Vec<_> = (10_000..75_000).map(coin).collect();
    apply(&store, &mut model, 9, &bulk, &[]).await;
    let records = seeded_blocks(&store).await;
    store
        .set_peak(&header_at(&records, 5_000_006))
        .await
        .unwrap();
    #[cfg(feature = "hint")]
    store
        .apply_hints(&[(Bytes32::from([1; 32]), Bytes32::from([2; 32]))])
        .await
        .unwrap();
    let expected_blocks = store.block_count_metrics().await.unwrap();
    assert_eq!(
        (
            expected_blocks.compact_blocks,
            expected_blocks.uncompact_blocks
        ),
        (1, 1)
    );
    drop(store);
    downgrade(&path);

    let store = RocksDbStore::open(&path).await.unwrap();
    // Writes land while the pass is running: coins on both sides of wherever it has got to,
    // a spend of old coins, and a rollback.
    let late: Vec<_> = (80_000..80_400).map(coin).collect();
    let spent = ids(&bulk[..300]);
    apply(&store, &mut model, 10, &late[..200], &spent).await;
    apply(&store, &mut model, 11, &late[200..], &ids(&late[..50])).await;
    store.rollback_to(10).await.unwrap();
    model.rollback(10);
    store
        .set_peak(&header_at(&records, 5_000_003))
        .await
        .unwrap();
    built(&store).await;
    assert_eq!(store.coin_counts().await.unwrap(), model.counts());
    assert_eq!(
        store.block_count_metrics().await.unwrap(),
        metrics(0, 1, expected_blocks.hint_count)
    );
    for sort_dir in [SortDirection::Asc, SortDirection::Desc] {
        for spent in [None, Some(true), Some(false)] {
            let mut req = request(CoinListSort::Amount, sort_dir, spent);
            req.offset = 150;
            assert_eq!(
                store.coin_list(&req, 10).await.unwrap(),
                model.list(&req),
                "{req:?}"
            );
        }
    }
    // The amount index holds exactly one entry for each coin.
    let (mut seen, mut req) = (
        0u64,
        request(CoinListSort::Amount, SortDirection::Asc, None),
    );
    loop {
        let (total, page) = store.coin_list(&req, 10).await.unwrap();
        assert_eq!(total, model.counts().0);
        seen += page.len() as u64;
        if page.len() < 200 || req.offset == CoinListRequest::MAX_OFFSET {
            break;
        }
        req.offset += 200;
    }
    assert_eq!(seen, 20_200);

    // The upgrade is not repeated, and the finished database opens as the current schema.
    drop(store);
    let store = RocksDbStore::open(&path).await.unwrap();
    assert_eq!(store.coin_counts().await.unwrap(), model.counts());
    store
        .set_peak(&header_at(&records, 5_000_006))
        .await
        .unwrap();
    assert_eq!(
        store.block_count_metrics().await.unwrap(),
        metrics(1, 1, expected_blocks.hint_count)
    );
}

#[tokio::test]
async fn an_unfinished_upgrade_gives_no_partial_answer() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rocks");
    let store = RocksDbStore::open(&path).await.unwrap();
    seeded(&store).await;
    drop(store);
    // An upgrade that stopped before its first chunk.
    let db = rocksdb::DB::open_cf(
        &rocksdb::Options::default(),
        &path,
        SCHEMA_2_FAMILIES.iter().copied().chain(["amount"]),
    )
    .unwrap();
    db.put("!coins", [0u8; 16]).unwrap();
    db.put("!coin-build", []).unwrap();
    db.put("!block-scan", 0u32.to_be_bytes()).unwrap();
    drop(db);
    // A current-thread runtime does not run the background pass until this task yields.
    let store = RocksDbStore::open(&path).await.unwrap();
    let error = store.coin_counts().await.unwrap_err().to_string();
    assert!(error.contains("still being built"), "{error}");
    let listed = store
        .coin_list(&request(CoinListSort::Amount, SortDirection::Asc, None), 8)
        .await;
    assert!(listed.is_err());
}
