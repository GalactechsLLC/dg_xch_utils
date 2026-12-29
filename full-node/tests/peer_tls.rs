#[path = "../../tests/support/network.rs"]
mod network;
use dg_xch_clients::websocket::wallet::WalletClient;
use dg_xch_clients::websocket::{
    ClientIdentity, ConnectError, ServerCertificate, WsClientConfig, WsClientOptions,
};
use dg_xch_core::blockchain::sized_bytes::Bytes32;
use dg_xch_core::constants::{CHIA_CA_CRT, CHIA_CA_KEY};
use dg_xch_core::ssl::{AllowAny, generate_ca_signed_cert_data, load_certs_from_bytes};
use dg_xch_core::utils::hash_256;
use network::NETWORK_TIMEOUT;
use rustls::ServerConfig;
use std::io::Error;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

fn public_test_identity() -> ClientIdentity {
    ClientIdentity::from_pem(CHIA_CA_CRT.as_bytes(), CHIA_CA_KEY.as_bytes()).unwrap()
}

fn fresh_identity() -> ClientIdentity {
    let (cert, key) =
        generate_ca_signed_cert_data(CHIA_CA_CRT.as_bytes(), CHIA_CA_KEY.as_bytes()).unwrap();
    ClientIdentity::from_pem(&cert, &key).unwrap()
}

fn config(port: u16) -> Arc<WsClientConfig> {
    Arc::new(WsClientConfig {
        host: "127.0.0.1".into(),
        port,
        server_port: 0,
        network_id: "mainnet".into(),
        ssl_info: None,
        software_version: None,
        protocol_version: Default::default(),
        additional_headers: None,
        rate_limited: false,
    })
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

async fn listen() -> (TcpListener, u16) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

async fn dial(port: u16, options: WsClientOptions) -> Result<WalletClient, Error> {
    WalletClient::connect(
        config(port),
        Arc::new(AtomicBool::new(true)),
        NETWORK_TIMEOUT.as_secs(),
        options,
    )
    .await
}

fn reason(error: &Error) -> &ConnectError {
    error
        .get_ref()
        .unwrap()
        .downcast_ref()
        .expect("typed connect error")
}

async fn run_peer<T>(peer: impl Future<Output = ()>, client: impl Future<Output = T>) -> T {
    tokio::time::timeout(NETWORK_TIMEOUT, futures_util::future::join(peer, client))
        .await
        .expect("loopback peer and client completed")
        .1
}

async fn accept_websocket(
    listener: TcpListener,
) -> tokio_tungstenite::WebSocketStream<tokio_rustls::server::TlsStream<tokio::net::TcpStream>> {
    let identity = public_test_identity();
    let server = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(identity.cert_chain, identity.private_key)
        .unwrap();
    let (tcp, _) = listener.accept().await.unwrap();
    let tls = TlsAcceptor::from(Arc::new(server))
        .accept(tcp)
        .await
        .unwrap();
    tokio_tungstenite::accept_async(tls).await.unwrap()
}

#[tokio::test]
async fn close_during_chia_handshake_returns_the_close_status() {
    use dg_xch_clients::websocket::DisconnectReason;
    use dg_xch_core::protocols::{ChiaMessage, MessageHandler, PeerMap, ProtocolMessageTypes};
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};
    struct Capture(tokio::sync::mpsc::Sender<ProtocolMessageTypes>);
    #[async_trait::async_trait]
    impl MessageHandler for Capture {
        async fn handle(
            &self,
            msg: Arc<ChiaMessage>,
            _: Arc<Bytes32>,
            _: PeerMap,
        ) -> Result<(), Error> {
            self.0.try_send(msg.msg_type).unwrap();
            Ok(())
        }
    }
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let (listener, port) = listen().await;
    let peer = async {
        let mut ws = accept_websocket(listener).await;
        assert!(ws.next().await.unwrap().unwrap().is_binary());
        ws.send(
            ChiaMessage::new(
                ProtocolMessageTypes::CoinStateUpdate,
                Default::default(),
                &0u8,
                None,
            )
            .unwrap()
            .into(),
        )
        .await
        .unwrap();
        ws.close(Some(CloseFrame {
            code: CloseCode::Normal,
            reason: "maintenance".into(),
        }))
        .await
        .unwrap();
    };
    let options = WsClientOptions {
        identity: Some(public_test_identity()),
        unsolicited_handler: Some(Arc::new(Capture(tx))),
        ..Default::default()
    };
    let error = run_peer(peer, dial(port, options)).await.err().unwrap();
    assert_eq!(
        rx.try_recv().unwrap(),
        ProtocolMessageTypes::CoinStateUpdate
    );
    assert!(matches!(reason(&error),
        ConnectError::HandshakeClosed(DisconnectReason::Close { code: Some(1000), reason })
        if reason == "maintenance"));
}

