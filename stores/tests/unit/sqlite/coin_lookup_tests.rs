use super::{COIN_LOOKUP_BATCH, coin_lookup_query};
use crate::sqlite::SqliteStore;
use dg_xch_core::blockchain::sized_bytes::Bytes32;
use sqlx::{Connection, Row};

#[cfg(feature = "coin-index")]
#[tokio::test]
async fn rollback_states_match_before_and_after_index_creation() {
    use crate::CoinStore;
    use dg_xch_core::blockchain::coin::Coin;
    use dg_xch_core::blockchain::coin_record::CoinRecord;
    use std::sync::Arc;

    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(
        SqliteStore::open(&directory.path().join("rollback.sqlite"))
            .await
            .unwrap(),
    );
    let coin = |tag: u8| CoinRecord {
        coin: Coin {
            parent_coin_info: Bytes32::from([tag; 32]),
            puzzle_hash: Bytes32::from([9; 32]),
            amount: u64::from(tag),
        },
        confirmed_block_index: 0,
        spent_block_index: 0,
        coinbase: tag == 5,
        timestamp: 0,
        spent: false,
    };
    let [old, at_fork, ephemeral, both, added, later, spent_at_fork] =
        [1, 2, 3, 4, 5, 6, 7].map(coin);
    let blocks = [
        (9, vec![old, spent_at_fork], vec![]),
        (10, vec![at_fork], vec![spent_at_fork.coin.name()]),
        (
            11,
            vec![ephemeral],
            vec![at_fork.coin.name(), ephemeral.coin.name()],
        ),
        (12, vec![both], vec![]),
        (13, vec![added], vec![old.coin.name(), both.coin.name()]),
        (14, vec![later], vec![]),
    ];
    for (height, additions, removals) in blocks {
        store
            .apply_block(height, u64::from(height) * 10, &additions, &removals)
            .await
            .unwrap();
    }
    // The span excludes the fork and includes the peak. Additions take priority
    // over spends in the same block and in later blocks of the abandoned branch.
    let expected = [
        CoinRecord {
            spent_block_index: 11,
            spent: true,
            ..ephemeral
        },
        CoinRecord {
            confirmed_block_index: 10,
            timestamp: 100,
            ..at_fork
        },
        CoinRecord {
            spent_block_index: 13,
            spent: true,
            ..both
        },
        added,
        CoinRecord {
            confirmed_block_index: 9,
            timestamp: 90,
            ..old
        },
    ];
    // A new database has both rollback indexes. Drop them to stand in for an older one.
    {
        use sqlx::ConnectOptions;
        let mut connection = store.maintenance_options.connect().await.unwrap();
        sqlx::raw_sql("DROP INDEX coin_record_confirmed_index; DROP INDEX coin_record_spent_index")
            .execute(&mut connection)
            .await
            .unwrap();
    }
    for indexed in [false, true] {
        if indexed {
            store.ensure_reorg_indexes().await.unwrap();
        }
        assert_eq!(
            store.rolled_back_coin_states(10, 13).await.unwrap(),
            expected
        );
        assert!(
            store
                .rolled_back_coin_states(10, 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .rolled_back_coin_states(12, 10)
                .await
                .unwrap()
                .is_empty()
        );

        // DDL runs on a separate connection. Prepare the plan on a fresh connection
        // so EXPLAIN cannot return a cached plan from before the schema change.
        use sqlx::ConnectOptions;
        let mut connection = store.maintenance_options.connect().await.unwrap();
        let explain = format!("EXPLAIN QUERY PLAN {}", super::ROLLED_BACK_COINS);
        let plan: Vec<String> = sqlx::query(sqlx::AssertSqlSafe(explain))
            .bind(11_i64)
            .bind(13_i64)
            .fetch_all(&mut connection)
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.get("detail"))
            .collect();
        let scans = plan
            .iter()
            .filter(|line| line.contains("SCAN coin_record"))
            .count();
        if indexed {
            assert_eq!(scans, 0, "{plan:?}");
            for index in ["coin_record_confirmed_index", "coin_record_spent_index"] {
                assert!(plan.iter().any(|line| line.contains(index)), "{plan:?}");
            }
        } else {
            assert_eq!(scans, 1, "{plan:?}");
        }
    }
}

#[tokio::test]
async fn batched_lookup_uses_primary_key_with_and_without_statistics() {
    let directory = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&directory.path().join("plan.sqlite"))
        .await
        .unwrap();
    let mut writer = store.writer.lock().await;
    for analyze in [false, true] {
        if analyze {
            sqlx::query(
                "WITH RECURSIVE sequence(value) AS (VALUES(1) UNION ALL \
                 SELECT value + 1 FROM sequence WHERE value < 1000) \
                 INSERT INTO coin_record (coin_name, confirmed_index, spent_index, coinbase, \
                 puzzle_hash, coin_parent, amount, timestamp) \
                 SELECT randomblob(32), 1, 0, 0, zeroblob(32), zeroblob(32), zeroblob(8), 1 FROM sequence",
            )
            .execute(&mut *writer)
            .await
            .unwrap();
            sqlx::query("ANALYZE").execute(&mut *writer).await.unwrap();
        }
        for size in [1, 17, COIN_LOOKUP_BATCH] {
            let names = vec![Bytes32::from([7; 32]); size];
            let query = coin_lookup_query(&names);
            let sql = format!("EXPLAIN QUERY PLAN {}", query.sql().as_str());
            // The builder emits fixed SQL and bind placeholders, never interpolated values.
            let mut explain = sqlx::query(sqlx::AssertSqlSafe(sql));
            for (ordinal, name) in names.iter().enumerate() {
                explain = explain.bind(ordinal as i64).bind(*name);
            }
            let plan: Vec<String> = explain
                .fetch_all(&mut *writer)
                .await
                .unwrap()
                .into_iter()
                .map(|row| row.get("detail"))
                .collect();
            assert!(
                plan.iter()
                    .any(|detail| detail.contains("SEARCH coins USING PRIMARY KEY")),
                "{plan:?}"
            );
            assert!(
                !plan.iter().any(|detail| detail.contains("SCAN coins")),
                "{plan:?}"
            );
        }
    }
}

