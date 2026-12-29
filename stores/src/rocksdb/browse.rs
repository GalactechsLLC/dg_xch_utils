//! One page of every coin on the chain.
//!
//! Each order is read from the index that already holds it, so a page costs the rows it
//! skips and returns, never a sort of the whole set. A search narrows the set to the coins
//! whose id or puzzle hash starts with the given digits and orders those in memory.
use super::*;
use crate::explorer::work_deadline;
use dg_xch_core::blockchain::coin_record::CoinRecord;
use dg_xch_core::protocols::explorer::{CoinListRequest, CoinListSort, SortDirection};
use std::collections::{BTreeSet, HashSet};

type Entry = Result<(Box<[u8]>, Box<[u8]>), ::rocksdb::Error>;

// Takes ids in page order: drops the offset, keeps the limit.
struct Pager {
    skip: usize,
    take: usize,
    ids: Vec<Bytes32>,
}

impl Pager {
    fn full(&self) -> bool {
        self.ids.len() >= self.take
    }

    fn offer(&mut self, id: Bytes32) {
        if self.skip > 0 {
            self.skip -= 1;
        } else if !self.full() {
            self.ids.push(id);
        }
    }
}

// Visit the committed keys of one family between two inclusive bounds, in either direction.
fn walk(
    view: &View<'_>,
    low: &[u8],
    high: &[u8],
    reverse: bool,
    mut visit: impl FnMut(&[u8], &[u8]) -> Result<bool, StoreError>,
) -> Result<(), StoreError> {
    let mode = if reverse {
        IteratorMode::From(high, Direction::Reverse)
    } else {
        IteratorMode::From(low, Direction::Forward)
    };
    for entry in view.snapshot.iterator_cf(view.families[family(low)], mode) {
        let (k, value) = entry?;
        if k.as_ref() < low || k.as_ref() > high {
            break;
        }
        if !visit(&k, &value)? {
            break;
        }
    }
    Ok(())
}

fn bounds(prefix: &[u8], width: usize) -> (Vec<u8>, Vec<u8>) {
    let (mut low, mut high) = (prefix.to_vec(), prefix.to_vec());
    low.resize(prefix.len() + width, 0x00);
    high.resize(prefix.len() + width, 0xff);
    (low, high)
}

fn is_spent(spent_height: u32, height: u32) -> bool {
    spent_height != 0 && spent_height <= height
}

// Coins in coin-id order, read from the coin family itself.
fn by_id(
    view: &View<'_>,
    pager: &mut Pager,
    reverse: bool,
    spent: Option<bool>,
    height: u32,
    started: Instant,
) -> Result<(), StoreError> {
    let (low, high) = bounds(&[COIN], 32);
    walk(view, &low, &high, reverse, |k, value| {
        work_deadline(started)?;
        let record: CoinRecord = decode(value)?;
        if record.confirmed_block_index <= height
            && spent.is_none_or(|wanted| wanted == is_spent(record.spent_block_index, height))
        {
            pager.offer(hash(&k[1..])?);
        }
        Ok(!pager.full())
    })
}

// Coins in the order of a height index (`a` confirmed, `d` spent), or of one spent state
// by confirmation height (`w`). The coin id is the last 32 bytes of every such key.
fn by_height(
    view: &View<'_>,
    pager: &mut Pager,
    prefix: &[u8],
    reverse: bool,
    height: u32,
    started: Instant,
) -> Result<(), StoreError> {
    let low = bounds(prefix, 36).0;
    let mut high = prefix.to_vec();
    high.extend_from_slice(&height.to_be_bytes());
    let high = bounds(&high, 32).1;
    walk(view, &low, &high, reverse, |k, _| {
        work_deadline(started)?;
        if k.len() != low.len() {
            return Err(StoreError::Corrupt("invalid rocksdb height index".into()));
        }
        pager.offer(hash(&k[k.len() - 32..])?);
        Ok(!pager.full())
    })
}

// Coins in amount order. The index is split by spent state, so a filter reads one half and
// no filter merges the two.
fn by_amount(
    view: &View<'_>,
    pager: &mut Pager,
    reverse: bool,
    spent: Option<bool>,
    started: Instant,
) -> Result<(), StoreError> {
    let half = |flag: bool| bounds(&[AMOUNT, u8::from(flag)], 40);
    let id = |k: &[u8]| -> Result<Bytes32, StoreError> {
        if k.len() != 42 {
            return Err(StoreError::Corrupt("invalid rocksdb amount index".into()));
        }
        hash(&k[10..])
    };
    if let Some(flag) = spent {
        let (low, high) = half(flag);
        return walk(view, &low, &high, reverse, |k, _| {
            work_deadline(started)?;
            pager.offer(id(k)?);
            Ok(!pager.full())
        });
    }
    let open = |flag: bool| {
        let (low, high) = half(flag);
        let mode = if reverse {
            IteratorMode::From(&high, Direction::Reverse)
        } else {
            IteratorMode::From(&low, Direction::Forward)
        };
        view.snapshot
            .iterator_cf(view.families[family(&low)], mode)
            .take_while(move |entry| {
                entry.as_ref().map_or(true, |(k, _)| {
                    k.as_ref() >= &low[..] && k.as_ref() <= &high[..]
                })
            })
            .peekable()
    };
    let (mut unspent, mut spent) = (open(false), open(true));
    while !pager.full() {
        work_deadline(started)?;
        // Compare past the spent flag: amount, then coin id.
        let order = |entry: &Entry| entry.as_ref().ok().map(|(k, _)| k[2..].to_vec());
        let take_unspent = match (unspent.peek(), spent.peek()) {
            (None, None) => break,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (Some(a), Some(b)) => match (order(a), order(b)) {
                (Some(a), Some(b)) => (a <= b) != reverse,
                // Surface a read error from whichever side has it.
                (None, _) => true,
                (_, None) => false,
            },
        };
        let (k, _) = if take_unspent {
            unspent.next()
        } else {
            spent.next()
        }
        .expect("peeked")?;
        pager.offer(id(&k)?);
    }
    Ok(())
}

