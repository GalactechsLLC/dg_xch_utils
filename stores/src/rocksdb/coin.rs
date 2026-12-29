use super::*;
use crate::{BlockStore, CoinStore};
use async_trait::async_trait;
use dg_xch_core::blockchain::coin_record::CoinRecord;
#[cfg(feature = "coin-index")]
use dg_xch_core::protocols::wallet::{CoinState, CoinStateFilters};

fn coin(view: &View<'_>, id: &Bytes32) -> Result<Option<CoinRecord>, StoreError> {
    view.get(&key(COIN, id))?
        .map(|bytes| decode(&bytes))
        .transpose()
}

// What a puzzle-hash entry carries, so history, balance and wallet pages are answered
// from the index and only the coins actually returned are read.
#[cfg(feature = "coin-index")]
#[derive(Clone, Copy)]
struct PuzzleEntry {
    confirmed: u32,
    spent: u32,
    amount: u64,
}

#[cfg(feature = "coin-index")]
impl PuzzleEntry {
    fn decode(bytes: &[u8]) -> Result<Self, StoreError> {
        let bytes: [u8; 16] = bytes
            .try_into()
            .map_err(|_| StoreError::Corrupt("invalid rocksdb puzzle entry".into()))?;
        Ok(Self {
            confirmed: u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            spent: u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            amount: u64::from_be_bytes([
                bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14],
                bytes[15],
            ]),
        })
    }
}

fn coin_indexes(id: &Bytes32, record: &CoinRecord) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut entries = vec![(
        index(CONFIRMED, record.confirmed_block_index.to_be_bytes(), id),
        Vec::new(),
    )];
    if record.spent_block_index > 0 {
        entries.push((
            index(SPENT, record.spent_block_index.to_be_bytes(), id),
            Vec::new(),
        ));
    }
    #[cfg(feature = "coin-index")]
    {
        let mut value = Vec::with_capacity(16);
        value.extend_from_slice(&record.confirmed_block_index.to_be_bytes());
        value.extend_from_slice(&record.spent_block_index.to_be_bytes());
        value.extend_from_slice(&record.coin.amount.to_be_bytes());
        entries.push((index(PUZZLE, record.coin.puzzle_hash, id), value));
        entries.push((index(PARENT, record.coin.parent_coin_info, id), Vec::new()));
        entries.push((counts::amount_key(id, record), Vec::new()));
        entries.push((counts::state_key(id, record), Vec::new()));
    }
    entries
}

type CoinWrites = Vec<(Vec<u8>, Option<Vec<u8>>)>;

fn coin_writes(
    id: &Bytes32,
    old: Option<&CoinRecord>,
    value: Option<&CoinRecord>,
) -> Result<CoinWrites, StoreError> {
    let old_entries = old.map(|r| coin_indexes(id, r)).unwrap_or_default();
    let new_entries = value.map(|r| coin_indexes(id, r)).unwrap_or_default();
    let mut writes = Vec::with_capacity(old_entries.len() + new_entries.len() + 1);
    for (k, _) in &old_entries {
        if !new_entries.iter().any(|(new, _)| new == k) {
            writes.push((k.clone(), None));
        }
    }
    for entry in new_entries {
        if !old_entries.contains(&entry) {
            writes.push((entry.0, Some(entry.1)));
        }
    }
    writes.push((
        key(COIN, id),
        value.map(|r| r.to_bytes(VERSION)).transpose()?,
    ));
    Ok(writes)
}

fn write_coin(
    view: &mut View<'_>,
    id: &Bytes32,
    value: Option<CoinRecord>,
) -> Result<(), StoreError> {
    let old = coin(view, id)?;
    let delta = counts::CoinGate::read(view)?.tally(id, old.as_ref(), value.as_ref());
    view.pending
        .extend(coin_writes(id, old.as_ref(), value.as_ref())?);
    counts::adjust(view, COIN_COUNTS, delta)
}

