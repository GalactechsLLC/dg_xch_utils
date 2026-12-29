//! Embedded full-node storage: atomic write batches, every index maintained with the write.
//!
//! Nothing is deferred. A coin and all of its index entries land in one batch, so there is
//! no index build after sync and no step that holds the writer for longer than a commit.
mod block;
#[cfg(feature = "coin-index")]
mod browse;
mod coin;
mod counts;

use crate::{BatchHandle, StoreError};
use ::rocksdb::{
    BlockBasedOptions, Cache, ColumnFamily, ColumnFamilyDescriptor, DB, Direction, IteratorMode,
    Options, Snapshot, WriteBatch, WriteOptions,
};
use dg_xch_core::blockchain::sized_bytes::Bytes32;
use dg_xch_core::traits::SizedBytes;
use dg_xch_serialize::{ChiaProtocolVersion, ChiaSerialize};
use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::{OwnedMutexGuard, Semaphore};

const VERSION: ChiaProtocolVersion = ChiaProtocolVersion::Chia0_0_37;
type Pending = HashMap<Vec<u8>, Option<Vec<u8>>>;

// A key is one prefix byte and its payload. The prefix selects the column family, so
// each kind of data gets its own memtable, compaction and table options.
//
// coin    c  coin id                      -> CoinRecord
// height  a  confirmed height, coin id    -> empty
//         d  spent height, coin id        -> empty (spent coins only)
// puzzle  p  puzzle hash, coin id         -> confirmed height, spent height, amount
// parent  q  parent coin id, coin id      -> empty
// hint    h  hint, coin id                -> empty
// block   r  header hash                  -> BlockRecord
//         s  header hash                  -> status byte
//         m  height                       -> main-chain header hash
//         n  height, header hash          -> empty (record without a body)
//         e  header hash                  -> sub-epoch segments
//         k  header hash                  -> MMR checkpoint
//         u  height, header hash          -> empty (body with a VDF proof not yet compact)
// body    b  header hash                  -> zstd FullBlock, stored in blob files
// amount  v  spent flag, amount, coin id  -> empty
//         w  spent flag, confirmed height, coin id -> empty
// default !  metadata
const COIN: u8 = b'c';
const RECORD: u8 = b'r';
const BODY: u8 = b'b';
const STATUS: u8 = b's';
const MAIN: u8 = b'm';
const MISSING: u8 = b'n';
const CONFIRMED: u8 = b'a';
const SPENT: u8 = b'd';
const PUZZLE: u8 = b'p';
const PARENT: u8 = b'q';
const HINT: u8 = b'h';
const SEGMENTS: u8 = b'e';
const CHECKPOINT: u8 = b'k';
const UNCOMPACT: u8 = b'u';
const AMOUNT: u8 = b'v';
const STATE: u8 = b'w';
const PEAK: &[u8] = b"!peak";
// Coins in total and spent, as two big-endian u64.
const COIN_COUNTS: &[u8] = b"!coins";
// Main-chain blocks with a body: fully compact, and not.
const BLOCK_COUNTS: &[u8] = b"!blocks";
const HINT_COUNT: &[u8] = b"!hints";
// Present while a database from schema 2 is brought up to date in the background.
// `!coin-build` holds the last coin id folded into the counts and the amount index (empty
// before the first), `!block-scan` the next height to classify. Absent means complete.
const COIN_BUILD: &[u8] = b"!coin-build";
const BLOCK_SCAN: &[u8] = b"!block-scan";
const SCHEMA: &[u8] = b"!schema";
const FEATURES: &[u8] = b"!features";
const SCHEMA_VERSION: &[u8] = b"4";
// Upgraded in place: the counts and the amount index are built from the existing coins.
const UPGRADABLE_SCHEMA: &[u8] = b"2";

const FAMILIES: [&str; 9] = [
    "default", "coin", "height", "puzzle", "parent", "hint", "block", "body", "amount",
];

fn family(key: &[u8]) -> usize {
    match key.first() {
        Some(&COIN) => 1,
        Some(&(CONFIRMED | SPENT)) => 2,
        Some(&PUZZLE) => 3,
        Some(&PARENT) => 4,
        Some(&HINT) => 5,
        Some(&(RECORD | STATUS | MAIN | MISSING | SEGMENTS | CHECKPOINT | UNCOMPACT)) => 6,
        Some(&BODY) => 7,
        Some(&(AMOUNT | STATE)) => 8,
        _ => 0,
    }
}