#[tokio::test]
async fn initial_chia_handshake_accepts_a_peer_supplied_id() {
    use dg_xch_core::protocols::{ChiaMessage, ProtocolMessageTypes};
    use dg_xch_serialize::ChiaSerialize;
    use futures_util::{SinkExt, StreamExt};
    let (listener, port) = listen().await;
    let peer = async {
        let mut ws = accept_websocket(listener).await;
        let frame = ws.next().await.unwrap().unwrap().into_data();
        let mut msg = ChiaMessage::from_bytes_exact(&frame, Default::default()).unwrap();
        assert_eq!(msg.msg_type, ProtocolMessageTypes::Handshake);
        msg.id = Some(91);
        ws.send(msg.into()).await.unwrap();
    };
    let options = WsClientOptions {
        identity: Some(public_test_identity()),
        ..Default::default()
    };
    assert!(
        run_peer(peer, dial(port, options))
            .await
            .unwrap()
            .client
            .handshake
            .is_some()
    );
}

#[test]
fn malformed_identity_errors_exclude_input_bytes() {
    let bad_pem = b"-----BEGIN TEST_PRIVATE_INPUT";
    for (cert, key) in [
        (CHIA_CA_CRT.as_bytes(), bad_pem.as_slice()),
        (bad_pem.as_slice(), CHIA_CA_KEY.as_bytes()),
    ] {
        let error = ClientIdentity::from_pem(cert, key).err().unwrap();
        let message = format!("{error} {error:?}");
        assert!(!message.contains("TEST_PRIVATE_INPUT"));
        assert!(!message.contains(&format!("{bad_pem:?}")));
        assert!(error.get_ref().unwrap().source().is_none());
    }
}

#[tokio::test]
async fn pinned_leaf_requires_its_private_key_in_tls12_and_tls13() {
    use rustls::sign::{CertifiedKey, SingleCertAndKey};
    let provider = provider();
    let identity = fresh_identity();
    let pin = Bytes32::from(hash_256(&identity.cert_chain[0]));
    let other_key = provider
        .key_provider
        .load_private_key(public_test_identity().private_key)
        .unwrap();
    let resolver = Arc::new(SingleCertAndKey::from(CertifiedKey::new(
        identity.cert_chain,
        other_key,
    )));
    for version in [&rustls::version::TLS12, &rustls::version::TLS13] {
        let server = ServerConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[version])
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(resolver.clone());
        let (listener, port) = listen().await;
        let peer = async {
            let (tcp, _) = listener.accept().await.unwrap();
            assert!(
                TlsAcceptor::from(Arc::new(server))
                    .accept(tcp)
                    .await
                    .is_err()
            );
        };
        let options = WsClientOptions {
            identity: Some(public_test_identity()),
            server_certificate: ServerCertificate::Pinned(pin),
            ..Default::default()
        };
        let result = run_peer(peer, dial(port, options)).await;
        let error = result.err().unwrap();
        assert!(matches!(reason(&error), ConnectError::Tls(e)
            if matches!(e.get_ref().and_then(|e| e.downcast_ref::<rustls::Error>()),
                Some(rustls::Error::InvalidCertificate(rustls::CertificateError::BadSignature)))));
    }
}

#[tokio::test]
async fn pinning_an_intermediate_rejects_the_leaf_before_upgrade() {
    let mut identity = fresh_identity();
    let ca = load_certs_from_bytes(CHIA_CA_CRT.as_bytes())
        .unwrap()
        .remove(0);
    let pin = Bytes32::from(hash_256(&ca));
    identity.cert_chain.push(ca);
    let server = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(identity.cert_chain, identity.private_key)
        .unwrap();
    let (listener, port) = listen().await;
    let peer = async {
        let (tcp, _) = listener.accept().await.unwrap();
        assert!(
            TlsAcceptor::from(Arc::new(server))
                .accept(tcp)
                .await
                .is_err()
        );
    };
    let options = WsClientOptions {
        identity: Some(public_test_identity()),
        server_certificate: ServerCertificate::Pinned(pin),
        ..Default::default()
    };
    let result = run_peer(peer, dial(port, options)).await;
    assert!(matches!(
        reason(&result.err().unwrap()),
        ConnectError::PinMismatch
    ));
}

