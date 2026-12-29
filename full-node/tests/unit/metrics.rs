use super::{
    BOOT_GRACE_SECS, CHAIN_FRESHNESS_SECS, CONFIRM_MAX_SECS, HealthState, IndexMaintenance,
    LivenessSnapshot, MAINTENANCE_RECOVERY_SECS, MetricsSnapshot, STALL_SECS, StoreSnapshot,
    render_metrics,
};
use dg_xch_stores::HistogramSnapshot;

fn below_tip_with_peers() -> LivenessSnapshot {
    LivenessSnapshot {
        has_peak: true,
        peak_height: 50,
        claimed_peak: 100,
        outbound_peers: 5,
        ..Default::default()
    }
}

const BOOT: u64 = 1_000_000;

// Inside the boot grace window the probe is healthy even when below tip, with peers, and no
// progress recorded — a cold start must not be killed while it fetches + verifies its first proof.
#[test]
fn boot_grace_is_healthy_even_when_below_tip() {
    let hs = HealthState::new_at(BOOT, false);
    let v = hs.verdict(&below_tip_with_peers(), BOOT + BOOT_GRACE_SECS - 1, 0);
    assert_eq!(v.status, "200 OK");
    assert!(v.body.contains("boot grace"), "body: {}", v.body);
}

// The forward target becomes zero when no peer is ahead. A recent local transaction
// establishes freshness even when the last observed height advance predates the stall window.
#[test]
fn caught_up_is_healthy() {
    let hs = HealthState::new_at(BOOT, false);
    let now = BOOT + STALL_SECS * 10;
    for claimed_peak in [0, 90, 100] {
        let snap = LivenessSnapshot {
            peak_height: 100,
            claimed_peak,
            last_tx_timestamp: Some(now - CHAIN_FRESHNESS_SECS),
            ..below_tip_with_peers()
        };
        let v = hs.verdict(&snap, now, 0);
        assert_eq!(v.status, "200 OK");
        assert!(v.body.contains("caught up"), "body: {}", v.body);
    }
}

#[test]
fn private_chain_can_idle_but_must_follow_a_higher_target() {
    let hs = HealthState::new_at(BOOT, true);
    let now = BOOT + STALL_SECS * 10;
    let idle = LivenessSnapshot {
        claimed_peak: 0,
        last_tx_timestamp: Some(BOOT),
        ..below_tip_with_peers()
    };
    let verdict = hs.verdict(&idle, now, 0);
    assert_eq!(verdict.status, "200 OK");
    assert!(verdict.body.contains("private chain idle"));
    assert_eq!(
        hs.verdict(&below_tip_with_peers(), now, 0).status,
        "503 Service Unavailable"
    );
}

#[test]
fn private_chain_can_idle_at_genesis_but_an_empty_store_is_distinct() {
    let state = HealthState::new_at(BOOT, true);
    let now = BOOT + STALL_SECS * 10;
    let mut snap = LivenessSnapshot {
        peak_height: 0,
        claimed_peak: 0,
        ..below_tip_with_peers()
    };
    assert_eq!(state.verdict(&snap, now, 0).status, "200 OK");
    snap.claimed_peak = 1;
    assert_eq!(
        state.verdict(&snap, now, 0).status,
        "503 Service Unavailable"
    );
    snap.claimed_peak = 0;
    snap.has_peak = false;
    assert_eq!(
        state.verdict(&snap, now, 0).status,
        "503 Service Unavailable"
    );
}

#[test]
fn shorter_equal_or_missing_claim_cannot_mask_a_stale_chain() {
    let hs = HealthState::new_at(BOOT, false);
    hs.observe(100, 1, BOOT);
    let now = BOOT + STALL_SECS + 1;
    hs.observe(100, 50, now); // Downloads do not establish confirmation progress.
    for claimed_peak in [0, 90, 100] {
        for last_tx_timestamp in [None, Some(now - CHAIN_FRESHNESS_SECS - 2)] {
            let snap = LivenessSnapshot {
                peak_height: 100,
                claimed_peak,
                last_tx_timestamp,
                ..below_tip_with_peers()
            };
            let grace = hs.verdict(&snap, now - 1, 0);
            assert_eq!(grace.status, "200 OK");
            assert!(!grace.body.contains("caught up"));
            let v = hs.verdict(&snap, now, 0);
            assert_eq!(v.status, "503 Service Unavailable");
            assert!(v.body.contains("no forward sync target"), "{}", v.body);
            assert_eq!(hs.verdict(&snap, now, now - 1).status, "200 OK");
        }
    }
}

