use super::*;

// How often ageing claims are re-verified. A claim becomes due at CLAIM_REFRESH_AFTER and
// expires at STALE_CLAIM_TTL, so this cadence gives each claim about a dozen attempts.
const CLAIM_REFRESH_INTERVAL: Duration = Duration::from_secs(15);
// One block without its generator is small; a peer that cannot answer in this time gets
// another attempt next round.
const CLAIM_PROBE_TIMEOUT: Duration = Duration::from_secs(20);
// Bounds on one round: the heaviest due claims, each asked of a few fetch sources at once.
const CLAIMS_PER_ROUND: usize = 4;
const PROBES_PER_CLAIM: usize = 3;

/// A fetch source that can show the block it holds at a height.
#[async_trait]
pub(in crate::node) trait ClaimProbe: Send + Sync {
    async fn block_at(&self, height: u32) -> Option<FullBlock>;
}

struct OutboundProbe(Arc<OutboundPeer>);

#[async_trait]
impl ClaimProbe for OutboundProbe {
    async fn block_at(&self, height: u32) -> Option<FullBlock> {
        dg_xch_node::sync::request_block(&self.0, height, CLAIM_PROBE_TIMEOUT)
            .await
            .ok()
    }
}

// The served block must be exactly the announced peak: same height, weight and header hash.
fn attests(block: &FullBlock, claim: &PeakClaim) -> bool {
    block.height() == claim.height
        && block.reward_chain_block.weight == claim.weight
        && block
            .header_hash()
            .is_ok_and(|hash| hash == claim.header_hash)
}

/// Re-verify the claims that are due and renew those a fetch source still serves. Peers
/// announce a peak only when it changes, so this is what keeps a quiet network's sync target
/// alive. A claim no source serves is left to expire. Returns the number of claims renewed.
pub(in crate::node) async fn refresh_due_claims(
    book: &PeakBook,
    probes: &[Arc<dyn ClaimProbe>],
    rotation: &mut usize,
) -> usize {
    if probes.is_empty() {
        return 0;
    }
    let mut tasks = tokio::task::JoinSet::new();
    for claim in book.refresh_due().into_iter().take(CLAIMS_PER_ROUND) {
        for offset in 0..probes.len().min(PROBES_PER_CLAIM) {
            let probe = probes[rotation.wrapping_add(offset) % probes.len()].clone();
            tasks.spawn(async move {
                let served = probe.block_at(claim.height).await;
                (claim, served.is_some_and(|block| attests(&block, &claim)))
            });
        }
        *rotation = rotation.wrapping_add(1);
    }
    let mut renewed: Vec<PeakClaim> = Vec::new();
    while let Some(result) = tasks.join_next().await {
        if let Ok((claim, true)) = result
            && !renewed.contains(&claim)
            && book.refresh(&claim)
        {
            renewed.push(claim);
        }
    }
    renewed.len()
}

// Independent of the sync driver so a probe never delays a driver tick. The driver's JoinSet
// owns and cancels this task on shutdown.
pub(super) async fn peak_refresher<S: BlockStore + CoinStore + Send + Sync + 'static>(
    node: Arc<FullNode<S>>,
    registry: Arc<dyn OutboundPeers>,
) {
    let mut rotation = 0usize;
    while node.run.load(Ordering::Relaxed) {
        tokio::time::sleep(CLAIM_REFRESH_INTERVAL).await;
        let due = node.peak_book.refresh_due().len();
        if due == 0 {
            continue;
        }
        let probes: Vec<Arc<dyn ClaimProbe>> = registry
            .live_peers()
            .await
            .into_iter()
            .map(|peer| Arc::new(OutboundProbe(peer)) as Arc<dyn ClaimProbe>)
            .collect();
        let renewed = refresh_due_claims(&node.peak_book, &probes, &mut rotation).await;
        debug!(
            "peak claim refresh due={due} renewed={renewed} peers={}",
            probes.len()
        );
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/node/refresh.rs"]
mod tests;