#[tokio::test]
async fn upgrade_status_and_optional_public_certificate_header() {
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
    assert!(rustls::crypto::CryptoProvider::get_default().is_none());
    let identity = fresh_identity();
    let server = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_client_cert_verifier(AllowAny::new())
        .with_single_cert(identity.cert_chain, identity.private_key)
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(server));
    let (listener, port) = listen().await;
    for send_header in [true, false] {
        let (cert, key) =
            generate_ca_signed_cert_data(CHIA_CA_CRT.as_bytes(), CHIA_CA_KEY.as_bytes()).unwrap();
        let mut combined_pem = cert;
        combined_pem.extend_from_slice(CHIA_CA_CRT.as_bytes());
        combined_pem.extend_from_slice(&key);
        let identity = ClientIdentity::from_pem(&combined_pem, &key).unwrap();
        let expected_chain = identity.cert_chain.clone();
        let peer = async {
            let (tcp, _) = listener.accept().await.unwrap();
            let tls = acceptor.accept(tcp).await.unwrap();
            assert_eq!(
                tls.get_ref().1.peer_certificates(),
                Some(expected_chain.as_slice())
            );
            #[expect(
                clippy::result_large_err,
                reason = "tungstenite requires an HTTP response as the callback error"
            )]
            let upgrade =
                tokio_tungstenite::accept_hdr_async(tls, |request: &Request, _: Response| {
                    let header = request.headers().get("chia-client-cert");
                    assert_eq!(header.is_some(), send_header);
                    if let Some(header) = header {
                        let value = header.to_str().unwrap();
                        assert_eq!(value.matches("BEGIN%20CERTIFICATE").count(), 2);
                        assert!(!value.contains("PRIVATE"));
                    }
                    Err(tokio_tungstenite::tungstenite::http::Response::builder()
                        .status(403)
                        .body(None)
                        .unwrap())
                })
                .await;
            assert!(upgrade.is_err());
        };
        let mut cfg = config(port);
        Arc::get_mut(&mut cfg).unwrap().additional_headers =
            Some([("Chia-Client-Cert".into(), "custom".into())].into());
        let mut options = WsClientOptions {
            identity: Some(identity),
            ..Default::default()
        };
        if !send_header {
            options.send_client_cert_header = false;
        }
        let client = WalletClient::connect(
            cfg,
            Arc::new(AtomicBool::new(true)),
            NETWORK_TIMEOUT.as_secs(),
            options,
        );
        let result = run_peer(peer, client).await;
        assert!(matches!(
            reason(&result.err().unwrap()),
            ConnectError::HttpStatus(403)
        ));
    }
    assert!(rustls::crypto::CryptoProvider::get_default().is_none());
}

#[tokio::test]
async fn tcp_failure_and_connection_deadline_are_distinguishable() {
    let (listener, port) = listen().await;
    let options = || WsClientOptions {
        identity: Some(public_test_identity()),
        ..Default::default()
    };
    let error = WalletClient::connect(config(port), Arc::new(AtomicBool::new(true)), 0, options())
        .await
        .err()
        .unwrap();
    assert!(matches!(reason(&error), ConnectError::TimedOut));
    drop(listener);
    let error = dial(port, options()).await.err().unwrap();
    assert!(
        matches!(reason(&error), ConnectError::Transport(e) if e.kind() == std::io::ErrorKind::ConnectionRefused)
    );
}

#[tokio::test]
async fn local_identity_and_upgrade_request_errors_are_typed() {
    let mut identity = fresh_identity();
    identity.private_key = public_test_identity().private_key;
    let result = dial(
        0,
        WsClientOptions {
            identity: Some(identity),
            ..Default::default()
        },
    )
    .await;
    assert!(
        matches!(reason(&result.err().unwrap()), ConnectError::Tls(e) if e.kind() == std::io::ErrorKind::InvalidInput)
    );

    let mut cfg = config(0);
    Arc::get_mut(&mut cfg).unwrap().additional_headers =
        Some([("bad header".into(), "value".into())].into());
    let options = WsClientOptions {
        identity: Some(public_test_identity()),
        ..Default::default()
    };
    let result = WalletClient::connect(cfg, Arc::new(AtomicBool::new(true)), 1, options).await;
    assert!(matches!(
        reason(&result.err().unwrap()),
        ConnectError::WebSocket(_)
    ));
}

#[tokio::test]
async fn invalid_chia_handshake_returns_its_reason_and_drops_the_stream() {
    use dg_xch_core::protocols::shared::Handshake;
    use dg_xch_core::protocols::{ChiaMessage, ProtocolMessageTypes};
    use dg_xch_serialize::{ChiaProtocolVersion, ChiaSerialize};
    use futures_util::{SinkExt, StreamExt};

    let identity = fresh_identity();
    let server = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(identity.cert_chain, identity.private_key)
        .unwrap();
    let (listener, port) = listen().await;
    let peer = async {
        let (tcp, _) = listener.accept().await.unwrap();
        let tls = TlsAcceptor::from(Arc::new(server))
            .accept(tcp)
            .await
            .unwrap();
        let mut ws = tokio_tungstenite::accept_async(tls).await.unwrap();
        let frame = ws.next().await.unwrap().unwrap().into_data();
        let version = ChiaProtocolVersion::default();
        let msg = ChiaMessage::from_bytes_exact(&frame, version).unwrap();
        let mut handshake = Handshake::from_bytes_exact(msg.data.as_slice(), version).unwrap();
        handshake.network_id = "different-network".into();
        ws.send(
            ChiaMessage::new(ProtocolMessageTypes::Handshake, version, &handshake, None)
                .unwrap()
                .into(),
        )
        .await
        .unwrap();
        // The failed constructor must release both halves of the socket.
        assert!(
            ws.next()
                .await
                .is_none_or(|frame| frame.is_err() || frame.unwrap().is_close())
        );
    };
    let options = WsClientOptions {
        identity: Some(public_test_identity()),
        ..Default::default()
    };
    let result = run_peer(peer, dial(port, options)).await;
    assert!(
        matches!(reason(&result.err().unwrap()), ConnectError::Handshake(e) if e.kind() == std::io::ErrorKind::InvalidData)
    );
}
