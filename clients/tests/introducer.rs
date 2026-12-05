use dg_xch_clients::ClientSSLConfig;
use dg_xch_clients::websocket::{
    ClientIdentity, PeerRequestError, WsClient, WsClientConfig, WsClientOptions,
};
use dg_xch_core::blockchain::peer_info::TimestampedPeerInfo;
use dg_xch_core::blockchain::sized_bytes::Bytes32;
use dg_xch_core::constants::{CHIA_CA_CRT, CHIA_CA_KEY};
use dg_xch_core::protocols::introducer::{RequestPeersIntroducer, RespondPeersIntroducer};
use dg_xch_core::protocols::shared::{ErrorMessage, Handshake};
use dg_xch_core::protocols::{
    ChiaMessage, MessageHandler, NodeType, PeerMap, ProtocolMessageTypes,
};
use dg_xch_core::ssl::AllowAny;
use dg_xch_serialize::ChiaSerialize;
use futures_util::{SinkExt, StreamExt};
use std::io::{Error, ErrorKind};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{RwLock, mpsc};
use tokio_rustls::{TlsAcceptor, server::TlsStream};
use tokio_tungstenite::WebSocketStream;

type PeerSocket = WebSocketStream<TlsStream<TcpStream>>;
const NETWORK_TIMEOUT: Duration = Duration::from_secs(60);

async fn connect(
    role: NodeType,
    unsolicited_handler: Option<Arc<dyn MessageHandler + Send + Sync>>,
) -> (WsClient, PeerSocket) {
    assert!(rustls::crypto::CryptoProvider::get_default().is_none());
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    // Use the bundled public test credentials so the peer needs no RSA key generation.
    let test_identity =
        || ClientIdentity::from_pem(CHIA_CA_CRT.as_bytes(), CHIA_CA_KEY.as_bytes()).unwrap();
    let server_identity = test_identity();
    let identity = test_identity();
    let chain = identity.cert_chain.clone();
    let peer = async move {
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_client_cert_verifier(AllowAny::new())
        .with_single_cert(server_identity.cert_chain, server_identity.private_key)
        .unwrap();
        let (tcp, _) = listener.accept().await.unwrap();
        let tls = TlsAcceptor::from(Arc::new(config))
            .accept(tcp)
            .await
            .unwrap();
        assert_eq!(tls.get_ref().1.peer_certificates(), Some(chain.as_slice()));
        let mut ws = tokio_tungstenite::accept_async(tls).await.unwrap();
        let request = read(&mut ws).await;
        assert_eq!(request.msg_type, ProtocolMessageTypes::Handshake);
        let greeting =
            Handshake::from_bytes_exact(request.data.as_slice(), Default::default()).unwrap();
        assert_eq!(NodeType::from(greeting.node_type), role);
        send(
            &mut ws,
            ProtocolMessageTypes::Handshake,
            &Handshake {
                node_type: NodeType::Introducer as u8,
                ..greeting
            },
            None,
        )
        .await;
        ws
    };
    let client = WsClient::connect(
        Arc::new(WsClientConfig {
            host: "127.0.0.1".into(),
            port,
            server_port: 0,
            network_id: "mainnet".into(),
            ssl_info: Some(ClientSSLConfig::default()),
            software_version: None,
            protocol_version: Default::default(),
            additional_headers: None,
            rate_limited: false,
        }),
        role,
        Arc::new(RwLock::new(Default::default())),
        Arc::new(AtomicBool::new(true)),
        NETWORK_TIMEOUT.as_secs(),
        WsClientOptions {
            identity: Some(identity),
            unsolicited_handler,
            ..Default::default()
        },
    );
    let (client, peer) = tokio::join!(client, peer);
    assert!(rustls::crypto::CryptoProvider::get_default().is_none());
    (client.unwrap(), peer)
}

async fn read(ws: &mut PeerSocket) -> ChiaMessage {
    let frame = ws.next().await.unwrap().unwrap().into_data();
    ChiaMessage::from_bytes_exact(frame.as_ref(), Default::default()).unwrap()
}

async fn send(
    ws: &mut PeerSocket,
    kind: ProtocolMessageTypes,
    body: &impl ChiaSerialize,
    id: Option<u16>,
) {
    ws.send(
        ChiaMessage::new(kind, Default::default(), body, id)
            .unwrap()
            .into(),
    )
    .await
    .unwrap();
}

async fn receive_request(ws: &mut PeerSocket) -> u16 {
    let message = read(ws).await;
    assert_eq!(
        message.msg_type,
        ProtocolMessageTypes::RequestPeersIntroducer
    );
    RequestPeersIntroducer::from_bytes_exact(message.data.as_slice(), Default::default()).unwrap();
    message.id.expect("introducer request must carry an ID")
}

async fn start_request(
    ws: &mut PeerSocket,
    pending: Pin<&mut impl Future<Output = Result<Vec<TimestampedPeerInfo>, PeerRequestError>>>,
) -> u16 {
    tokio::select! {
        id = receive_request(ws) => id,
        reply = pending => panic!("request finished before reply: {reply:?}"),
    }
}

