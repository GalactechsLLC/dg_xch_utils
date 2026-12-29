use super::*;

impl<S> FullNode<S>
where
    S: BlockStore + CoinStore + Send + Sync + 'static,
{
    /// Follow a peer's tip: pull `from..=to`, confirm each block through the engine, and drive the per-peak
    /// side effects (mempool revalidation + wallet coin-state updates). Returns the confirmed peak.
    ///
    /// # Errors
    /// Returns an I/O error if the peer cannot serve the range, a block fails validation, or a store/notify
    /// step fails.
    pub async fn sync_follow(
        &self,
        source: &Arc<dyn BlockRangeSource>,
        from: u32,
        to: u32,
    ) -> Result<Option<(Bytes32, u32)>, Error> {
        self.follow_step(source, from, to)
            .await
            .map_err(|e| Error::other(e.to_string()))
    }

    /// [`FullNode::sync_follow`] over pre-fetched, height-sorted blocks — the driver's prefetch
    /// overlap feeds this so the next window's download runs during this window's validation.
    ///
    /// # Errors
    /// Returns an error if a block fails validation or the store errors.
    pub async fn sync_follow_blocks(
        &self,
        blocks: &[dg_xch_core::blockchain::full_block::FullBlock],
    ) -> Result<Option<(Bytes32, u32)>, Error> {
        self.follow_step_blocks(blocks)
            .await
            .map_err(|e| Error::other(e.to_string()))
    }

    pub(in crate::node) async fn follow_step(
        &self,
        source: &Arc<dyn BlockRangeSource>,
        from: u32,
        to: u32,
    ) -> Result<Option<(Bytes32, u32)>, SyncError> {
        let confirmed = {
            let mut chaser = self.chaser.lock().await;
            chaser.follow_to_reporting(source, from, to).await?
        };
        self.finish_confirmed_window(confirmed).await
    }

    // Typed core of [`FullNode::sync_follow_blocks`].
    pub(in crate::node) async fn follow_step_blocks(
        &self,
        blocks: &[dg_xch_core::blockchain::full_block::FullBlock],
    ) -> Result<Option<(Bytes32, u32)>, SyncError> {
        self.follow_step_blocks_pre(blocks, None).await
    }

    // [`FullNode::follow_step_blocks`] with driver-precomputed window bodies (the cross-window body
    // pipeline: window N+1's CLVM/BLS precompute ran while window N validated).
    pub(in crate::node) async fn follow_step_blocks_pre(
        &self,
        blocks: &[dg_xch_core::blockchain::full_block::FullBlock],
        pre: Option<std::collections::HashMap<u32, dg_xch_node::engine::PrecomputedBody>>,
    ) -> Result<Option<(Bytes32, u32)>, SyncError> {
        let confirmed = {
            let mut chaser = self.chaser.lock().await;
            chaser.follow_blocks_reporting_pre(blocks, pre).await?
        };
        self.finish_confirmed_window(confirmed).await
    }

    // Stage half of the stage-ahead pipeline: window into the overlay, no writer, no drains —
    // callable while the PREVIOUS window's spawned drain still owns the CPU. An `Err` here has
    // NOT cleared the overlay (see `Chaser::stage_window_pre`); the caller confirms its pending
    // window first, then clears.
    pub(in crate::node) async fn stage_step_window(
        &self,
        blocks: Vec<dg_xch_core::blockchain::full_block::FullBlock>,
        pre: Option<std::collections::HashMap<u32, dg_xch_node::engine::PrecomputedBody>>,
    ) -> Result<dg_xch_node::sync::StagedWindow, SyncError> {
        let mut chaser = self.chaser.lock().await;
        chaser.stage_window_pre(blocks, pre).await
    }

    // Confirm half: the drain's verdict lands the window (archive + coins + peak, one
    // transaction) and the per-peak side effects fire exactly as in the serial step.
    pub(in crate::node) async fn confirm_step_window(
        &self,
        window: dg_xch_node::sync::StagedWindow,
        verdict: dg_xch_node::sync::WindowVerdict,
    ) -> Result<Option<(Bytes32, u32)>, SyncError> {
        let confirmed = {
            let mut chaser = self.chaser.lock().await;
            chaser.confirm_window_pre(window, verdict).await?
        };
        self.finish_confirmed_window(confirmed).await
    }

    /// The mirrored `short_sync_backtrack` step, driven when a follow
    /// window fails with the unknown-parent orphan: the chain reorged at/below our stored tip, so
    /// the fork point is fetched backward from the same peer and the collected branch resubmitted
    /// through the ordinary follow pipeline (the engine's existing fork choice performs the reorg).
    /// The per-peak side effects (wallet coin-state + mempool revalidation) fire for every newly
    /// confirmed block exactly as in [`FullNode::sync_follow`].
    ///
    /// # Errors
    /// [`SyncError::DeepFork`] when the fork is deeper than the backtrack cap — the caller must fall
    /// back to the weight-proof long sync instead of retrying; any
    /// fetch/validation/store error otherwise.
    pub async fn sync_backtrack(
        &self,
        source: &Arc<dyn BlockRangeSource>,
        from: u32,
        to: u32,
    ) -> Result<Option<(Bytes32, u32)>, SyncError> {
        // Mark the fetch+confirm in flight for the /health stall dump (cleared on EVERY exit path —
        // a wedged request is exactly when the dump needs its age).
        self.follow_inflight_since.store(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            Ordering::Relaxed,
        );
        let stepped = {
            let mut chaser = self.chaser.lock().await;
            chaser.follow_backtrack_reporting(source, from, to).await
        };
        self.follow_inflight_since.store(0, Ordering::Relaxed);
        let confirmed = stepped?;
        self.finish_confirmed_window(confirmed).await
    }

    /// One near-tip follow step via `new_peak` ladder: forward-extend first, backtrack only on
    /// the unknown-parent orphan ([`Chaser::follow_tip_step_reporting`]). This is the near-tip band's
    /// entry — a direct child of the peak confirms with a single forward `[from, to]` fetch, so the
    /// confirmed peak pins the network tip at lag 0-1 instead of paying a backward peak-refetch per
    /// block. A real reorg at/below the tip still resolves through the same backtrack recovery arm.
    pub async fn sync_tip_step(
        &self,
        source: &Arc<dyn BlockRangeSource>,
        from: u32,
        to: u32,
    ) -> Result<Option<(Bytes32, u32)>, SyncError> {
        self.follow_inflight_since.store(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
            Ordering::Relaxed,
        );
        let stepped = {
            let mut chaser = self.chaser.lock().await;
            chaser.follow_tip_step_reporting(source, from, to).await
        };
        self.follow_inflight_since.store(0, Ordering::Relaxed);
        let confirmed = stepped?;
        self.finish_confirmed_window(confirmed).await
    }

    pub(in crate::node) async fn finish_confirmed_window(
        &self,
        confirmed: dg_xch_node::sync::ConfirmedWindow,
    ) -> Result<Option<(Bytes32, u32)>, SyncError> {
        let peak = self
            .finish_follow_step(confirmed.peak, &confirmed.deltas)
            .await?;
        match confirmed.rejection {
            Some(error) => Err(error),
            None => Ok(peak),
        }
    }

    // S8 — a confirmed block made from an unfinished block OUR farmer signed. It is matched on what
    // the farmer signed, which infusion leaves alone, never on the header hash. A reorg takes back
    // the confirmations above its fork first, so a block that is orphaned and later returns to the
    // main chain is counted, taken back and counted again.
    async fn count_farmed(&self, cd: &ConfirmedDelta) {
        let mut farmed = self.farmed.lock().await;
        if farmed.is_empty() {
            return;
        }
        let d = &cd.delta;
        if let Some(reorg) = &cd.reorg {
            for orphaned in farmed.rolled_back(reorg.fork_height) {
                self.producer.full_block_orphaned();
                warn!(
                    "Our farmed block was orphaned by a reorg: height={} header={} unfinished_reward_hash={} fork_height={} event={}",
                    orphaned.height,
                    orphaned.header_hash,
                    orphaned.key.unfinished_reward_hash,
                    reorg.fork_height,
                    "producer.full_block.orphaned"
                );
            }
        }
        let key = FarmedKey {
            unfinished_reward_hash: d.unfinished_reward_hash,
            foliage_block_data_hash: d.foliage_block_data_hash,
        };
        if farmed.confirmed(&key, d.header_hash, d.height) {
            self.producer.full_block();
            info!(
                "Our farmed block was confirmed: height={} header={} unfinished_reward_hash={} event={}",
                d.height, d.header_hash, key.unfinished_reward_hash, "producer.full_block.added"
            );
        }
    }

    // Shared tail of every follow-shaped step: per-peak side effects + the synced flag.
    pub(in crate::node) async fn finish_follow_step(
        &self,
        peak: Option<(Bytes32, u32)>,
        deltas: &[ConfirmedDelta],
    ) -> Result<Option<(Bytes32, u32)>, SyncError> {
        let started = std::time::Instant::now();
        // Bulk catch-up confirms hundreds of blocks a second and has its own progress line.
        let at_tip = self.synced.load(Ordering::Relaxed);
        for cd in deltas {
            let d = &cd.delta;
            self.count_farmed(cd).await;
            self.notify_new_peak(d, cd.reorg.as_ref())
                .await
                .map_err(SyncError::Io)?;
            if at_tip {
                self.log_block_added(d, cd.reorg.is_some()).await;
            }
        }
        if peak.is_some() {
            self.update_synced().await;
        }
        self.sync_metrics
            .post_confirm_total_micros
            .fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        Ok(peak)
    }

    pub async fn update_synced(&self) {
        // On a failed read keep the last known state: reporting "not synced" would close the
        // gossip gates and could start index maintenance decisions from a peak of zero.
        let peak = match self.store.get_peak().await {
            Ok(peak) => peak,
            Err(e) => {
                warn!("could not read the chain peak; keeping the synced state error={e}");
                return;
            }
        };
        let synced = match peak {
            Some((hash, _)) => self.chain_is_current(&hash).await,
            None => false,
        };
        let was_synced = self.synced.swap(synced, Ordering::Relaxed);
        let local = peak.map_or(0, |(_, height)| height);
        if synced != was_synced {
            if synced {
                info!("node synced height={local}");
            } else {
                info!("node resuming sync height={local}");
            }
        }
        let tip_lag = self
            .claimed_peak
            .load(Ordering::Relaxed)
            .saturating_sub(local);
        let sqlite = matches!(self.config.backend, Backend::Sqlite(_));
        let indexes = self.config.performance.sqlite_indexes;
        // Give block intake priority between SQLite statements. A single statement
        // must still own the writer until it commits or rolls back.
        let at_tip = synced
            && if sqlite {
                indexes != crate::config::SqliteIndexes::Off && tip_lag == 0
            } else {
                tip_lag <= SHORT_SYNC_BLOCKS_BEHIND_THRESHOLD
            };
        let deep_behind = !synced
            && local > 0
            && tip_lag > SHED_TIP_LAG_BLOCKS
            && (!sqlite || self.config.performance.sqlite_shed_indexes);
        if let Some(job) = self.index_maintenance.schedule(at_tip, deep_behind) {
            let store = self.store.clone();
            let mut tasks = self.maintenance_tasks.lock().await;
            // Shutdown clears run before draining this same task set. An update
            // already in flight may have been waiting for the lock during the drain.
            if !self.run.load(Ordering::Relaxed) {
                return;
            }
            while tasks.try_join_next().is_some() {}
            tasks.spawn(async move {
                let started = std::time::Instant::now();
                let action = job.action;
                info!("index maintenance started action={action:?} tip_lag={tip_lag}");
                let result = match action {
                    super::maintenance::IndexAction::Build => store.build_index_step(indexes).await,
                    super::maintenance::IndexAction::Shed => store.shed_service_indexes().await.map(|_| true),
                };
                let delay = job.finish(&result);
                match result {
                    Ok(true) => info!("index maintenance completed action={action:?} elapsed_ms={}", started.elapsed().as_millis()),
                    Ok(false) => info!("SQLite index built, deferring remaining indexes until caught up"),
                    Err(error) => warn!("index maintenance failed action={action:?} retry_after_secs={} error={error}", delay.as_secs()),
                }
            });
        }
    }

    // — walk from the peak to the last transaction block and compare its
    // timestamp against now - 7 minutes. The walk is bounded generously: mainnet guarantees a
    // transaction block within far fewer records, and a missing/older-than-window record is simply
    // "not synced" — fail-closed on a stale chain.
    pub(in crate::node) async fn chain_is_current(&self, peak_hash: &Bytes32) -> bool {
        let mut curr = self.store.get_block_record(peak_hash).await.ok().flatten();
        for _ in 0..512 {
            match &curr {
                None => return false,
                Some(rec) if rec.timestamp.is_some() => break,
                Some(rec) => {
                    curr = self
                        .store
                        .get_block_record(&rec.prev_hash)
                        .await
                        .ok()
                        .flatten();
                }
            }
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        curr.and_then(|r| r.timestamp)
            .is_some_and(|ts| ts >= now.saturating_sub(crate::metrics::CHAIN_FRESHNESS_SECS))
    }
}