fn prepare_changes(
    changes: &[crate::types::OwnedCoinChanges],
    workers: &rayon::ThreadPool,
) -> crate::types::PreparedCoinWindow {
    use rayon::prelude::*;
    let hashed: Vec<Vec<_>> = workers.install(|| {
        changes
            .par_iter()
            .map(|change| {
                let chunks: Vec<Vec<_>> = change
                    .additions
                    .par_chunks(512)
                    .map(|records| {
                        dg_xch_core::compute::measure(
                            dg_xch_core::compute::Phase::CoinPrepare,
                            || {
                                records
                                    .iter()
                                    .map(|record| {
                                        (
                                            record.coin.name(),
                                            CoinRecord {
                                                confirmed_block_index: change.height,
                                                spent_block_index: 0,
                                                spent: false,
                                                timestamp: change.timestamp,
                                                ..*record
                                            },
                                        )
                                    })
                                    .collect()
                            },
                        )
                    })
                    .collect();
                chunks.into_iter().flatten().collect()
            })
            .collect()
    });
    let mut additions = HashMap::new();
    let mut removals = HashMap::new();
    for (change, records) in changes.iter().zip(hashed) {
        for (id, record) in records {
            removals.remove(&id);
            additions.insert(id, record);
        }
        for id in &change.removals {
            if let Some(record) = additions.get_mut(id) {
                record.spent_block_index = change.height;
                record.spent = change.height != 0;
            } else {
                removals.insert(*id, change.height);
            }
        }
    }
    let hints = if cfg!(feature = "hint") {
        let mut pairs: Vec<_> = changes
            .iter()
            .flat_map(|c| c.hints.iter().copied())
            .collect();
        pairs.sort_unstable_by_key(|(hint, id)| (hint.bytes(), id.bytes()));
        pairs.dedup();
        pairs
    } else {
        Vec::new()
    };
    crate::types::PreparedCoinWindow::Rocksdb {
        additions: additions.into_iter().collect(),
        removals: removals.into_iter().collect(),
        hints,
    }
}

fn apply_prepared(
    view: &mut View<'_>,
    prepared: crate::types::PreparedCoinWindow,
    workers: &rayon::ThreadPool,
) -> Result<(), StoreError> {
    use rayon::prelude::*;
    let crate::types::PreparedCoinWindow::Rocksdb {
        additions,
        removals,
        hints: pairs,
    } = prepared
    else {
        return Err(StoreError::Batch(
            "coins prepared by another backend".into(),
        ));
    };
    let gate = counts::CoinGate::read(view)?;
    // Every id occurs once. Read the current batch overlay here, never a pre-writer snapshot.
    let writes: Result<Vec<(Vec<_>, [i64; 2])>, StoreError> = workers.install(|| {
        additions
            .par_chunks(512)
            .map(|chunk| {
                dg_xch_core::compute::measure(dg_xch_core::compute::Phase::CoinPrepare, || {
                    let mut writes = Vec::new();
                    let mut delta = [0i64; 2];
                    let keys: Vec<_> = chunk.iter().map(|(id, _)| key(COIN, id)).collect();
                    for ((id, value), bytes) in chunk.iter().zip(view.get_many(&keys)?) {
                        let old = bytes.as_deref().map(decode::<CoinRecord>).transpose()?;
                        let change = gate.tally(id, old.as_ref(), Some(value));
                        delta = [delta[0] + change[0], delta[1] + change[1]];
                        writes.extend(coin_writes(id, old.as_ref(), Some(value))?);
                    }
                    Ok((writes, delta))
                })
            })
            .chain(removals.par_chunks(512).map(|chunk| {
                dg_xch_core::compute::measure(dg_xch_core::compute::Phase::CoinPrepare, || {
                    let mut writes = Vec::new();
                    let mut delta = [0i64; 2];
                    let keys: Vec<_> = chunk.iter().map(|(id, _)| key(COIN, id)).collect();
                    for ((id, height), bytes) in chunk.iter().zip(view.get_many(&keys)?) {
                        let Some(old) = bytes.as_deref().map(decode::<CoinRecord>).transpose()?
                        else {
                            continue;
                        };
                        let mut value = old;
                        value.spent_block_index = *height;
                        value.spent = *height != 0;
                        let change = gate.tally(id, Some(&old), Some(&value));
                        delta = [delta[0] + change[0], delta[1] + change[1]];
                        writes.extend(coin_writes(id, Some(&old), Some(&value))?);
                    }
                    Ok((writes, delta))
                })
            }))
            .collect()
    });
    let mut delta = [0i64; 2];
    for (writes, change) in writes? {
        view.pending.extend(writes);
        delta = [delta[0] + change[0], delta[1] + change[1]];
    }
    counts::adjust(view, COIN_COUNTS, delta)?;
    hints(view, &pairs)
}