// No outbound peers = nothing to sync from; a restart cannot fix an empty address book, so the
// probe must not thrash the pod for a network-side condition.
#[test]
fn no_peers_is_healthy() {
    let hs = HealthState::new_at(BOOT, false);
    let snap = LivenessSnapshot {
        outbound_peers: 0,
        ..below_tip_with_peers()
    };
    let v = hs.verdict(&snap, BOOT + BOOT_GRACE_SECS + STALL_SECS + 5, 0);
    assert_eq!(v.status, "200 OK");
    assert!(v.body.contains("no outbound peers"), "body: {}", v.body);
}

// Below tip, with peers, past grace, but progress recorded inside the stall window: healthy.
#[test]
fn recent_progress_is_healthy() {
    let hs = HealthState::new_at(BOOT, false);
    let progressed_at = BOOT + BOOT_GRACE_SECS + 10;
    hs.observe(60, 0, progressed_at); // confirmed peak advanced 0 -> 60
    let v = hs.verdict(&below_tip_with_peers(), progressed_at + STALL_SECS - 1, 0);
    assert_eq!(v.status, "200 OK");
    assert!(v.body.contains("advancing"), "body: {}", v.body);
}

// The silent-stall signature: below tip, with peers, past grace, no advance for > STALL_SECS.
// This is the exact condition the worker-thread panic produced and the one the orchestrator must restart.
#[test]
fn stalled_below_tip_is_unhealthy() {
    let hs = HealthState::new_at(BOOT, false);
    // last_progress is seeded to BOOT; evaluate well past both grace and the stall window.
    let now = BOOT + STALL_SECS + BOOT_GRACE_SECS + 1;
    let v = hs.verdict(&below_tip_with_peers(), now, 0);
    assert_eq!(v.status, "503 Service Unavailable");
    assert!(v.body.contains("stalled"), "body: {}", v.body);
}

// The download counter is a secondary progress witness: during fast-sync the confirmed peak does
// not move until a window lands, but blocks_downloaded climbs — that must count as liveness.
#[test]
fn download_progress_alone_is_healthy() {
    let hs = HealthState::new_at(BOOT, false);
    let t = BOOT + BOOT_GRACE_SECS + 10;
    hs.observe(0, 5000, t); // peak flat, only blocks_downloaded advanced
    let v = hs.verdict(
        &LivenessSnapshot {
            has_peak: false,
            peak_height: 0,
            ..below_tip_with_peers()
        },
        t + STALL_SECS - 1,
        0,
    );
    assert_eq!(v.status, "200 OK");
    assert!(v.body.contains("advancing"), "body: {}", v.body);
}

#[test]
fn downloads_cannot_hide_stalled_confirmation_near_tip() {
    let state = HealthState::new_at(BOOT, false);
    state.observe(60, 100, BOOT + 10);
    let now = BOOT + 10 + STALL_SECS + 1;
    state.observe(60, 200, now);
    let verdict = state.verdict(
        &LivenessSnapshot {
            peak_height: 60,
            ..below_tip_with_peers()
        },
        now,
        0,
    );
    assert_eq!(verdict.status, "503 Service Unavailable");
}

#[test]
fn maintenance_grace_requires_a_sustained_pause_in_both_confirmations_and_index_progress() {
    let state = HealthState::new_at(BOOT, false);
    let start = BOOT + STALL_SECS * 10;
    let snapshot = LivenessSnapshot {
        maintenance: Some(IndexMaintenance {
            started_unix: start,
            progress_unix: 0,
        }),
        ..below_tip_with_peers()
    };
    let verdict = state.verdict(&snapshot, start + STALL_SECS, 0);
    assert_eq!(verdict.status, "200 OK");
    assert!(verdict.body.starts_with("ok: index maintenance"));
    let now = start + STALL_SECS + 1;
    let stalled = state.verdict(&snapshot, now, 0);
    assert_eq!(stalled.status, "503 Service Unavailable");
    assert!(stalled.body.contains("no index maintenance progress"));
    state.observe(50, 0, now);
    assert_eq!(state.verdict(&snapshot, now, 0).status, "200 OK");
}