type Families<'a> = [&'a ColumnFamily; FAMILIES.len()];

fn families(db: &DB) -> Result<Families<'_>, StoreError> {
    let mut handles = Vec::with_capacity(FAMILIES.len());
    for name in FAMILIES {
        handles.push(db.cf_handle(name).ok_or_else(|| {
            StoreError::Corrupt(format!("rocksdb column family {name} is missing"))
        })?);
    }
    handles
        .try_into()
        .map_err(|_| StoreError::Corrupt("rocksdb column family set".into()))
}

/// Memory and file limits for one store.
#[derive(Clone, Copy, Debug)]
pub struct RocksDbConfig {
    /// Shared block cache for every column family, in bytes.
    pub block_cache_bytes: usize,
}

impl Default for RocksDbConfig {
    fn default() -> Self {
        Self {
            block_cache_bytes: 2 << 30,
        }
    }
}

// Half the soft descriptor limit, so peers and RPC keep the rest.
fn open_file_budget() -> i32 {
    let soft = std::fs::read_to_string("/proc/self/limits")
        .ok()
        .and_then(|limits| {
            limits
                .lines()
                .find(|line| line.starts_with("Max open files"))
                .and_then(|line| line.split_whitespace().nth(3)?.parse::<i64>().ok())
        })
        .unwrap_or(1024);
    (soft / 2).clamp(256, 16_384) as i32
}

fn table(cache: &Cache, point_lookups: bool) -> BlockBasedOptions {
    let mut table = BlockBasedOptions::default();
    table.set_block_cache(cache);
    table.set_block_size(16 * 1024);
    // Index and filter blocks count against the cache, so memory stays bounded as files grow.
    table.set_cache_index_and_filter_blocks(true);
    table.set_pin_l0_filter_and_index_blocks_in_cache(true);
    if point_lookups {
        // Most coin and block lookups during sync are for keys that do not exist yet.
        table.set_bloom_filter(10.0, false);
    }
    table
}

// A directory written before the column-family layout holds everything in the default
// family. Opening it with the families below would add them to its manifest, after which the
// build that wrote it could no longer open it either. Look first, without writing.
fn refuse_other_layout(path: &Path) -> Result<(), StoreError> {
    if !path.join("CURRENT").exists() {
        return Ok(());
    }
    let present = DB::list_cf(&Options::default(), path)?;
    if FAMILIES
        .iter()
        .all(|name| present.iter().any(|have| have == name))
    {
        return Ok(());
    }
    let db = DB::open_for_read_only(&Options::default(), path, false)?;
    let schema = db.get(SCHEMA)?;
    if matches!(schema.as_deref(), Some(version) if version == SCHEMA_VERSION || version == UPGRADABLE_SCHEMA)
    {
        return Ok(());
    }
    if schema.is_some()
        || db
            .iterator(IteratorMode::Start)
            .next()
            .transpose()?
            .is_some()
    {
        return Err(StoreError::Corrupt(
            "unsupported rocksdb schema version; the directory was left unchanged".into(),
        ));
    }
    Ok(())
}

fn family_options(name: &str, cache: &Cache) -> Options {
    let mut options = Options::default();
    // Keys and values are hashes and already-compressed bodies. Compressing them again
    // costs CPU on every compaction and saves nothing.
    options.set_compression_type(::rocksdb::DBCompressionType::None);
    options.set_level_compaction_dynamic_level_bytes(true);
    let (buffer_mib, point_lookups) = match name {
        "coin" => (256, true),
        "puzzle" | "parent" => (128, false),
        // A hint is looked up before it is written, so that the hint count stays exact.
        "block" | "body" | "hint" => (64, true),
        _ => (64, false),
    };
    options.set_write_buffer_size(buffer_mib << 20);
    options.set_max_write_buffer_number(4);
    options.set_target_file_size_base(128 << 20);
    options.set_max_bytes_for_level_base(1 << 30);
    options.set_block_based_table_factory(&table(cache, point_lookups));
    if name == "body" {
        // Bodies are large and never change. Blob files keep them out of compaction,
        // which would otherwise rewrite every block several times.
        options.set_enable_blob_files(true);
        options.set_min_blob_size(512);
        options.set_blob_file_size(256 << 20);
        options.set_blob_compression_type(::rocksdb::DBCompressionType::None);
        options.set_enable_blob_gc(true);
    }
    options
}

