pub mod farmer;
pub mod full_node;
pub mod harvester;
pub mod introducer;
mod tls;
pub mod wallet;

use crate::ClientSSLConfig;
use async_trait::async_trait;
use dg_xch_core::blockchain::sized_bytes::Bytes32;
use dg_xch_core::constants::{CHIA_CA_CRT, CHIA_CA_KEY};
use dg_xch_core::protocols::outbound_limiter::{OutboundLimiter, ThrottleOutcome};
use dg_xch_core::protocols::rate_limits::{Limit, RateLimiter, composed_limit};
use dg_xch_core::protocols::shared::{CAPABILITIES, ErrorMessage, Handshake};
use dg_xch_core::protocols::{
    ChiaMessage, ChiaMessageFilter, ChiaMessageHandler, MessageHandler, NodeType, SocketPeer,
    WebsocketConnection,
};
pub use dg_xch_core::protocols::{DisconnectReason, PayloadLimits};
use dg_xch_core::protocols::{PeerMap, ProtocolMessageTypes, WebsocketMsgStream};
use dg_xch_serialize::{ChiaProtocolVersion, ChiaSerialize};
use log::debug;
use reqwest::header::{HeaderName, HeaderValue};
use serde::Deserialize;
use std::collections::HashMap;
use std::env;
use std::io::{Cursor, Error, ErrorKind};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
pub use tls::{ClientIdentity, ConnectError, ServerCertificate};
use tokio::sync::RwLock;
use tokio::sync::mpsc::Sender;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

use uuid::Uuid;
pub use wallet::WalletRequestError as PeerRequestError;

fn _version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
fn _pkg_name() -> &'static str {
    env!("CARGO_PKG_NAME")
}

#[must_use]
pub fn version() -> String {
    format!("{}: {}", _pkg_name(), _version())
}

fn outbound_handshake(
    config: &WsClientConfig,
    node_type: NodeType,
    protocol_version: ChiaProtocolVersion,
) -> Handshake {
    Handshake {
        network_id: config.network_id.clone(),
        protocol_version: protocol_version.to_string(),
        software_version: config.software_version.clone().unwrap_or_else(version),
        server_port: config.server_port,
        node_type: node_type as u8,
        capabilities: CAPABILITIES
            .iter()
            .map(|entry| (entry.0, entry.1.to_string()))
            .collect(),
    }
}

#[test]
fn test_version() {
    println!("{}", version());
}

pub struct WsClient {
    remote_node_id: Bytes32,
    disconnect_reason: Arc<OnceLock<DisconnectReason>>,
    wallet_peak: Option<Arc<wallet::PeakHandler>>,
    pub peer_peak: Arc<dg_xch_core::protocols::peer_peak::PeerPeak>,
    pub connection: Arc<RwLock<WebsocketConnection>>,
    pub client_config: Arc<WsClientConfig>,
    pub handshake: Option<Handshake>,
    handle: JoinHandle<()>,
    run: Arc<AtomicBool>,
}
impl WsClient {
    pub async fn new(
        client_config: Arc<WsClientConfig>,
        node_type: NodeType,
        message_handlers: Arc<RwLock<HashMap<Uuid, Arc<ChiaMessageHandler>>>>,
        run: Arc<AtomicBool>,
        timeout: u64,
    ) -> Result<Self, Error> {
        Self::connect(
            client_config,
            node_type,
            message_handlers,
            run,
            timeout,
            WsClientOptions::default(),
        )
        .await
    }

