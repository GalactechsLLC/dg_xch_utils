use super::*;

#[test]
fn custom_chain_identity_is_bound_to_database_and_rules() {
    let directory = tempfile::tempdir().unwrap();
    let mut config = cfg(&[]).unwrap();
    config.network_id = "dgx".into();
    config.backend = Backend::Sqlite(directory.path().join("chain.db"));
    config.bind_chain_identity().unwrap();
    config.bind_chain_identity().unwrap();
    let mut changed = ChainDefinition::default();
    changed.rewards.initial_farmer += 1;
    config.chain_definition = Some(changed);
    assert!(config.bind_chain_identity().is_err());
    config.chain_definition = None;
    config.network_id = "mainnet".into();
    assert!(config.bind_chain_identity().is_err());
}

#[test]
fn custom_chain_rejects_unmarked_existing_database_and_unknown_network() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("chain.db");
    std::fs::write(&path, b"existing chain data").unwrap();
    let mut config = cfg(&[]).unwrap();
    config.backend = Backend::Sqlite(path);
    config.network_id = "dgx".into();
    assert!(config.bind_chain_identity().is_err());
    config.network_id = "typo".into();
    assert!(config.consensus_constants().is_err());
    config.network_id = "mainnet".into();
    config.chain_definition = Some(ChainDefinition::default());
    assert!(config.consensus_constants().is_err());
}

#[test]
fn performance_bounds_reject_zero_and_unbounded_work() {
    assert!(PerformanceConfig::default().validate().is_ok());
    for invalid in [
        PerformanceConfig {
            compute_workers: Some(0),
            ..PerformanceConfig::default()
        },
        PerformanceConfig {
            compute_workers: Some(1025),
            ..PerformanceConfig::default()
        },
        PerformanceConfig {
            validation_window_blocks: Some(0),
            ..PerformanceConfig::default()
        },
        PerformanceConfig {
            validation_window_blocks: Some(4097),
            ..PerformanceConfig::default()
        },
        PerformanceConfig {
            validation_window_mb: 0,
            ..PerformanceConfig::default()
        },
        PerformanceConfig {
            confirm_transaction_blocks: Some(0),
            ..PerformanceConfig::default()
        },
        PerformanceConfig {
            confirm_transaction_coin_changes: Some(0),
            ..PerformanceConfig::default()
        },
        PerformanceConfig {
            confirm_transaction_coin_changes: Some(100_000_001),
            ..PerformanceConfig::default()
        },
        PerformanceConfig {
            confirm_transaction_coin_mb: Some(0),
            ..PerformanceConfig::default()
        },
        PerformanceConfig {
            confirm_transaction_coin_mb: Some(65_537),
            ..PerformanceConfig::default()
        },
        PerformanceConfig {
            sqlite_writer_cache_mb: Some(0),
            ..PerformanceConfig::default()
        },
    ] {
        assert!(invalid.validate().is_err());
    }
}

fn cfg(peers: &[&str]) -> Result<Config, String> {
    let owned: Vec<String> = peers.iter().map(|s| (*s).to_string()).collect();
    Config::build(
        "0.0.0.0:8444",
        "0.0.0.0:8555",
        None,
        &owned,
        None,
        "sqlite:///data/chain.db",
        "mainnet",
        None,
        false,
        0,
        false,
        None,
        None,
        P2pSettings::default(),
        &[],
        &[],
    )
}

#[test]
fn trusted_peers_default_empty_and_pass_through() {
    assert!(cfg(&[]).unwrap().trusted_peers.is_empty());
    assert!(cfg(&[]).unwrap().trusted_cidrs.is_empty());
    let c = Config::build(
        "0.0.0.0:8444",
        "0.0.0.0:8555",
        None,
        &[],
        None,
        "sqlite:///data/chain.db",
        "mainnet",
        None,
        false,
        0,
        false,
        None,
        None,
        P2pSettings::default(),
        &["aa".repeat(32)],
        &["10.0.0.0/8".to_string()],
    )
    .unwrap();
    assert_eq!(c.trusted_peers, vec!["aa".repeat(32)]);
    assert_eq!(c.trusted_cidrs, vec!["10.0.0.0/8".to_string()]);
}

#[test]
fn no_peer_flags_yield_empty_manual_peers() {
    assert!(cfg(&[]).unwrap().manual_peers.is_empty());
}

#[test]
fn repeated_peer_flags_all_parse_in_order() {
    // A DNS service name and a bare IP must both parse; order is preserved.
    let c = cfg(&["chia-node-0.peers.example:8444", "10.101.159.8:8444"]).unwrap();
    assert_eq!(
        c.manual_peers,
        vec![
            ("chia-node-0.peers.example".to_string(), 8444),
            ("10.101.159.8".to_string(), 8444),
        ]
    );
}

#[test]
fn a_peer_without_a_port_is_rejected() {
    assert!(cfg(&["chia-node-0.peers"]).is_err());
}

