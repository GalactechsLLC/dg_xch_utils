use super::*;
use crate::{BlockStore, CoinStore};

#[test]
fn only_an_on_demand_rollback_can_skip_indexes_on_a_failed_space_check() {
    let no_space = || StoreError::Io(std::io::ErrorKind::StorageFull.into());
    for mode in [SchemaMode::All, SchemaMode::SingleIndex] {
        assert!(
            mode.preflight_error(no_space())
                .unwrap_err()
                .is_storage_full()
        );
    }
    let mode = SchemaMode::BeforeRollback;
    assert!(!mode.preflight_error(no_space()).unwrap());
    assert!(
        !mode
            .preflight_error(StoreError::Io(std::io::ErrorKind::PermissionDenied.into()))
            .unwrap()
    );
    assert!(
        mode.preflight_error(StoreError::Backend(sqlx::Error::RowNotFound))
            .is_err()
    );
}

async fn deferred(store: &SqliteStore) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT name FROM sqlite_schema WHERE type='index' AND (name LIKE 'coin_record_%' OR name='coin_hint_coin_name') ORDER BY name"
    ).fetch_all(&store.read).await.unwrap()
}

// A database created before the rollback indexes were made at open: it holds coins and has
// neither index, so reopening it does not create them.
async fn as_older_database(store: &SqliteStore) {
    let mut conn = store.maintenance_options.connect().await.unwrap();
    sqlx::raw_sql(
        "DROP INDEX coin_record_confirmed_index; DROP INDEX coin_record_spent_index; \
         INSERT INTO coin_record VALUES (zeroblob(32), 1, 0, 0, zeroblob(32), zeroblob(32), \
         zeroblob(8), 0)",
    )
    .execute(&mut conn)
    .await
    .unwrap();
}

#[tokio::test]
async fn a_new_database_has_the_rollback_indexes_and_shedding_keeps_them() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("new.db")).await.unwrap();
    let reorg = ["coin_record_confirmed_index", "coin_record_spent_index"];
    assert_eq!(deferred(&store).await, reorg);
    store.shed_service_indexes().await.unwrap();
    assert_eq!(deferred(&store).await, reorg);
    // Nothing to build, so the reorg path's request does no schema work.
    let before = store.telemetry.schema_statements.load(Ordering::Relaxed);
    store.ensure_reorg_indexes().await.unwrap();
    assert_eq!(
        store.telemetry.schema_statements.load(Ordering::Relaxed),
        before
    );
}

#[tokio::test]
async fn deferred_indexes_resume_one_at_a_time_without_repeating_completed_work() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("resume.db");
    {
        let store = SqliteStore::open(&path).await.unwrap();
        as_older_database(&store).await;
        assert!(store.build_index_step(SqliteIndexes::Off).await.unwrap());
        assert!(deferred(&store).await.is_empty());
        assert!(!store.build_index_step(SqliteIndexes::Reorg).await.unwrap());
        assert_eq!(deferred(&store).await, ["coin_record_confirmed_index"]);
        // The regular writer is available before the next step.
        let batch = store.begin().await.unwrap();
        store.commit(batch).await.unwrap();
    }
    let store = Arc::new(SqliteStore::open(&path).await.unwrap());
    assert!(store.build_index_step(SqliteIndexes::Reorg).await.unwrap());
    assert_eq!(
        deferred(&store).await,
        ["coin_record_confirmed_index", "coin_record_spent_index"]
    );
    assert!(store.build_index_step(SqliteIndexes::Reorg).await.unwrap());
    assert_eq!(store.telemetry.schema_statements.load(Ordering::Relaxed), 1);
    store.shed_service_indexes().await.unwrap();
    assert_eq!(deferred(&store).await.len(), 2);
}

