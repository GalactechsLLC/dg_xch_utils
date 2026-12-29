//! Running totals kept with every write, and the one-time build of them for a database
//! written before they existed.
//!
//! A total is changed in the same batch as the keys it counts, so it is exact at every
//! commit and through every rollback. A database from schema 2 has none: its coins and
//! blocks are folded in by a background pass that takes the writer for one short chunk at a
//! time. A live write counts a coin or a block only once the pass has gone past it, so
//! nothing is counted twice or missed.
use super::*;
use dg_xch_core::blockchain::coin_record::CoinRecord;
use dg_xch_core::blockchain::full_block::FullBlock;

const COIN_CHUNK: usize = 20_000;
const BLOCK_CHUNK: u32 = 4096;
const BLOCK_READERS: usize = 16;
const BODY_HEAD: u64 = 64 * 1024;

pub(super) fn pair(bytes: Option<&[u8]>) -> Result<[u64; 2], StoreError> {
    let Some(bytes) = bytes else {
        return Ok([0, 0]);
    };
    let bytes: [u8; 16] = bytes
        .try_into()
        .map_err(|_| StoreError::Corrupt("invalid rocksdb counter".into()))?;
    let (first, second) = bytes.split_at(8);
    Ok([
        u64::from_be_bytes(first.try_into().expect("eight bytes")),
        u64::from_be_bytes(second.try_into().expect("eight bytes")),
    ])
}

fn pair_bytes(values: [u64; 2]) -> Vec<u8> {
    let mut bytes = values[0].to_be_bytes().to_vec();
    bytes.extend_from_slice(&values[1].to_be_bytes());
    bytes
}

fn shifted(current: [u64; 2], delta: [i64; 2]) -> Result<[u64; 2], StoreError> {
    let shift = |value: u64, by: i64| {
        value
            .checked_add_signed(by)
            .ok_or_else(|| StoreError::Corrupt("rocksdb counter out of range".into()))
    };
    Ok([shift(current[0], delta[0])?, shift(current[1], delta[1])?])
}

pub(super) fn adjust(
    view: &mut View<'_>,
    counter: &[u8],
    delta: [i64; 2],
) -> Result<(), StoreError> {
    if delta != [0, 0] {
        let next = shifted(pair(view.get(counter)?.as_deref())?, delta)?;
        view.put(counter.to_vec(), pair_bytes(next));
    }
    Ok(())
}

/// How far the coin pass has gone: `None` once every coin is counted.
pub(super) struct CoinGate(Option<Vec<u8>>);

impl CoinGate {
    pub(super) fn read(view: &View<'_>) -> Result<Self, StoreError> {
        Ok(Self(view.get(COIN_BUILD)?))
    }

    fn counts(&self, id: &Bytes32) -> bool {
        match &self.0 {
            None => true,
            Some(last) => !last.is_empty() && id.bytes().as_slice() <= last.as_slice(),
        }
    }

    /// The change one coin write makes to `(total, spent)`.
    pub(super) fn tally(
        &self,
        id: &Bytes32,
        old: Option<&CoinRecord>,
        new: Option<&CoinRecord>,
    ) -> [i64; 2] {
        if !self.counts(id) {
            return [0, 0];
        }
        let spent = |record: Option<&CoinRecord>| {
            i64::from(record.is_some_and(|r| r.spent_block_index > 0))
        };
        [
            i64::from(new.is_some()) - i64::from(old.is_some()),
            spent(new) - spent(old),
        ]
    }
}

/// Coins of one spent state in confirmation order.
pub(super) fn state_key(id: &Bytes32, record: &CoinRecord) -> Vec<u8> {
    let mut key = Vec::with_capacity(38);
    key.push(STATE);
    key.push(u8::from(record.spent_block_index > 0));
    key.extend_from_slice(&record.confirmed_block_index.to_be_bytes());
    key.extend_from_slice(id.as_ref());
    key
}

