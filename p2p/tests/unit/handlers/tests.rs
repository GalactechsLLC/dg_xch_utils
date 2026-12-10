use super::served;
use dg_xch_core::protocols::ProtocolMessageTypes;

// The dispatch filter must MATCH tip announcements, block requests, the pure-gossip
// broadcasts (so they graceful-ignore instead of logging "No Matches"), AND the four block
// replies (solicited and recently timed-out ones are consumed by the read loop's correlation-id
// fast path before the handler scan, so a match here is genuinely unsolicited → the close arm).
// RespondProofOfWeight stays oneshot-owned and unmatched — it falls to the read loop's
// no-match drop.
#[test]
fn filter_matches_gossip_but_not_oneshot_responses() {
    for t in [
        ProtocolMessageTypes::Handshake,
        ProtocolMessageTypes::NewPeak,
        ProtocolMessageTypes::RequestBlock,
        ProtocolMessageTypes::RequestBlocks,
        ProtocolMessageTypes::RespondBlock,
        ProtocolMessageTypes::RespondBlocks,
        ProtocolMessageTypes::RejectBlock,
        ProtocolMessageTypes::RejectBlocks,
        ProtocolMessageTypes::NewCompactVdf,
        ProtocolMessageTypes::NewSignagePointOrEndOfSubSlot,
        ProtocolMessageTypes::NewUnfinishedBlock2,
        ProtocolMessageTypes::RequestMempoolTransactions,
        ProtocolMessageTypes::RequestProofOfWeight,
        ProtocolMessageTypes::NewInfusionPointVdf,
        ProtocolMessageTypes::NewSignagePointVdf,
        ProtocolMessageTypes::NewEndOfSubSlotVdf,
        ProtocolMessageTypes::SendTransaction,
        ProtocolMessageTypes::RequestPuzzleSolution,
        ProtocolMessageTypes::RequestBlockHeader,
        ProtocolMessageTypes::RequestHeaderBlocks,
        ProtocolMessageTypes::RequestBlockHeaders,
        ProtocolMessageTypes::RequestAdditions,
        ProtocolMessageTypes::RequestRemovals,
        ProtocolMessageTypes::RequestChildren,
        ProtocolMessageTypes::RegisterInterestInPuzzleHash,
        ProtocolMessageTypes::RegisterInterestInCoin,
        ProtocolMessageTypes::RequestPuzzleState,
        ProtocolMessageTypes::RequestCoinState,
        ProtocolMessageTypes::RequestRemovePuzzleSubscriptions,
        ProtocolMessageTypes::RequestRemoveCoinSubscriptions,
        ProtocolMessageTypes::RequestFeeEstimates,
    ] {
        assert!(
            served(t),
            "{t:?} must be handled (dispatched or graceful-ignored)"
        );
    }
    assert!(
        !served(ProtocolMessageTypes::RespondProofOfWeight),
        "RespondProofOfWeight is oneshot-owned and must not match the dispatch filter"
    );
}

#[tokio::test]
async fn blocked_peer_operations_do_not_hold_the_peer_registry() {
    use super::{NetCounters, peer_node_type, peer_version, send};
    use dg_xch_core::blockchain::sized_bytes::Bytes32;
    use dg_xch_core::protocols::full_node::RequestPeers;
    use dg_xch_core::protocols::{
        NodeType, PeerMap, SocketPeer, WebsocketConnection, WebsocketMsgStream,
    };
    use dg_xch_serialize::ChiaProtocolVersion;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::RwLock;
    use tokio_tungstenite::tungstenite::protocol::Role;
    use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (client, server) = tokio::join!(tokio::net::TcpStream::connect(address), listener.accept());
    let _client = client.unwrap();
    let socket = WebSocketStream::from_raw_socket(
        MaybeTlsStream::Plain(server.unwrap().0),
        Role::Server,
        None,
    )
    .await;
    let peers: PeerMap = Arc::new(RwLock::new(HashMap::new()));
    let id = Bytes32::from([1; 32]);
    let (connection, _reader) = WebsocketConnection::new(
        WebsocketMsgStream::Tls(Box::new(socket)),
        Arc::new(RwLock::new(HashMap::new())),
        Arc::new(id),
        peers.clone(),
        None,
        Arc::from("peer registry lock regression"),
    );
    let peer = Arc::new(SocketPeer {
        peer_peak: Default::default(),
        node_type: Arc::new(RwLock::new(NodeType::FullNode)),
        protocol_version: Arc::new(RwLock::new(ChiaProtocolVersion::default())),
        capabilities: Default::default(),
        v3: connection.v3(),
        websocket: Arc::new(RwLock::new(connection)),
        host: None,
        bans: None,
        outbound_limiter: None,
    });
    peers.write().await.insert(id, peer.clone());
    let socket_guard = peer.websocket.write().await;
    let version_guard = peer.protocol_version.write().await;
    let type_guard = peer.node_type.write().await;
    let operations = {
        let peers = peers.clone();
        async move {
            let counters = NetCounters::default();
            tokio::join!(
                send(
                    &counters,
                    &peers,
                    &id,
                    ProtocolMessageTypes::RequestPeers,
                    &RequestPeers {},
                    None,
                    ChiaProtocolVersion::default()
                ),
                peer_version(&peers, &id),
                peer_node_type(&peers, &id),
            )
        }
    };
    tokio::pin!(operations);
    assert!(
        tokio::time::timeout(Duration::from_millis(10), &mut operations)
            .await
            .is_err()
    );
    assert!(
        peers.try_write().is_ok(),
        "blocked socket/metadata locks must not block registry writers"
    );
    drop((socket_guard, version_guard, type_guard));
    let (sent, version, node_type) = tokio::time::timeout(Duration::from_secs(1), operations)
        .await
        .unwrap();
    sent.unwrap();
    assert_eq!(version, ChiaProtocolVersion::default());
    assert_eq!(node_type, NodeType::FullNode);
}
