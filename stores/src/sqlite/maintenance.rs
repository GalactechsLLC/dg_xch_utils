use super::{SqliteIndexes, SqliteStore, index_space};
use crate::{error::StoreError, telemetry::StoreTelemetry};
use sqlx::{ConnectOptions, Connection};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

struct ActiveSchema(Arc<StoreTelemetry>);

impl Drop for ActiveSchema {
    fn drop(&mut self) {
        self.0.schema_active.fetch_sub(1, Ordering::Release);
    }
}

// The longest a step with no progress signal of its own is vouched for. The largest reset
// seen took 13 minutes for a 31 GiB log.
const TICKING_LIMIT: std::time::Duration = std::time::Duration::from_secs(60 * 60);

// Runs a step SQLite reports no progress for (a checkpoint, a wait for the writer) and
// keeps the maintenance progress clock moving while it does. The clock stops at
// `TICKING_LIMIT`, so a step that never returns is still reported as stalled.
pub(super) async fn ticking<F: std::future::Future>(
    telemetry: &StoreTelemetry,
    step: F,
) -> F::Output {
    tokio::pin!(step);
    let started = std::time::Instant::now();
    loop {
        tokio::select! {
            output = &mut step => return output,
            () = tokio::time::sleep(std::time::Duration::from_secs(5)) => {
                if started.elapsed() < TICKING_LIMIT {
                    telemetry.schema_progress_unix.store(now(), Ordering::Relaxed);
                }
            }
        }
    }
}

// Marks the store as under maintenance for a step outside the schema runner.
pub(super) struct Maintenance(Arc<StoreTelemetry>);

impl Maintenance {
    pub(super) fn begin(telemetry: Arc<StoreTelemetry>) -> Self {
        telemetry
            .schema_started_unix
            .store(now(), Ordering::Relaxed);
        telemetry
            .schema_progress_unix
            .store(now(), Ordering::Relaxed);
        telemetry.schema_active.fetch_add(1, Ordering::Release);
        Self(telemetry)
    }
}

