use crate::websocket::{
    ClientIdentity, WsClient, WsClientConfig, WsClientOptions, send_oneshot_request,
};
use async_trait::async_trait;
use dg_xch_core::blockchain::sized_bytes::Bytes32;
use dg_xch_core::constants::{CHIA_CA_CRT, CHIA_CA_KEY};
use dg_xch_core::protocols::shared::ErrorMessage;
use dg_xch_core::protocols::wallet::*;
use dg_xch_core::protocols::{
    ChiaMessage, ChiaMessageFilter, ChiaMessageHandler, MessageHandler, NodeType, PeerMap,
    ProtocolMessageTypes,
};
use dg_xch_serialize::{ChiaProtocolVersion, ChiaSerialize};
use std::collections::HashMap;
use std::convert::Infallible;
use std::fmt::{Debug, Display, Formatter};
use std::io::{Error, ErrorKind};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::RwLock;

/// A peer may respond with a request-specific reject or a general protocol
/// error. Transport, deadline and decoding failures carry an I/O error.
/// An expired deadline has kind `TimedOut`.
#[derive(Debug)]
pub enum WalletRequestError<R = Infallible> {
    Rejected(R),
    Peer(ErrorMessage),
    Io(Error),
}

impl<R> From<Error> for WalletRequestError<R> {
    fn from(error: Error) -> Self {
        Self::Io(error)
    }
}

impl<R: Debug> Display for WalletRequestError<R> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Rejected(reject) => write!(f, "wallet request rejected: {reject:?}"),
            Self::Peer(error) => write!(f, "peer error {}: {}", error.code, error.message),
            Self::Io(error) => Display::fmt(error, f),
        }
    }
}

impl<R: Debug> std::error::Error for WalletRequestError<R> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Rejected(_) | Self::Peer(_) => None,
            Self::Io(error) => Some(error),
        }
    }
}

pub(super) struct PeakHandler {
    version: ChiaProtocolVersion,
    latest: Mutex<Option<NewPeakWallet>>,
}

impl PeakHandler {
    pub(super) fn new(version: ChiaProtocolVersion) -> (Arc<Self>, Arc<ChiaMessageHandler>) {
        let peak = Arc::new(Self {
            version,
            latest: Mutex::new(None),
        });
        let handler = ChiaMessageHandler::new(
            Arc::new(ChiaMessageFilter {
                msg_type: Some(ProtocolMessageTypes::NewPeakWallet),
                id: None,
                custom_fn: Some(Box::new(|msg| msg.id.is_none())),
            }),
            peak.clone(),
        );
        (peak, Arc::new(handler))
    }
}

#[async_trait]
impl MessageHandler for PeakHandler {
    async fn handle(
        &self,
        msg: Arc<ChiaMessage>,
        _peer_id: Arc<Bytes32>,
        _peers: PeerMap,
    ) -> Result<(), Error> {
        let peak = NewPeakWallet::from_bytes_exact(msg.data.as_slice(), self.version)?;
        *self
            .latest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(peak);
        Ok(())
    }
}

// The wire structs and message codes share names. Each method admits only its
// declared reply types for the connection-assigned correlation ID.
macro_rules! wallet_request {
    ($method:ident, $req:ident, $resp:ident, $reject:ident $(, $alias:ident)?) => {
        pub async fn $method(
            &self,
            body: &$req,
            timeout: Duration,
        ) -> Result<$resp, WalletRequestError<$reject>> {
            let reply = self
                .exchange(
                    body,
                    ProtocolMessageTypes::$req,
                    &[ProtocolMessageTypes::$resp, ProtocolMessageTypes::$reject $(, ProtocolMessageTypes::$alias)?, ProtocolMessageTypes::Error],
                    timeout,
                )
                .await?;
            let version = self.client.client_config.protocol_version;
            if reply.msg_type != ProtocolMessageTypes::$resp {
                return Err(WalletRequestError::Rejected($reject::from_bytes_exact(
                    reply.data.as_slice(),
                    version,
                )?));
            }
            Ok($resp::from_bytes_exact(reply.data.as_slice(), version)?)
        }
    };
    ($method:ident, $req:ident, $resp:ident) => {
        pub async fn $method(&self, body: &$req, timeout: Duration) -> Result<$resp, WalletRequestError> {
            let reply = self
                .exchange(
                    body,
                    ProtocolMessageTypes::$req,
                    &[ProtocolMessageTypes::$resp, ProtocolMessageTypes::Error],
                    timeout,
                )
                .await?;
            Ok($resp::from_bytes_exact(
                reply.data.as_slice(),
                self.client.client_config.protocol_version,
            )?)
        }
    };
}