pub struct RocksDbStore {
    db: Arc<DB>,
    options: Arc<Options>,
    writer: Arc<tokio::sync::Mutex<()>>,
    workers: Arc<Semaphore>,
    near_tip: AtomicBool,
    coin_workers: Arc<rayon::ThreadPool>,
    telemetry: Arc<crate::telemetry::StoreTelemetry>,
    // Ends the background builders of an upgraded database.
    stop: Arc<AtomicBool>,
}

impl Drop for RocksDbStore {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub(crate) struct RocksBatch {
    db: Arc<DB>,
    state: Mutex<BatchState>,
    options: Arc<Options>,
    in_flight: AtomicUsize,
    // Workers retain this Arc, so cancellation never releases the writer during database work.
    _writer: OwnedMutexGuard<()>,
    started: Instant,
    _timing: crate::telemetry::OperationTimer,
}

#[derive(Default)]
struct BatchState {
    pending: Pending,
    failed: bool,
    finished: bool,
}

// Retained by each worker, including after its async caller has been cancelled.
struct StageLease(Arc<RocksBatch>);
impl Drop for StageLease {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Drop for RocksBatch {
    fn drop(&mut self) {
        if let Ok(state) = self.state.get_mut()
            && !state.finished
            && !state.pending.is_empty()
        {
            log::info!(
                "rocksdb abandoned_batch pending_keys={} failed={} writer_hold_us={}",
                state.pending.len(),
                state.failed,
                self.started.elapsed().as_micros()
            );
        }
    }
}

impl From<::rocksdb::Error> for StoreError {
    fn from(error: ::rocksdb::Error) -> Self {
        Self::Rocksdb(error)
    }
}

fn key(prefix: u8, suffix: impl AsRef<[u8]>) -> Vec<u8> {
    let mut key = vec![prefix];
    key.extend_from_slice(suffix.as_ref());
    key
}

fn index(prefix: u8, group: impl AsRef<[u8]>, id: &Bytes32) -> Vec<u8> {
    let mut key = key(prefix, group);
    key.extend_from_slice(id.as_ref());
    key
}

fn hash(bytes: &[u8]) -> Result<Bytes32, StoreError> {
    let bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|_| StoreError::Corrupt("invalid rocksdb hash length".into()))?;
    Ok(Bytes32::from(bytes))
}

fn height(bytes: &[u8]) -> Result<u32, StoreError> {
    let bytes: [u8; 4] = bytes
        .try_into()
        .map_err(|_| StoreError::Corrupt("invalid rocksdb height length".into()))?;
    Ok(u32::from_be_bytes(bytes))
}

fn decode<T: ChiaSerialize>(bytes: &[u8]) -> Result<T, StoreError> {
    let mut cursor = Cursor::new(bytes);
    let value = T::from_bytes(&mut cursor, VERSION)?;
    if cursor.position() != bytes.len() as u64 {
        return Err(StoreError::Corrupt("trailing rocksdb value bytes".into()));
    }
    Ok(value)
}

struct View<'a> {
    snapshot: Snapshot<'a>,
    families: Families<'a>,
    pending: &'a mut Pending,
}

