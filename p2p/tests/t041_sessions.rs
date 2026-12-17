mod common;

use common::{
    drop_all_server_peers, empty_api, fast_settings, peer, spawn_full_node, spawn_introducer,
    wait_for_reconnections, wait_until,
};
use dg_xch_p2p::Supervisor;
use std::time::Duration;

static NETWORK_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn outbound_dials_and_reconnects_and_inbound_accepts() {
    let _guard = NETWORK_TEST_LOCK.lock().await;
    let server = spawn_full_node(empty_api()).await;
    let mut sup = Supervisor::new(fast_settings());
    sup.seed_addresses(&[peer("127.0.0.1", server.port, 1)])
        .await;
    sup.start_outbound();

    let reg = sup.registry.clone();
    assert!(
        wait_until(
            || async { reg.outbound_count().await >= 1 },
            Duration::from_secs(60)
        )
        .await,
        "outbound slot dials the loopback peer"
    );
    // inbound accept: the server admitted the dialing peer
    assert!(
        !server.peers.read().await.is_empty(),
        "server accepted inbound"
    );

    // Drop the peer server-side; the slot must reconnect from OUTSIDE the dead channel.
    let previous = reg.outbound_peers().await;
    drop_all_server_peers(&server).await;
    assert!(
        wait_for_reconnections(&reg, &previous, Duration::from_secs(60)).await,
        "slot re-dials a fresh channel after the drop"
    );

    sup.stop().await;
    assert_eq!(
        reg.outbound_count().await,
        0,
        "all channels drained on stop"
    );
    server
        .run
        .store(false, std::sync::atomic::Ordering::Relaxed);
}

#[tokio::test]
async fn manual_peer_persists_across_a_drop() {
    let _guard = NETWORK_TEST_LOCK.lock().await;
    let server = spawn_full_node(empty_api()).await;
    let mut sup = Supervisor::new(fast_settings());
    sup.start_manual("127.0.0.1", server.port);

    let reg = sup.registry.clone();
    assert!(
        wait_until(
            || async { reg.outbound_count().await == 1 },
            Duration::from_secs(60)
        )
        .await,
        "manual peer connects"
    );

    let previous = reg.outbound_peers().await;
    drop_all_server_peers(&server).await;
    assert!(
        wait_for_reconnections(&reg, &previous, Duration::from_secs(60)).await,
        "manual peer reconnects (persists across the drop)"
    );

    sup.stop().await;
    server
        .run
        .store(false, std::sync::atomic::Ordering::Relaxed);
}

#[tokio::test]
async fn seed_is_one_shot_and_fills_the_pool() {
    let _guard = NETWORK_TEST_LOCK.lock().await;
    // The introducer hands back two peers over the introducer protocol (RequestPeersIntroducer ->
    // RespondPeersIntroducer); the seed pulls them into the book and exits.
    let server = spawn_introducer(vec![peer("1.1.1.1", 8444, 42), peer("2.2.2.2", 8444, 42)]).await;
    let settings = fast_settings();
    let book = std::sync::Arc::new(tokio::sync::Mutex::new(dg_xch_p2p::AddressBook::new(
        &settings,
    )));
    let accepted = dg_xch_p2p::seed_once("127.0.0.1", server.port, book.clone(), &settings)
        .await
        .expect("seed completes");
    assert_eq!(accepted, 2, "seed filled the address pool then completed");
    assert_eq!(book.lock().await.len(), 2);
    server
        .run
        .store(false, std::sync::atomic::Ordering::Relaxed);
}

#[tokio::test]
async fn manual_and_discovered_peers_share_the_outbound_target() {
    let _guard = NETWORK_TEST_LOCK.lock().await;
    let manual = spawn_full_node(empty_api()).await;
    let discovered = spawn_full_node(empty_api()).await;
    let mut sup = Supervisor::new(fast_settings());
    sup.seed_addresses(&[
        peer("127.0.0.1", manual.port, 1),
        peer("127.0.0.1", discovered.port, 1),
    ])
    .await;
    // A duplicate flag must leave a slot available for discovery.
    sup.start_manual("127.0.0.1", manual.port);
    sup.start_manual("127.0.0.1", manual.port);
    sup.start_outbound();
    let reg = sup.registry.clone();
    assert!(
        wait_until(
            || async { reg.outbound_count().await == 2 },
            common::network::NETWORK_TIMEOUT
        )
        .await
    );
    let peers = reg.outbound_peers().await;
    assert!(peers.iter().any(|p| p.endpoint.1 == manual.port));
    assert!(peers.iter().any(|p| p.endpoint.1 == discovered.port));
    sup.stop().await;
    for server in [manual, discovered] {
        server
            .run
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

#[tokio::test]
async fn stopping_a_manual_dial_cancels_tls_and_releases_the_endpoint() {
    use tokio::io::AsyncReadExt;
    let _guard = NETWORK_TEST_LOCK.lock().await;
    common::install_crypto();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = (
        "127.0.0.1".to_string(),
        listener.local_addr().unwrap().port(),
    );
    let mut sup = Supervisor::new(fast_settings());
    sup.start_manual(&endpoint.0, endpoint.1);
    let (mut socket, _) = tokio::time::timeout(common::network::NETWORK_TIMEOUT, listener.accept())
        .await
        .unwrap()
        .unwrap();
    // Leave the TLS handshake unanswered. The client must drop its socket on cancellation.
    tokio::time::timeout(Duration::from_secs(2), async {
        sup.stop().await;
        let mut data = Vec::new();
        match socket.read_to_end(&mut data).await {
            Ok(_) => (),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => (),
            Err(e) => panic!("unexpected socket error {e}"),
        }
    })
    .await
    .expect("shutdown must not wait for the connection timeout");
    sup.registry.reserve_outbound(&endpoint).await.unwrap();
    sup.registry.release_outbound(&endpoint).await;
}

#[tokio::test]
async fn failed_manual_dial_releases_reservation_and_backoff_is_interruptible() {
    let _guard = NETWORK_TEST_LOCK.lock().await;
    common::install_crypto();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = (
        "127.0.0.1".to_string(),
        listener.local_addr().unwrap().port(),
    );
    let mut settings = fast_settings();
    settings.retry_timeout = Duration::from_secs(30);
    let mut sup = Supervisor::new(settings);
    sup.start_manual(&endpoint.0, endpoint.1);
    let (socket, _) = tokio::time::timeout(common::network::NETWORK_TIMEOUT, listener.accept())
        .await
        .unwrap()
        .unwrap();
    drop(socket);
    // Wait for the failed dial to actually release its reservation before requesting shutdown.
    assert!(
        wait_until(
            || async { sup.registry.reserve_outbound(&endpoint).await.is_ok() },
            common::network::NETWORK_TIMEOUT
        )
        .await
    );
    sup.registry.release_outbound(&endpoint).await;
    tokio::time::timeout(Duration::from_secs(2), sup.stop())
        .await
        .expect("shutdown must not wait for the retry timer");
}
