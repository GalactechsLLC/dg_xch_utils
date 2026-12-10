use super::{RECORD_LOOKUP_BATCH, record_lookup_query};
use crate::sqlite::SqliteStore;
use dg_xch_core::blockchain::sized_bytes::Bytes32;
use sqlx::Row;

#[tokio::test]
async fn block_lookup_batch_uses_primary_key_with_and_without_statistics() {
    let directory = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&directory.path().join("blocks.sqlite"))
        .await
        .unwrap();
    let mut writer = store.writer.lock().await;
    for analyze in [false, true] {
        if analyze {
            sqlx::query(
                "WITH RECURSIVE sequence(value) AS (VALUES(1) UNION ALL \
                 SELECT value + 1 FROM sequence WHERE value < 1000) \
                 INSERT INTO block_record (header_hash, prev_hash, height, weight, \
                 total_iters, is_transaction_block, record) \
                 SELECT randomblob(32), zeroblob(32), value, zeroblob(16), \
                 zeroblob(16), 0, zeroblob(64) FROM sequence",
            )
            .execute(&mut *writer)
            .await
            .unwrap();
            sqlx::query("ANALYZE").execute(&mut *writer).await.unwrap();
        }
        for size in [1, 17, RECORD_LOOKUP_BATCH] {
            let hashes = vec![Bytes32::from([7; 32]); size];
            let query = record_lookup_query(&hashes);
            let sql = format!("EXPLAIN QUERY PLAN {}", query.sql().as_str());
            let mut explain = sqlx::query(sqlx::AssertSqlSafe(sql));
            for (ordinal, hash) in hashes.iter().enumerate() {
                explain = explain.bind(ordinal as i64).bind(*hash);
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
                    .any(|detail| detail.contains("SEARCH records USING PRIMARY KEY")),
                "{plan:?}"
            );
            assert!(
                !plan.iter().any(|detail| detail.contains("SCAN records")),
                "{plan:?}"
            );
        }
    }
}