    /// Connect with per-connection options. A supplied identity bypasses configured paths
    /// and environment variables.
    pub async fn connect(
        client_config: Arc<WsClientConfig>,
        node_type: NodeType,
        message_handlers: Arc<RwLock<HashMap<Uuid, Arc<ChiaMessageHandler>>>>,
        run: Arc<AtomicBool>,
        timeout: u64,
        mut options: WsClientOptions,
    ) -> Result<Self, Error> {
        let identity = if let Some(identity) = options.identity.take() {
            identity
        } else if let Some(ssl_info) = &client_config.ssl_info {
            ClientIdentity::from_files(ssl_info)?
        } else if let (Ok(crt), Ok(key)) = (env::var("PRIVATE_CA_CRT"), env::var("PRIVATE_CA_KEY"))
        {
            ClientIdentity::signed_by(crt.as_bytes(), key.as_bytes())?
        } else {
            ClientIdentity::signed_by(CHIA_CA_CRT.as_bytes(), CHIA_CA_KEY.as_bytes())?
        };
        Self::build(
            client_config,
            node_type,
            message_handlers,
            run,
            identity,
            timeout,
            options,
        )
        .await
    }
    pub async fn with_ca(
        client_config: Arc<WsClientConfig>,
        node_type: NodeType,
        message_handlers: Arc<RwLock<HashMap<Uuid, Arc<ChiaMessageHandler>>>>,
        run: Arc<AtomicBool>,
        cert_data: &[u8],
        key_data: &[u8],
        timeout: u64,
    ) -> Result<Self, Error> {
        Self::build(
            client_config,
            node_type,
            message_handlers,
            run,
            ClientIdentity::signed_by(cert_data, key_data)?,
            timeout,
            WsClientOptions::default(),
        )
        .await
    }
    async fn build(
        client_config: Arc<WsClientConfig>,
        node_type: NodeType,
        message_handlers: Arc<RwLock<HashMap<Uuid, Arc<ChiaMessageHandler>>>>,
        run: Arc<AtomicBool>,
        identity: ClientIdentity,
        timeout_secs: u64,
        options: WsClientOptions,
    ) -> Result<Self, Error> {
        if client_config.rate_limited
            && let Limit::Rl(rule) = composed_limit(ProtocolMessageTypes::Handshake, false)
            && u64::from(rule.frequency) * u64::from(options.outbound_limit_percentage) < 100
        {
            return Err(ConnectError::Handshake(Error::new(
                ErrorKind::InvalidInput,
                "outbound limit percentage permits fewer than one handshake per window",
            ))
            .into());
        }
        let mut request = format!("wss://{}:{}/ws", client_config.host, client_config.port)
            .into_client_request()
            .map_err(ConnectError::WebSocket)?;
        if let Some(m) = &client_config.additional_headers {
            for (k, v) in m {
                request.headers_mut().insert(
                    HeaderName::from_str(k).map_err(ConnectError::invalid_header)?,
                    HeaderValue::from_str(v).map_err(ConnectError::invalid_header)?,
                );
            }
        }
        if options.send_client_cert_header {
            request.headers_mut().insert(
                "chia-client-cert",
                identity.header_value().map_err(ConnectError::Tls)?,
            );
        } else {
            request.headers_mut().remove("chia-client-cert");
        }
        let (stream, remote_node_id) = timeout(
            Duration::from_secs(timeout_secs),
            tls::connect(
                request,
                WebSocketConfig::default()
                    .max_message_size(Some(options.max_message_size))
                    .max_frame_size(Some(options.max_frame_size)),
                identity,
                options.server_certificate,
            ),
        )
        .await
        .map_err(|_| ConnectError::TimedOut)??;
        let peer_id = Arc::new(remote_node_id);
        let peers = Arc::new(RwLock::new(HashMap::new()));
        let limiter = if client_config.rate_limited {
            Some(Arc::new(RateLimiter::new(true)))
        } else {
            None
        };
        let outbound_limiter = if client_config.rate_limited {
            Some(Arc::new(OutboundLimiter::with_percentage(
                options.outbound_limit_percentage,
            )))
        } else {
            None
        };
        let (mut ws_con, mut stream) = WebsocketConnection::new(
            WebsocketMsgStream::Tls(Box::new(stream)),
            message_handlers,
            peer_id.clone(),
            peers.clone(),
            limiter,
            Arc::<str>::from(format!(
                "outbound endpoint={}:{}",
                client_config.host, client_config.port
            )),
        );
        stream.set_payload_limits(options.payload_limits);
        let handshake_reply = stream.expect_handshake();
        if let Some(handler) = options.unsolicited_handler {
            stream.set_unsolicited_handler(handler);
        }
        let wallet_peak = (node_type == NodeType::Wallet).then(|| {
            let (peak, handler) = wallet::PeakHandler::new(client_config.protocol_version);
            stream.set_ordered_handler(handler);
            peak
        });
        let v3 = ws_con.v3();
        let peer_peak = Arc::new(dg_xch_core::protocols::peer_peak::PeerPeak::default());
        let peer_capabilities = Arc::new(RwLock::new(Vec::new()));
        ws_con.set_outbound_policy(outbound_limiter.clone(), peer_capabilities.clone());
        let connection = Arc::new(RwLock::new(ws_con));
        peers.write().await.insert(
            *peer_id.as_ref(),
            Arc::new(SocketPeer {
                peer_peak: peer_peak.clone(),
                node_type: Arc::new(RwLock::new(NodeType::Harvester)),
                protocol_version: Arc::new(RwLock::new(client_config.protocol_version)),
                capabilities: peer_capabilities.clone(),
                websocket: connection.clone(),
                host: client_config.host.parse::<std::net::IpAddr>().ok(),
                bans: None,
                outbound_limiter: outbound_limiter.clone(),
                v3,
            }),
        );
        let handle_run = run.clone();
        let protocol_version = client_config.protocol_version;
        let mut ws_client = WsClient {
            remote_node_id,
            disconnect_reason: stream.disconnect_reason_handle(),
            wallet_peak,
            peer_peak,
            connection,
            client_config,
            handshake: None,
            handle: tokio::spawn(async move { stream.run(handle_run).await }),
            run,
        };
        ws_client
            .perform_handshake(node_type, protocol_version, handshake_reply)
            .await?;
        // Record the advertised capabilities for the read loop's v1/v2 limit selection.
        if let Some(hs) = ws_client.handshake.as_ref() {
            *peer_capabilities.write().await = hs.capabilities.clone();
        }
        Ok(ws_client)
    }