impl View<'_> {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        match self.pending.get(key) {
            Some(value) => Ok(value.clone()),
            None => Ok(self.snapshot.get_cf(self.families[family(key)], key)?),
        }
    }

    fn get_many(&self, keys: &[Vec<u8>]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        let mut result = vec![None; keys.len()];
        let mut missing = Vec::new();
        for (i, key) in keys.iter().enumerate() {
            if let Some(value) = self.pending.get(key) {
                result[i] = value.clone();
            } else {
                missing.push((i, key));
            }
        }
        if !missing.is_empty() {
            let values = self.snapshot.multi_get_cf(
                missing
                    .iter()
                    .map(|(_, key)| (self.families[family(key)], key)),
            );
            for ((i, _), value) in missing.into_iter().zip(values) {
                result[i] = value?;
            }
        }
        Ok(result)
    }

    fn put(&mut self, key: Vec<u8>, value: Vec<u8>) {
        self.pending.insert(key, Some(value));
    }

    fn delete(&mut self, key: Vec<u8>) {
        self.pending.insert(key, None);
    }

    // Stream the sorted merge of committed keys and the batch overlay. Callers stop in-scan.
    fn scan(
        &self,
        prefix: &[u8],
        visit: impl FnMut(&[u8], &[u8]) -> Result<bool, StoreError>,
    ) -> Result<(), StoreError> {
        self.scan_from(prefix, prefix, visit)
    }

    fn scan_from(
        &self,
        prefix: &[u8],
        start: &[u8],
        mut visit: impl FnMut(&[u8], &[u8]) -> Result<bool, StoreError>,
    ) -> Result<(), StoreError> {
        let mut disk = self
            .snapshot
            .iterator_cf(
                self.families[family(prefix)],
                IteratorMode::From(start, Direction::Forward),
            )
            .peekable();
        let mut staged: Vec<_> = self
            .pending
            .iter()
            .filter(|(k, _)| k.as_slice() >= start && k.starts_with(prefix))
            .collect();
        staged.sort_unstable_by_key(|(k, _)| *k);
        let mut staged = staged.into_iter().peekable();
        loop {
            let disk_key = match disk.peek() {
                Some(Ok((k, _))) if k.starts_with(prefix) => Some(k.as_ref()),
                Some(Err(_)) => {
                    let Err(error) = disk.next().unwrap() else {
                        unreachable!()
                    };
                    return Err(error.into());
                }
                _ => None,
            };
            let staged_key = staged.peek().map(|(k, _)| k.as_slice());
            match (disk_key, staged_key) {
                (None, None) => break,
                (Some(a), Some(b)) if a >= b => {
                    let equal = a == b;
                    let (k, value) = staged.next().unwrap();
                    if equal {
                        disk.next();
                    }
                    if let Some(value) = value
                        && !visit(k, value)?
                    {
                        break;
                    }
                }
                (None, Some(_)) => {
                    let (k, value) = staged.next().unwrap();
                    if let Some(value) = value
                        && !visit(k, value)?
                    {
                        break;
                    }
                }
                (Some(_), _) => {
                    let (k, value) = disk.next().unwrap()?;
                    if !visit(&k, &value)? {
                        break;
                    }
                }
            }
        }
        Ok(())
    }
}

impl RocksDbStore {
    /// Open or create the store with the default memory budget.
    ///
    /// # Errors
    /// Returns a store error if the directory cannot be opened or holds another schema.
    pub async fn open(path: &Path) -> Result<Self, StoreError> {
        Self::open_with(path, RocksDbConfig::default()).await
    }