fn apply(
    view: &mut View<'_>,
    h: u32,
    timestamp: u64,
    additions: &[CoinRecord],
    removals: &[Bytes32],
) -> Result<(), StoreError> {
    for addition in additions {
        let value = CoinRecord {
            confirmed_block_index: h,
            spent_block_index: 0,
            spent: false,
            timestamp,
            ..*addition
        };
        write_coin(view, &value.coin.name(), Some(value))?;
    }
    for id in removals {
        if let Some(old) = coin(view, id)? {
            let mut value = old;
            value.spent_block_index = h;
            value.spent = h != 0;
            let delta = counts::CoinGate::read(view)?.tally(id, Some(&old), Some(&value));
            view.pending
                .extend(coin_writes(id, Some(&old), Some(&value))?);
            counts::adjust(view, COIN_COUNTS, delta)?;
        }
    }
    Ok(())
}

// Only a hint that is not stored yet is written, so the hint count stays exact.
fn hints(view: &mut View<'_>, pairs: &[(Bytes32, Bytes32)]) -> Result<(), StoreError> {
    #[cfg(feature = "hint")]
    {
        let mut keys: Vec<_> = pairs
            .iter()
            .map(|(hint, id)| index(HINT, hint, id))
            .collect();
        keys.sort_unstable();
        keys.dedup();
        let mut added = 0i64;
        for chunk in keys.chunks(512) {
            let stored = view.get_many(chunk)?;
            for (key, stored) in chunk.iter().zip(stored) {
                if stored.is_none() {
                    view.put(key.clone(), Vec::new());
                    added += 1;
                }
            }
        }
        counts::adjust(view, HINT_COUNT, [added, 0])?;
    }
    #[cfg(not(feature = "hint"))]
    let _ = (view, pairs);
    Ok(())
}

fn rollback_coins(view: &mut View<'_>, fork: u32) -> Result<u64, StoreError> {
    let mut count = 0;
    for prefix in [CONFIRMED, SPENT] {
        let mut names = Vec::new();
        if let Some(start) = fork.checked_add(1) {
            view.scan_from(&[prefix], &key(prefix, start.to_be_bytes()), |k, _| {
                if k.len() != 37 {
                    return Err(StoreError::Corrupt("invalid rocksdb height index".into()));
                }
                names.push(hash(&k[5..])?);
                Ok(true)
            })?;
        }
        for id in names {
            let Some(mut value) = coin(view, &id)? else {
                return Err(StoreError::Corrupt("dangling rocksdb height index".into()));
            };
            if prefix == CONFIRMED {
                write_coin(view, &id, None)?;
            } else {
                value.spent_block_index = 0;
                value.spent = false;
                write_coin(view, &id, Some(value))?;
            }
            count += 1;
        }
    }
    // Hint mappings intentionally survive rollback, matching the existing store contract.
    log::info!("rocksdb rollback_coins fork_height={fork} reverted={count}");
    Ok(count)
}

#[cfg(feature = "coin-index")]
fn indexed_coins(
    view: &View<'_>,
    prefix: &[u8],
    mut visit: impl FnMut(CoinRecord) -> Result<bool, StoreError>,
) -> Result<(), StoreError> {
    view.scan(prefix, |k, _| {
        if k.len() != prefix.len() + 32 {
            return Err(StoreError::Corrupt("invalid rocksdb coin index".into()));
        }
        let id = hash(&k[prefix.len()..])?;
        let value = coin(view, &id)?
            .ok_or_else(|| StoreError::Corrupt("dangling rocksdb coin index".into()))?;
        visit(value)
    })
}

