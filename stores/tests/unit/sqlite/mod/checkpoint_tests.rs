use super::*;
use crate::{BlockStore, SqliteStore};
use sqlx::{ConnectOptions, Connection};

fn outcome(log: i64, checkpointed: i64) -> Option<CheckpointOutcome> {
    Some(CheckpointOutcome {
        busy: 0,
        log,
        checkpointed,
    })
}

#[test]
fn write_activity_retriggers_after_reuse_and_coalesces_notifications() {
    let now = Instant::now();
    let mut schedule = Schedule::new(now);
    assert_eq!(schedule.reason(now, 1000, 4120, 100, false, 0), None);
    assert_eq!(
        schedule.reason(now + MIN_PASS_INTERVAL, 1000, 4120, 100, false, 0),
        Some("write_budget")
    );
    schedule.writes_at_pass = 1000;
    schedule.last_pass = now + MIN_PASS_INTERVAL;
    schedule.observe(schedule.last_pass, outcome(1000, 1000));
    assert_eq!(
        schedule.reason(now + Duration::from_secs(1), 1000, 4120, 100, false, 0),
        None
    );
    assert_eq!(
        schedule.reason(now + Duration::from_secs(1), 1001, 4120, 100, false, 0),
        Some("write_budget")
    );
}

#[test]
fn periodic_probe_covers_startup_and_unsampled_writes() {
    let now = Instant::now();
    let schedule = Schedule::new(now);
    assert_eq!(
        schedule.reason(now + Duration::from_secs(1), 0, 4120, 100, false, 0),
        None
    );
    assert_eq!(
        schedule.reason(now + BULK_INTERVAL, 0, 4120, 100, false, 0),
        Some("interval")
    );
    assert_eq!(
        schedule.reason(now + Duration::from_secs(1), 0, 4120, 100, true, 0),
        Some("interval")
    );
}

#[test]
fn stalled_backlog_requires_time_size_and_spaced_escalation() {
    let now = Instant::now();
    let mut schedule = Schedule::new(now);
    schedule.observe(now, outcome(100, 10));
    assert!(!schedule.may_escalate(now, 4120, 100));
    assert_eq!(
        schedule.reason(now + RETRY_INTERVAL, 0, 4120, 100, false, 0),
        Some("backlog")
    );
    let later = now + STALL_INTERVAL;
    assert!(schedule.may_escalate(later, 4120, 100));
    assert!(!schedule.may_escalate(later, 4120, 1_000_000));
    schedule.last_escalation = Some(later);
    assert!(!schedule.may_escalate(later + STALL_INTERVAL, 4120, 100));
    assert!(schedule.may_escalate(later + ESCALATION_INTERVAL, 4120, 100));
}

#[test]
fn progress_and_reset_restart_stall_age_and_completion_clears_it() {
    let now = Instant::now();
    let mut schedule = Schedule::new(now);
    schedule.observe(now, outcome(100, 10));
    let later = now + STALL_INTERVAL;
    schedule.observe(later, outcome(110, 11));
    assert!(!schedule.may_escalate(later, 4120, 100));
    assert_eq!(schedule.progress_age(later), 0);
    schedule.observe(later + STALL_INTERVAL, outcome(10, 1));
    assert_eq!(schedule.progress_age(later + STALL_INTERVAL), 0);
    schedule.observe(later + STALL_INTERVAL, outcome(10, 10));
    assert!(!schedule.retry);
    assert!(schedule.stalled_since.is_none());
}

#[test]
fn error_retries_without_inventing_a_pinned_reader() {
    let now = Instant::now();
    let mut schedule = Schedule::new(now);
    schedule.observe(now, None);
    assert!(schedule.retry);
    assert!(!schedule.may_escalate(now + STALL_INTERVAL, 4120, 100));
    assert_eq!(
        schedule.reason(now + RETRY_INTERVAL, 0, 4120, 100, false, 0),
        Some("backlog")
    );
}

async fn open_probe(budget: u64) -> (tempfile::TempDir, SqliteStore) {
    let directory = tempfile::tempdir().unwrap();
    let store =
        SqliteStore::open_with_wal_drain_trigger(&directory.path().join("chain.db"), budget)
            .await
            .unwrap();
    sqlx::query("CREATE TABLE checkpoint_probe (id INTEGER PRIMARY KEY, data BLOB)")
        .execute(&mut *store.writer.lock().await)
        .await
        .unwrap();
    (directory, store)
}