#[test]
fn p2p_settings_are_validated_and_preserved() {
    let mut p2p = P2pSettings {
        host_pool_capacity: 2_000,
        heartbeat: std::time::Duration::from_secs(30),
        ..P2pSettings::default()
    };
    let c = Config::build(
        "0.0.0.0:8444",
        "127.0.0.1:8555",
        None,
        &[],
        None,
        "sqlite:///data/chain.db",
        "mainnet",
        None,
        false,
        0,
        false,
        None,
        None,
        p2p,
        &[],
        &[],
    )
    .unwrap();
    assert_eq!(c.p2p, p2p);

    p2p.address_lower = p2p.address_upper + 1;
    assert!(
        Config::build(
            "0.0.0.0:8444",
            "127.0.0.1:8555",
            None,
            &[],
            None,
            "sqlite:///data/chain.db",
            "mainnet",
            None,
            false,
            0,
            false,
            None,
            None,
            p2p,
            &[],
            &[],
        )
        .is_err()
    );
}

#[test]
fn rocksdb_urls_and_chain_identity_use_a_directory() {
    assert_eq!(
        Backend::parse("rocksdb:///data/chain"),
        Backend::Rocksdb("/data/chain".into())
    );
    assert_eq!(
        Backend::parse("rocksdb:chain"),
        Backend::Rocksdb("chain".into())
    );
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("rocks");
    let mut config = cfg(&[]).unwrap();
    config.network_id = "dgx".into();
    config.backend = Backend::Rocksdb(path.clone());
    config.bind_chain_identity().unwrap();
    assert!(path.join("chain-identity").exists());
    config.bind_chain_identity().unwrap();
    config.network_id = "mainnet".into();
    assert!(config.bind_chain_identity().is_err());
    config.network_id = "dgx".into();
    let occupied = directory.path().join("occupied");
    std::fs::create_dir(&occupied).unwrap();
    std::fs::write(occupied.join("CURRENT"), b"existing data").unwrap();
    config.backend = Backend::Rocksdb(occupied);
    assert!(config.bind_chain_identity().is_err());
}

#[test]
fn manual_peers_exclude_local_endpoints_and_count_distinct_slots() {
    let mut c = cfg(&[
        "127.0.0.1:8444",
        "localhost:8444",
        "PEER.example:8444",
        "peer.example:8444",
        "peer.example:8445",
    ])
    .unwrap();
    assert_eq!(
        c.manual_peers,
        vec![("peer.example".into(), 8444), ("peer.example".into(), 8445)]
    );
    c.advertise = Some("[2001:db8::1]:8555".parse().unwrap());
    c.manual_peers.push(("[2001:db8:0::1]".into(), 8555));
    c.p2p.target_outbound = 2;
    c.normalize_manual_peers().unwrap();
    assert_eq!(c.manual_peers.len(), 2);
    c.p2p.target_outbound = 1;
    assert!(
        c.normalize_manual_peers()
            .unwrap_err()
            .contains("--target-outbound")
    );
    assert!(cfg(&["peer.example:0"]).is_err());
    assert!(cfg(&[":8444"]).is_err());
}

#[test]
fn a_bare_path_selects_rocksdb_unless_it_names_a_sqlite_file() {
    assert_eq!(
        Backend::parse("/data/rocks"),
        Backend::Rocksdb("/data/rocks".into())
    );
    assert_eq!(
        Backend::parse("/data/chain.db"),
        Backend::Sqlite("/data/chain.db".into())
    );
    assert_eq!(
        Backend::parse("chain.SQLITE3"),
        Backend::Sqlite("chain.SQLITE3".into())
    );
    // An existing file is a SQLite database whatever it is called.
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("chain");
    std::fs::write(&file, b"sqlite").unwrap();
    assert_eq!(
        Backend::parse(file.to_str().unwrap()),
        Backend::Sqlite(file.clone())
    );
}

#[test]
fn the_default_store_is_rocksdb_and_a_lone_legacy_database_keeps_running() {
    use crate::config::LegacySqlite;
    let directory = tempfile::tempdir().unwrap();
    let data = directory.path();
    let rocks = data.join("rocks");
    let legacy = data.join("chain.db");
    assert_eq!(
        Backend::default_url(data),
        format!("rocksdb://{}", rocks.display())
    );
    assert_eq!(Backend::Rocksdb(rocks.clone()).legacy_sqlite(), None);

    // An upgraded node: only the SQLite file exists, so the node stays on it.
    std::fs::write(&legacy, b"sqlite").unwrap();
    let url = Backend::default_url(data);
    assert_eq!(url, format!("sqlite://{}", legacy.display()));
    assert_eq!(
        Backend::parse(&url).legacy_sqlite(),
        Some(LegacySqlite::InUse(legacy.clone()))
    );

    // Once a RocksDB store exists it is the default, and the SQLite file is only reported.
    std::fs::create_dir(&rocks).unwrap();
    std::fs::write(rocks.join("CURRENT"), b"MANIFEST-000001\n").unwrap();
    let url = Backend::default_url(data);
    assert_eq!(url, format!("rocksdb://{}", rocks.display()));
    assert_eq!(
        Backend::parse(&url).legacy_sqlite(),
        Some(LegacySqlite::Unused(legacy))
    );
}
