use super::*;

#[cfg(test)]
#[path = "../../../tests/unit/node/recovery_hardening.rs"]
mod tests;

// The confirmed head the queue should rebase to = engine peak + 1, or the follow base when no peak yet.
// `None` when the peak could not be read: rebasing to the follow base then would restart the
// queue from genesis under a populated chain.
pub(in crate::node) async fn follow_head<S: BlockStore + CoinStore + Send + Sync + 'static>(
    node: &Arc<FullNode<S>>,
) -> Option<u32> {
    match node.store.get_peak().await {
        Ok(Some((_, h))) => Some(h.saturating_add(1)),
        Ok(None) if node.config.sync_from > 0 => Some(node.config.sync_from.saturating_sub(63)),
        Ok(None) => Some(0),
        Err(e) => {
            warn!("could not read the chain peak; leaving the block queue where it is error={e}");
            None
        }
    }
}

// One rotation peer as a block-range source for driver-side recovery fetches.
async fn recovery_source(
    registry: &Arc<dyn OutboundPeers>,
    rotation: &mut usize,
) -> Option<Arc<dyn BlockRangeSource>> {
    let peers = registry.live_peers().await;
    if peers.is_empty() {
        return None;
    }
    let idx = *rotation % peers.len();
    *rotation = rotation.wrapping_add(1);
    Some(
        Arc::new(OutboundPeerSource::new(peers[idx].clone(), REQUEST_TIMEOUT))
            as Arc<dyn BlockRangeSource>,
    )
}

fn verified_seed_generator(
    constants: &dg_xch_core::consensus::constants::ConsensusConstants,
    block: &FullBlock,
    height: u32,
) -> Option<(Bytes32, dg_xch_core::clvm::program::SerializedProgram)> {
    use dg_xch_core::consensus::block_generator::{
        BlockGeneratorFlags, transactions_generator_root_for_flags, transactions_info_hash,
    };
    use dg_xch_core::utils::hash_256;
    use dg_xch_serialize::{ChiaProtocolVersion, ChiaSerialize};

    if block.height() != height {
        return None;
    }
    let info = block.transactions_info.as_ref()?;
    let foliage = block.foliage_transaction_block.as_ref()?;
    let generator = block.generator_program()?;
    let version = ChiaProtocolVersion::default();
    if transactions_generator_root_for_flags(
        generator,
        &BlockGeneratorFlags::for_block_version(constants, height, block.version),
        constants,
    )
    .ok()?
        != info.generator_root
        || transactions_info_hash(info).ok()? != foliage.transactions_info_hash
        || Some(Bytes32::from(hash_256(foliage.to_bytes(version).ok()?)))
            != block.foliage.foliage_transaction_block_hash
        || block
            .reward_chain_block
            .hash_for_constants(&constants.proof_rules_for_block_version(block.version))
            .ok()?
            != block.foliage.reward_block_hash
    {
        return None;
    }
    Some((block.header_hash().ok()?, generator.clone()))
}

async fn fetch_seed_refs<S: BlockStore + CoinStore + Send + Sync + 'static>(
    node: &Arc<FullNode<S>>,
    source: &Arc<dyn BlockRangeSource>,
    witness: Option<&Arc<dyn BlockRangeSource>>,
    heights: &[u32],
) -> Vec<(u32, dg_xch_core::clvm::program::SerializedProgram)> {
    let mut out = Vec::with_capacity(heights.len());
    for &h in heights {
        let cached = {
            let mut cache = node.seed_ref_cache.lock().await;
            let hit = cache.iter().position(|(height, _)| *height == h);
            hit.and_then(|i| cache.remove(i)).map(|entry| {
                let generator = entry.1.clone();
                cache.push_back(entry);
                generator
            })
        };
        let generator = match cached {
            Some(generator) => generator,
            None => {
                let Ok(fetched) = source.fetch_range(h, h).await else {
                    warn!("recovery peer failed to serve ref block height={}", h);
                    continue;
                };
                let Some((header_hash, generator)) = fetched
                    .iter()
                    .find_map(|block| verified_seed_generator(&node.constants, block, h))
                else {
                    warn!(
                        "recovery peer served no generator for ref block height={}",
                        h
                    );
                    continue;
                };
                match node.store.get_block_record_by_height(h).await {
                    Ok(Some(record)) if record.header_hash == header_hash => {}
                    Ok(Some(_)) => {
                        warn!("recovery peer served an off-chain ref block height={h}");
                        continue;
                    }
                    Ok(None) => {
                        let Some(witness) =
                            witness.filter(|peer| peer.peer_id() != source.peer_id())
                        else {
                            warn!("recovery ref needs an independent witness height={h}");
                            continue;
                        };
                        let corroborated =
                            witness.fetch_range(h, h).await.ok().is_some_and(|blocks| {
                                blocks
                                    .iter()
                                    .filter_map(|block| {
                                        verified_seed_generator(&node.constants, block, h)
                                    })
                                    .any(|(hash, bytes)| hash == header_hash && bytes == generator)
                            });
                        if !corroborated {
                            warn!("recovery peers disagree on ref block height={h}");
                            continue;
                        }
                    }
                    Err(error) => {
                        warn!("recovery ref record lookup failed height={h} error={error}");
                        continue;
                    }
                }
                debug!(
                    "fetched out-of-span generator ref for the consumer height={}",
                    h
                );
                let mut cache = node.seed_ref_cache.lock().await;
                cache.push_back((h, generator.clone()));
                if cache.len() > SEED_REF_CACHE_CAP {
                    cache.pop_front();
                }
                generator
            }
        };
        out.push((h, generator));
    }
    out
}

