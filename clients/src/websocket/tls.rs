use dg_xch_core::blockchain::sized_bytes::Bytes32;
use dg_xch_core::protocols::shared::NoCertificateVerification;
use dg_xch_core::ssl::{
    generate_ca_signed_cert_data, load_certs, load_certs_from_bytes, load_private_key,
    load_private_key_from_bytes,
};
use dg_xch_core::utils::hash_256;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, OtherError, SignatureScheme};
use std::fmt::{self, Display, Formatter};
use std::io::{Error, ErrorKind};
use std::sync::Arc;
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::handshake::client::Request;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, client_async_with_config};

/// A TLS identity owned by the caller. The first certificate is the leaf.
pub struct ClientIdentity {
    pub cert_chain: Vec<CertificateDer<'static>>,
    pub private_key: PrivateKeyDer<'static>,
}

impl ClientIdentity {
    /// Load a certificate chain and its private key from PEM in memory.
    pub fn from_pem(cert_chain: &[u8], private_key: &[u8]) -> Result<Self, Error> {
        Ok(Self {
            cert_chain: load_certs_from_bytes(cert_chain).map_err(certificate_input_error)?,
            private_key: load_private_key_from_bytes(private_key)
                .map_err(private_key_input_error)?,
        })
    }

    pub(super) fn from_files(config: &crate::ClientSSLConfig) -> Result<Self, ConnectError> {
        Ok(Self {
            cert_chain: load_certs(&config.ssl_crt_path)
                .map_err(|e| ConnectError::Tls(certificate_input_error(e)))?,
            private_key: load_private_key(&config.ssl_key_path)
                .map_err(|e| ConnectError::Tls(private_key_input_error(e)))?,
        })
    }

    /// Generate a fresh client key and certificate signed by the supplied CA.
    /// Call this on a blocking thread when dialing from an async runtime.
    ///
    /// # Errors
    /// Returns a TLS error if signing or parsing the identity fails.
    pub fn signed_by(ca_cert: &[u8], ca_key: &[u8]) -> Result<Self, ConnectError> {
        let (cert, key) = generate_ca_signed_cert_data(ca_cert, ca_key).map_err(|e| {
            ConnectError::Tls(Error::new(
                e.kind(),
                "failed to generate client TLS identity",
            ))
        })?;
        Self::from_pem(&cert, &key).map_err(ConnectError::Tls)
    }

    // Re-encode only the public certificates, including when the input was a combined PEM file.
    pub(super) fn header_value(&self) -> Result<reqwest::header::HeaderValue, Error> {
        let mut pem = String::new();
        for cert in &self.cert_chain {
            pem.push_str(
                &pem_rfc7468::encode_string(
                    "CERTIFICATE",
                    pem_rfc7468::LineEnding::default(),
                    cert,
                )
                .map_err(Error::other)?,
            );
        }
        reqwest::header::HeaderValue::from_str(&urlencoding::encode(&pem)).map_err(Error::other)
    }
}

// PEM parse errors may contain the offending line, including private-key input.
fn certificate_input_error(e: Error) -> Error {
    Error::new(e.kind(), "could not load client certificate chain")
}

fn private_key_input_error(e: Error) -> Error {
    Error::new(e.kind(), "could not load client private key")
}

/// How the client authenticates the remote TLS leaf. Both modes verify handshake signatures.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ServerCertificate {
    #[default]
    AcceptAny,
    /// SHA-256 of the DER-encoded leaf (the Chia node ID).
    Pinned(Bytes32),
}

#[derive(Debug)]
struct PinnedCertificate(Bytes32);

impl ServerCertVerifier for PinnedCertificate {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if Bytes32::from(hash_256(end_entity)) == self.0 {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(CertificateError::Other(OtherError(Arc::new(ConnectError::PinMismatch))).into())
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        NoCertificateVerification.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        NoCertificateVerification.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        NoCertificateVerification.supported_verify_schemes()
    }
}

/// A connection failure carried inside the constructor's `std::io::Error`.
#[derive(Debug)]
#[non_exhaustive]
pub enum ConnectError {
    TimedOut,
    /// TCP connection or name resolution failed.
    Transport(Error),
    /// TLS setup or negotiation failed.
    Tls(Error),
    PinMismatch,
    /// HTTP status returned by the WebSocket upgrade.
    HttpStatus(u16),
    WebSocket(WsError),
    /// The Chia protocol handshake failed after the upgrade.
    Handshake(Error),
    /// The WebSocket connection ended before the peer supplied its Chia handshake.
    HandshakeClosed(super::DisconnectReason),
}

