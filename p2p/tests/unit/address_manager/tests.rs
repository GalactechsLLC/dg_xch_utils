use super::*;

fn peer(host: &str, port: u16, ts: u64) -> TimestampedPeerInfo {
    TimestampedPeerInfo {
        host: host.to_string(),
        port,
        timestamp: ts,
    }
}

#[test]
fn gossiped_peers_are_stored_and_deduped_on_intake() {
    let mut book = AddressBook::new(&P2pSettings::default());
    let accepted = book.insert_many(&[peer("1.1.1.1", 8444, 10), peer("2.2.2.2", 8444, 10)]);
    assert_eq!(accepted, 2);
    // re-gossip of the same endpoints is fully deduped
    let again = book.insert_many(&[peer("1.1.1.1", 8444, 99), peer("2.2.2.2", 8444, 99)]);
    assert_eq!(again, 0);
    assert_eq!(book.len(), 2);
}

#[test]
fn a_flood_of_junk_holds_the_ring_at_its_cap() {
    let settings = P2pSettings {
        host_pool_capacity: 64,
        ..P2pSettings::default()
    };
    let mut book = AddressBook::new(&settings);
    let flood: Vec<_> = (0..100_000u32)
        .map(|i| {
            let o = i.to_le_bytes();
            peer(&format!("{}.{}.{}.{}", o[0], o[1], o[2], o[3]), 8444, 1)
        })
        .collect();
    let accepted = book.insert_many(&flood);
    assert_eq!(book.len(), 64, "ring bounded at capacity under flood");
    assert!(accepted <= 100_000);
}

#[test]
fn take_moves_to_reserved_and_reclaim_returns() {
    let mut book = AddressBook::new(&P2pSettings::default());
    book.insert_many(&[peer("1.1.1.1", 8444, 10)]);
    let taken = book.take().expect("a candidate");
    assert!(book.is_empty(), "taken address leaves the pool");
    // a duplicate gossip while reserved is skipped
    assert_eq!(book.insert_many(&[peer("1.1.1.1", 8444, 20)]), 0);
    book.reclaim(&taken, false);
    assert_eq!(book.len(), 1, "clean disconnect returns to pool");
}

#[test]
fn failed_endpoint_cools_down_with_escalating_delay() {
    let mut book = AddressBook::new(&P2pSettings::default());
    let candidate = peer("1.1.1.1", 8444, 10);
    book.insert_many(std::slice::from_ref(&candidate));
    let now = std::time::Instant::now();
    let taken = book.take_at(now).expect("candidate ready");

    let first = book.cooldown_at(&taken, std::time::Duration::from_secs(1), now);
    assert_eq!(first.failures, 1);
    assert_eq!(first.delay, std::time::Duration::from_secs(1));
    assert!(book.take_at(now).is_none(), "cooling endpoint is skipped");
    assert!(
        !book.has_ready_at(now),
        "a non-empty pool can have no currently usable candidates"
    );

    let retry_at = now + first.delay;
    let taken = book.take_at(retry_at).expect("cooldown elapsed");
    let second = book.cooldown_at(&taken, std::time::Duration::from_secs(1), retry_at);
    assert_eq!(second.failures, 2);
    assert_eq!(second.delay, std::time::Duration::from_secs(2));
}

#[test]
fn healthy_reclaim_clears_endpoint_failure_history() {
    let mut book = AddressBook::new(&P2pSettings::default());
    let candidate = peer("1.1.1.1", 8444, 10);
    book.insert_many(std::slice::from_ref(&candidate));
    let now = std::time::Instant::now();
    let taken = book.take_at(now).expect("candidate ready");
    let first = book.cooldown_at(&taken, std::time::Duration::from_secs(1), now);
    let taken = book
        .take_at(now + first.delay)
        .expect("candidate ready after cooldown");
    book.reclaim(&taken, false);
    let taken = book
        .take_at(now + first.delay)
        .expect("healthy endpoint immediately reusable");
    let reset = book.cooldown_at(&taken, std::time::Duration::from_secs(1), now + first.delay);
    assert_eq!(reset.failures, 1);
}

#[test]
fn violation_reclaim_forgets_the_peer() {
    let mut book = AddressBook::new(&P2pSettings::default());
    book.insert_many(&[peer("1.1.1.1", 8444, 10)]);
    let taken = book.take().expect("a candidate");
    book.reclaim(&taken, true);
    assert!(book.is_empty(), "a violating peer is not returned");
}

#[test]
fn self_authority_is_never_stored() {
    let mut book = AddressBook::new(&P2pSettings::default());
    book.add_self("9.9.9.9", 8444);
    let accepted = book.insert_many(&[peer("9.9.9.9", 8444, 10), peer("1.1.1.1", 8444, 10)]);
    assert_eq!(accepted, 1, "own advertised authority is skipped on intake");
}