    /// Open or create the store.
    ///
    /// # Errors
    /// Returns a store error if the directory cannot be opened or holds another schema.
    pub async fn open_with(path: &Path, config: RocksDbConfig) -> Result<Self, StoreError> {
        let path = path.to_owned();
        let (db, options) = tokio::task::spawn_blocking(move || -> Result<(DB, Options), StoreError> {
            let started = Instant::now();
            std::fs::create_dir_all(&path)?;
            let cores = std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get);
            let jobs = cores.div_ceil(2).clamp(2, 16);
            refuse_other_layout(&path)?;
            let cache_bytes = config.block_cache_bytes.max(64 << 20);
            let cache = Cache::new_lru_cache(cache_bytes);
            // Memtables are charged to the block cache, so the cache size bounds both. Without
            // this the eight families could hold several GiB of write buffers on top of it.
            let write_buffers = ::rocksdb::WriteBufferManager::new_write_buffer_manager_with_cache(
                (cache_bytes / 2).clamp(32 << 20, 2 << 30),
                false,
                cache.clone(),
            );
            let mut options = Options::default();
            options.set_write_buffer_manager(&write_buffers);
            options.create_if_missing(true);
            options.create_missing_column_families(true);
            options.enable_statistics();
            options.set_max_open_files(open_file_budget());
            options.set_max_background_jobs(jobs as i32);
            options.set_max_subcompactions((jobs / 2).max(1) as u32);
            options.set_bytes_per_sync(1 << 20);
            // Force a flush of the oldest column family before the WAL grows past this, so
            // recovery after a crash replays a bounded log.
            options.set_max_total_wal_size(2 << 30);
            let descriptors = FAMILIES
                .iter()
                .map(|name| ColumnFamilyDescriptor::new(*name, family_options(name, &cache)));
            let db = DB::open_cf_descriptors(&options, &path, descriptors)?;
            // The feature tier is fixed when the directory is created. A different tier would
            // either leave index entries out or leave stale ones behind.
            let features = [u8::from(cfg!(feature = "coin-index")), u8::from(cfg!(feature = "hint"))];
            match db.get(SCHEMA)? {
                Some(version) if version != SCHEMA_VERSION && version != UPGRADABLE_SCHEMA => return Err(StoreError::Corrupt("unsupported rocksdb schema version".into())),
                Some(version) => {
                    let stored = db.get(FEATURES)?.ok_or_else(|| StoreError::Corrupt("missing rocksdb feature metadata".into()))?;
                    if stored != features { return Err(StoreError::Batch("rocksdb feature tier differs from the database; use the original tier or a fresh directory".into())); }
                    if version == UPGRADABLE_SCHEMA { counts::begin_upgrade(&db)?; }
                }
                None => {
                    if db.iterator(IteratorMode::Start).next().transpose()?.is_some() {
                        return Err(StoreError::Corrupt("rocksdb schema marker missing from nonempty database".into()));
                    }
                    let mut batch = WriteBatch::default();
                    batch.put(SCHEMA, SCHEMA_VERSION);
                    batch.put(FEATURES, features);
                    for counter in [COIN_COUNTS, BLOCK_COUNTS, HINT_COUNT] { batch.put(counter, [0u8; 16]); }
                    let mut write = WriteOptions::default();
                    write.set_sync(true);
                    db.write_opt(batch, &write)?;
                }
            }
            log::info!("rocksdb open path={} schema=4 coin_index={} hint={} block_cache_mib={} background_jobs={jobs} max_open_files={} elapsed_ms={}", path.display(), features[0], features[1], config.block_cache_bytes >> 20, open_file_budget(), started.elapsed().as_millis());
            Ok((db, options))
        }).await.map_err(|e| StoreError::Batch(format!("rocksdb open worker: {e}")))??;
        let coin_workers = rayon::ThreadPoolBuilder::new()
            .num_threads(
                std::thread::available_parallelism()
                    .map_or(1, std::num::NonZeroUsize::get)
                    .div_ceil(4)
                    .clamp(1, 16),
            )
            .thread_name(|index| format!("dg-rocks-coin-{index}"))
            .build()
            .map_err(|e| StoreError::Batch(format!("rocksdb coin workers: {e}")))?;
        let db = Arc::new(db);
        let writer = Arc::new(tokio::sync::Mutex::new(()));
        let coin_workers = Arc::new(coin_workers);
        let stop = Arc::new(AtomicBool::new(false));
        counts::spawn_builders(&db, &writer, &stop);
        Ok(Self {
            db,
            options: Arc::new(options),
            writer,
            stop,
            workers: Arc::new(Semaphore::new(8)),
            near_tip: AtomicBool::new(false),
            coin_workers,
            telemetry: crate::telemetry::StoreTelemetry::new(),
        })
    }

    async fn read<T: Send + 'static>(
        &self,
        operation: &'static str,
        f: impl FnOnce(&View<'_>) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, StoreError> {
        let permit = self
            .workers
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| StoreError::Batch(e.to_string()))?;
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let started = Instant::now();
            let mut pending = Pending::new();
            let view = View {
                snapshot: db.snapshot(),
                families: families(&db)?,
                pending: &mut pending,
            };
            let result = f(&view);
            log::debug!(
                "rocksdb read operation={operation} elapsed_us={} success={}",
                started.elapsed().as_micros(),
                result.is_ok()
            );
            result
        })
        .await
        .map_err(|e| StoreError::Batch(format!("rocksdb read worker: {e}")))?
    }

    fn batch(&self, batch: &BatchHandle) -> Result<Arc<RocksBatch>, StoreError> {
        let crate::types::BatchInner::Rocksdb(batch) = &batch.inner else {
            return Err(StoreError::Corrupt(
                "batch was opened by a different backend".into(),
            ));
        };
        if !Arc::ptr_eq(&self.db, &batch.db) {
            return Err(StoreError::Corrupt(
                "batch belongs to a different rocksdb instance".into(),
            ));
        }
        Ok(batch.clone())
    }

    async fn mutate<T: Send + 'static>(
        &self,
        batch: &BatchHandle,
        operation: &'static str,
        f: impl FnOnce(&mut View<'_>) -> Result<T, StoreError> + Send + 'static,
    ) -> Result<T, StoreError> {
        let batch = self.batch(batch)?;
        let permit = self
            .workers
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| StoreError::Batch(e.to_string()))?;
        batch.in_flight.fetch_add(1, Ordering::SeqCst);
        let lease = StageLease(batch.clone());
        tokio::task::spawn_blocking(move || {
            let _lease = lease;
            let _permit = permit;
            let started = Instant::now();
            let mut state = batch
                .state
                .lock()
                .map_err(|_| StoreError::Batch("rocksdb batch mutex poisoned".into()))?;
            if state.failed || state.finished {
                return Err(StoreError::Batch(
                    "rocksdb batch previously failed; drop it".into(),
                ));
            }
            let mut view = View {
                snapshot: batch.db.snapshot(),
                families: families(&batch.db)?,
                pending: &mut state.pending,
            };
            let result = f(&mut view);
            drop(view);
            if result.is_err() {
                state.failed = true;
            }
            log::debug!(
                "rocksdb stage operation={operation} elapsed_us={} pending_keys={} success={}",
                started.elapsed().as_micros(),
                state.pending.len(),
                result.is_ok()
            );
            result
        })
        .await
        .map_err(|e| StoreError::Batch(format!("rocksdb stage worker: {e}")))?
    }

    fn log_properties(db: &DB, options: &Options) {
        use ::rocksdb::statistics::Ticker;
        log::debug!(
            "rocksdb counters stall_us_total={} bytes_written_total={} bytes_read_total={} wal_bytes_written_total={} wal_syncs_total={} compaction_read_bytes_total={} compaction_write_bytes_total={} flush_write_bytes_total={} cache_hits_total={} cache_misses_total={}",
            options.get_ticker_count(Ticker::StallMicros),
            options.get_ticker_count(Ticker::BytesWritten),
            options.get_ticker_count(Ticker::BytesRead),
            options.get_ticker_count(Ticker::WalFileBytes),
            options.get_ticker_count(Ticker::WalFileSynced),
            options.get_ticker_count(Ticker::CompactReadBytes),
            options.get_ticker_count(Ticker::CompactWriteBytes),
            options.get_ticker_count(Ticker::FlushWriteBytes),
            options.get_ticker_count(Ticker::BlockCacheHit),
            options.get_ticker_count(Ticker::BlockCacheMiss)
        );
        let get = |name| db.property_int_value(name).ok().flatten().unwrap_or(0);
        // Per-family figures: the default family holds only metadata.
        let sum = |name| -> u64 {
            FAMILIES
                .iter()
                .filter_map(|family| db.cf_handle(family))
                .map(|handle| {
                    db.property_int_value_cf(handle, name)
                        .ok()
                        .flatten()
                        .unwrap_or(0)
                })
                .sum()
        };
        log::debug!(
            "rocksdb stats memtable_bytes={} block_cache_bytes={} pending_compaction_bytes={} live_sst_bytes={} running_compactions={} running_flushes={} write_stopped={} background_errors={}",
            sum("rocksdb.cur-size-all-mem-tables"),
            get("rocksdb.block-cache-usage"),
            sum("rocksdb.estimate-pending-compaction-bytes"),
            sum("rocksdb.live-sst-files-size"),
            get("rocksdb.num-running-compactions"),
            get("rocksdb.num-running-flushes"),
            get("rocksdb.is-write-stopped"),
            get("rocksdb.background-errors")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BlockStore;

    #[tokio::test]
    async fn cancelled_stage_retains_writer_until_the_worker_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let store = RocksDbStore::open(&dir.path().join("rocks")).await.unwrap();
        let batch = store.begin().await.unwrap();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let mut mutation = Box::pin(store.mutate(&batch, "cancel_probe", move |view| {
            entered_tx.send(()).unwrap();
            release_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            view.put(b"!cancel_probe".to_vec(), vec![1]);
            Ok(())
        }));
        tokio::select! {
            _ = entered_rx => {},
            result = &mut mutation => panic!("stage finished early: {result:?}"),
        }
        drop(mutation);
        drop(batch);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), store.begin())
                .await
                .is_err()
        );
        release_tx.send(()).unwrap();
        let batch = tokio::time::timeout(std::time::Duration::from_secs(5), store.begin())
            .await
            .unwrap()
            .unwrap();
        drop(batch);
        assert!(store.db.get(b"!cancel_probe").unwrap().is_none());
    }
}