// Visit a puzzle hash's entries in coin-id order, starting after `after` when given.
#[cfg(feature = "coin-index")]
fn puzzle_entries(
    view: &View<'_>,
    ph: &Bytes32,
    after: Option<&Bytes32>,
    mut visit: impl FnMut(Bytes32, PuzzleEntry) -> Result<bool, StoreError>,
) -> Result<(), StoreError> {
    let prefix = key(PUZZLE, ph);
    let start = after.map_or_else(|| prefix.clone(), |id| index(PUZZLE, ph, id));
    view.scan_from(&prefix, &start, |k, value| {
        if k.len() != prefix.len() + 32 {
            return Err(StoreError::Corrupt("invalid rocksdb puzzle index".into()));
        }
        let id = hash(&k[prefix.len()..])?;
        if after == Some(&id) {
            return Ok(true);
        }
        visit(id, PuzzleEntry::decode(value)?)
    })
}

#[cfg(feature = "coin-index")]
pub(super) fn coins(view: &View<'_>, ids: &[Bytes32]) -> Result<Vec<CoinRecord>, StoreError> {
    let mut result = Vec::with_capacity(ids.len());
    for chunk in ids.chunks(512) {
        let keys: Vec<_> = chunk.iter().map(|id| key(COIN, id)).collect();
        for bytes in view.get_many(&keys)? {
            let bytes =
                bytes.ok_or_else(|| StoreError::Corrupt("dangling rocksdb coin index".into()))?;
            result.push(decode::<CoinRecord>(&bytes)?);
        }
    }
    Ok(result)
}

// The counts and the amount index of an upgraded database are complete only once the
// background pass has reached the last coin. Until then there is no partial answer.
fn browse_ready(view: &View<'_>) -> Result<(), StoreError> {
    if view.get(COIN_BUILD)?.is_some() {
        return Err(StoreError::Io(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "Coin counts and the amount index are still being built for this database; retry later",
        )));
    }
    Ok(())
}

#[async_trait]
impl CoinStore for RocksDbStore {
    fn supports_explorer_queries(&self) -> bool {
        cfg!(feature = "coin-index")
    }

    fn supports_wallet_sync(&self) -> bool {
        cfg!(feature = "hint")
    }

    fn supports_coin_browse(&self) -> bool {
        true
    }

    async fn coin_counts(&self) -> Result<(u64, u64), StoreError> {
        self.read("coin_counts", |view| {
            browse_ready(view)?;
            let [total, spent] = counts::pair(view.get(COIN_COUNTS)?.as_deref())?;
            Ok((total, spent))
        })
        .await
    }

    #[cfg(feature = "coin-index")]
    async fn coin_list(
        &self,
        request: &dg_xch_core::protocols::explorer::CoinListRequest,
        height: u32,
    ) -> Result<(u64, Vec<CoinRecord>), StoreError> {
        request
            .validate()
            .map_err(|e| StoreError::Corrupt(e.into()))?;
        let request = request.clone();
        self.read("coin_list", move |view| {
            browse_ready(view)?;
            browse::coin_list(view, &request, height)
        })
        .await
    }