#[tokio::test]
async fn introducer_correlates_overlapping_requests_for_either_role() {
    tokio::time::timeout(NETWORK_TIMEOUT, async {
        for role in [NodeType::Wallet, NodeType::FullNode] {
            let (client, mut peer) = connect(role, None).await;
            let mut first = std::pin::pin!(client.request_peers_introducer(NETWORK_TIMEOUT));
            let first_id = start_request(&mut peer, first.as_mut()).await;
            let mut second = std::pin::pin!(client.request_peers_introducer(NETWORK_TIMEOUT));
            let second_id = start_request(&mut peer, second.as_mut()).await;
            assert_ne!(first_id, second_id);

            let empty = RespondPeersIntroducer { peer_list: vec![] };
            let nonempty = RespondPeersIntroducer {
                peer_list: vec![TimestampedPeerInfo {
                    host: "192.0.2.1".into(),
                    port: 8444,
                    timestamp: 1,
                }],
            };
            // Neither a different message type with the same ID nor an ID-less reply may
            // satisfy the second request, even when its payload decodes as a peer list.
            send(
                &mut peer,
                ProtocolMessageTypes::RespondPeers,
                &empty,
                Some(second_id),
            )
            .await;
            send(
                &mut peer,
                ProtocolMessageTypes::RespondPeersIntroducer,
                &empty,
                None,
            )
            .await;
            send(
                &mut peer,
                ProtocolMessageTypes::RespondPeersIntroducer,
                &nonempty,
                Some(second_id),
            )
            .await;
            send(
                &mut peer,
                ProtocolMessageTypes::RespondPeersIntroducer,
                &empty,
                Some(first_id),
            )
            .await;
            assert_eq!(second.await.unwrap(), nonempty.peer_list);
            assert_eq!(first.await.unwrap(), empty.peer_list);
        }
    })
    .await
    .expect("loopback exchange completed");
}

#[tokio::test]
async fn introducer_preserves_protocol_decode_and_disconnect_errors() {
    tokio::time::timeout(NETWORK_TIMEOUT, async {
        let (client, mut peer) = connect(NodeType::Wallet, None).await;
        let error = ErrorMessage {
            code: 17,
            message: "busy".into(),
            data: Some(vec![4]),
        };
        let mut pending = std::pin::pin!(client.request_peers_introducer(NETWORK_TIMEOUT));
        let id = start_request(&mut peer, pending.as_mut()).await;
        send(&mut peer, ProtocolMessageTypes::Error, &error, Some(id)).await;
        assert!(matches!(pending.await, Err(PeerRequestError::Peer(reply)) if reply == error));

        let mut pending = std::pin::pin!(client.request_peers_introducer(NETWORK_TIMEOUT));
        let id = start_request(&mut peer, pending.as_mut()).await;
        // A zero peer count followed by one extra byte must fail exact decoding.
        send(&mut peer, ProtocolMessageTypes::RespondPeersIntroducer, &(0u32, 0u8), Some(id)).await;
        assert!(matches!(pending.await, Err(PeerRequestError::Io(error)) if error.kind() == ErrorKind::InvalidData));

        let mut pending = std::pin::pin!(client.request_peers_introducer(NETWORK_TIMEOUT));
        start_request(&mut peer, pending.as_mut()).await;
        peer.close(None).await.unwrap();
        assert!(matches!(pending.await, Err(PeerRequestError::Io(error)) if error.kind() == ErrorKind::UnexpectedEof));
        assert!(matches!(client.request_peers_introducer(NETWORK_TIMEOUT).await,
            Err(PeerRequestError::Io(error)) if error.kind() == ErrorKind::NotConnected));
    })
    .await
    .expect("loopback exchange completed");
}

struct Capture(mpsc::UnboundedSender<(ProtocolMessageTypes, Option<u16>)>);

#[async_trait::async_trait]
impl MessageHandler for Capture {
    async fn handle(
        &self,
        msg: Arc<ChiaMessage>,
        _: Arc<Bytes32>,
        _: PeerMap,
    ) -> Result<(), Error> {
        self.0.send((msg.msg_type, msg.id)).unwrap();
        Ok(())
    }
}

#[tokio::test]
async fn introducer_timeout_retires_only_the_expected_reply_types() {
    tokio::time::timeout(NETWORK_TIMEOUT, async {
        let (tx, mut unsolicited) = mpsc::unbounded_channel();
        let (client, mut peer) = connect(NodeType::Wallet, Some(Arc::new(Capture(tx)))).await;
        let expired = client.request_peers_introducer(Duration::from_millis(250)).await;
        assert!(matches!(expired, Err(PeerRequestError::Io(error)) if error.kind() == ErrorKind::TimedOut));
        let expired_id = receive_request(&mut peer).await;
        let mut pending = std::pin::pin!(client.request_peers_introducer(NETWORK_TIMEOUT));
        let new_id = start_request(&mut peer, pending.as_mut()).await;
        assert_ne!(expired_id, new_id);

        let peers = RespondPeersIntroducer { peer_list: vec![] };
        send(&mut peer, ProtocolMessageTypes::RespondPeersIntroducer, &peers, Some(expired_id)).await;
        send(&mut peer, ProtocolMessageTypes::RequestPeersIntroducer, &RequestPeersIntroducer {}, Some(expired_id)).await;
        send(&mut peer, ProtocolMessageTypes::RespondPeersIntroducer, &peers, Some(new_id)).await;
        assert!(pending.await.unwrap().is_empty());
        assert_eq!(unsolicited.try_recv().unwrap(), (ProtocolMessageTypes::RequestPeersIntroducer, Some(expired_id)));
        assert!(unsolicited.try_recv().is_err());
    })
    .await
    .expect("loopback exchange completed");
}