impl Drop for Maintenance {
    fn drop(&mut self) {
        self.0.schema_active.fetch_sub(1, Ordering::Release);
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

// All schema statements are fixed migrations. Keep the names in sync with SQLite's
// catalog so interrupted jobs resume at the first missing index after a restart.
fn index_name(statement: &str) -> Option<&str> {
    statement
        .strip_prefix("CREATE INDEX IF NOT EXISTS ")?
        .split_whitespace()
        .next()
}

pub(super) fn index_sql(indexes: SqliteIndexes) -> String {
    if indexes == SqliteIndexes::Off {
        return String::new();
    }
    let sql = crate::strip_sql_comments(include_str!(
        "../../migrations/sqlite/0006_reorg_indexes.sql"
    ));
    #[cfg(feature = "coin-index")]
    let sql = {
        let mut sql = sql;
        if indexes != SqliteIndexes::Reorg {
            let service = crate::strip_sql_comments(include_str!(
                "../../migrations/sqlite/0003_service_indexes.sql"
            ));
            for statement in service.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                // Full builds the paging indexes, which already answer every lookup the two
                // plain ones do: on this WITHOUT ROWID table `(puzzle_hash)` is physically
                // `(puzzle_hash, coin_name)`, the summary cursor, and `(coin_parent)` is a prefix
                // of the parent page. Basic builds the plain pair instead.
                let paging = matches!(
                    index_name(statement),
                    Some(
                        "coin_record_history_page"
                            | "coin_record_parent_page"
                            | "coin_record_summary_cursor"
                    )
                );
                let plain = matches!(
                    index_name(statement),
                    Some("coin_record_puzzle_hash" | "coin_record_coin_parent")
                );
                if (indexes == SqliteIndexes::Basic && paging)
                    || (indexes == SqliteIndexes::Full && plain)
                {
                    continue;
                }
                sql.push_str(statement);
                sql.push(';');
            }
            #[cfg(feature = "hint")]
            sql.push_str(
                "CREATE INDEX IF NOT EXISTS coin_hint_coin_name ON coin_hint (coin_name);",
            );
        }
        sql
    };
    sql
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SchemaMode {
    All,
    SingleIndex,
    BeforeRollback,
}

impl SchemaMode {
    fn preflight_error(self, error: StoreError) -> Result<bool, StoreError> {
        // A conservative capacity estimate must never prevent a switch to a heavier
        // chain. Only a failed filesystem probe or an estimated shortfall can take
        // this fallback. Propagate SQLite errors, including failures executing DDL.
        if self == Self::BeforeRollback && matches!(error, StoreError::Io(_)) {
            log::warn!(
                "Skipping SQLite rollback indexes, rollback may scan the coin table: {error}"
            );
            return Ok(false);
        }
        Err(error)
    }
}

impl SqliteStore {
    pub(crate) async fn run_schema(&self, sql: String) -> Result<(), StoreError> {
        self.run_schema_steps(sql, SchemaMode::All)
            .await
            .map(|_| ())
    }

    pub(super) async fn run_schema_steps(
        &self,
        sql: String,
        mode: SchemaMode,
    ) -> Result<bool, StoreError> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let _cancel = CancelOnDrop(cancelled.clone());
        let options = self.maintenance_options.clone();
        let schema_gate = self.schema_gate.clone();
        let writer = self.writer.clone();
        let telemetry = self.telemetry.clone();
        let checkpoint = self.checkpoint_notify.clone();
        tokio::spawn(async move {
            let _schema_guard = schema_gate.lock_owned().await;
            if cancelled.load(Ordering::Relaxed) {
                return Err(StoreError::Batch("schema maintenance cancelled".into()));
            }
            let mut connection = options.connect().await?;
            let memory_only: i64 = sqlx::query_scalar("SELECT sqlite_compileoption_used('TEMP_STORE=3')")
                .fetch_one(&mut connection).await?;
            if memory_only != 0 {
                return Err(StoreError::Batch("SQLite TEMP_STORE=3 prevents disk-backed index sorting".into()));
            }
            let progress = telemetry.clone();
            let stopped = cancelled.clone();
            connection.lock_handle().await?.set_progress_handler(10_000, move || {
                progress.schema_vm_steps.fetch_add(10_000, Ordering::Relaxed);
                progress.schema_progress_unix.store(now(), Ordering::Relaxed);
                !stopped.load(Ordering::Relaxed)
            });
            telemetry.schema_started_unix.store(now(), Ordering::Relaxed);
            telemetry.schema_progress_unix.store(now(), Ordering::Relaxed);
            telemetry.schema_active.fetch_add(1, Ordering::Release);
            let _active = ActiveSchema(telemetry.clone());
            let mut outcome = Ok(true);
            let mut executed = false;
            for statement in sql.split(';').map(str::trim).filter(|statement| !statement.is_empty()) {
                if cancelled.load(Ordering::Relaxed) {
                    outcome = Err(StoreError::Batch("schema maintenance cancelled".into()));
                    break;
                }
                // The schema gate serializes index changes. Avoid taking the writer at all
                // for completed statements, including when disk space is now scarce.
                let index = index_name(statement);
                if let Some(index) = index {
                    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='index' AND name=?)")
                        .bind(index).fetch_one(&mut connection).await?;
                    if exists {
                        continue;
                    }
                    if mode == SchemaMode::SingleIndex && executed {
                        outcome = Ok(false);
                        break;
                    }
                }
                let _writer_guard = writer.clone().lock_owned().await;
                if cancelled.load(Ordering::Relaxed) {
                    outcome = Err(StoreError::Batch("schema maintenance cancelled".into()));
                    break;
                }
                if let Some(index) = index
                    && let Err(error) = index_space::preflight(&mut connection, index).await
                {
                    telemetry.schema_errors.fetch_add(1, Ordering::Relaxed);
                    outcome = mode.preflight_error(error);
                    break;
                }
                let started = Instant::now();
                log::info!("SQLite index statement started temp_store=FILE cache_mib=16 sort_threads={} sql={statement}", super::index_sort_threads());
                // run_schema is crate-private and called only with embedded migrations or
                // fixed index statements; no request data or identifiers are interpolated.
                let result = sqlx::query(sqlx::AssertSqlSafe(statement)).execute(&mut connection).await;
                let elapsed = started.elapsed();
                let finished = now();
                telemetry.schema_progress_unix.store(finished, Ordering::Relaxed);
                if elapsed.as_secs() >= 300 {
                    telemetry.schema_long_statement_finished_unix.store(finished, Ordering::Relaxed);
                }
                telemetry.schema_seconds.record(elapsed.as_secs_f64());
                telemetry.schema_statements.fetch_add(1, Ordering::Relaxed);
                if let Err(error) = result {
                    telemetry.schema_errors.fetch_add(1, Ordering::Relaxed);
                    log::warn!("SQLite index statement failed elapsed_ms={} error={error}", started.elapsed().as_millis());
                    outcome = Err(StoreError::Backend(error));
                    break;
                }
                log::info!("SQLite index statement completed elapsed_ms={} sql={statement}", started.elapsed().as_millis());
                executed = true;
                // A build leaves its whole index in the WAL (48 GB for one mainnet index).
                // Until that is copied back, every page read searches the WAL index first,
                // which made the next build and the next rollback many times slower. Copy
                // it back before the writer is released. A reader that pins an older
                // snapshot only makes this pass partial; the checkpointer finishes it.
                if index.is_some() {
                    let reset = Instant::now();
                    let outcome = ticking(
                        &telemetry,
                        sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)").fetch_one(&mut connection),
                    )
                    .await;
                    match outcome {
                        Ok(_) => log::info!("SQLite WAL reset after index build elapsed_ms={}", reset.elapsed().as_millis()),
                        Err(error) => log::warn!("SQLite WAL reset after index build failed elapsed_ms={} error={error}", reset.elapsed().as_millis()),
                    }
                    telemetry.schema_progress_unix.store(now(), Ordering::Relaxed);
                }
                drop(_writer_guard);
                checkpoint.notify_one();
                tokio::task::yield_now().await;
            }
            connection.lock_handle().await?.remove_progress_handler();
            let closed = connection.close().await;
            checkpoint.notify_one();
            let complete = outcome?;
            closed?;
            Ok(complete)
        }).await.map_err(|error| StoreError::Io(std::io::Error::other(error)))?
    }

    #[must_use]
    pub fn memory_usage() -> (u64, u64) {
        let mut current = 0i64;
        let mut peak = 0i64;
        let status = unsafe {
            libsqlite3_sys::sqlite3_status64(
                libsqlite3_sys::SQLITE_STATUS_MEMORY_USED,
                &mut current,
                &mut peak,
                0,
            )
        };
        if status == libsqlite3_sys::SQLITE_OK {
            (current.max(0) as u64, peak.max(0) as u64)
        } else {
            (0, 0)
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/sqlite/mod/maintenance_tests.rs"]
mod tests;