#[cfg(feature = "coin-index")]
#[tokio::test]
async fn basic_keeps_service_indexes_and_full_adds_only_paging_indexes() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("tiers.db"))
        .await
        .unwrap();
    // The two rollback indexes exist from the first open.
    let mut count = deferred(&store).await.len();
    assert_eq!(count, 2);
    loop {
        let done = store.build_index_step(SqliteIndexes::Basic).await.unwrap();
        count += 1;
        assert_eq!(deferred(&store).await.len(), count);
        if done {
            break;
        }
        assert!(count < 6);
    }
    let basic = deferred(&store).await;
    assert_eq!(basic.len(), 5 + usize::from(cfg!(feature = "hint")));
    for name in [
        "coin_record_puzzle_hash",
        "coin_record_coin_parent",
        "coin_record_unspent_by_ph",
    ] {
        assert!(basic.iter().any(|s| s == name));
    }
    #[cfg(feature = "hint")]
    assert!(basic.iter().any(|s| s == "coin_hint_coin_name"));
    for i in 1..=3 {
        assert_eq!(
            store.build_index_step(SqliteIndexes::Full).await.unwrap(),
            i == 3
        );
        assert_eq!(deferred(&store).await.len(), count + i);
    }
    let all = deferred(&store).await;
    for name in [
        "coin_record_history_page",
        "coin_record_parent_page",
        "coin_record_summary_cursor",
    ] {
        assert!(all.iter().any(|s| s == name));
    }
    for profile in [
        SqliteIndexes::Off,
        SqliteIndexes::Reorg,
        SqliteIndexes::Basic,
    ] {
        assert!(store.build_index_step(profile).await.unwrap());
        assert_eq!(deferred(&store).await, all);
    }
}

#[tokio::test]
async fn sqlite_full_is_recognized_without_matching_error_text() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&dir.path().join("full.db"))
        .await
        .unwrap();
    let mut conn = store.maintenance_options.connect().await.unwrap();
    sqlx::query("PRAGMA max_page_count=1")
        .execute(&mut conn)
        .await
        .unwrap();
    let error = sqlx::query("CREATE TABLE too_large AS SELECT zeroblob(1048576) AS data")
        .execute(&mut conn)
        .await
        .unwrap_err();
    assert!(StoreError::Backend(error).is_storage_full());
}

#[tokio::test]
async fn maintenance_has_an_isolated_disk_backed_sort_profile() {
    let directory = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&directory.path().join("chain.db"))
        .await
        .unwrap();
    let mut maintenance = store.maintenance_options.connect().await.unwrap();
    for (pragma, expected) in [
        ("PRAGMA temp_store", 1i64),
        ("PRAGMA cache_size", -16384),
        ("PRAGMA mmap_size", 0),
        ("PRAGMA threads", crate::sqlite::index_sort_threads() as i64),
    ] {
        let value: i64 = sqlx::query_scalar(pragma)
            .fetch_one(&mut maintenance)
            .await
            .unwrap();
        assert_eq!(value, expected, "{pragma}");
    }
    as_older_database(&store).await;
    store.build_indexes().await.unwrap();
    assert_eq!(store.writer_cache_size().await.unwrap(), -262_144);
    assert_eq!(store.telemetry.schema_active.load(Ordering::Relaxed), 0);
    assert!(store.telemetry.schema_statements.load(Ordering::Relaxed) >= 2);
    store.ensure_reorg_indexes().await.unwrap();
}

#[tokio::test]
async fn cancelled_schema_work_releases_the_writer_and_can_retry() {
    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(
        SqliteStore::open(&directory.path().join("chain.db"))
            .await
            .unwrap(),
    );
    let worker = store.clone();
    let task = tokio::spawn(async move {
        worker.run_schema("CREATE TABLE cancelled_copy AS WITH RECURSIVE counter(value) AS (VALUES(0) UNION ALL SELECT value+1 FROM counter WHERE value < 1000000000) SELECT value FROM counter".into()).await
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while store.telemetry.schema_vm_steps.load(Ordering::Relaxed) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while store.telemetry.schema_active.load(Ordering::Relaxed) != 0 {
            tokio::task::yield_now().await;
        }
        store.build_indexes().await.unwrap();
        let batch = store.begin().await.unwrap();
        store.commit(batch).await.unwrap();
    })
    .await
    .unwrap();
    assert_eq!(store.telemetry.schema_errors.load(Ordering::Relaxed), 1);
    let exists: i64 =
        sqlx::query_scalar("SELECT count(*) FROM sqlite_master WHERE name = 'cancelled_copy'")
            .fetch_one(&mut *store.writer.lock().await)
            .await
            .unwrap();
    assert_eq!(exists, 0);
}

#[tokio::test]
async fn failed_schema_work_preserves_the_regular_writer() {
    let directory = tempfile::tempdir().unwrap();
    let store = SqliteStore::open(&directory.path().join("chain.db"))
        .await
        .unwrap();
    assert!(store.run_schema("CREATE INDEX IF NOT EXISTS coin_record_confirmed_index ON coin_record(confirmed_index); CREATE INDEX bad ON missing_table(no_column)".into()).await.is_err());
    assert_eq!(store.telemetry.schema_active.load(Ordering::Relaxed), 0);
    assert_eq!(store.writer_cache_size().await.unwrap(), -262_144);
    store.build_indexes().await.unwrap();
}