async fn sqlite_sources() -> (
    tempfile::TempDir,
    super::MetricsSources<dg_xch_stores::SqliteStore>,
) {
    use super::MetricsSources;
    use dg_xch_stores::SqliteStore;
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(
        SqliteStore::open(&dir.path().join("chain.db"))
            .await
            .unwrap(),
    );
    let sources = MetricsSources {
        store,
        metrics: Default::default(),
        claimed_peak: Arc::new(100.into()),
        registry: Arc::new(dg_xch_p2p::PeerRegistry::new(Default::default())),
        sync_from: 0,
        inbound_peers: Default::default(),
        net: Default::default(),
        mempool: Arc::new(tokio::sync::Mutex::new(dg_xch_node::Mempool::new(
            &dg_xch_core::consensus::constants::MAINNET,
        ))),
        sp_current_index: Default::default(),
        signage_points_total: Default::default(),
        health: HealthState::new_at(BOOT, false),
        producer: Default::default(),
        follow_inflight_since: Default::default(),
    };
    (dir, sources)
}

#[tokio::test]
async fn liveness_checks_the_latest_confirmed_transaction_for_non_transaction_peaks() {
    use dg_xch_core::blockchain::block_record::BlockRecord;
    use dg_xch_stores::BlockStore;
    use std::sync::atomic::Ordering;

    let (_dir, sources) = sqlite_sources().await;
    let records: Vec<BlockRecord> =
        serde_json::from_str(include_str!("../fixtures/block_records.json")).unwrap();
    let tx_time = records[0].timestamp.unwrap();
    assert!(records[1].timestamp.is_none());
    sources
        .store
        .add_block_records(&records[..2])
        .await
        .unwrap();
    sources.claimed_peak.store(0, Ordering::Relaxed);
    for peak in &records[..2] {
        sources.store.set_peak(&peak.header_hash).await.unwrap();
        let snap = sources.sample_liveness().await;
        assert!(snap.has_peak);
        assert_eq!(snap.last_tx_timestamp, Some(tx_time));
        assert_eq!(snap.tip_lag, 0);
    }
    sources
        .claimed_peak
        .store(records[1].height + 5, Ordering::Relaxed);
    let chasing = sources.sample_liveness().await;
    assert_eq!(chasing.tip_lag, 5);
    assert_eq!(chasing.last_tx_timestamp, None);
}

#[tokio::test]
async fn liveness_samples_sqlite_maintenance_and_restores_stall_detection() {
    use dg_xch_stores::BlockStore;
    use std::sync::atomic::Ordering;

    let (_dir, sources) = sqlite_sources().await;
    let telemetry = sources.store.telemetry().unwrap();

    let now = super::unix_now();
    telemetry.schema_started_unix.store(now, Ordering::Relaxed);
    telemetry.schema_active.store(1, Ordering::Release);
    let (status, body) = sources.health_check().await;
    assert_eq!(status, "200 OK");
    assert!(body.starts_with("ok: index maintenance"), "{body}");

    // Active work can block confirmations for many minutes. Surface the pause without
    // prompting a restart that would discard the index build.
    telemetry
        .schema_started_unix
        .store(now - STALL_SECS * 4, Ordering::Relaxed);
    telemetry.schema_progress_unix.store(now, Ordering::Relaxed);
    let (status, body) = sources.health_check().await;
    assert_eq!(status, "200 OK");
    assert!(body.starts_with("degraded: index maintenance"), "{body}");
    telemetry
        .schema_progress_unix
        .store(now - STALL_SECS - 1, Ordering::Relaxed);
    let (status, body) = sources.health_check().await;
    assert_eq!(status, "503 Service Unavailable");
    assert!(body.contains("no index maintenance progress"), "{body}");

    // Exercise the real liveness sampler, with peers supplied to model the stalled node
    // without opening network connections. A progress update alone grants no recovery time.
    telemetry.schema_progress_unix.store(now, Ordering::Relaxed);
    for (active, expected) in [(1, "200 OK"), (0, "503 Service Unavailable")] {
        telemetry.schema_active.store(active, Ordering::Release);
        let mut snapshot = sources.sample_liveness().await;
        snapshot.outbound_peers = 2;
        let verdict = sources.health.verdict(&snapshot, now, 0);
        assert_eq!(verdict.status, expected);
    }
}