#[tokio::test]
async fn memory_statement_journal_rolls_back_only_the_failed_statement() {
    let directory = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&directory.path().join("statement.sqlite"))
        .await
        .unwrap();
    let mut writer = store.writer.lock().await;
    sqlx::query("CREATE TABLE statement_atomicity (id INTEGER PRIMARY KEY, payload BLOB NOT NULL)")
        .execute(&mut *writer)
        .await
        .unwrap();
    sqlx::query(
        "WITH RECURSIVE sequence(value) AS (VALUES(1) UNION ALL \
         SELECT value + 1 FROM sequence WHERE value < 512) \
         INSERT INTO statement_atomicity SELECT value, zeroblob(4096) FROM sequence",
    )
    .execute(&mut *writer)
    .await
    .unwrap();
    let mut transaction = writer.begin().await.unwrap();
    sqlx::query("INSERT INTO statement_atomicity VALUES (513, zeroblob(16))")
        .execute(&mut *transaction)
        .await
        .unwrap();
    let result = sqlx::query(
        "UPDATE statement_atomicity SET payload = \
         CASE WHEN id = 512 THEN NULL ELSE zeroblob(8192) END WHERE id <= 512",
    )
    .execute(&mut *transaction)
    .await;
    assert!(result.is_err());
    let lengths: i64 = sqlx::query_scalar("SELECT sum(length(payload)) FROM statement_atomicity")
        .fetch_one(&mut *transaction)
        .await
        .unwrap();
    assert_eq!(lengths, 512 * 4096 + 16);
    transaction.commit().await.unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM statement_atomicity")
        .fetch_one(&mut *writer)
        .await
        .unwrap();
    assert_eq!(count, 513);
}

#[tokio::test]
async fn sqlite_connections_use_memory_temp_storage_and_keep_wal_normal() {
    let directory = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&directory.path().join("temp.sqlite"))
        .await
        .unwrap();
    let mut writer = store.writer.lock().await;
    let mut reader = store.read.acquire().await.unwrap();
    for connection in [&mut *writer, &mut *reader] {
        let temp_store: i64 = sqlx::query_scalar("PRAGMA temp_store")
            .fetch_one(&mut *connection)
            .await
            .unwrap();
        assert_eq!(temp_store, 2);
        let journal: String = sqlx::query_scalar("PRAGMA journal_mode")
            .fetch_one(&mut *connection)
            .await
            .unwrap();
        assert_eq!(journal, "wal");
        let synchronous: i64 = sqlx::query_scalar("PRAGMA synchronous")
            .fetch_one(&mut *connection)
            .await
            .unwrap();
        assert_eq!(synchronous, 1);
    }
}

// A reorg two blocks deep stalled mainnet nodes for hours: the spent index was entered at its
// first entry and walked to the fork height. Both statements must seek with the bound height.
#[tokio::test]
async fn rollback_statements_seek_the_spent_index_at_the_fork_height() {
    use sqlx::ConnectOptions;
    let directory = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&directory.path().join("seek.sqlite"))
        .await
        .unwrap();
    let mut connection = store.maintenance_options.connect().await.unwrap();
    #[cfg(feature = "coin-index")]
    let statements = [super::ROLLED_BACK_COINS, super::UNSPEND_ABOVE];
    #[cfg(not(feature = "coin-index"))]
    let statements = [super::UNSPEND_ABOVE];
    for sql in statements {
        let program = sqlx::query(sqlx::AssertSqlSafe(format!("EXPLAIN {sql}")))
            .fetch_all(&mut connection)
            .await
            .unwrap();
        let step = |row: &sqlx::sqlite::SqliteRow| {
            (
                row.get::<String, _>("opcode"),
                row.get::<i64, _>("p1"),
                row.get::<i64, _>("p2"),
                row.get::<i64, _>("p3"),
            )
        };
        let steps: Vec<_> = program.iter().map(step).collect();
        let root: i64 = sqlx::query_scalar(
            "SELECT rootpage FROM sqlite_schema WHERE name = 'coin_record_spent_index'",
        )
        .fetch_one(&mut connection)
        .await
        .unwrap();
        // One cursor can be reopened on several indexes, so follow what each is open on and
        // what last wrote each register.
        let mut open = std::collections::HashMap::new();
        let mut written = std::collections::HashMap::new();
        let mut seeks = 0;
        for (opcode, p1, p2, p3) in &steps {
            if opcode.contains("Open") || opcode == "ReopenIdx" {
                open.insert(*p1, *p2);
            } else if opcode == "Variable" || opcode == "Integer" {
                written.insert(*p2, opcode.as_str());
            } else if opcode.starts_with("Seek") && open.get(p1) == Some(&root) {
                seeks += 1;
                assert_eq!(
                    written.get(p3),
                    Some(&"Variable"),
                    "the spent index seek does not start at the fork height: {sql}"
                );
            }
        }
        assert!(seeks > 0, "the spent index is not used by: {sql}");
    }
}
