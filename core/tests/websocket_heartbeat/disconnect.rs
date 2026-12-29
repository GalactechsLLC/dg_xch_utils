use dg_xch_core::protocols::{
    ChiaMessage, DisconnectReason, ProtocolMessageTypes, WebsocketConnection, WebsocketMsgStream,
};
use futures_util::StreamExt;
use std::io::{Error, ErrorKind};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{
    Error as WsError, Message, error::ProtocolError, protocol::Role,
};

// Feed exactly one transport result (or EOF) through the boxed, embedding-server interface.
async fn terminated_by(frame: Option<Result<Message, WsError>>) -> DisconnectReason {
    let (transport, remote) = tokio::io::duplex(256);
    drop(remote);
    let stream = WebSocketStream::from_raw_socket(transport, Role::Client, None).await;
    let count = usize::from(frame.is_some());
    let mut frame = frame;
    let stream = stream.map(move |_| frame.take().unwrap()).take(count);
    let (conn, mut reader) = WebsocketConnection::new(
        WebsocketMsgStream::Boxed(Box::new(stream)),
        Default::default(),
        Default::default(),
        Default::default(),
        None,
        "test".into(),
    );
    let (_, waiting) = conn.register_request().unwrap();
    let handshake = reader.expect_handshake();
    reader.run(Arc::new(AtomicBool::new(true))).await;
    assert!(waiting.await.is_err());
    assert!(handshake.await.is_err());
    reader.disconnect_reason_handle().get().unwrap().clone()
}

#[tokio::test]
async fn reset_io_and_eof_are_distinguishable() {
    for error in [
        WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake),
        WsError::Io(ErrorKind::ConnectionReset.into()),
    ] {
        assert_eq!(
            terminated_by(Some(Err(error))).await,
            DisconnectReason::Reset
        );
    }
    for kind in [ErrorKind::UnexpectedEof, ErrorKind::ConnectionAborted] {
        assert_eq!(
            terminated_by(Some(Err(WsError::Io(Error::new(kind, "read failed"))))).await,
            DisconnectReason::Io {
                kind,
                detail: "read failed".into()
            }
        );
    }
    assert_eq!(terminated_by(None).await, DisconnectReason::EndOfStream);
}

#[tokio::test]
async fn websocket_tls_and_unknown_message_errors_are_reported() {
    let error = WsError::Protocol(ProtocolError::SendAfterClosing);
    let expected = DisconnectReason::WebSocket(error.to_string());
    assert_eq!(terminated_by(Some(Err(error))).await, expected);
    let tls = tokio_tungstenite::tungstenite::error::TlsError::InvalidDnsName;
    let expected = DisconnectReason::Tls(tls.to_string());
    assert_eq!(terminated_by(Some(Err(WsError::Tls(tls)))).await, expected);
    let unknown = ChiaMessage::new(
        ProtocolMessageTypes::Unknown,
        Default::default(),
        &0u8,
        None,
    )
    .unwrap();
    assert_eq!(
        terminated_by(Some(Ok(unknown.into()))).await,
        DisconnectReason::UnknownMessageType
    );
}

#[tokio::test]
async fn local_shutdown_records_a_reason_before_waking_requests() {
    let (transport, _remote) = tokio::io::duplex(256);
    let socket = WebSocketStream::from_raw_socket(transport, Role::Client, None).await;
    let (conn, mut reader) = WebsocketConnection::new(
        WebsocketMsgStream::Boxed(Box::new(socket)),
        Default::default(),
        Default::default(),
        Default::default(),
        None,
        "test".into(),
    );
    let (_, waiting) = conn.register_request().unwrap();
    let reason = reader.disconnect_reason_handle();
    let reading = tokio::spawn(async move { reader.run(Arc::new(AtomicBool::new(false))).await });
    assert!(waiting.await.is_err());
    assert_eq!(reason.get(), Some(&DisconnectReason::LocalShutdown));
    reading.await.unwrap();
}

#[tokio::test]
async fn handshake_and_requests_wake_before_violation_cleanup() {
    use dg_xch_core::protocols::{PayloadLimits, PeerMap};
    use futures_util::SinkExt;
    use tokio::sync::oneshot::error::TryRecvError;

    let (transport, remote) = tokio::io::duplex(256);
    let socket = WebSocketStream::from_raw_socket(transport, Role::Client, None).await;
    let mut peer = WebSocketStream::from_raw_socket(remote, Role::Server, None).await;
    let peers = PeerMap::default();
    let (conn, mut reader) = WebsocketConnection::new(
        WebsocketMsgStream::Boxed(Box::new(socket)),
        Default::default(),
        Default::default(),
        peers.clone(),
        None,
        "test".into(),
    );
    reader.set_payload_limits(Some(PayloadLimits {
        default: 0,
        by_type: Default::default(),
    }));
    let (_, mut request) = conn.register_request().unwrap();
    let mut handshake = reader.expect_handshake();
    let reason = reader.disconnect_reason_handle();
    let msg_type = ProtocolMessageTypes::Handshake;
    peer.send(
        ChiaMessage::new(msg_type, Default::default(), &1u8, None)
            .unwrap()
            .into(),
    )
    .await
    .unwrap();
    // The reader can look up the peer but cannot remove it until this guard drops.
    let held = peers.read().await;
    let mut reading = Box::pin(reader.run(Arc::new(AtomicBool::new(true))));
    assert!(futures_util::poll!(&mut reading).is_pending());
    assert!(matches!(handshake.try_recv(), Err(TryRecvError::Closed)));
    assert!(matches!(request.try_recv(), Err(TryRecvError::Closed)));
    assert_eq!(
        reason.get(),
        Some(&DisconnectReason::PayloadSize {
            msg_type,
            size: 1,
            limit: 0
        })
    );
    drop(held);
    reading.await;
}