#[tokio::test]
async fn long_index_recovery_expires_from_completion_even_with_repeated_probes() {
    use dg_xch_stores::BlockStore;
    use std::sync::atomic::Ordering;

    let (_dir, sources) = sqlite_sources().await;
    let telemetry = sources.store.telemetry().unwrap();
    let finished = BOOT + STALL_SECS * 4;
    let queued_since = finished - CONFIRM_MAX_SECS - 1;
    telemetry
        .schema_long_statement_finished_unix
        .store(finished, Ordering::Relaxed);
    telemetry.schema_active.store(0, Ordering::Release);
    for age in [0, MAINTENANCE_RECOVERY_SECS - 1, MAINTENANCE_RECOVERY_SECS] {
        let sampled = sources.sample_liveness().await;
        assert!(!sampled.has_peak);
        let snap = LivenessSnapshot {
            long_statement_finished_unix: sampled.long_statement_finished_unix,
            ..below_tip_with_peers()
        };
        let verdict = sources.health.verdict(&snap, finished + age, queued_since);
        if age < MAINTENANCE_RECOVERY_SECS {
            assert_eq!(verdict.status, "200 OK");
            assert!(verdict.body.contains("index maintenance finished"));
        } else {
            assert_eq!(verdict.status, "503 Service Unavailable");
        }
    }
}

// A /debug/heap request against a process without ACTIVE jemalloc profiling
// must fail loud with the exact activation env var — never resolve to an empty profile. This
// holds in BOTH unprofiled environments: a prof-less build (macOS dev / non-`profiling`
// feature: opt.prof itself is absent) and a prof-compiled build started without
// `_RJEM_MALLOC_CONF` (opt.prof reads false). The only environment where it may succeed is a
// live deploy that set the env var — which no test runner does.
#[test]
#[cfg(feature = "profiling")]
fn heap_dump_without_active_profiling_fails_naming_the_env_var() {
    let err = super::profiling::jemalloc_prof_dump()
        .expect_err("dump must not succeed without _RJEM_MALLOC_CONF");
    assert!(
        err.contains("_RJEM_MALLOC_CONF=prof:true,prof_active:true,lg_prof_sample:19"),
        "error must carry the exact activation string, got: {err}"
    );
}