#[test]
fn age_drops_stale_entries() {
    let mut book = AddressBook::new(&P2pSettings::default());
    book.insert_many(&[peer("1.1.1.1", 8444, 100), peer("2.2.2.2", 8444, 9000)]);
    book.age(10_000, 6000);
    assert_eq!(book.len(), 1, "entry older than threshold aged out");
}

#[test]
fn persist_round_trips_and_dedups_on_reload() {
    let mut a = AddressBook::new(&P2pSettings::default());
    a.insert_many(&[peer("1.1.1.1", 8444, 10), peer("2.2.2.2", 8444, 20)]);
    let blob = a.serialize();
    let mut b = AddressBook::new(&P2pSettings::default());
    assert_eq!(b.load_str(&blob), 2, "restart reloads the persisted pool");
    assert_eq!(b.load_str(&blob), 0, "reload is deduped on intake");
    assert_eq!(b.len(), 2);
}

#[test]
fn fetch_returns_a_bounded_random_subset() {
    let settings = P2pSettings::default();
    let mut book = AddressBook::new(&settings);
    let many: Vec<_> = (0..50u16).map(|i| peer("1.1.1.1", 8000 + i, 1)).collect();
    book.insert_many(&many);
    let sample = book.fetch();
    assert!(sample.len() >= settings.address_lower && sample.len() <= settings.address_upper);
}

#[test]
fn fetch_samples_wrapped_ring_without_duplicates_or_mutating_it() {
    let settings = P2pSettings {
        host_pool_capacity: 6,
        address_lower: 3,
        address_upper: 3,
        ..P2pSettings::default()
    };
    let mut book = AddressBook::new(&settings);
    let peers: Vec<_> = (0..10)
        .map(|i| peer("1.1.1.1", 8000 + i, i.into()))
        .collect();
    book.insert_many(&peers);
    assert!(
        !book.pool.as_slices().1.is_empty(),
        "exercise both ring slices"
    );
    let before = book.serialize();
    for _ in 0..32 {
        let sample = book.fetch();
        assert_eq!(sample.len(), 3);
        let endpoints: HashSet<_> = sample.iter().map(endpoint).collect();
        assert_eq!(endpoints.len(), sample.len());
        assert!(endpoints.is_subset(&book.pooled));
        assert_eq!(book.serialize(), before);
    }
    book.address_lower = 6;
    book.address_upper = 6;
    assert_eq!(
        book.fetch().iter().map(endpoint).collect::<HashSet<_>>(),
        book.pooled
    );
}

#[test]
fn aging_preserves_ring_order_and_only_removes_expired_retry_state() {
    let settings = P2pSettings {
        host_pool_capacity: 6,
        ..P2pSettings::default()
    };
    let mut book = AddressBook::new(&settings);
    let peers: Vec<_> = (0..10)
        .map(|i| peer("1.1.1.1", 8000 + i, if i % 2 == 0 { 100 } else { 0 }))
        .collect();
    book.insert_many(&peers);
    let now = Instant::now();
    book.cooldown_at(&peers[4], Duration::from_secs(1), now);
    book.cooldown_at(&peers[5], Duration::from_secs(1), now);
    book.age(100, 50);
    assert_eq!(
        book.pool.iter().map(|peer| peer.port).collect::<Vec<_>>(),
        [8004, 8006, 8008]
    );
    assert_eq!(
        book.pool.iter().map(endpoint).collect::<HashSet<_>>(),
        book.pooled
    );
    assert!(book.retry.contains_key(&endpoint(&peers[4])));
    assert!(!book.retry.contains_key(&endpoint(&peers[5])));
    assert_eq!(
        book.insert_many(&peers[4..5]),
        0,
        "retained peers remain deduplicated"
    );
    assert_eq!(
        book.insert_many(&peers[5..6]),
        1,
        "expired peers may be rediscovered"
    );
}

#[test]
fn healthy_candidate_fast_path_preserves_reservations() {
    let mut book = AddressBook::new(&P2pSettings::default());
    assert!(!book.has_ready());
    assert!(book.take().is_none());
    let peers: Vec<_> = (0..20).map(|i| peer("1.1.1.1", 8000 + i, 1)).collect();
    book.insert_many(&peers);
    let mut picked = HashSet::new();
    while let Some(peer) = book.take() {
        assert!(picked.insert(endpoint(&peer)));
        assert!(!book.pooled.contains(&endpoint(&peer)));
        assert!(book.reserved.contains(&endpoint(&peer)));
    }
    assert_eq!(picked.len(), 20);
    assert!(!book.has_ready());
}