// Rebase the queue to the current engine peak — the driver's head-invariant restore after any recovery that changed,
// or left unchanged, the peak. The generation bump wakes the fetch_scheduler to abort in-flight windows
// and replan on the (possibly rewound) branch, so no readahead handle crosses the task boundary.
async fn rebase_to_peak<S: BlockStore + CoinStore + Send + Sync + 'static>(
    node: &Arc<FullNode<S>>,
    queue: &Arc<BlockQueue>,
) {
    node.seed_ref_cache.lock().await.clear();
    if let Some(head) = follow_head(node).await {
        queue.rebase(head);
    }
}

// Service one consumer recovery request with the driver's peer (the peer-mediated half of recovery). Runs the
// EXISTING sync_backtrack / bulk_sync / resume_repair unchanged; the consumer is parked holding nothing.
pub(super) async fn handle_recovery<S: BlockStore + CoinStore + Send + Sync + 'static>(
    node: &Arc<FullNode<S>>,
    registry: &Arc<dyn OutboundPeers>,
    queue: &Arc<BlockQueue>,
    rotation: &mut usize,
    req: RecoveryRequest,
) {
    match req {
        RecoveryRequest::SeedRefs { heights, reply } => {
            let generators = match recovery_source(registry, rotation).await {
                Some(source) => {
                    let witness = registry
                        .live_peers()
                        .await
                        .into_iter()
                        .map(|peer| {
                            Arc::new(OutboundPeerSource::new(peer, REQUEST_TIMEOUT))
                                as Arc<dyn BlockRangeSource>
                        })
                        .find(|peer| peer.peer_id() != source.peer_id());
                    fetch_seed_refs(node, &source, witness.as_ref(), &heights).await
                }
                None => Vec::new(),
            };
            let _ = reply.send(generators);
        }
        RecoveryRequest::Orphan { from, to, reply } => {
            warn!(
                "driver servicing orphan backtrack for the consumer from={} to={}",
                from, to
            );
            if let Some(source) = recovery_source(registry, rotation).await {
                match node.sync_backtrack(&source, from, to).await {
                    Ok(Some((_, h))) => info!("backtrack converged past the fork height={}", h),
                    Ok(None) => {}
                    Err(SyncError::DeepFork { base, floor }) => {
                        warn!(
                            "fork deeper than the backtrack cap; driving long sync base={} floor={}",
                            base, floor
                        );
                        // Re-resolve the fork against confirmed state; never replace a full
                        // chain with an unrelated recent-chain checkpoint during recovery.
                        *node.long_sync_anchor.write().await = None;
                        match node.ensure_long_sync_anchor(registry).await {
                            Ok(true) => info!("long-sync fork anchor established after deep fork"),
                            Ok(false) => {}
                            Err(e) => {
                                warn!("deep-fork long sync failed, retry next window error={}", e)
                            }
                        }
                    }
                    Err(e) => {
                        warn!(
                            "orphan backtrack failed, retry next window from={} to={} error={}",
                            from, to, e
                        )
                    }
                }
            }
            rebase_to_peak(node, queue).await;
            let _ = reply.send(());
        }
        RecoveryRequest::MissingRecord { reply } => {
            // Re-arm resume repair until it completes (bounded): floor re-measure + epoch-depth backfill
            // + cache re-warm.
            // `deepen = true`: the consumer PROVED a stage walk missed a record, so a clean floor
            // walk means the miss is below the standard backfill floor — anchor the backfill at
            // the walk's reach point instead of replying "nothing to do" forever.
            for _ in 0..8 {
                match node.resume_repair(registry, true).await {
                    Ok(true) => break,
                    Ok(false) => tokio::time::sleep(DRIVER_TICK).await,
                    Err(e) => {
                        warn!(
                            "resume repair failed during recovery, retry next window error={}",
                            e
                        );
                        break;
                    }
                }
            }
            rebase_to_peak(node, queue).await;
            let _ = reply.send(());
        }
        RecoveryRequest::Reset { reply } => {
            rebase_to_peak(node, queue).await;
            let _ = reply.send(());
        }
    }
}

// Emit a confirmed peak to the announcer WITHOUT ever blocking the confirm consumer. NewPeak is
// best-effort gossip — a newer confirmed peak supersedes an older one — and, the load-bearing reason,
// the peer-free consumer must NEVER park on the announcer: a blocking `peak_tx.send().await` on a full
// buffer back-pressures the consumer off the BlockQueue, which in turn parks the producer on a full
// buffer — a permanent sync stall. `try_send` drops the announcement iff the 256-deep buffer is full,
// and the next confirmed peak carries a fresher tip. Returns false only when the announcer is GONE
// (receiver dropped) so the consumer can exit cleanly.
