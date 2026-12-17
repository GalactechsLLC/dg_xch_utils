#[path = "../../tests/support/grouped_pos2.rs"]
mod grouped_pos2;
#[path = "../../tests/support/network.rs"]
mod network;

use async_trait::async_trait;
use dg_full_node::server::{ActiveNode, BackendHandle};
use dg_full_node::{Config, FullNode};
use dg_xch_core::blockchain::full_block::FullBlock;
use dg_xch_core::blockchain::peer_info::TimestampedPeerInfo;
use dg_xch_core::blockchain::sized_bytes::Bytes32;
use dg_xch_core::protocols::PeerMap;
use dg_xch_core::protocols::full_node::NewPeak;
use dg_xch_p2p::{FullNodeApi, P2pSettings, full_node_handlers};
use dg_xch_servers::websocket::{WebsocketServer, WebsocketServerConfig};
use dg_xch_stores::{BlockStore, SqliteStore};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::{Notify, RwLock};
use tokio::time::{sleep, timeout};

struct ServingPeer {
    blocks: Vec<FullBlock>,
    requests_for_two: AtomicUsize,
    in_progress: Notify,
    resume: Notify,
}

#[async_trait]
impl FullNodeApi for ServingPeer {
    async fn block_by_height(&self, height: u32) -> Option<Box<FullBlock>> {
        // Pause while assembling the first response to RequestBlocks(1..=3). The test
        // closes the socket before any reply can reach the client.
        if height == 2 && self.requests_for_two.fetch_add(1, Ordering::Relaxed) == 0 {
            self.in_progress.notify_one();
            self.resume.notified().await;
            return None;
        }
        self.blocks.get(height as usize).cloned().map(Box::new)
    }

    async fn gossip_peers(&self) -> Vec<TimestampedPeerInfo> {
        Vec::new()
    }

    async fn full_node_peak(&self) -> Option<NewPeak> {
        let tip = self.blocks.last()?;
        Some(NewPeak {
            header_hash: tip.header_hash().unwrap(),
            height: tip.height(),
            weight: tip.reward_chain_block.weight,
            fork_point_with_previous_peak: tip.height(),
            unfinished_reward_block_hash: tip
                .foliage
                .foliage_block_data
                .unfinished_reward_block_hash,
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tip_follower_confirms_pos2_blocks_after_a_mid_request_disconnect() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let (constants, blocks) = grouped_pos2::chain();
    let peer = Arc::new(ServingPeer {
        blocks,
        requests_for_two: AtomicUsize::new(0),
        in_progress: Notify::new(),
        resume: Notify::new(),
    });
    assert_eq!(peer.blocks.len(), 4);
    assert!(
        peer.blocks
            .iter()
            .all(|b| b.reward_chain_block.proof_of_space.version == 1)
    );
    let genesis = (peer.blocks[0].header_hash().unwrap(), 0);
    let tip = (peer.blocks[3].header_hash().unwrap(), 3);
    let address = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let db = tempfile::tempdir().unwrap();
    let path = db.path().join("chain.sqlite");
    let config = Config::build(
        "127.0.0.1:0",
        "127.0.0.1:0",
        None,
        &[address.to_string()],
        None,
        path.to_str().unwrap(),
        "mainnet",
        None,
        false,
        0,
        false,
        None,
        None,
        P2pSettings {
            target_outbound: 1,
            retry_timeout: Duration::from_millis(100),
            ..Default::default()
        },
        &[],
        &[],
    )
    .unwrap();
    let connections: PeerMap = Default::default();
    let handlers = full_node_handlers(
        peer.clone(),
        config.handshake_network_id().unwrap(),
        address.port(),
    );
    let server = WebsocketServer::new(
        &WebsocketServerConfig {
            host: address.ip().to_string(),
            port: address.port(),
            ssl_info: None,
        },
        connections.clone(),
        Arc::new(RwLock::new(handlers)),
    )
    .unwrap();
    let run = Arc::new(AtomicBool::new(true));
    let server_run = run.clone();
    let server_task = tokio::spawn(async move { server.run(server_run).await });
    network::wait_for_listener(address.port()).await;

    let store = Arc::new(SqliteStore::open(&path).await.unwrap());
    let node =
        Arc::new(FullNode::boot_with_store_constants(config, store.clone(), constants).unwrap());
    assert_eq!(
        node.sync_follow_blocks(&peer.blocks[..1]).await.unwrap(),
        Some(genesis)
    );
    node.attach_rpc_live(Bytes32::default());
    let services = Arc::new(node.start_services().await.unwrap());
    let active = ActiveNode::Sqlite(BackendHandle {
        sources: Arc::new(node.metrics_sources(&services)),
        node,
    });

    let exercise = async {
        timeout(network::NETWORK_TIMEOUT, peer.in_progress.notified())
            .await
            .expect("tip follower requested the missing range");
        let first = services.peer_registry.outbound_peers().await[0].clone();
        let socket = connections.read().await.values().next().unwrap().clone();
        socket.websocket.write().await.close(None).await.unwrap();
        peer.resume.notify_one();
        assert_eq!(store.get_peak().await.unwrap(), Some(genesis));

        // The supervisor and tip follower must recover without a second explicit dial or fetch.
        timeout(network::NETWORK_TIMEOUT, async {
            while store.get_peak().await.unwrap() != Some(tip) {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("replacement session confirmed the exact PoS2 tip");
        let current = services.peer_registry.outbound_peers().await;
        assert_eq!(current.len(), 1);
        assert!(first.is_closed() && !Arc::ptr_eq(&first, &current[0]));
        assert!(peer.requests_for_two.load(Ordering::Relaxed) >= 2);
        for block in &peer.blocks[1..] {
            let record = store
                .get_block_record_by_height(block.height())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(record.header_hash, block.header_hash().unwrap());
        }
        active.shutdown().await;
        services.begin_shutdown();
        run.store(false, Ordering::Relaxed);
    };
    timeout(
        network::NETWORK_TIMEOUT * 2 + Duration::from_secs(10),
        async {
            tokio::join!(
                services.run_peer_supervisor(),
                active.run_tip_follower(&services),
                exercise
            );
            server_task.await.unwrap().unwrap();
        },
    )
    .await
    .expect("peer recovery and shutdown completed");
}