pub(super) fn amount_key(id: &Bytes32, record: &CoinRecord) -> Vec<u8> {
    let mut key = Vec::with_capacity(42);
    key.push(AMOUNT);
    key.push(u8::from(record.spent_block_index > 0));
    key.extend_from_slice(&record.coin.amount.to_be_bytes());
    key.extend_from_slice(id.as_ref());
    key
}

/// Whether the block pass has classified height `h`, so a live change to it is counted.
pub(super) fn block_counted(view: &View<'_>, h: u32) -> Result<bool, StoreError> {
    Ok(match view.get(BLOCK_SCAN)? {
        None => true,
        Some(next) => h < height(&next)?,
    })
}

/// Start the in-place upgrade of a schema-2 database. The marker and the cursors land in
/// one synced batch, so an interrupted upgrade resumes instead of starting over.
pub(super) fn begin_upgrade(db: &DB) -> Result<(), StoreError> {
    let started = Instant::now();
    let mut hints = 0u64;
    if cfg!(feature = "hint") {
        let family = db
            .cf_handle(FAMILIES[5])
            .ok_or_else(|| StoreError::Corrupt("rocksdb hint family is missing".into()))?;
        for entry in db.iterator_cf(family, IteratorMode::Start) {
            entry?;
            hints += 1;
        }
    }
    let mut batch = WriteBatch::default();
    batch.put(COIN_COUNTS, [0u8; 16]);
    batch.put(BLOCK_COUNTS, [0u8; 16]);
    batch.put(HINT_COUNT, pair_bytes([hints, 0]));
    batch.put(COIN_BUILD, []);
    // The block pass starts at the lowest main-chain height the database holds.
    let blocks = db
        .cf_handle(FAMILIES[6])
        .ok_or_else(|| StoreError::Corrupt("rocksdb block family is missing".into()))?;
    let lowest = match db
        .iterator_cf(blocks, IteratorMode::From(&[MAIN], Direction::Forward))
        .next()
        .transpose()?
    {
        Some((k, _)) if k.len() == 5 && k[0] == MAIN => height(&k[1..])?,
        _ => 0,
    };
    batch.put(BLOCK_SCAN, lowest.to_be_bytes());
    batch.put(SCHEMA, SCHEMA_VERSION);
    let mut write = WriteOptions::default();
    write.set_sync(true);
    db.write_opt(batch, &write)?;
    log::info!(
        "rocksdb schema upgrade started from=2 to=4 hints={hints} elapsed_ms={}; coin counts, the browse indexes and block counts are built in the background",
        started.elapsed().as_millis()
    );
    Ok(())
}