impl ConnectError {
    pub(super) fn invalid_header(
        error: impl Into<tokio_tungstenite::tungstenite::http::Error>,
    ) -> Self {
        Self::WebSocket(WsError::HttpFormat(error.into()))
    }
}

impl Display for ConnectError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimedOut => f.write_str("connection timed out"),
            Self::Transport(e) => write!(f, "TCP connection failed: {e}"),
            Self::Tls(e) => write!(f, "TLS failed: {e}"),
            Self::PinMismatch => f.write_str("peer TLS leaf does not match the pinned certificate"),
            Self::HttpStatus(status) => write!(f, "WebSocket upgrade returned HTTP {status}"),
            Self::WebSocket(e) => write!(f, "WebSocket upgrade failed: {e}"),
            Self::Handshake(e) => write!(f, "Chia handshake failed: {e}"),
            Self::HandshakeClosed(reason) => {
                write!(f, "connection ended during Chia handshake: {reason:?}")
            }
        }
    }
}

impl std::error::Error for ConnectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transport(e) | Self::Tls(e) | Self::Handshake(e) => Some(e),
            Self::WebSocket(e) => Some(e),
            _ => None,
        }
    }
}

impl From<ConnectError> for Error {
    fn from(error: ConnectError) -> Self {
        let kind = match &error {
            ConnectError::TimedOut => ErrorKind::TimedOut,
            ConnectError::Transport(e)
            | ConnectError::Tls(e)
            | ConnectError::Handshake(e)
            | ConnectError::WebSocket(WsError::Io(e)) => e.kind(),
            ConnectError::WebSocket(WsError::HttpFormat(_) | WsError::Url(_)) => {
                ErrorKind::InvalidData
            }
            ConnectError::PinMismatch => ErrorKind::PermissionDenied,
            ConnectError::HandshakeClosed(_) => ErrorKind::UnexpectedEof,
            _ => ErrorKind::Other,
        };
        if kind == ErrorKind::TimedOut && !matches!(error, ConnectError::Handshake(_)) {
            Self::new(kind, ConnectError::TimedOut)
        } else {
            Self::new(kind, error)
        }
    }
}

fn tls_error(error: Error) -> ConnectError {
    if let Some(rustls::Error::InvalidCertificate(CertificateError::Other(other))) = error
        .get_ref()
        .and_then(|e| e.downcast_ref::<rustls::Error>())
        && matches!(
            other.0.downcast_ref::<ConnectError>(),
            Some(ConnectError::PinMismatch)
        )
    {
        ConnectError::PinMismatch
    } else {
        ConnectError::Tls(error)
    }
}

pub(super) async fn connect(
    request: Request,
    config: WebSocketConfig,
    identity: ClientIdentity,
    server_certificate: ServerCertificate,
) -> Result<(WebSocketStream<MaybeTlsStream<TcpStream>>, Bytes32), ConnectError> {
    let verifier: Arc<dyn ServerCertVerifier> = match server_certificate {
        ServerCertificate::AcceptAny => Arc::new(NoCertificateVerification),
        ServerCertificate::Pinned(pin) => Arc::new(PinnedCertificate(pin)),
    };
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(dg_xch_core::ssl::default_provider()));
    let tls_config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| ConnectError::Tls(Error::new(ErrorKind::InvalidInput, e)))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(identity.cert_chain, identity.private_key)
        .map_err(|_| {
            ConnectError::Tls(Error::new(
                ErrorKind::InvalidInput,
                "invalid client certificate chain or private key",
            ))
        })?;
    let host = request.uri().host().ok_or_else(|| {
        ConnectError::Transport(Error::new(ErrorKind::InvalidInput, "missing peer hostname"))
    })?;
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let server_name = ServerName::try_from(host.to_owned())
        .map_err(|e| ConnectError::Tls(Error::new(ErrorKind::InvalidInput, e)))?;
    let tcp = TcpStream::connect((host, request.uri().port_u16().unwrap_or(443)))
        .await
        .map_err(ConnectError::Transport)?;
    let tls = TlsConnector::from(Arc::new(tls_config))
        .connect(server_name, tcp)
        .await
        .map_err(tls_error)?;
    let leaf = tls
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|chain| chain.first())
        .ok_or_else(|| {
            ConnectError::Tls(Error::new(
                ErrorKind::InvalidData,
                "missing peer TLS certificate",
            ))
        })?;
    let peer_id = Bytes32::from(hash_256(leaf));
    let (ws, _) = client_async_with_config(request, MaybeTlsStream::Rustls(tls), Some(config))
        .await
        .map_err(|e| match e {
            WsError::Http(response) => ConnectError::HttpStatus(response.status().as_u16()),
            e => ConnectError::WebSocket(e),
        })?;
    Ok((ws, peer_id))
}