// Coins whose id or puzzle hash starts with the search digits, ordered in memory. Only the
// rows that can reach the page are kept.
fn search(
    view: &View<'_>,
    request: &CoinListRequest,
    range: ([u8; 32], [u8; 32]),
    height: u32,
    started: Instant,
) -> Result<(u64, Vec<Bytes32>), StoreError> {
    let reverse = request.sort_dir == SortDirection::Desc;
    let capacity = (request.offset + request.limit) as usize;
    let mut total = 0u64;
    let mut kept: BTreeSet<(u64, [u8; 32])> = BTreeSet::new();
    let mut keep = |id: Bytes32, confirmed: u32, spent_height: u32, amount: u64| {
        let spent = is_spent(spent_height, height);
        if confirmed > height || request.spent.is_some_and(|wanted| wanted != spent) {
            return;
        }
        total += 1;
        let rank = match request.sort_by {
            CoinListSort::ConfirmedHeight | CoinListSort::Timestamp => u64::from(confirmed),
            CoinListSort::SpentHeight => u64::from(if spent { spent_height } else { 0 }),
            CoinListSort::Amount => amount,
            CoinListSort::CoinId => 0,
        };
        kept.insert((rank, id.bytes()));
        if kept.len() > capacity {
            if reverse {
                kept.pop_first();
            } else {
                kept.pop_last();
            }
        }
    };
    let mut by_coin_id = HashSet::new();
    walk(
        view,
        &key(COIN, range.0),
        &key(COIN, range.1),
        false,
        |k, value| {
            work_deadline(started)?;
            let record: CoinRecord = decode(value)?;
            let id = hash(&k[1..])?;
            by_coin_id.insert(id);
            keep(
                id,
                record.confirmed_block_index,
                record.spent_block_index,
                record.coin.amount,
            );
            Ok(true)
        },
    )?;
    let low = bounds(&key(PUZZLE, range.0), 32).0;
    let high = bounds(&key(PUZZLE, range.1), 32).1;
    walk(view, &low, &high, false, |k, value| {
        work_deadline(started)?;
        if k.len() != 65 || value.len() != 16 {
            return Err(StoreError::Corrupt("invalid rocksdb puzzle index".into()));
        }
        let id = hash(&k[33..])?;
        if !by_coin_id.contains(&id) {
            let word =
                |at: usize| u32::from_be_bytes(value[at..at + 4].try_into().expect("four bytes"));
            let amount = u64::from_be_bytes(value[8..].try_into().expect("eight bytes"));
            keep(id, word(0), word(4), amount);
        }
        Ok(true)
    })?;
    let ordered: Vec<_> = if reverse {
        kept.into_iter().rev().collect()
    } else {
        kept.into_iter().collect()
    };
    let ids = ordered
        .into_iter()
        .skip(request.offset as usize)
        .take(request.limit as usize)
        .map(|(_, id)| Bytes32::from(id))
        .collect();
    Ok((total, ids))
}

pub(super) fn coin_list(
    view: &View<'_>,
    request: &CoinListRequest,
    height: u32,
) -> Result<(u64, Vec<CoinRecord>), StoreError> {
    let started = Instant::now();
    let (total, ids) = if let Some(range) = request.search_range() {
        search(view, request, range, height, started)?
    } else {
        let reverse = request.sort_dir == SortDirection::Desc;
        let mut pager = Pager {
            skip: request.offset as usize,
            take: request.limit as usize,
            ids: Vec::with_capacity(request.limit as usize),
        };
        let spent = request.spent;
        match request.sort_by {
            CoinListSort::CoinId => by_id(view, &mut pager, reverse, spent, height, started)?,
            // A coin takes the timestamp of its block, so the two orders are the same.
            CoinListSort::ConfirmedHeight | CoinListSort::Timestamp => {
                let index = match spent {
                    None => vec![CONFIRMED],
                    Some(flag) => vec![STATE, u8::from(flag)],
                };
                by_height(view, &mut pager, &index, reverse, height, started)?;
            }
            CoinListSort::Amount => by_amount(view, &mut pager, reverse, spent, started)?,
            // Unspent coins have no spent height and sort as zero, among themselves by id.
            CoinListSort::SpentHeight => {
                let unspent =
                    |pager: &mut Pager| by_id(view, pager, reverse, Some(false), height, started);
                let spent_coins =
                    |pager: &mut Pager| by_height(view, pager, &[SPENT], reverse, height, started);
                match (spent, reverse) {
                    (Some(false), _) => unspent(&mut pager)?,
                    (Some(true), _) => spent_coins(&mut pager)?,
                    (None, false) => {
                        unspent(&mut pager)?;
                        if !pager.full() {
                            spent_coins(&mut pager)?;
                        }
                    }
                    (None, true) => {
                        spent_coins(&mut pager)?;
                        if !pager.full() {
                            unspent(&mut pager)?;
                        }
                    }
                }
            }
        }
        let [all, spent_count] = counts::pair(view.get(COIN_COUNTS)?.as_deref())?;
        let total = match spent {
            None => all,
            Some(true) => spent_count,
            Some(false) => all.saturating_sub(spent_count),
        };
        (total, pager.ids)
    };
    let mut records = super::coin::coins(view, &ids)?;
    for record in &mut records {
        if record.spent_block_index > height {
            record.spent_block_index = 0;
            record.spent = false;
        }
    }
    Ok((total, records))
}