// The render must expose every counter/gauge as a Prometheus
// series with its value, including the peak and claimed heights the dashboard graphs.
#[test]
fn render_exposes_all_series_with_values() {
    let mut commit_near_tip = HistogramSnapshot::default();
    commit_near_tip.buckets[3] = 7; // <= 0.1s
    commit_near_tip.count = 9;
    commit_near_tip.sum_micros = 1_500_000; // 1.5s total
    let snap = MetricsSnapshot {
        peak_height: 9_054_698,
        claimed_peak: 9_054_720,
        tip_lag: 22,
        sync_base_height: Some(4_575_000),
        store: Some(StoreSnapshot {
            wal_bytes: 487_000_000,
            schema_active: 0,
            near_tip: 1,
            commit_catch_up: HistogramSnapshot::default(),
            commit_near_tip,
            checkpoint: HistogramSnapshot {
                buckets: [5; 12],
                count: 6,
                sum_micros: 250_000,
            },
            wal_frames: 1_200,
            wal_frames_checkpointed_total: 88_000,
            checkpoint_busy_total: 4,
            checkpoint_errors_total: 1,
            record_reads: 65_432,
            coin_reads: 12_345,
            read_pool_idle: 3,
            read_pool_size: 4,
        }),
        blocks_downloaded: 42,
        blocks_confirmed: 40,
        reclaimed: 3,
        peak_window: 256,
        peak_inflight_blocks: 32,
        rss_bytes: 123_456_789,
        outbound_peers: 8,
        inbound_peers: 5,
        inbound_connections: 37,
        window_vdf_micros: 2_660_000,
        window_sig_micros: 44_000,
        window_body_micros: 120_000,
        window_stage_micros: 1_900_000,
        window_confirm_micros: 9_500,
        window_blocks: 32,
        window_tx_blocks: 13,
        window_body_provided: 11,
        window_pre_wait_micros: 71_000,
        window_drain_wait_micros: 380_000,
        alloc_allocated: 900_000_000,
        alloc_active: 950_000_000,
        alloc_resident: 1_100_000_000,
        alloc_retained: 4_000_000_000,
        engine_cache_records: 4_096,
        engine_pending_orphans: 17,
        engine_staged_generators: 12,
        difficulty_window_cache_hits: 51_310,
        difficulty_window_store_reads: 32,
        follow_fetch_wait_micros: 777_000,
        follow_step_micros: 1_888_000,
        readahead_depth: 6,
        readahead_inflight: 4,
        readahead_hits: 30,
        readahead_misses: 2,
        queue_resident_bytes: 268_435_456,
        queue_len: 96,
        outbound_tip: 9_100_000,
        sync_from: 4_575_000,
        messages_in: vec![("new_peak", 7), ("new_transaction", 3)],
        messages_out: vec![("request_transaction", 2)],
        bytes_in: 10_240,
        bytes_out: 2_048,
        mempool_size: 5,
        mempool_cost: 1_000_000,
        mempool_max_cost: 550_000_000_000,
        sp_current_index: 41,
        signage_points_total: 1_234,
        last_reorg_depth: 2,
        producer_declares_received: 88,
        producer_candidates_built: 55,
        producer_request_signed_values: 44,
        producer_signed_values_received: 33,
        producer_ub_assembled: 22,
        producer_full_blocks: 11,
        producer_validated: vec![("accepted", 50), ("pospace_verify_fail", 4)],
        producer_full_blocks_orphaned: 1,
        producer_timelord_delivery: vec![("local", "no_timelord_peer", 6), ("relayed", "sent", 4)],
        producer_candidates_dropped: vec![("ub_inbox_full", 6), ("ub_prev_unknown", 2)],
        producer_candidates_requeued: vec![("ub_prev_store_error", 3)],
        producer_ub_broadcast: vec![("timelord", 9)],
    };
    let text = render_metrics(&snap);
    assert!(text.contains("fullnode_peak_height 9054698"));
    assert!(text.contains("fullnode_claimed_peak_height 9054720"));
    assert!(text.contains("fullnode_blocks_downloaded_total 42"));
    assert!(text.contains("fullnode_blocks_confirmed_total 40"));
    assert!(text.contains("fullnode_reservations_reclaimed_total 3"));
    assert!(text.contains("fullnode_peak_reservation_window 256"));
    assert!(text.contains("fullnode_peak_inflight_blocks 32"));
    assert!(text.contains("fullnode_process_resident_bytes 123456789"));
    assert!(text.contains("fullnode_outbound_peers 8"));
    assert!(text.contains("fullnode_window_vdf_micros 2660000"));
    assert!(text.contains("fullnode_window_sig_micros 44000"));
    assert!(text.contains("fullnode_window_body_micros 120000"));
    assert!(text.contains("fullnode_window_stage_micros 1900000"));
    assert!(text.contains("fullnode_window_confirm_micros 9500"));
    assert!(text.contains("fullnode_window_blocks 32"));
    assert!(text.contains("fullnode_window_tx_blocks 13"));
    assert!(text.contains("fullnode_window_body_provided 11"));
    assert!(text.contains("fullnode_window_pre_wait_micros 71000"));
    assert!(text.contains("fullnode_window_drain_wait_micros 380000"));
    assert!(text.contains("fullnode_alloc_allocated_bytes 900000000"));
    assert!(text.contains("fullnode_alloc_resident_bytes 1100000000"));
    assert!(text.contains("fullnode_engine_cache_records 4096"));
    assert!(text.contains("fullnode_engine_pending_orphans 17"));
    assert!(text.contains("fullnode_engine_staged_generators 12"));
    assert!(text.contains("fullnode_difficulty_window_cache_hits_total 51310"));
    assert!(text.contains("fullnode_difficulty_window_store_reads_total 32"));
    assert!(text.contains("fullnode_follow_fetch_wait_micros_total 777000"));
    assert!(text.contains("fullnode_follow_step_micros_total 1888000"));
    assert!(text.contains("fullnode_readahead_depth 6"));
    assert!(text.contains("fullnode_queue_resident_bytes 268435456"));
    assert!(text.contains("fullnode_queue_len 96"));
    assert!(text.contains("fullnode_readahead_inflight_windows 4"));
    assert!(text.contains("fullnode_readahead_hits_total 30"));
    assert!(text.contains("fullnode_readahead_misses_total 2"));
    assert!(text.contains("fullnode_sync_from_height 4575000"));
    assert!(text.contains("fullnode_inbound_peers 5"));
    assert!(text.contains("fullnode_inbound_connections 37"));
    assert!(text.contains("fullnode_net_bytes_in_total 10240"));
    assert!(text.contains("fullnode_net_bytes_out_total 2048"));
    assert!(text.contains("fullnode_mempool_size 5"));
    assert!(text.contains("fullnode_mempool_cost 1000000"));
    assert!(text.contains("fullnode_mempool_max_total_cost 550000000000"));
    assert!(text.contains("fullnode_current_signage_point 41"));
    assert!(text.contains("fullnode_signage_points_total 1234"));
    assert!(text.contains("fullnode_last_reorg_depth 2"));
    assert!(text.contains("fullnode_producer_declares_received_total 88"));
    assert!(text.contains("fullnode_producer_candidates_built_total 55"));
    assert!(text.contains("fullnode_producer_request_signed_values_total 44"));
    assert!(text.contains("fullnode_producer_signed_values_received_total 33"));
    assert!(text.contains("fullnode_producer_ub_assembled_total 22"));
    assert!(text.contains("fullnode_producer_full_blocks_total 11"));
    assert!(text.contains("fullnode_producer_full_blocks_orphaned_total 1"));
    assert!(text.contains(
        "fullnode_producer_timelord_delivery_total{origin=\"local\",result=\"no_timelord_peer\"} 6"
    ));
    assert!(text.contains(
        "fullnode_producer_timelord_delivery_total{origin=\"relayed\",result=\"sent\"} 4"
    ));
    assert!(!text.contains("reason=\"no_timelord_peer\""));
    assert!(text.contains("fullnode_producer_declares_validated_total{result=\"accepted\"} 50"));
    assert!(
        text.contains(
            "fullnode_producer_candidates_requeued_total{reason=\"ub_prev_store_error\"} 3"
        )
    );
    assert!(
        text.contains("fullnode_producer_candidates_dropped_total{reason=\"ub_inbox_full\"} 6")
    );
    assert!(text.contains("fullnode_producer_ub_broadcast_total{peer_type=\"timelord\"} 9"));
    assert!(text.contains("fullnode_net_messages_in_total{msg=\"new_peak\"} 7"));
    assert!(text.contains("fullnode_net_messages_in_total{msg=\"new_transaction\"} 3"));
    assert!(text.contains("fullnode_net_messages_out_total{msg=\"request_transaction\"} 2"));
    // TYPE lines are present (Prometheus rejects a series without one).
    assert!(text.contains("# TYPE fullnode_peak_height gauge"));
    assert!(text.contains("# TYPE fullnode_blocks_downloaded_total counter"));
    // The tip-lag / sync-floor / memory-attribution gauges.
    assert!(text.contains("fullnode_tip_lag 22"));
    assert!(text.contains("fullnode_sync_base_height 4575000"));
    assert!(text.contains("fullnode_alloc_active_bytes 950000000"));
    assert!(text.contains("fullnode_alloc_retained_bytes 4000000000"));
    // WAL + phase gauges.
    assert!(text.contains("fullnode_sqlite_wal_bytes 487000000"));
    assert!(text.contains("fullnode_store_near_tip 1"));
    assert!(text.contains("fullnode_sqlite_wal_frames 1200"));
    assert!(text.contains("fullnode_sqlite_wal_frames_checkpointed_total 88000"));
    assert!(text.contains("fullnode_sqlite_checkpoint_busy_total 4"));
    assert!(text.contains("fullnode_sqlite_checkpoint_errors_total 1"));
    assert!(text.contains("fullnode_store_record_reads_total 65432"));
    assert!(text.contains("fullnode_store_coin_reads_total 12345"));
    // The phase-labelled commit histogram in full Prometheus histogram shape —
    // cumulative buckets, +Inf, _sum in seconds, _count.
    assert!(text.contains("# TYPE fullnode_store_commit_seconds histogram"));
    assert!(text.contains("fullnode_store_commit_seconds_bucket{phase=\"near_tip\",le=\"0.1\"} 7"));
    assert!(
        text.contains("fullnode_store_commit_seconds_bucket{phase=\"near_tip\",le=\"+Inf\"} 9")
    );
    assert!(text.contains("fullnode_store_commit_seconds_sum{phase=\"near_tip\"} 1.5"));
    assert!(text.contains("fullnode_store_commit_seconds_count{phase=\"near_tip\"} 9"));
    assert!(
        text.contains("fullnode_store_commit_seconds_bucket{phase=\"catch_up\",le=\"+Inf\"} 0")
    );
    // The unlabelled checkpoint histogram renders bare le buckets.
    assert!(text.contains("fullnode_sqlite_checkpoint_seconds_bucket{le=\"0.01\"} 5"));
    assert!(text.contains("fullnode_sqlite_checkpoint_seconds_bucket{le=\"+Inf\"} 6"));
    assert!(text.contains("fullnode_sqlite_checkpoint_seconds_count 6"));
}

