use crate::config::P2pSettings;
use dg_xch_core::blockchain::peer_info::TimestampedPeerInfo;
use rand::seq::index::sample;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

pub type Endpoint = (String, u16);

const RETRY_BACKOFF_CAP: Duration = Duration::from_secs(300);

#[derive(Clone, Copy)]
struct RetryState {
    failures: u32,
    ready_at: Instant,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetryStatus {
    pub failures: u32,
    pub delay: Duration,
}

fn endpoint(p: &TimestampedPeerInfo) -> Endpoint {
    (p.host.clone(), p.port)
}

// libbitcoin `hosts`: a bounded ring (circular_buffer host_pool_capacity), deduped
// on intake against the pooled + reserved + self sets, randomly selected, aged.
pub struct AddressBook {
    pool: VecDeque<TimestampedPeerInfo>,
    pooled: HashSet<Endpoint>,
    reserved: HashSet<Endpoint>,
    retry: HashMap<Endpoint, RetryState>,
    selfs: HashSet<Endpoint>,
    capacity: usize,
    address_lower: usize,
    address_upper: usize,
}

impl AddressBook {
    #[must_use]
    pub fn new(settings: &P2pSettings) -> Self {
        Self {
            pool: VecDeque::with_capacity(settings.host_pool_capacity),
            pooled: HashSet::new(),
            reserved: HashSet::new(),
            retry: HashMap::new(),
            selfs: HashSet::new(),
            capacity: settings.host_pool_capacity,
            address_lower: settings.address_lower,
            address_upper: settings.address_upper,
        }
    }

    pub fn add_self(&mut self, host: &str, port: u16) {
        self.selfs.insert((host.to_string(), port));
    }

    #[must_use]
    pub fn is_self(&self, host: &str, port: u16) -> bool {
        self.selfs.contains(&(host.to_string(), port))
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.pool.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pool.is_empty()
    }

    // Flood-bounded intake: dedup against pooled/reserved/self, evict oldest when full
    // (the ring never grows past capacity no matter how many are gossiped). Returns the
    // count actually accepted (libbitcoin hosts.cpp save).
    pub fn insert_many(&mut self, peers: &[TimestampedPeerInfo]) -> usize {
        let mut accepted = 0;
        for p in peers {
            let ep = endpoint(p);
            if self.selfs.contains(&ep) || self.reserved.contains(&ep) || self.pooled.contains(&ep)
            {
                continue;
            }
            if self.pool.len() >= self.capacity
                && let Some(old) = self.pool.pop_front()
            {
                let old_endpoint = endpoint(&old);
                self.pooled.remove(&old_endpoint);
                self.retry.remove(&old_endpoint);
            }
            self.pooled.insert(ep);
            self.pool.push_back(p.clone());
            accepted += 1;
        }
        accepted
    }

    // Random dial candidate; moved to the reserved (connected) set.
    pub fn take(&mut self) -> Option<TimestampedPeerInfo> {
        self.take_at(Instant::now())
    }

    fn take_at(&mut self, now: Instant) -> Option<TimestampedPeerInfo> {
        if self.pool.is_empty() {
            return None;
        }
        let idx = if self.retry.is_empty() {
            // The common healthy-pool path needs neither a full scan nor a
            // temporary vector of every index.
            rand::random_range(0..self.pool.len())
        } else {
            let ready: Vec<usize> = self
                .pool
                .iter()
                .enumerate()
                .filter_map(|(index, peer)| {
                    self.retry
                        .get(&endpoint(peer))
                        .is_none_or(|state| state.ready_at <= now)
                        .then_some(index)
                })
                .collect();
            if ready.is_empty() {
                return None;
            }
            ready[rand::random_range(0..ready.len())]
        };
        let picked = self.pool.remove(idx)?;
        let ep = endpoint(&picked);
        self.pooled.remove(&ep);
        self.reserved.insert(ep);
        Some(picked)
    }

    /// Whether at least one pooled endpoint is currently outside its retry cooldown.
    #[must_use]
    pub fn has_ready(&self) -> bool {
        self.has_ready_at(Instant::now())
    }

    fn has_ready_at(&self, now: Instant) -> bool {
        if self.retry.is_empty() {
            return !self.pool.is_empty();
        }
        self.pool.iter().any(|peer| {
            self.retry
                .get(&endpoint(peer))
                .is_none_or(|state| state.ready_at <= now)
        })
    }

