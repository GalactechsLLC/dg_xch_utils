use super::*;
use crate::node::hardening;
use crate::peak_book::{CLAIM_REFRESH_AFTER, STALE_CLAIM_TTL};
use std::sync::atomic::AtomicUsize;

struct Probe {
    block: Option<FullBlock>,
    calls: AtomicUsize,
}

impl Probe {
    fn serving(block: Option<FullBlock>) -> Arc<Self> {
        Arc::new(Self {
            block,
            calls: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl ClaimProbe for Probe {
    async fn block_at(&self, height: u32) -> Option<FullBlock> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.block.clone().filter(|block| block.height() == height)
    }
}

fn claim_of(block: &FullBlock) -> PeakClaim {
    PeakClaim {
        header_hash: block.header_hash().unwrap(),
        height: block.height(),
        weight: block.reward_chain_block.weight,
    }
}

// An empty store that syncs forward from genesis, so the fill target is the claim itself.
async fn catching_up_node() -> (tempfile::TempDir, Arc<FullNode<SqliteStore>>) {
    let (_template_directory, template) = hardening::node().await;
    let mut config = template.config.clone();
    drop(template);
    let directory = tempfile::tempdir().unwrap();
    config.backend = Backend::Sqlite(directory.path().join("chain.sqlite"));
    config.sync_from = 0;
    let node = Arc::new(FullNode::boot(config).await.unwrap());
    (directory, node)
}

fn sweep(node: &FullNode<SqliteStore>) {
    node.peak_book.reconcile(&HashSet::new());
}

// The observed stall: every peer stays connected but none announces a new peak for longer than
// the claim TTL. The refresher must keep the fetch target alive for as long as a fetch source
// still serves the claimed peak.
#[tokio::test]
async fn quiet_network_keeps_the_sync_target_alive() {
    let (_directory, node) = catching_up_node().await;
    let tip = hardening::fixture();
    let claim = claim_of(&tip);
    let outbound = node.peak_book.outbound_guard();
    node.peak_book.record(outbound.key(), false, claim);
    let probe = Probe::serving(Some(tip));
    let probes: Vec<Arc<dyn ClaimProbe>> = vec![probe.clone()];
    let mut rotation = 0;

    // A fresh claim is not probed.
    assert_eq!(
        refresh_due_claims(&node.peak_book, &probes, &mut rotation).await,
        0
    );
    assert_eq!(probe.calls.load(Ordering::Relaxed), 0);

    // Twenty minutes of silence, four claim lifetimes.
    for _ in 0..10 {
        node.peak_book.advance_clock(CLAIM_REFRESH_AFTER);
        assert_eq!(
            refresh_due_claims(&node.peak_book, &probes, &mut rotation).await,
            1
        );
        sweep(&node);
        assert_eq!(node.sync_target().await, Some(claim));
        assert_eq!(follow_fill_claimed(&node).await, Some(claim.height));
        assert_eq!(node.peak_book.outbound_tip(), Some(claim.height));
    }
    assert_eq!(probe.calls.load(Ordering::Relaxed), 10);
}

// Stale-peer protection: a claim is renewed only by the exact block it names. A silent source,
// a source on another chain at that height, and a source reporting another weight renew nothing,
// so the claim expires on schedule. The next announcement restores the target without a restart.
#[tokio::test]
async fn unserved_claims_expire_and_a_new_announcement_recovers() {
    let (_directory, node) = catching_up_node().await;
    let tip = hardening::fixture();
    let claim = claim_of(&tip);
    let outbound = node.peak_book.outbound_guard();
    node.peak_book.record(outbound.key(), false, claim);

    let mut other_chain = tip.clone();
    other_chain.foliage.prev_block_hash = Bytes32::const_new([0xEE; 32]);
    let mut other_weight = tip.clone();
    other_weight.reward_chain_block.weight += 1;
    let probes: Vec<Arc<dyn ClaimProbe>> = vec![
        Probe::serving(None),
        Probe::serving(Some(other_chain)),
        Probe::serving(Some(other_weight)),
    ];
    let mut rotation = 0;

    node.peak_book.advance_clock(CLAIM_REFRESH_AFTER);
    assert_eq!(
        refresh_due_claims(&node.peak_book, &probes, &mut rotation).await,
        0
    );
    assert_eq!(node.sync_target().await, Some(claim));

    node.peak_book
        .advance_clock(STALE_CLAIM_TTL - CLAIM_REFRESH_AFTER + Duration::from_secs(1));
    assert_eq!(
        refresh_due_claims(&node.peak_book, &probes, &mut rotation).await,
        0
    );
    sweep(&node);
    assert_eq!(node.sync_target().await, None);
    assert_eq!(follow_fill_claimed(&node).await, None);
    assert!(!node.peak_book.has_live_claims());
    // Losing every claim mid catch-up must not flip the database into its near-tip profile.
    assert!(!database_near_tip(4_978_118, None, true, false));

    node.peak_book.record(outbound.key(), false, claim);
    assert_eq!(node.sync_target().await, Some(claim));
    assert_eq!(follow_fill_claimed(&node).await, Some(claim.height));
}

// Without a fetch source nothing can be verified, so nothing is renewed.
#[tokio::test]
async fn no_fetch_source_renews_nothing() {
    let (book, tip) = (
        PeakBook::new(Arc::new(AtomicU32::new(0))),
        hardening::fixture(),
    );
    book.record(Bytes32::const_new([1; 32]), true, claim_of(&tip));
    book.advance_clock(CLAIM_REFRESH_AFTER);
    assert_eq!(refresh_due_claims(&book, &[], &mut 0).await, 0);
}