    #[cfg(feature = "hint")]
    async fn wallet_coin_records(
        &self,
        request: &dg_xch_core::protocols::wallet_sync::WalletCoinRecordsRequest,
        height: u32,
    ) -> Result<dg_xch_core::protocols::wallet_sync::WalletCoinRecordsResponse, StoreError> {
        request.validate().map_err(StoreError::Corrupt)?;
        let request = request.clone();
        self.read("wallet_coin_records", move |view| {
            // Each selector contributes its first limit + 1 ids after the cursor, so the
            // first limit + 1 ids of the union are among them.
            let take = request.limit as usize + 1;
            let mut page = std::collections::BTreeSet::new();
            let puzzle_hashes: std::collections::HashSet<_> =
                request.puzzle_hashes.iter().copied().collect();
            for ph in puzzle_hashes {
                let mut taken = 0;
                puzzle_entries(view, &ph, request.cursor.as_ref(), |id, entry| {
                    if entry.confirmed <= height {
                        page.insert(id.bytes());
                        taken += 1;
                    }
                    Ok(taken < take)
                })?;
            }
            let hints: std::collections::HashSet<_> = request.hints.iter().copied().collect();
            for hint in hints {
                let prefix = key(HINT, hint);
                let start = request
                    .cursor
                    .as_ref()
                    .map_or_else(|| prefix.clone(), |id| index(HINT, hint, id));
                let mut taken = 0;
                view.scan_from(&prefix, &start, |k, _| {
                    let id = hash(&k[prefix.len()..])?;
                    if request.cursor == Some(id) {
                        return Ok(true);
                    }
                    // A hint can name a coin that was rolled back or never confirmed.
                    if coin(view, &id)?.is_some_and(|c| c.confirmed_block_index <= height) {
                        page.insert(id.bytes());
                        taken += 1;
                    }
                    Ok(taken < take)
                })?;
            }
            let ids: Vec<_> = page.into_iter().take(take).map(Bytes32::from).collect();
            let records = coins(view, &ids)?;
            Ok(crate::wallet_sync::response(&request, height, records))
        })
        .await
    }

    #[cfg(feature = "coin-index")]
    async fn coin_page(
        &self,
        request: &dg_xch_core::protocols::explorer::CoinPageRequest,
        height: u32,
    ) -> Result<Vec<CoinRecord>, StoreError> {
        request
            .validate()
            .map_err(|e| StoreError::Corrupt(e.into()))?;
        let request = request.clone();
        self.read("coin_page", move |view| {
            let started = std::time::Instant::now();
            let mut page = std::collections::BTreeMap::new();
            let capacity = (request.offset + request.limit) as usize;
            let (prefix, ids) = if request.parent_ids.is_empty() {
                (PUZZLE, &request.puzzle_hashes)
            } else {
                (PARENT, &request.parent_ids)
            };
            let hashes: std::collections::HashSet<_> = ids.iter().copied().collect();
            let mut keep = |mut coin: CoinRecord| {
                if coin.spent_block_index > height {
                    coin.spent_block_index = 0;
                    coin.spent = false;
                }
                page.insert(
                    (
                        coin.confirmed_block_index,
                        Vec::<u8>::from(coin.coin.name()),
                    ),
                    coin,
                );
                if page.len() > capacity {
                    page.pop_first();
                }
            };
            if prefix == PUZZLE {
                // Rank on the index entries alone, then read only the page that survives.
                let mut newest = std::collections::BTreeSet::new();
                for ph in hashes {
                    puzzle_entries(view, &ph, None, |id, entry| {
                        crate::explorer::work_deadline(started)?;
                        let spent = entry.spent != 0 && entry.spent <= height;
                        if entry.confirmed <= height
                            && request.spent.is_none_or(|wanted| wanted == spent)
                        {
                            newest.insert((entry.confirmed, id.bytes()));
                            if newest.len() > capacity {
                                newest.pop_first();
                            }
                        }
                        Ok(true)
                    })?;
                }
                let ids: Vec<_> = newest
                    .into_iter()
                    .map(|(_, id)| Bytes32::from(id))
                    .collect();
                for coin in coins(view, &ids)? {
                    keep(coin);
                }
            } else {
                for parent in hashes {
                    indexed_coins(view, &key(prefix, parent), |coin| {
                        crate::explorer::work_deadline(started)?;
                        let spent = coin.spent_block_index != 0 && coin.spent_block_index <= height;
                        if coin.confirmed_block_index <= height
                            && request.spent.is_none_or(|wanted| wanted == spent)
                        {
                            keep(coin);
                        }
                        Ok(true)
                    })?;
                }
            }
            Ok(page
                .into_values()
                .rev()
                .skip(request.offset as usize)
                .take(request.limit as usize)
                .collect())
        })
        .await
    }
    #[cfg(feature = "coin-index")]
    async fn coin_summary(
        &self,
        ph: &Bytes32,
        height: u32,
    ) -> Result<dg_xch_core::protocols::explorer::CoinSummary, StoreError> {
        let ph = *ph;
        self.read("coin_summary", move |view| {
            // The index entry carries everything the totals need except the timestamp, and
            // timestamps rise with the confirmation height. So the scan reads no coin record,
            // and only the oldest and newest coins are fetched for their timestamps.
            let started = std::time::Instant::now();
            let mut total = crate::explorer::Summary::default();
            let mut ends: Option<((u32, Bytes32), (u32, Bytes32))> = None;
            puzzle_entries(view, &ph, None, |id, entry| {
                crate::explorer::work_deadline(started)?;
                if entry.confirmed > height {
                    return Ok(true);
                }
                total.add_entry(entry.confirmed, entry.spent, entry.amount, height)?;
                let here = (entry.confirmed, id);
                ends = Some(match ends {
                    None => (here, here),
                    Some((first, last)) => (
                        if here.0 < first.0 { here } else { first },
                        if here.0 > last.0 { here } else { last },
                    ),
                });
                Ok(true)
            })?;
            if let Some(((_, first), (_, last))) = ends {
                let stamps = coins(view, &[first, last])?;
                total.seen(stamps[0].timestamp, stamps[1].timestamp);
            }
            Ok(total.finish())
        })
        .await
    }