pub(super) fn spawn_builders(
    db: &Arc<DB>,
    writer: &Arc<tokio::sync::Mutex<()>>,
    stop: &Arc<AtomicBool>,
) {
    let pending = |key| matches!(db.get(key), Ok(Some(_)));
    if !pending(COIN_BUILD) && !pending(BLOCK_SCAN) {
        return;
    }
    let (db, writer, stop) = (db.clone(), writer.clone(), stop.clone());
    tokio::spawn(async move {
        // Reading block bodies waits on the disk, not the CPU: the pass gets its own wide
        // pool for as long as it runs, instead of the two or three coin workers.
        let workers = match rayon::ThreadPoolBuilder::new()
            .num_threads(BLOCK_READERS)
            .thread_name(|index| format!("dg-rocks-upgrade-{index}"))
            .build()
        {
            Ok(pool) => Arc::new(pool),
            Err(error) => {
                log::error!("rocksdb schema upgrade could not start its readers error={error}");
                return;
            }
        };
        let started = Instant::now();
        for (name, pass) in [("coins", Pass::Coins), ("blocks", Pass::Blocks)] {
            let mut done = 0u64;
            let mut reported = Instant::now();
            loop {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let step = match pass {
                    Pass::Coins => {
                        // The chunk reads committed coins and writes their entries under the
                        // writer, so no block batch can change a coin in between.
                        let guard = writer.clone().lock_owned().await;
                        let db = db.clone();
                        tokio::task::spawn_blocking(move || {
                            let _guard = guard;
                            coin_chunk(&db)
                        })
                        .await
                    }
                    Pass::Blocks => {
                        let (db, writer, workers) = (db.clone(), writer.clone(), workers.clone());
                        tokio::task::spawn_blocking(move || block_chunk(&db, &writer, &workers))
                            .await
                    }
                };
                match step {
                    Ok(Ok(Some(count))) => done += count,
                    Ok(Ok(None)) => break,
                    Ok(Err(error)) => {
                        log::error!(
                            "rocksdb schema upgrade failed pass={name} error={error}; it resumes at the next start"
                        );
                        return;
                    }
                    Err(error) => {
                        log::error!(
                            "rocksdb schema upgrade worker failed pass={name} error={error}"
                        );
                        return;
                    }
                }
                if reported.elapsed().as_secs() >= 30 {
                    reported = Instant::now();
                    log::info!(
                        "rocksdb schema upgrade progress pass={name} done={done} elapsed_secs={}",
                        started.elapsed().as_secs()
                    );
                }
                // Let a waiting block batch take the writer between chunks.
                tokio::task::yield_now().await;
            }
            log::info!(
                "rocksdb schema upgrade pass complete pass={name} done={done} elapsed_secs={}",
                started.elapsed().as_secs()
            );
        }
    });
}

#[derive(Clone, Copy)]
enum Pass {
    Coins,
    Blocks,
}

// Fold the next coins into the counts and the amount index. The caller holds the writer.
fn coin_chunk(db: &DB) -> Result<Option<u64>, StoreError> {
    let Some(last) = db.get(COIN_BUILD)? else {
        return Ok(None);
    };
    let families = families(db)?;
    let start = if last.is_empty() {
        vec![COIN]
    } else {
        key(COIN, &last)
    };
    let mut batch = WriteBatch::default();
    let mut delta = [0i64; 2];
    let mut newest = None;
    for entry in db.iterator_cf(families[1], IteratorMode::From(&start, Direction::Forward)) {
        let (k, value) = entry?;
        if k.len() != 33 || k[0] != COIN {
            return Err(StoreError::Corrupt("invalid rocksdb coin key".into()));
        }
        if !last.is_empty() && k[1..] == last[..] {
            continue;
        }
        let record: CoinRecord = decode(&value)?;
        let id = hash(&k[1..])?;
        delta[0] += 1;
        delta[1] += i64::from(record.spent_block_index > 0);
        if cfg!(feature = "coin-index") {
            batch.put_cf(families[8], amount_key(&id, &record), []);
            batch.put_cf(families[8], state_key(&id, &record), []);
        }
        newest = Some(id);
        if delta[0] as usize == COIN_CHUNK {
            break;
        }
    }
    match &newest {
        Some(id) => batch.put(COIN_BUILD, id.bytes()),
        None => batch.delete(COIN_BUILD),
    }
    batch.put(
        COIN_COUNTS,
        pair_bytes(shifted(pair(db.get(COIN_COUNTS)?.as_deref())?, delta)?),
    );
    db.write(batch)?;
    Ok(Some(delta[0] as u64))
}