    /// SHA-256 of the remote TLS leaf's DER, as used to identify inbound peers.
    #[must_use]
    pub fn remote_node_id(&self) -> Bytes32 {
        self.remote_node_id
    }

    /// The terminal reason recorded by the connection's read loop, when available.
    #[must_use]
    pub fn disconnect_reason(&self) -> Option<&DisconnectReason> {
        self.disconnect_reason.get()
    }

    pub async fn shutdown(&mut self) -> Result<(), Error> {
        self.run.store(false, Ordering::Relaxed);
        self.connection.write().await.shutdown().await
    }

    pub async fn join(mut self) -> Result<(), Error> {
        (&mut self.handle)
            .await
            .map_err(|e| Error::other(format!("Failed to join farmer: {e:?}")))
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.handle.is_finished()
    }

    /// Send `msg` to this dialed peer, self-throttling first when the outbound limiter is
    /// installed. The peer's negotiated capabilities (from its handshake reply) select the v1/v2
    /// numbers; a frequency-capped over-budget message is paced WITHOUT holding the connection
    /// write lock, so an `Unlimited` serve reply is never stalled behind it. A dropped message
    /// (exempt over budget, or the bounded attempt cap) is logged and swallowed. With no limiter
    /// this writes directly.
    pub async fn send(&self, msg: ChiaMessage) -> Result<(), Error> {
        if let ThrottleOutcome::Drop(reason) = admit_outbound(&self.connection, &msg).await {
            debug!(
                "Self-rate-limiting outbound {:?} to dialed peer: {reason:?}",
                msg.msg_type
            );
            return Ok(());
        }
        self.connection.write().await.send(msg.into()).await
    }

