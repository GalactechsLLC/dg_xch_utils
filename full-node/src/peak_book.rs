use dg_xch_core::blockchain::sized_bytes::Bytes32;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Cap on tracked claims.
pub const MAX_TRACKED_CLAIMS: usize = 256;
/// Cap on the quarantine cache.
pub const BAD_PEAK_CACHE_SIZE: usize = 100;
/// Claim-liveness backstop: a claim not re-announced within this window stops being selectable.
pub const STALE_CLAIM_TTL: Duration = Duration::from_secs(300);
/// Age at which a claim is due for re-verification. Peers announce a peak only when it changes,
/// so on a quiet network a connected, honest peer can stay silent past [`STALE_CLAIM_TTL`]. The
/// refresher re-verifies a claim this old against a live fetch source, leaving several attempts
/// before the claim expires.
pub const CLAIM_REFRESH_AFTER: Duration = Duration::from_secs(120);

/// One peer's announced peak (`header_hash`, `height`, `weight`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PeakClaim {
    pub header_hash: Bytes32,
    pub height: u32,
    pub weight: u128,
}

struct Entry {
    claim: PeakClaim,
    /// Inbound claims are keyed by the server-side peer id and reconciled against the live inbound
    /// map each driver tick; outbound claims are keyed by a minted per-connection id and retracted
    /// by the connection's [`ClaimGuard`] drop.
    inbound: bool,
    recorded_at: Instant,
}

struct Inner {
    claims: HashMap<Bytes32, Entry>,
    /// Quarantined peak hashes with the height they claimed.
    bad: Vec<(Bytes32, u32)>,
    /// The last confirmed (height, weight) read by the sync driver or follower.
    local_peak: Option<(u32, u128)>,
    /// The forward target used for lag reporting and the tip-follower wake signal.
    published: Option<PeakClaim>,
}

pub struct PeakBook {
    published_height: Arc<AtomicU32>,
    next_outbound_key: AtomicU64,
    inner: Mutex<Inner>,
    #[cfg(test)]
    clock_advance_ms: AtomicU64,
}

impl PeakBook {
    #[must_use]
    pub fn new(published_height: Arc<AtomicU32>) -> Self {
        Self {
            published_height,
            next_outbound_key: AtomicU64::new(1),
            inner: Mutex::new(Inner {
                claims: HashMap::new(),
                bad: Vec::new(),
                local_peak: None,
                published: None,
            }),
            #[cfg(test)]
            clock_advance_ms: AtomicU64::new(0),
        }
    }

    #[cfg(not(test))]
    #[allow(clippy::unused_self)]
    fn now(&self) -> Instant {
        Instant::now()
    }

    // Tests age every claim by advancing the book's clock instead of sleeping.
    #[cfg(test)]
    fn now(&self) -> Instant {
        Instant::now() + Duration::from_millis(self.clock_advance_ms.load(Ordering::Relaxed))
    }