// Whether a stored body has a proof that is not compact. The proofs are the first fields of
// a block, so only the head of the body is decompressed and parsed; a body whose head is
// too short for them is decoded whole.
fn bulky(body: &[u8], head: u64) -> Result<bool, StoreError> {
    use dg_xch_core::blockchain::reward_chain_block::RewardChainBlock;
    use dg_xch_core::blockchain::subslot_bundle::SubSlotBundle;
    use dg_xch_core::blockchain::vdf_proof::VdfProof;
    use std::io::Read;
    let mut start = Vec::new();
    zstd::stream::read::Decoder::new(body)?
        .take(head)
        .read_to_end(&mut start)?;
    let mut cursor = Cursor::new(&start[..]);
    let proofs = (|| -> Result<bool, std::io::Error> {
        let slots = Vec::<SubSlotBundle>::from_bytes(&mut cursor, VERSION)?;
        RewardChainBlock::from_bytes(&mut cursor, VERSION)?;
        let sp = Option::<VdfProof>::from_bytes(&mut cursor, VERSION)?;
        let ip = VdfProof::from_bytes(&mut cursor, VERSION)?;
        Ok(!FullBlock::proofs_are_compact(&slots, sp.as_ref(), &ip))
    })();
    match proofs {
        Ok(bulky) => Ok(bulky),
        Err(_) => {
            let block: FullBlock = decode(&zstd::decode_all(body)?)?;
            Ok(!block.is_fully_compactified())
        }
    }
}

fn uncompact_key(h: u32, id: &Bytes32) -> Vec<u8> {
    index(UNCOMPACT, h.to_be_bytes(), id)
}

// Classify the next main-chain bodies. Decoding runs without the writer; the result is
// written under it, and a body that changed in between is classified again.
fn block_chunk(
    db: &DB,
    writer: &tokio::sync::Mutex<()>,
    workers: &rayon::ThreadPool,
) -> Result<Option<u64>, StoreError> {
    use rayon::prelude::*;
    let Some(next) = db.get(BLOCK_SCAN)? else {
        return Ok(None);
    };
    let first = height(&next)?;
    let families = families(db)?;
    let uncompact = |bytes: &[u8]| bulky(bytes, BODY_HEAD);
    let read = |h: u32| -> Result<Option<(u32, Bytes32, Vec<u8>)>, StoreError> {
        let Some(id) = db.get_cf(families[6], key(MAIN, h.to_be_bytes()))? else {
            return Ok(None);
        };
        let id = hash(&id)?;
        Ok(db
            .get_cf(families[7], key(BODY, id))?
            .map(|body| (h, id, body)))
    };
    let heights: Vec<u32> = (first..first.saturating_add(BLOCK_CHUNK)).collect();
    // Nothing committed since this point means every body read below is still current.
    let read_at = db.latest_sequence_number();
    let seen: Vec<_> = workers.install(|| {
        heights
            .par_iter()
            .map(|h| {
                read(*h)?
                    .map(|(h, id, body)| Ok((h, id, uncompact(&body)?, body)))
                    .transpose()
            })
            .collect::<Result<Vec<_>, StoreError>>()
    })?;
    let _guard = writer.blocking_lock();
    let unchanged = db.latest_sequence_number() == read_at;
    let peak = match db.get(PEAK)? {
        Some(bytes) if bytes.len() == 36 => Some(height(&bytes[32..])?),
        Some(_) => return Err(StoreError::Corrupt("invalid rocksdb peak".into())),
        None => None,
    };
    let mut batch = WriteBatch::default();
    let mut delta = [0i64; 2];
    let mut end = first;
    for (h, was) in heights.iter().zip(seen) {
        if peak.is_none_or(|peak| *h > peak) {
            break;
        }
        end = h + 1;
        let (h, id, flag) = if unchanged {
            match was {
                Some((h, id, flag, _)) => (h, id, flag),
                None => continue,
            }
        } else {
            // A commit landed while the bodies were being read: look at each again.
            let Some((h, id, body)) = read(*h)? else {
                continue;
            };
            let flag = match was {
                Some((_, seen_id, flag, seen_body)) if seen_id == id && seen_body == body => flag,
                _ => uncompact(&body)?,
            };
            (h, id, flag)
        };
        if flag {
            batch.put_cf(families[6], uncompact_key(h, &id), []);
            delta[1] += 1;
        } else {
            batch.delete_cf(families[6], uncompact_key(h, &id));
            delta[0] += 1;
        }
    }
    // Past the peak there is nothing left to classify, and new blocks count themselves.
    if end == first {
        batch.delete(BLOCK_SCAN);
        db.write(batch)?;
        return Ok(None);
    }
    batch.put(BLOCK_SCAN, end.to_be_bytes());
    batch.put(
        BLOCK_COUNTS,
        pair_bytes(shifted(pair(db.get(BLOCK_COUNTS)?.as_deref())?, delta)?),
    );
    db.write(batch)?;
    Ok(Some(u64::from(end - first)))
}