    async fn exchange<T: ChiaSerialize, R>(
        &self,
        body: &T,
        request: ProtocolMessageTypes,
        replies: &'static [ProtocolMessageTypes],
        timeout: Duration,
        closed_message: &'static str,
    ) -> Result<Arc<ChiaMessage>, PeerRequestError<R>> {
        let version = self.client_config.protocol_version;
        let msg = ChiaMessage::new(request, version, body, None)?;
        let reply = tokio::time::timeout(timeout, async {
            let mut pending = self
                .connection
                .read()
                .await
                .register_guarded_request_types(replies)?;
            send_oneshot_request(&self.connection, msg, &pending, version).await?;
            pending
                .recv()
                .await
                .map_err(|_| Error::new(ErrorKind::UnexpectedEof, closed_message))
        })
        .await
        .map_err(|_| Error::new(ErrorKind::TimedOut, format!("{request:?} timed out")))??;
        if reply.msg_type == ProtocolMessageTypes::Error {
            return Err(PeerRequestError::Peer(ErrorMessage::from_bytes_exact(
                reply.data.as_slice(),
                version,
            )?));
        }
        Ok(reply)
    }

    async fn perform_handshake(
        &mut self,
        node_type: NodeType,
        chia_protocol_version: ChiaProtocolVersion,
        reply: tokio::sync::oneshot::Receiver<Arc<ChiaMessage>>,
    ) -> Result<(), ConnectError> {
        let msg = ChiaMessage::new(
            ProtocolMessageTypes::Handshake,
            chia_protocol_version,
            &outbound_handshake(&self.client_config, node_type, chia_protocol_version),
            None,
        )
        .map_err(ConnectError::Handshake)?;
        let transport_error = |error| {
            self.disconnect_reason().cloned().map_or(
                ConnectError::Handshake(error),
                ConnectError::HandshakeClosed,
            )
        };
        throttle_request(&self.connection, &msg)
            .await
            .map_err(ConnectError::Handshake)?;
        self.connection
            .write()
            .await
            .send(msg.into())
            .await
            .map_err(transport_error)?;
        let reply = timeout(Duration::from_secs(15), reply)
            .await
            .map_err(|_| {
                ConnectError::Handshake(Error::new(ErrorKind::TimedOut, "Chia handshake timed out"))
            })?
            .map_err(|e| transport_error(Error::new(ErrorKind::UnexpectedEof, e)))?;
        let handshake = Handshake::from_bytes_exact(reply.data.as_slice(), chia_protocol_version)
            .map_err(ConnectError::Handshake)?;
        if handshake.network_id != self.client_config.network_id
            || NodeType::from(handshake.node_type) == NodeType::Unknown
        {
            return Err(ConnectError::Handshake(Error::new(
                ErrorKind::InvalidData,
                "Peer handshake has an invalid network or node type",
            )));
        }
        self.handshake = Some(handshake);
        Ok(())
    }
}