async fn write_probe(store: &SqliteStore, bytes: i64) {
    let mut batch = store.begin().await.unwrap();
    sqlx::query("INSERT OR REPLACE INTO checkpoint_probe VALUES (1, zeroblob(?))")
        .bind(bytes)
        .execute(batch.sqlite_conn().unwrap())
        .await
        .unwrap();
    store.commit(batch).await.unwrap();
}

async fn wait_for_pass(store: &SqliteStore, previous: u64) {
    tokio::time::timeout(Duration::from_secs(6), async {
        while store
            .telemetry
            .checkpoint_passive
            .calls
            .load(Ordering::Relaxed)
            <= previous
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn reused_wal_is_drained_again_without_truncation() {
    let (_directory, store) = open_probe(16 * 1024).await;
    write_probe(&store, 256 * 1024).await;
    wait_for_pass(&store, 0).await;
    let allocation = store.wal_file_bytes();
    let requests = store
        .telemetry
        .checkpoint_write_budget
        .load(Ordering::Relaxed);
    let passes = store
        .telemetry
        .checkpoint_passive
        .calls
        .load(Ordering::Relaxed);
    write_probe(&store, 32 * 1024).await;
    wait_for_pass(&store, passes).await;
    assert!(
        store
            .telemetry
            .checkpoint_write_budget
            .load(Ordering::Relaxed)
            > requests
    );
    assert_eq!(store.wal_file_bytes(), allocation);
    assert_eq!(
        store
            .telemetry
            .checkpoint_truncate
            .calls
            .load(Ordering::Relaxed),
        0
    );
    assert_eq!(
        store
            .telemetry
            .wal_outstanding_frames
            .load(Ordering::Relaxed),
        0
    );
}

#[test]
fn caught_up_reclaims_large_checkpointed_wal_without_bulk_truncation_churn() {
    let now = Instant::now();
    let mut schedule = Schedule::new(now);
    schedule.observe(now, outcome(100, 100));
    assert_eq!(
        schedule.allocation_reclaim(now, false, IDLE_WAL_RECLAIM_BYTES),
        None
    );
    assert_eq!(
        schedule.allocation_reclaim(now, true, IDLE_WAL_RECLAIM_BYTES - 1),
        None
    );
    assert_eq!(
        schedule.allocation_reclaim(now, true, IDLE_WAL_RECLAIM_BYTES),
        Some(Truncate::Opportunistic)
    );
    schedule.last_escalation = Some(now);
    assert_eq!(
        schedule.allocation_reclaim(now, true, IDLE_WAL_RECLAIM_BYTES),
        None
    );
    assert_eq!(
        schedule.allocation_reclaim(now + ESCALATION_INTERVAL, true, IDLE_WAL_RECLAIM_BYTES),
        Some(Truncate::Opportunistic)
    );
    schedule.observe(now, outcome(200, 100));
    assert_eq!(
        schedule.allocation_reclaim(now + ESCALATION_INTERVAL, true, IDLE_WAL_RECLAIM_BYTES),
        None
    );
}

#[test]
fn wal_pressure_overrides_idle_backoff_and_progress_in_both_phases() {
    let now = Instant::now();
    let mut schedule = Schedule::new(now);
    schedule.observe(now, outcome(100, 100));
    let due = now + MIN_PASS_INTERVAL;
    assert_eq!(
        schedule.allocation_reclaim(due, false, WAL_PRESSURE_BYTES - 1),
        None
    );
    for near_tip in [false, true] {
        assert_eq!(
            schedule.reason(now, 0, 4120, u64::MAX, near_tip, WAL_PRESSURE_BYTES),
            None
        );
        assert_eq!(
            schedule.reason(due, 0, 4120, u64::MAX, near_tip, WAL_PRESSURE_BYTES),
            Some("interval")
        );
        assert_eq!(
            schedule.allocation_reclaim(due, near_tip, WAL_PRESSURE_BYTES),
            Some(Truncate::Queued)
        );
    }
    schedule.observe(due, outcome(200, 150));
    assert_eq!(
        schedule.allocation_reclaim(due, false, WAL_PRESSURE_BYTES),
        Some(Truncate::Queued)
    );
}

// Drive each checkpoint directly with a small database. The scheduling tests supply
// synthetic file lengths so the suite never needs to allocate a 1 GiB WAL.
async fn manual_probe() -> (tempfile::TempDir, SqliteStore, SqliteConnection) {
    let (directory, mut store) = open_probe(u64::MAX).await;
    store.checkpointer.abort();
    assert!((&mut store.checkpointer).await.unwrap_err().is_cancelled());
    let conn = store
        .maintenance_options
        .clone()
        .busy_timeout(Duration::ZERO)
        .connect()
        .await
        .unwrap();
    write_probe(&store, 64 * 1024).await;
    (directory, store, conn)
}

// Poll once while the writer is held to establish FIFO ordering without sleeps.
fn assert_pending<F: Future>(future: std::pin::Pin<&mut F>) {
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(future.poll(&mut context).is_pending());
}

#[tokio::test]
async fn pressure_truncate_takes_a_turn_between_schema_writes() {
    let (_directory, store, mut conn) = manual_probe().await;
    let mut schedule = Schedule::new(Instant::now());
    let mut previous = 0;
    let mut maintenance = store.maintenance_options.connect().await.unwrap();
    let active = store.writer.lock().await;
    // Schema maintenance uses its own connection while holding the shared writer mutex.
    let mut truncate = Box::pin(schedule.truncate(
        Truncate::Queued,
        &mut conn,
        &store.telemetry,
        &mut previous,
        &store.writer,
    ));
    assert_pending(truncate.as_mut());
    sqlx::query("CREATE INDEX checkpoint_probe_idx ON checkpoint_probe(data)")
        .execute(&mut maintenance)
        .await
        .unwrap();
    let mut next_writer = Box::pin(store.writer.lock());
    assert_pending(next_writer.as_mut());
    drop(active);
    tokio::select! {
        biased;
        _ = &mut next_writer => panic!("a later writer overtook the queued checkpoint"),
        () = truncate => {}
    }
    let mut writer = next_writer.await;
    assert_eq!(store.wal_file_bytes(), 0);
    assert_eq!(
        store
            .telemetry
            .checkpoint_truncate
            .calls
            .load(Ordering::Relaxed),
        1
    );
    let bytes: i64 = sqlx::query_scalar(
        "SELECT length(data) FROM checkpoint_probe INDEXED BY checkpoint_probe_idx",
    )
    .fetch_one(&mut *writer)
    .await
    .unwrap();
    assert_eq!(bytes, 64 * 1024);
}

#[tokio::test]
async fn pressure_truncate_backs_off_for_pinned_reader_then_reclaims() {
    let (_directory, store, mut conn) = manual_probe().await;
    let mut schedule = Schedule::new(Instant::now());
    let mut previous = 0;
    let mut reader = store.read.begin().await.unwrap();
    let original: i64 = sqlx::query_scalar("SELECT length(data) FROM checkpoint_probe")
        .fetch_one(&mut *reader)
        .await
        .unwrap();
    write_probe(&store, 128 * 1024).await;
    schedule
        .truncate(
            Truncate::Queued,
            &mut conn,
            &store.telemetry,
            &mut previous,
            &store.writer,
        )
        .await;
    assert_eq!(
        store
            .telemetry
            .checkpoint_busy_total
            .load(Ordering::Relaxed),
        1
    );
    assert!(schedule.retry);
    let retry = schedule.last_escalation.unwrap() + PRESSURE_RETRY_INTERVAL;
    assert_eq!(
        schedule.allocation_reclaim(retry - MIN_PASS_INTERVAL, true, WAL_PRESSURE_BYTES),
        None
    );
    write_probe(&store, 256 * 1024).await;
    let snapshot: i64 = sqlx::query_scalar("SELECT length(data) FROM checkpoint_probe")
        .fetch_one(&mut *reader)
        .await
        .unwrap();
    assert_eq!(snapshot, original);
    reader.rollback().await.unwrap();
    let mode = schedule
        .allocation_reclaim(retry, false, WAL_PRESSURE_BYTES)
        .unwrap();
    schedule
        .truncate(
            mode,
            &mut conn,
            &store.telemetry,
            &mut previous,
            &store.writer,
        )
        .await;
    assert_eq!(store.wal_file_bytes(), 0);
    assert!(!schedule.retry);
    let latest: i64 = sqlx::query_scalar("SELECT length(data) FROM checkpoint_probe")
        .fetch_one(&store.read)
        .await
        .unwrap();
    assert_eq!(latest, 256 * 1024);
}

#[tokio::test]
async fn cancelling_a_queued_truncate_releases_its_writer_slot() {
    let (_directory, store, mut conn) = manual_probe().await;
    let mut schedule = Schedule::new(Instant::now());
    let mut previous = 0;
    let active = store.writer.lock().await;
    schedule
        .truncate(
            Truncate::Opportunistic,
            &mut conn,
            &store.telemetry,
            &mut previous,
            &store.writer,
        )
        .await;
    assert_eq!(
        store
            .telemetry
            .checkpoint_escalation_deferred
            .load(Ordering::Relaxed),
        1
    );
    let mut waiting = Box::pin(schedule.truncate(
        Truncate::Queued,
        &mut conn,
        &store.telemetry,
        &mut previous,
        &store.writer,
    ));
    assert_pending(waiting.as_mut());
    drop(waiting);
    drop(active);
    assert!(store.writer.try_lock().is_ok());
    assert!(schedule.last_escalation.is_none());
    assert_eq!(
        store
            .telemetry
            .checkpoint_truncate
            .calls
            .load(Ordering::Relaxed),
        0
    );
}

#[tokio::test]
async fn near_tip_truncates_a_fully_checkpointed_large_wal() {
    let (_directory, store) = open_probe(16 * 1024).await;
    let bytes = IDLE_WAL_RECLAIM_BYTES as i64 + 4096;
    write_probe(&store, bytes).await;
    wait_for_pass(&store, 0).await;
    assert!(store.wal_file_bytes() >= IDLE_WAL_RECLAIM_BYTES);
    let passive_before = store
        .telemetry
        .checkpoint_passive
        .calls
        .load(Ordering::Relaxed);
    assert_eq!(
        store
            .telemetry
            .checkpoint_truncate
            .calls
            .load(Ordering::Relaxed),
        0
    );
    store.set_near_tip(true);
    tokio::time::timeout(Duration::from_secs(15), async {
        while store.wal_file_bytes() != 0
            || store
                .telemetry
                .checkpoint_truncate
                .calls
                .load(Ordering::Relaxed)
                == 0
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        store
            .telemetry
            .checkpoint_truncate
            .calls
            .load(Ordering::Relaxed)
            > 0
    );
    assert!(
        store
            .telemetry
            .checkpoint_passive
            .calls
            .load(Ordering::Relaxed)
            > passive_before
    );
    assert_eq!(
        store
            .telemetry
            .checkpoint_errors_total
            .load(Ordering::Relaxed),
        0
    );
    let stored_bytes: i64 =
        sqlx::query_scalar("SELECT length(data) FROM checkpoint_probe WHERE id=1")
            .fetch_one(&mut *store.writer.lock().await)
            .await
            .unwrap();
    assert_eq!(stored_bytes, bytes);
}

#[tokio::test]
async fn pinned_reader_does_not_trigger_immediate_truncate_or_stall_writer() {
    let (directory, store) = open_probe(16 * 1024).await;
    write_probe(&store, 128 * 1024).await;
    wait_for_pass(&store, 0).await;
    let mut reader = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(directory.path().join("chain.db"))
        .read_only(true)
        .connect()
        .await
        .unwrap();
    let mut transaction = reader.begin().await.unwrap();
    sqlx::query("SELECT * FROM checkpoint_probe")
        .fetch_all(&mut *transaction)
        .await
        .unwrap();
    let passes = store
        .telemetry
        .checkpoint_passive
        .calls
        .load(Ordering::Relaxed);
    write_probe(&store, 256 * 1024).await;
    wait_for_pass(&store, passes).await;
    assert!(
        store
            .telemetry
            .wal_outstanding_frames
            .load(Ordering::Relaxed)
            > 0
    );
    assert!(
        store
            .telemetry
            .checkpoint_incomplete
            .load(Ordering::Relaxed)
            > 0
    );
    assert_eq!(
        store
            .telemetry
            .checkpoint_truncate
            .calls
            .load(Ordering::Relaxed),
        0
    );
    tokio::time::timeout(Duration::from_secs(1), write_probe(&store, 64 * 1024))
        .await
        .unwrap();
    transaction.rollback().await.unwrap();
    tokio::time::timeout(Duration::from_secs(6), async {
        while store
            .telemetry
            .wal_outstanding_frames
            .load(Ordering::Relaxed)
            > 0
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn continuous_commits_do_not_starve_background_progress() {
    let (_directory, store) = open_probe(16 * 1024).await;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(2) {
        write_probe(&store, 64 * 1024).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        store
            .telemetry
            .checkpoint_passive
            .calls
            .load(Ordering::Relaxed)
            >= 2
    );
    assert!(
        store
            .telemetry
            .wal_frames_checkpointed_total
            .load(Ordering::Relaxed)
            > 0
    );
    assert_eq!(
        store
            .telemetry
            .checkpoint_truncate
            .calls
            .load(Ordering::Relaxed),
        0
    );
}

#[tokio::test]
async fn reopen_drains_preexisting_wal_without_commit_notification() {
    let (directory, store) = open_probe(u64::MAX).await;
    store.checkpointer.abort();
    write_probe(&store, 128 * 1024).await;
    let mut reader = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(directory.path().join("chain.db"))
        .read_only(true)
        .connect()
        .await
        .unwrap();
    sqlx::query("SELECT * FROM checkpoint_probe")
        .fetch_all(&mut reader)
        .await
        .unwrap();
    drop(store);
    let reopened = SqliteStore::open(&directory.path().join("chain.db"))
        .await
        .unwrap();
    wait_for_pass(&reopened, 0).await;
    let bytes: i64 = sqlx::query_scalar("SELECT length(data) FROM checkpoint_probe WHERE id = 1")
        .fetch_one(&reopened.read)
        .await
        .unwrap();
    assert_eq!(bytes, 128 * 1024);
    assert_eq!(
        reopened
            .telemetry
            .wal_outstanding_frames
            .load(Ordering::Relaxed),
        0
    );
    assert!(
        reopened
            .telemetry
            .checkpoint_interval
            .load(Ordering::Relaxed)
            > 0
    );
}

#[tokio::test]
async fn escalation_waits_for_writer_and_does_not_wait_for_pinned_reader() {
    let (directory, store) = open_probe(16 * 1024).await;
    write_probe(&store, 128 * 1024).await;
    wait_for_pass(&store, 0).await;
    let mut reader = sqlx::sqlite::SqliteConnectOptions::new()
        .filename(directory.path().join("chain.db"))
        .read_only(true)
        .connect()
        .await
        .unwrap();
    let mut transaction = reader.begin().await.unwrap();
    sqlx::query("SELECT * FROM checkpoint_probe")
        .fetch_all(&mut *transaction)
        .await
        .unwrap();
    write_probe(&store, 256 * 1024).await;
    let writer_guard = store.writer.lock().await;
    tokio::time::timeout(Duration::from_secs(40), async {
        while store
            .telemetry
            .checkpoint_escalation_deferred
            .load(Ordering::Relaxed)
            == 0
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        store
            .telemetry
            .checkpoint_truncate
            .calls
            .load(Ordering::Relaxed),
        0
    );
    drop(writer_guard);
    tokio::time::timeout(Duration::from_secs(3), async {
        while store
            .telemetry
            .checkpoint_truncate
            .calls
            .load(Ordering::Relaxed)
            == 0
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        store
            .telemetry
            .checkpoint_busy_total
            .load(Ordering::Relaxed)
            > 0
    );
    tokio::time::timeout(Duration::from_secs(1), write_probe(&store, 64 * 1024))
        .await
        .unwrap();
    let old_bytes: i64 =
        sqlx::query_scalar("SELECT length(data) FROM checkpoint_probe WHERE id = 1")
            .fetch_one(&mut *transaction)
            .await
            .unwrap();
    assert_eq!(old_bytes, 128 * 1024);
    transaction.rollback().await.unwrap();
    tokio::time::timeout(Duration::from_secs(6), async {
        while store
            .telemetry
            .wal_outstanding_frames
            .load(Ordering::Relaxed)
            > 0
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        store
            .telemetry
            .checkpoint_truncate
            .calls
            .load(Ordering::Relaxed),
        1
    );
    assert_eq!(
        store
            .telemetry
            .checkpoint_no_progress_seconds
            .load(Ordering::Relaxed),
        0
    );
}

#[test]
fn drained_idle_wal_backs_off_but_new_writes_are_not_delayed() {
    let now = Instant::now();
    let mut schedule = Schedule::new(now);
    schedule.observe(now, outcome(100, 100));
    assert_eq!(
        schedule.reason(now + BULK_INTERVAL, 0, 4120, 100_000, true, 0),
        None
    );
    assert_eq!(
        schedule.reason(now + IDLE_PROBE_INTERVAL, 0, 4120, 100_000, true, 0),
        Some("interval")
    );
    assert_eq!(
        schedule.reason(now + RETRY_INTERVAL, 1, 4120, 100_000, true, 0),
        Some("interval")
    );
}

#[tokio::test]
async fn commits_leave_checkpointing_to_background_worker() {
    let (_directory, store) = open_probe(16 * 1024).await;
    let automatic: i64 = sqlx::query_scalar("PRAGMA wal_autocheckpoint")
        .fetch_one(&mut *store.writer.lock().await)
        .await
        .unwrap();
    assert_eq!(automatic, 0);
    write_probe(&store, 256 * 1024).await;
    wait_for_pass(&store, 0).await;
    assert!(
        store
            .telemetry
            .wal_frames_checkpointed_total
            .load(Ordering::Relaxed)
            > 0
    );
}