/// The class of the block at `(h, id)` for the block counts: `None` without a body,
/// otherwise whether a proof is still bulky.
pub(super) fn block_class(
    view: &View<'_>,
    h: u32,
    id: &Bytes32,
) -> Result<Option<bool>, StoreError> {
    if view.get(&index(MISSING, h.to_be_bytes(), id))?.is_some()
        || view.get(&key(RECORD, id))?.is_none()
    {
        return Ok(None);
    }
    Ok(Some(view.get(&uncompact_key(h, id))?.is_some()))
}

fn class_delta(class: Option<bool>, by: i64) -> [i64; 2] {
    match class {
        None => [0, 0],
        Some(false) => [by, 0],
        Some(true) => [0, by],
    }
}

/// Point height `h` of the main chain at `id`, or at nothing, keeping the block counts.
pub(super) fn set_main(
    view: &mut View<'_>,
    h: u32,
    id: Option<&Bytes32>,
) -> Result<(), StoreError> {
    let slot = key(MAIN, h.to_be_bytes());
    let old = view.get(&slot)?;
    if old.as_deref() == id.map(AsRef::as_ref) {
        return Ok(());
    }
    if block_counted(view, h)? {
        let mut delta = [0i64; 2];
        if let Some(old) = &old {
            let left = class_delta(block_class(view, h, &hash(old)?)?, -1);
            delta = [delta[0] + left[0], delta[1] + left[1]];
        }
        if let Some(id) = id {
            let joined = class_delta(block_class(view, h, id)?, 1);
            delta = [delta[0] + joined[0], delta[1] + joined[1]];
        }
        adjust(view, BLOCK_COUNTS, delta)?;
    }
    match id {
        Some(id) => view.put(slot, id.bytes().to_vec()),
        None => view.delete(slot),
    }
    Ok(())
}

/// Record the proof form of a body about to be written at `(h, id)`.
pub(super) fn classify_body(
    view: &mut View<'_>,
    h: u32,
    id: &Bytes32,
    block: &FullBlock,
) -> Result<(), StoreError> {
    let before = block_class(view, h, id)?;
    let bulky = !block.is_fully_compactified();
    let on_main = view.get(&key(MAIN, h.to_be_bytes()))?.as_deref() == Some(id.as_ref());
    if on_main && block_counted(view, h)? && before != Some(bulky) {
        let left = class_delta(before, -1);
        let joined = class_delta(Some(bulky), 1);
        adjust(
            view,
            BLOCK_COUNTS,
            [left[0] + joined[0], left[1] + joined[1]],
        )?;
    }
    if bulky {
        view.put(uncompact_key(h, id), Vec::new());
    } else if before == Some(true) {
        view.delete(uncompact_key(h, id));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_head_of_a_body_gives_the_same_class_as_the_whole_block() {
        for raw in [
            include_str!("../../tests/fixtures/full_block_5000000.json"),
            include_str!("../../tests/fixtures/full_block_5000004.json"),
        ] {
            let mut block: FullBlock = serde_json::from_str(raw).unwrap();
            for flip in [false, true] {
                if flip {
                    block.challenge_chain_ip_proof.witness_type ^= 1;
                }
                let body = zstd::encode_all(&block.to_bytes(VERSION).unwrap()[..], 3).unwrap();
                let whole = !block.is_fully_compactified();
                assert_eq!(bulky(&body, BODY_HEAD).unwrap(), whole);
                // A head too short for the proofs falls back to the whole block.
                assert_eq!(bulky(&body, 64).unwrap(), whole);
            }
        }
    }
}