impl Drop for WsClient {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// Options for one outbound connection. Existing constructors use the defaults.
pub struct WsClientOptions {
    /// When supplied, use this identity directly for TLS client authentication.
    pub identity: Option<ClientIdentity>,
    pub server_certificate: ServerCertificate,
    /// Include the public certificate chain as URL-encoded PEM in the upgrade request.
    pub send_client_cert_header: bool,
    /// Maximum assembled inbound WebSocket message size in bytes, including the Chia envelope.
    pub max_message_size: usize,
    /// Maximum inbound WebSocket frame payload size in bytes.
    pub max_frame_size: usize,
    /// Optional per-type Chia payload limits, applied inside the WebSocket limits.
    pub payload_limits: Option<PayloadLimits>,
    /// Percentage of the peer's time-based budgets to use when rate limiting is enabled.
    /// Must allow at least one handshake per window (currently 20% or more).
    pub outbound_limit_percentage: u32,
    /// Called in wire order for messages other than solicited or recognized late replies,
    /// the initial handshake, and wallet peak notifications. This runs on the read loop:
    /// finish promptly and never wait for another frame on the same connection.
    pub unsolicited_handler: Option<Arc<dyn MessageHandler + Send + Sync>>,
}

impl Default for WsClientOptions {
    fn default() -> Self {
        Self {
            identity: None,
            server_certificate: ServerCertificate::AcceptAny,
            send_client_cert_header: true,
            max_message_size: 64 << 20,
            max_frame_size: 64 << 20,
            payload_limits: None,
            outbound_limit_percentage: 100,
            unsolicited_handler: None,
        }
    }
}

#[derive(Clone)]
pub struct WsClientConfig {
    pub host: String,
    /// Remote WebSocket port to dial.
    pub port: u16,
    /// Our listening port advertised in the Chia handshake, or zero when this client does not
    /// accept inbound peer connections.
    pub server_port: u16,
    pub network_id: String,
    pub ssl_info: Option<ClientSSLConfig>,
    //Used to control software version sent to server, default is dg_xch_clients: VERSION
    pub software_version: Option<String>,
    pub protocol_version: ChiaProtocolVersion,
    pub additional_headers: Option<HashMap<String, String>>,
    /// Install the per-connection inbound limiter and outbound self-throttle for any client role.
    pub rate_limited: bool,
}

impl WsClientConfig {
    fn with_farming_protocol(
        mut config: Arc<Self>,
        constants: &dg_xch_core::consensus::constants::ConsensusConstants,
    ) -> Arc<Self> {
        if constants.uses_chia_hf2() && config.protocol_version == ChiaProtocolVersion::default() {
            Arc::make_mut(&mut config).protocol_version = ChiaProtocolVersion::Chia0_0_39;
        }
        config
    }
}

#[cfg(test)]
mod handshake_tests {
    use super::*;