    async fn get_coin_record(&self, name: &Bytes32) -> Result<Option<CoinRecord>, StoreError> {
        let name = *name;
        self.read("coin", move |view| coin(view, &name)).await
    }
    async fn get_coin_records(&self, names: &[Bytes32]) -> Result<Vec<CoinRecord>, StoreError> {
        let names = names.to_vec();
        self.read("coins", move |view| {
            let mut result = Vec::with_capacity(names.len());
            for chunk in names.chunks(512) {
                let keys: Vec<_> = chunk.iter().map(|id| key(COIN, id)).collect();
                for bytes in view.get_many(&keys)?.into_iter().flatten() {
                    result.push(decode::<CoinRecord>(&bytes)?);
                }
            }
            log::debug!(
                "rocksdb coins requested={} found={}",
                names.len(),
                result.len()
            );
            Ok(result)
        })
        .await
    }
    async fn apply_block(
        &self,
        h: u32,
        timestamp: u64,
        additions: &[CoinRecord],
        removals: &[Bytes32],
    ) -> Result<(), StoreError> {
        let mut batch = self.begin().await?;
        self.apply_block_in(&mut batch, h, timestamp, additions, removals)
            .await?;
        self.commit(batch).await
    }
    async fn apply_block_in(
        &self,
        batch: &mut BatchHandle,
        h: u32,
        timestamp: u64,
        additions: &[CoinRecord],
        removals: &[Bytes32],
    ) -> Result<(), StoreError> {
        let additions = additions.to_vec();
        let removals = removals.to_vec();
        self.mutate(batch, "coin_deltas", move |view| {
            log::debug!(
                "rocksdb coin_deltas height={h} additions={} removals={}",
                additions.len(),
                removals.len()
            );
            apply(view, h, timestamp, &additions, &removals)
        })
        .await
    }
    async fn prepare_coin_window(
        &self,
        changes: Vec<crate::types::OwnedCoinChanges>,
    ) -> Result<crate::types::PreparedCoinWindow, StoreError> {
        let workers = self.coin_workers.clone();
        let telemetry = self.telemetry.clone();
        tokio::task::spawn_blocking(move || {
            let _timer = telemetry.coin_prepare.start();
            let input = changes
                .iter()
                .map(|c| c.additions.len() + c.removals.len() + c.hints.len())
                .sum::<usize>();
            let prepared = prepare_changes(&changes, &workers);
            if let crate::types::PreparedCoinWindow::Rocksdb {
                additions,
                removals,
                hints,
            } = &prepared
            {
                telemetry
                    .coin_prepare_input_rows
                    .fetch_add(input as u64, Ordering::Relaxed);
                telemetry.coin_prepare_output_rows.fetch_add(
                    (additions.len() + removals.len() + hints.len()) as u64,
                    Ordering::Relaxed,
                );
            }
            Ok(prepared)
        })
        .await
        .map_err(|e| StoreError::Batch(format!("rocksdb coin preparation: {e}")))?
    }