pub struct WalletClient {
    pub client: WsClient,
}

impl WalletClient {
    pub async fn new(
        client_config: Arc<WsClientConfig>,
        run: Arc<AtomicBool>,
        timeout: u64,
    ) -> Result<Self, Error> {
        Self::connect(client_config, run, timeout, WsClientOptions::default()).await
    }

    /// Connect as a wallet. Without a supplied identity a leaf is generated from the Chia CA.
    pub async fn connect(
        client_config: Arc<WsClientConfig>,
        run: Arc<AtomicBool>,
        timeout: u64,
        mut options: WsClientOptions,
    ) -> Result<Self, Error> {
        let identity = match options.identity.take() {
            Some(identity) => identity,
            None => ClientIdentity::signed_by(CHIA_CA_CRT.as_bytes(), CHIA_CA_KEY.as_bytes())?,
        };
        let client = WsClient::build(
            client_config,
            NodeType::Wallet,
            Arc::new(RwLock::new(HashMap::new())),
            run,
            identity,
            timeout,
            options,
        )
        .await?;
        Ok(WalletClient { client })
    }

    /// The most recent peak announced by this peer, including the greeting.
    #[must_use]
    pub fn latest_peak(&self) -> Option<NewPeakWallet> {
        self.client
            .wallet_peak
            .as_ref()?
            .latest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    async fn exchange<T: ChiaSerialize, R>(
        &self,
        body: &T,
        request: ProtocolMessageTypes,
        replies: &'static [ProtocolMessageTypes],
        timeout: Duration,
    ) -> Result<Arc<ChiaMessage>, WalletRequestError<R>> {
        let version = self.client.client_config.protocol_version;
        let msg = ChiaMessage::new(request, version, body, None)?;
        let reply = tokio::time::timeout(timeout, async {
            let connection = &self.client.connection;
            let mut pending = connection
                .read()
                .await
                .register_guarded_request_types(replies)?;
            send_oneshot_request(connection, msg, &pending, version).await?;
            pending.recv().await.map_err(|_| {
                Error::new(ErrorKind::UnexpectedEof, "wallet peer closed before reply")
            })
        })
        .await
        .map_err(|_| Error::new(ErrorKind::TimedOut, format!("{request:?} timed out")))??;
        if reply.msg_type == ProtocolMessageTypes::Error {
            return Err(WalletRequestError::Peer(ErrorMessage::from_bytes_exact(
                reply.data.as_slice(),
                version,
            )?));
        }
        Ok(reply)
    }

    wallet_request!(
        request_puzzle_solution,
        RequestPuzzleSolution,
        RespondPuzzleSolution,
        RejectPuzzleSolution
    );
    wallet_request!(
        request_block_header,
        RequestBlockHeader,
        RespondBlockHeader,
        RejectHeaderRequest
    );
    wallet_request!(
        request_block_headers,
        RequestBlockHeaders,
        RespondBlockHeaders,
        RejectBlockHeaders,
        RejectHeaderBlocks
    );
    wallet_request!(
        request_coin_state,
        RequestCoinState,
        RespondCoinState,
        RejectCoinState
    );
    wallet_request!(
        request_puzzle_state,
        RequestPuzzleState,
        RespondPuzzleState,
        RejectPuzzleState
    );
    wallet_request!(request_children, RequestChildren, RespondChildren);
    wallet_request!(send_transaction, SendTransaction, TransactionAck);
    wallet_request!(
        request_remove_puzzle_subscriptions,
        RequestRemovePuzzleSubscriptions,
        RespondRemovePuzzleSubscriptions
    );
    wallet_request!(
        request_remove_coin_subscriptions,
        RequestRemoveCoinSubscriptions,
        RespondRemoveCoinSubscriptions
    );

    pub async fn join(self) -> Result<(), Error> {
        self.client.connection.write().await.shutdown().await?;
        self.client.join().await
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.client.handle.is_finished()
    }
}