    #[test]
    fn handshake_uses_local_identity_not_remote_destination() {
        let config = WsClientConfig {
            host: "remote.example".to_string(),
            port: 18444,
            server_port: 58444,
            network_id: "testnet11".to_string(),
            ssl_info: None,
            software_version: Some("test-client".to_string()),
            protocol_version: ChiaProtocolVersion::Chia0_0_37,
            additional_headers: None,
            rate_limited: false,
        };
        let handshake =
            outbound_handshake(&config, NodeType::FullNode, ChiaProtocolVersion::Chia0_0_37);

        assert_eq!(handshake.network_id, "testnet11");
        assert_eq!(handshake.server_port, 58444);
        assert_ne!(handshake.server_port, config.port);
        assert_eq!(handshake.software_version, "test-client");
        assert!(handshake.capabilities.contains(&(6, "1".to_owned())));
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct HandshakeResp {
    pub handshake: Handshake,
    pub success: bool,
}

pub struct OneShotHandler {
    pub id: Uuid,
    channel: Sender<Arc<ChiaMessage>>,
}
#[async_trait]
impl MessageHandler for OneShotHandler {
    async fn handle(
        &self,
        msg: Arc<ChiaMessage>,
        _peer_id: Arc<Bytes32>,
        _peers: PeerMap,
    ) -> Result<(), Error> {
        let _ = self.channel.try_send(msg);
        Ok(())
    }
}

async fn admit_outbound(
    connection: &Arc<RwLock<WebsocketConnection>>,
    msg: &ChiaMessage,
) -> ThrottleOutcome {
    let policy = connection.read().await.outbound_policy();
    let Some(policy) = policy else {
        return ThrottleOutcome::Admit;
    };
    let caps = policy.capabilities.read().await.clone();
    policy
        .limiter
        .admit(msg.msg_type, msg.data.as_slice().len(), &caps)
        .await
}

async fn throttle_request(
    connection: &Arc<RwLock<WebsocketConnection>>,
    msg: &ChiaMessage,
) -> Result<(), Error> {
    match admit_outbound(connection, msg).await {
        ThrottleOutcome::Admit => Ok(()),
        ThrottleOutcome::Drop(reason) => Err(Error::new(
            ErrorKind::WouldBlock,
            format!(
                "outbound {:?} request was not sent: {reason:?}",
                msg.msg_type
            ),
        )),
    }
}

async fn acquire_v3_out_window(
    connection: &Arc<RwLock<WebsocketConnection>>,
    msg: &ChiaMessage,
    id: u16,
) -> Result<(), Error> {
    let v3 = connection.read().await.v3();
    if !v3.is_active() {
        return Ok(());
    }
    const WAIT_STEP_MS: u64 = 25;
    const WAIT_CAP_MS: u64 = 30_000;
    let mut waited: u64 = 0;
    loop {
        match v3.out_acquire(msg.msg_type, id) {
            Ok(_) => return Ok(()),
            Err(()) => {
                if waited >= WAIT_CAP_MS {
                    return Err(Error::new(
                        ErrorKind::TimedOut,
                        format!(
                            "peer's v3 in-flight window for {:?} stayed full for {WAIT_CAP_MS} ms",
                            msg.msg_type
                        ),
                    ));
                }
                tokio::time::sleep(Duration::from_millis(WAIT_STEP_MS)).await;
                waited += WAIT_STEP_MS;
            }
        }
    }
}

pub async fn oneshot_message(
    connection: Arc<RwLock<WebsocketConnection>>,
    msg: ChiaMessage,
    custom_fn: Option<dg_xch_core::protocols::FilterFunction>,
    _msg_id: Option<u16>,
    timeout: Option<u64>,
) -> Result<Arc<ChiaMessage>, Error> {
    let mut request = connection
        .read()
        .await
        .register_guarded_request_matching(Arc::new(ChiaMessageFilter {
            msg_type: None,
            id: None,
            custom_fn,
        }))?;
    send_oneshot_request(&connection, msg, &request, ChiaProtocolVersion::default()).await?;
    match tokio::time::timeout(
        Duration::from_millis(timeout.unwrap_or(15000)),
        request.recv(),
    )
    .await
    {
        Ok(Ok(reply)) => Ok(reply),
        Ok(Err(_)) => Err(Error::other("Channel Closed before response received")),
        Err(_) => Err(Error::other("Timeout before oneshot_message completed")),
    }
}

async fn send_oneshot_request(
    connection: &Arc<RwLock<WebsocketConnection>>,
    mut msg: ChiaMessage,
    request: &dg_xch_core::protocols::PendingRequest,
    version: ChiaProtocolVersion,
) -> Result<(), Error> {
    let id = request.id();
    msg.id = Some(id);
    acquire_v3_out_window(connection, &msg, id).await?;
    throttle_request(connection, &msg).await?;
    let frame = tokio_tungstenite::tungstenite::Message::Binary(msg.to_bytes(version)?.into());
    if let Err(e) = connection.write().await.send(frame).await {
        return Err(Error::new(
            ErrorKind::InvalidData,
            format!("Failed to send data: {e:?}"),
        ));
    }
    Ok(())
}

pub async fn oneshot<R: ChiaSerialize>(
    connection: Arc<RwLock<WebsocketConnection>>,
    mut msg: ChiaMessage,
    resp_type: Option<ProtocolMessageTypes>,
    protocol_version: ChiaProtocolVersion,
    msg_id: Option<u16>,
    timeout: Option<u64>,
) -> Result<R, Error> {
    // Request/reply that carries a correlation id → connection-unique id + O(1) routing (the demux
    // fix). The id-less case (the Handshake verack, which correlates by type and happens once, before
    // any concurrent traffic exists) keeps the legacy type-filtered handler path below.
    if msg_id.is_some() || msg.id.is_some() {
        let mut request = connection
            .read()
            .await
            .register_guarded_request_matching(Arc::new(ChiaMessageFilter {
                msg_type: None,
                id: None,
                custom_fn: Some(Box::new(move |reply| {
                    resp_type.is_none_or(|expected| {
                        reply.msg_type == expected
                            || matches!(
                                (expected, reply.msg_type),
                                (
                                    ProtocolMessageTypes::RespondBlock,
                                    ProtocolMessageTypes::RejectBlock
                                ) | (
                                    ProtocolMessageTypes::RespondBlocks,
                                    ProtocolMessageTypes::RejectBlocks
                                )
                            )
                    })
                })),
            }))?;
        let id = request.id();
        msg.id = Some(id);
        acquire_v3_out_window(&connection, &msg, id).await?;
        throttle_request(&connection, &msg).await?;
        let frame =
            tokio_tungstenite::tungstenite::Message::Binary(msg.to_bytes(protocol_version)?.into());
        if let Err(e) = connection.write().await.send(frame).await {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!("Failed to parse send data: {e:?}"),
            ));
        }
        return match tokio::time::timeout(
            Duration::from_millis(timeout.unwrap_or(15000)),
            request.recv(),
        )
        .await
        {
            Ok(Ok(reply)) => {
                if resp_type.is_some_and(|expected| expected != reply.msg_type) {
                    return Err(Error::new(
                        ErrorKind::InvalidData,
                        "Peer rejected the request",
                    ));
                }
                decode_oneshot_reply(reply.data.bytes.as_slice(), protocol_version)
            }
            Ok(Err(_)) => Err(Error::other("Channel Closed before response received")),
            Err(_) => Err(Error::other("Timeout before oneshot completed")),
        };
    }
    let handle_uuid = Uuid::new_v4();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Arc<ChiaMessage>>(1);
    let handle = OneShotHandler {
        id: handle_uuid,
        channel: tx,
    };
    let handle = Arc::new(handle);
    let chia_handle = Arc::new(ChiaMessageHandler {
        filter: Arc::new(ChiaMessageFilter {
            msg_type: resp_type,
            id: msg_id,
            custom_fn: None,
        }),
        handle: handle.clone(),
    });
    let _subscription = connection.read().await.subscribe_guarded(chia_handle).await;
    throttle_request(&connection, &msg).await?;
    let frame =
        tokio_tungstenite::tungstenite::Message::Binary(msg.to_bytes(protocol_version)?.into());
    connection.write().await.send(frame).await.map_err(|e| {
        Error::new(
            ErrorKind::InvalidData,
            format!("Failed to parse send data: {e:?}"),
        )
    })?;
    match tokio::time::timeout(Duration::from_millis(timeout.unwrap_or(15000)), rx.recv()).await {
        Ok(Some(reply)) => decode_oneshot_reply(reply.data.as_slice(), protocol_version),
        Ok(None) => Err(Error::other("Channel Closed before response received")),
        Err(_) => Err(Error::new(
            ErrorKind::TimedOut,
            "Timeout before oneshot completed",
        )),
    }
}

fn decode_oneshot_reply<R: ChiaSerialize>(
    bytes: &[u8],
    protocol_version: ChiaProtocolVersion,
) -> Result<R, Error> {
    let mut cursor = Cursor::new(bytes);
    let response = R::from_bytes(&mut cursor, protocol_version)?;
    if cursor.position() != bytes.len() as u64 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "Trailing data in response",
        ));
    }
    Ok(response)
}