// A backend that records no store telemetry (mmap, postgres) must export NO store series at all
// — zeros would read as "commits observed, all instant" and poison the latency queries.
#[test]
fn render_skips_store_series_when_backend_has_none() {
    let snap = MetricsSnapshot {
        peak_height: 10,
        claimed_peak: 12,
        tip_lag: 2,
        store: None,
        sync_base_height: None,
        ..Default::default()
    };
    let text = render_metrics(&snap);
    assert!(
        text.contains("fullnode_tip_lag 2"),
        "tip lag is backend-independent"
    );
    assert!(!text.contains("fullnode_sqlite_wal_bytes"));
    assert!(!text.contains("fullnode_store_commit_seconds"));
    assert!(!text.contains("fullnode_store_near_tip"));
    // An empty store has NO sync floor — absent, never a fake genesis 0.
    assert!(!text.contains("fullnode_sync_base_height"));
}

#[test]
fn confirm_in_flight_is_healthy_though_peak_is_frozen() {
    let hs = HealthState::new_at(BOOT, false);
    // Evaluate long past both grace and the stall window with no observed progress.
    let now = BOOT + BOOT_GRACE_SECS + STALL_SECS * 3;
    // A confirm went in flight recently and is still running (well under the ceiling).
    let inflight_since = now - 40;
    let v = hs.verdict(&below_tip_with_peers(), now, inflight_since);
    assert_eq!(v.status, "200 OK");
    assert!(v.body.contains("confirm in flight"), "body: {}", v.body);
}