    async fn apply_prepared_coin_window_in(
        &self,
        batch: &mut BatchHandle,
        prepared: crate::types::PreparedCoinWindow,
    ) -> Result<(), StoreError> {
        let workers = self.coin_workers.clone();
        self.mutate(batch, "coin_window", move |view| {
            apply_prepared(view, prepared, &workers)
        })
        .await
    }

    async fn apply_coin_window_in(
        &self,
        batch: &mut BatchHandle,
        changes: &[crate::types::CoinChanges<'_>],
    ) -> Result<(), StoreError> {
        let changes = changes
            .iter()
            .map(|c| crate::types::OwnedCoinChanges {
                height: c.height,
                timestamp: c.timestamp,
                additions: c.additions.to_vec(),
                removals: c.removals.to_vec(),
                hints: c.hints.to_vec(),
            })
            .collect();
        let prepared = self.prepare_coin_window(changes).await?;
        self.apply_prepared_coin_window_in(batch, prepared).await
    }
    async fn rollback_to(&self, fork: u32) -> Result<u64, StoreError> {
        let mut batch = self.begin().await?;
        let count = self.rollback_to_in(&mut batch, fork).await?;
        self.commit(batch).await?;
        Ok(count)
    }
    async fn rollback_to_in(&self, batch: &mut BatchHandle, fork: u32) -> Result<u64, StoreError> {
        self.mutate(batch, "rollback_coins", move |view| {
            rollback_coins(view, fork)
        })
        .await
    }
    async fn apply_hints(&self, pairs: &[(Bytes32, Bytes32)]) -> Result<(), StoreError> {
        let mut batch = self.begin().await?;
        self.apply_hints_in(&mut batch, pairs).await?;
        self.commit(batch).await
    }
    async fn apply_hints_in(
        &self,
        batch: &mut BatchHandle,
        pairs: &[(Bytes32, Bytes32)],
    ) -> Result<(), StoreError> {
        let pairs = pairs.to_vec();
        self.mutate(batch, "hints", move |view| hints(view, &pairs))
            .await
    }
    #[cfg(feature = "coin-index")]
    async fn get_unspent_by_puzzle_hash(
        &self,
        ph: &Bytes32,
    ) -> Result<Vec<CoinRecord>, StoreError> {
        let ph = *ph;
        self.read("unspent_by_puzzle", move |view| {
            let mut ids = Vec::new();
            puzzle_entries(view, &ph, None, |id, entry| {
                if entry.spent == 0 {
                    ids.push(id);
                }
                Ok(true)
            })?;
            coins(view, &ids)
        })
        .await
    }
    #[cfg(feature = "coin-index")]
    async fn get_coins_by_parent(&self, parent: &Bytes32) -> Result<Vec<CoinRecord>, StoreError> {
        let prefix = key(PARENT, parent);
        self.read("coins_by_parent", move |view| {
            let mut result = Vec::new();
            indexed_coins(view, &prefix, |value| {
                result.push(value);
                Ok(true)
            })?;
            Ok(result)
        })
        .await
    }
    #[cfg(feature = "coin-index")]
    async fn get_coins_added_at_height(&self, h: u32) -> Result<Vec<CoinRecord>, StoreError> {
        self.read("coins_added", move |view| {
            let mut result = Vec::new();
            indexed_coins(view, &key(CONFIRMED, h.to_be_bytes()), |value| {
                result.push(value);
                Ok(true)
            })?;
            Ok(result)
        })
        .await
    }
    #[cfg(feature = "coin-index")]
    async fn get_coins_removed_at_height(&self, h: u32) -> Result<Vec<CoinRecord>, StoreError> {
        // A spent height of zero marks an unspent coin: nothing is removed at height zero.
        if h == 0 {
            return Ok(Vec::new());
        }
        self.read("coins_removed", move |view| {
            let mut result = Vec::new();
            indexed_coins(view, &key(SPENT, h.to_be_bytes()), |value| {
                result.push(value);
                Ok(true)
            })?;
            Ok(result)
        })
        .await
    }
    #[cfg(feature = "hint")]
    async fn get_coins_for_hint(
        &self,
        hint: &Bytes32,
        max_items: usize,
    ) -> Result<Vec<Bytes32>, StoreError> {
        let prefix = key(HINT, hint);
        self.read("hint_ids", move |view| {
            let mut result = Vec::new();
            if max_items > 0 {
                view.scan(&prefix, |k, _| {
                    result.push(hash(&k[prefix.len()..])?);
                    Ok(result.len() < max_items)
                })?;
            }
            Ok(result)
        })
        .await
    }
    #[cfg(feature = "coin-index")]
    async fn get_coin_states_by_puzzle_hashes(
        &self,
        hashes: &[Bytes32],
        min_height: u32,
        include_spent: bool,
        max_items: usize,
    ) -> Result<Vec<CoinState>, StoreError> {
        let hashes = hashes.to_vec();
        self.read("coin_states", move |view| {
            let mut result = Vec::new();
            for ph in hashes {
                if result.len() >= max_items {
                    break;
                }
                let mut ids = Vec::new();
                let room = max_items - result.len();
                puzzle_entries(view, &ph, None, |id, entry| {
                    if (entry.confirmed >= min_height || entry.spent >= min_height)
                        && (include_spent || entry.spent == 0)
                    {
                        ids.push(id);
                    }
                    Ok(ids.len() < room)
                })?;
                result.extend(
                    coins(view, &ids)?
                        .iter()
                        .map(crate::traits::coin_state_from_record),
                );
            }
            Ok(result)
        })
        .await
    }
    #[cfg(feature = "coin-index")]
    async fn batch_coin_states_by_puzzle_hashes(
        &self,
        hashes: &[Bytes32],
        min_height: u32,
        filters: &CoinStateFilters,
        max_items: usize,
    ) -> Result<(Vec<CoinState>, Option<u32>), StoreError> {
        let hashes = hashes.to_vec();
        let filters = filters.clone();
        self.read("paged_coin_states", move |view| {
            if !filters.include_spent && !filters.include_unspent {
                return Ok((Vec::new(), None));
            }
            // Rank on index entries and keep the smallest max_items + 1, so a hot puzzle
            // hash costs a scan of small entries and a bounded number of coin reads.
            let cap = max_items
                .checked_add(1)
                .ok_or_else(|| StoreError::Batch("coin-state limit overflow".into()))?;
            let mut ordered = std::collections::BTreeSet::new();
            let mut scanned = 0usize;
            let mut rank = |id: Bytes32, confirmed: u32, spent: u32, amount: u64| {
                scanned += 1;
                let activity = confirmed.max(spent);
                if activity >= min_height
                    && amount >= filters.min_amount
                    && ((spent != 0 && filters.include_spent)
                        || (spent == 0 && filters.include_unspent))
                {
                    ordered.insert((activity, id.bytes()));
                    if ordered.len() > cap {
                        ordered.pop_last();
                    }
                }
            };
            for ph in hashes {
                puzzle_entries(view, &ph, None, |id, entry| {
                    rank(id, entry.confirmed, entry.spent, entry.amount);
                    Ok(true)
                })?;
                #[cfg(feature = "hint")]
                if filters.include_hinted {
                    let prefix = key(HINT, ph);
                    view.scan(&prefix, |k, _| {
                        let id = hash(&k[prefix.len()..])?;
                        if let Some(value) = coin(view, &id)? {
                            rank(
                                id,
                                value.confirmed_block_index,
                                value.spent_block_index,
                                value.coin.amount,
                            );
                        }
                        Ok(true)
                    })?;
                }
            }
            let ids: Vec<_> = ordered
                .into_iter()
                .map(|(_, id)| Bytes32::from(id))
                .collect();
            let merged = coins(view, &ids)?
                .iter()
                .map(|record| {
                    (
                        record.coin.name(),
                        crate::traits::coin_state_from_record(record),
                    )
                })
                .collect();
            let result = crate::traits::page_coin_states(merged, max_items);
            log::debug!(
                "rocksdb paged_coin_states scanned={scanned} returned={} next_height={:?}",
                result.0.len(),
                result.1
            );
            Ok(result)
        })
        .await
    }
}