    #[cfg(test)]
    pub(crate) fn advance_clock(&self, by: Duration) {
        self.clock_advance_ms.fetch_add(
            u64::try_from(by.as_millis()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Mint the claim key + RAII retraction for one OUTBOUND connection. The outbound dispatch path
    /// can reach the same remote certificate through multiple service endpoints, so claims
    /// use a distinct connection key. Dropping the guard retracts the claim when the
    /// connection's handler map goes.
    #[must_use]
    pub fn outbound_guard(self: &Arc<Self>) -> ClaimGuard {
        let n = self.next_outbound_key.fetch_add(1, Ordering::Relaxed);
        // A minted key can never collide with a real inbound peer id (a cert hash): tagged prefix.
        let mut key = [0u8; 32];
        key[..8].copy_from_slice(b"outbound");
        key[24..].copy_from_slice(&n.to_be_bytes());
        ClaimGuard {
            book: self.clone(),
            key: Bytes32::const_new(key),
        }
    }

    /// Record `key`'s announced peak, replacing its previous claim: one claim per peer, newest
    /// announcement wins (which is also how an honest peer WITHDRAWS an over-claim: its next
    /// announcement replaces it). Returns `true` when the forward target changes.
    pub fn record(&self, key: Bytes32, inbound: bool, claim: PeakClaim) -> bool {
        let mut g = self.lock();
        let now = self.now();
        if g.claims.len() >= MAX_TRACKED_CLAIMS && !g.claims.contains_key(&key) {
            // At the cap, evict the stalest entry.
            if let Some(oldest) = g
                .claims
                .iter()
                .min_by_key(|(_, e)| e.recorded_at)
                .map(|(k, _)| *k)
            {
                g.claims.remove(&oldest);
            }
        }
        g.claims.insert(
            key,
            Entry {
                claim,
                inbound,
                recorded_at: now,
            },
        );
        self.republish(&mut g)
    }

    /// Retract `key`'s claim (the disconnect path).
    pub fn retract(&self, key: &Bytes32) {
        let mut g = self.lock();
        if g.claims.remove(key).is_some() {
            self.republish(&mut g);
        }
    }

    /// Retract every claim on `header_hash`, whoever made it. Driven when no peer will actually
    /// serve the claimed tip (the weight-proof fetch failed from every peer): an honest claimant
    /// re-announces within a block cadence, a phantom claim stays gone.
    pub fn retract_hash(&self, header_hash: &Bytes32) {
        let mut g = self.lock();
        let before = g.claims.len();
        g.claims.retain(|_, e| e.claim.header_hash != *header_hash);
        if g.claims.len() != before {
            self.republish(&mut g);
        }
    }

    /// Per-tick reconcile: drop inbound claims whose peer left the live inbound map and every
    /// claim past [`STALE_CLAIM_TTL`], then republish so a retraction rolls the claimed gauge
    /// back within one driver tick.
    pub fn reconcile(&self, live_inbound: &std::collections::HashSet<Bytes32>) {
        let mut g = self.lock();
        let now = self.now();
        g.claims.retain(|key, e| {
            (!e.inbound || live_inbound.contains(key))
                && now.saturating_duration_since(e.recorded_at) <= STALE_CLAIM_TTL
        });
        self.republish(&mut g);
    }

    /// The distinct live claims old enough to need re-verification, heaviest first. Quarantined
    /// hashes are excluded: they are never selectable, so keeping them alive buys nothing.
    #[must_use]
    pub fn refresh_due(&self) -> Vec<PeakClaim> {
        let g = self.lock();
        let now = self.now();
        let mut due: Vec<PeakClaim> = Vec::new();
        for e in g.claims.values() {
            let age = now.saturating_duration_since(e.recorded_at);
            if age >= CLAIM_REFRESH_AFTER
                && age <= STALE_CLAIM_TTL
                && !g.bad.iter().any(|(h, _)| *h == e.claim.header_hash)
                && !due.contains(&e.claim)
            {
                due.push(e.claim);
            }
        }
        due.sort_by_key(|c| std::cmp::Reverse((c.weight, c.height)));
        due
    }

    /// Renew every claim equal to `claim` after a fetch source served the block it names. The
    /// liveness evidence is that block, not the peer's silence: a claim its peer has since
    /// replaced no longer matches and is left alone, and a claim no source can serve is never
    /// renewed and still expires at [`STALE_CLAIM_TTL`]. Returns `true` when a claim was renewed.
    pub fn refresh(&self, claim: &PeakClaim) -> bool {
        let mut g = self.lock();
        let now = self.now();
        let mut renewed = false;
        for e in g.claims.values_mut().filter(|e| e.claim == *claim) {
            e.recorded_at = now;
            renewed = true;
        }
        if renewed {
            self.republish(&mut g);
        }
        renewed
    }

    /// Whether any live, selectable claim exists, including claims that do not advance the
    /// local peak. `false` means the node currently knows nothing about the network's tip.
    #[must_use]
    pub fn has_live_claims(&self) -> bool {
        self.heaviest().is_some()
    }

    /// Quarantine a peak hash whose weight proof failed to attest it. A quarantined hash is never
    /// selectable again (until evicted by the cache bound), so a poisoned peak cannot be
    /// re-selected every tick.
    pub fn quarantine(&self, header_hash: Bytes32, height: u32) {
        let mut g = self.lock();
        if !g.bad.iter().any(|(h, _)| *h == header_hash) {
            g.bad.push((header_hash, height));
            if g.bad.len() > BAD_PEAK_CACHE_SIZE {
                // Evict the minimum-height entry when over the cap.
                if let Some(min_idx) = g
                    .bad
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, (_, h))| *h)
                    .map(|(i, _)| i)
                {
                    g.bad.swap_remove(min_idx);
                }
            }
        }
        self.republish(&mut g);
    }

    #[must_use]
    pub fn is_quarantined(&self, header_hash: &Bytes32) -> bool {
        self.lock().bad.iter().any(|(h, _)| h == header_hash)
    }

    /// The heaviest live claim, including competing forks at or below the local height.
    #[must_use]
    pub fn heaviest(&self) -> Option<PeakClaim> {
        let g = self.lock();
        Self::heaviest_of(&g, None, self.now())
    }

    /// Select and publish the heaviest claim reachable by fetching from the next height.
    /// Keep shorter and equal-height forks in the book. A peer's advertised height and
    /// weight alone cannot establish that a header hash is invalid.
    #[must_use]
    pub(crate) fn forward_target(&self, local_peak: Option<(u32, u128)>) -> Option<PeakClaim> {
        let mut g = self.lock();
        g.local_peak = local_peak;
        self.republish(&mut g);
        g.published
    }

    fn heaviest_of(g: &Inner, local_peak: Option<(u32, u128)>, now: Instant) -> Option<PeakClaim> {
        g.claims
            .values()
            .filter(|e| now.saturating_duration_since(e.recorded_at) <= STALE_CLAIM_TTL)
            .map(|e| &e.claim)
            .filter(|c| {
                local_peak.is_none_or(|(height, weight)| c.height > height && c.weight > weight)
            })
            .filter(|c| !g.bad.iter().any(|(h, _)| *h == c.header_hash))
            .max_by_key(|c| (c.weight, c.height))
            .copied()
    }

    /// The highest peak height claimed by an OUTBOUND peer — the peers the fetch producer actually
    /// requests blocks from. The forward target can ride an INBOUND
    /// claim (a peer that dialed US, which we never fetch from) past this servable tip; the producer
    /// clamps its fetch frontier here so it never requests a range no fetch source can serve — a
    /// beyond-tip range every peer rejects, spun every tick. `None` when no live outbound peer has
    /// announced a peak yet (startup), where the caller leaves the frontier unclamped.
    #[must_use]
    pub fn outbound_tip(&self) -> Option<u32> {
        let g = self.lock();
        let now = self.now();
        g.claims
            .values()
            .filter(|e| {
                !e.inbound && now.saturating_duration_since(e.recorded_at) <= STALE_CLAIM_TTL
            })
            .filter(|e| !g.bad.iter().any(|(h, _)| *h == e.claim.header_hash))
            .map(|e| e.claim.height)
            .max()
    }

    // Use the same eligibility check for a fresh announcement and a change of local peak.
    fn republish(&self, g: &mut Inner) -> bool {
        let heaviest = Self::heaviest_of(g, g.local_peak, self.now());
        self.published_height
            .store(heaviest.map_or(0, |c| c.height), Ordering::Relaxed);
        let changed = heaviest != g.published;
        g.published = heaviest;
        changed
    }
}

/// RAII retraction for one outbound connection's claim: dropped with the connection's handler
/// map, it retracts the claim.
pub struct ClaimGuard {
    book: Arc<PeakBook>,
    key: Bytes32,
}

impl ClaimGuard {
    #[must_use]
    pub fn key(&self) -> Bytes32 {
        self.key
    }
}

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        self.book.retract(&self.key);
    }
}

#[cfg(test)]
#[path = "../tests/unit/peak_book.rs"]
mod tests;