// The anti-unkillable guard: a confirm that has been "in flight" past CONFIRM_MAX_SECS with no
// peak advance is not a slow write, it is a wedged/deadlocked writer — the node must still 503 so
// the orchestrator can restart it. Without this ceiling a permanent deadlock would keep the pod
// alive forever behind a stuck confirm.
#[test]
fn confirm_in_flight_past_ceiling_is_unhealthy() {
    let hs = HealthState::new_at(BOOT, false);
    let now = BOOT + BOOT_GRACE_SECS + STALL_SECS * 3;
    // In flight longer than the ceiling permits — a genuine deadlock, not a legitimate commit.
    let inflight_since = now - (CONFIRM_MAX_SECS + 5);
    let v = hs.verdict(&below_tip_with_peers(), now, inflight_since);
    assert_eq!(v.status, "503 Service Unavailable");
    assert!(v.body.contains("stalled"), "body: {}", v.body);
}

#[test]
fn stall_dump_debounces_per_episode() {
    let hs = HealthState::new_at(BOOT, false);
    assert!(hs.should_dump_stall(), "first 503 of the episode dumps");
    assert!(!hs.should_dump_stall(), "second 503 is suppressed");
    assert!(!hs.should_dump_stall(), "third 503 is suppressed");
    hs.clear_stall(); // a 200 ends the episode
    assert!(hs.should_dump_stall(), "next episode dumps again");
}