#[cfg(test)]
mod oneshot_decode_tests {
    use super::*;

    #[tokio::test]
    async fn oneshot_handler_forwards_shared_response_without_copying_payload() {
        let (channel, mut replies) = tokio::sync::mpsc::channel(1);
        let handler = OneShotHandler {
            id: Uuid::new_v4(),
            channel,
        };
        let reply = Arc::new(
            ChiaMessage::new(
                ProtocolMessageTypes::Handshake,
                ChiaProtocolVersion::default(),
                &vec![42u8; 1024 * 1024],
                None,
            )
            .unwrap(),
        );
        handler
            .handle(
                reply.clone(),
                Arc::new(Bytes32::default()),
                Arc::new(RwLock::new(HashMap::new())),
            )
            .await
            .unwrap();
        let received = replies.recv().await.unwrap();
        assert!(Arc::ptr_eq(&reply, &received));
        assert_eq!(received.data.as_slice(), reply.data.as_slice());
    }

    #[test]
    fn reply_decoding_rejects_trailing_data() {
        let version = ChiaProtocolVersion::default();
        assert_eq!(decode_oneshot_reply::<u8>(&[42], version).unwrap(), 42);
        assert!(decode_oneshot_reply::<u8>(&[42, 0], version).is_err());
    }
}