    // On channel stop: drop the reservation; a non-violating peer is returned to the
    // pool only if it is not full, so timeouts cannot drain the pool
    // (libbitcoin session_outbound.cpp reclaim policy, commit fe23205de).
    pub fn reclaim(&mut self, peer: &TimestampedPeerInfo, forget: bool) {
        let ep = endpoint(peer);
        self.reserved.remove(&ep);
        self.retry.remove(&ep);
        if forget || self.pooled.contains(&ep) {
            return;
        }
        if self.pool.len() < self.capacity {
            self.pooled.insert(ep);
            self.pool.push_back(peer.clone());
        }
    }

    /// Return a failed endpoint to the pool behind a per-address exponential cooldown. This keeps
    /// saturated or incompatible public nodes from occupying a hot reconnect loop while preserving
    /// them for a later attempt.
    pub fn cooldown(&mut self, peer: &TimestampedPeerInfo, retry_base: Duration) -> RetryStatus {
        self.cooldown_at(peer, retry_base, Instant::now())
    }

    fn cooldown_at(
        &mut self,
        peer: &TimestampedPeerInfo,
        retry_base: Duration,
        now: Instant,
    ) -> RetryStatus {
        let ep = endpoint(peer);
        self.reserved.remove(&ep);
        let failures = self
            .retry
            .get(&ep)
            .map_or(1, |state| state.failures.saturating_add(1));
        let multiplier = 1u32 << failures.saturating_sub(1).min(8);
        let delay = retry_base.saturating_mul(multiplier).min(RETRY_BACKOFF_CAP);
        self.retry.insert(
            ep.clone(),
            RetryState {
                failures,
                ready_at: now + delay,
            },
        );
        if !self.pooled.contains(&ep) && self.pool.len() < self.capacity {
            self.pooled.insert(ep.clone());
            self.pool.push_back(peer.clone());
        } else if !self.pooled.contains(&ep) {
            self.retry.remove(&ep);
        }
        RetryStatus { failures, delay }
    }

    // Randomized-size subset for RespondPeers gossip so pool size is not fingerprinted
    // (libbitcoin hosts.cpp fetch, address_lower..address_upper).
    #[must_use]
    pub fn fetch(&self) -> Vec<TimestampedPeerInfo> {
        if self.pool.is_empty() {
            return Vec::new();
        }
        let hi = self.address_upper.min(self.pool.len());
        let lo = self.address_lower.min(hi).max(1);
        let n = if lo == hi {
            lo
        } else {
            rand::random_range(lo..=hi)
        };
        let mut rng = rand::rng();
        // IndexedRandom::sample uses this same index sampler. Address the ring
        // directly so only the selected hosts are cloned, not the entire pool.
        sample(&mut rng, self.pool.len(), n)
            .into_iter()
            .map(|index| self.pool[index].clone())
            .collect()
    }

    // Drop entries older than the recent-peer threshold.
    pub fn age(&mut self, now: u64, threshold_secs: u64) {
        let cutoff = now.saturating_sub(threshold_secs);
        self.pool.retain(|peer| {
            if peer.timestamp >= cutoff {
                true
            } else {
                let ep = endpoint(peer);
                self.pooled.remove(&ep);
                self.retry.remove(&ep);
                false
            }
        });
    }

    // Persisted hosts file (libbitcoin hosts load/save): a restart does not re-bootstrap
    // from cold. Line-oriented `host\tport\ttimestamp`, deduped through the normal intake.
    #[must_use]
    pub fn serialize(&self) -> String {
        let mut out = String::new();
        for p in &self.pool {
            writeln!(out, "{}\t{}\t{}", p.host, p.port, p.timestamp)
                .expect("writing to a String cannot fail");
        }
        out
    }

    pub fn load_str(&mut self, data: &str) -> usize {
        let peers: Vec<TimestampedPeerInfo> = data
            .lines()
            .filter_map(|l| {
                let mut it = l.split('\t');
                Some(TimestampedPeerInfo {
                    host: it.next()?.to_string(),
                    port: it.next()?.parse().ok()?,
                    timestamp: it.next()?.parse().ok()?,
                })
            })
            .collect();
        self.insert_many(&peers)
    }

    /// # Errors
    /// Returns [`std::io::Error`] if the file cannot be written.
    pub fn save_file(&self, path: &Path) -> std::io::Result<()> {
        std::fs::write(path, self.serialize())
    }

    /// # Errors
    /// Returns [`std::io::Error`] if the file cannot be read.
    pub fn load_file(&mut self, path: &Path) -> std::io::Result<usize> {
        Ok(self.load_str(&std::fs::read_to_string(path)?))
    }
}

#[cfg(test)]
#[path = "../tests/unit/address_manager/tests.rs"]
mod tests;
