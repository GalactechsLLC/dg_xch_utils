use super::{serve_wallet, wallet_config};
use dg_xch_clients::websocket::wallet::{WalletClient, WalletRequestError};
use dg_xch_clients::websocket::{DisconnectReason, PayloadLimits, WsClientOptions};
use dg_xch_core::protocols::outbound_limiter::OutboundDecision;
use dg_xch_core::protocols::wallet::{NewPeakWallet, RequestChildren};
use dg_xch_core::protocols::{ChiaMessage, ProtocolMessageTypes as P};
use std::io::ErrorKind;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio_tungstenite::tungstenite::Message;

use super::common::network::NETWORK_TIMEOUT;

async fn connect(port: u16, options: WsClientOptions) -> WalletClient {
    WalletClient::connect(
        wallet_config("127.0.0.1".into(), port),
        Arc::new(AtomicBool::new(true)),
        NETWORK_TIMEOUT.as_secs(),
        options,
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn payload_limits_apply_before_correlated_delivery() {
    let (_node, port, _) = serve_wallet(true).await;
    let request = RequestChildren {
        coin_name: Default::default(),
    };
    // An empty RespondChildren is a 4-byte list count. Handshake and peak have their own caps.
    for (default, override_limit, delivered) in
        [(3, Some(4), true), (4, Some(3), false), (3, None, false)]
    {
        let mut by_type = [(P::Handshake, 1024), (P::NewPeakWallet, 300)]
            .into_iter()
            .collect::<std::collections::HashMap<_, _>>();
        if let Some(limit) = override_limit {
            by_type.insert(P::RespondChildren, limit);
        }
        let wallet = connect(
            port,
            WsClientOptions {
                payload_limits: Some(PayloadLimits { default, by_type }),
                ..Default::default()
            },
        )
        .await;
        let reply = wallet.request_children(&request, NETWORK_TIMEOUT).await;
        if delivered {
            assert!(reply.unwrap().coin_states.is_empty());
            assert_eq!(wallet.client.disconnect_reason(), None);
        } else {
            assert!(
                matches!(reply, Err(WalletRequestError::Io(e)) if e.kind() == ErrorKind::UnexpectedEof)
            );
            assert_eq!(
                wallet.client.disconnect_reason(),
                Some(&DisconnectReason::PayloadSize {
                    msg_type: P::RespondChildren,
                    size: 4,
                    limit: 3,
                })
            );
        }
    }
}

#[tokio::test]
async fn websocket_message_and_frame_limits_wake_waiters() {
    for (max_message_size, max_frame_size) in [(512, 1024), (1024, 512)] {
        let (_node, port, peers) = serve_wallet(true).await;
        let wallet = connect(
            port,
            WsClientOptions {
                max_message_size,
                max_frame_size,
                ..Default::default()
            },
        )
        .await;
        let mut waiter = wallet
            .client
            .connection
            .read()
            .await
            .register_guarded_request()
            .unwrap();
        let peer = peers.read().await.values().next().unwrap().clone();
        peer.websocket
            .write()
            .await
            .send(Message::Binary(vec![0; 513].into()))
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(NETWORK_TIMEOUT, waiter.recv())
                .await
                .unwrap()
                .is_err()
        );
        assert_eq!(
            wallet.client.disconnect_reason(),
            Some(&DisconnectReason::WebSocketSize {
                size: 513,
                limit: 512,
            })
        );
    }
}

#[tokio::test]
async fn outbound_share_must_admit_one_handshake_when_enabled() {
    let (_node, port, _) = serve_wallet(true).await;
    let options = |outbound_limit_percentage| WsClientOptions {
        outbound_limit_percentage,
        ..Default::default()
    };
    let mut cfg = wallet_config("127.0.0.1".into(), port);
    let dial = |cfg, share| {
        WalletClient::connect(
            cfg,
            Arc::new(AtomicBool::new(true)),
            NETWORK_TIMEOUT.as_secs(),
            options(share),
        )
    };
    assert_eq!(
        dial(cfg.clone(), 19).await.err().unwrap().kind(),
        ErrorKind::InvalidInput
    );
    assert!(dial(cfg.clone(), 20).await.is_ok());
    Arc::get_mut(&mut cfg).unwrap().rate_limited = false;
    assert!(dial(cfg, 0).await.is_ok());
}

#[tokio::test]
async fn wallet_charges_peak_notifications_and_applies_outbound_share() {
    let (_node, port, peers) = serve_wallet(true).await;
    let wallet = connect(
        port,
        WsClientOptions {
            outbound_limit_percentage: 50,
            ..Default::default()
        },
    )
    .await;
    let policy = wallet
        .client
        .connection
        .read()
        .await
        .outbound_policy()
        .unwrap();
    let caps = policy.capabilities.read().await;
    // RespondPeers admits ten per minute at 100%, five at the selected share.
    for _ in 0..5 {
        assert_eq!(
            policy.limiter.decide(P::RespondPeers, 4, &caps),
            OutboundDecision::Send
        );
    }
    assert_eq!(
        policy.limiter.decide(P::RespondPeers, 4, &caps),
        OutboundDecision::DropExempt
    );
    drop(caps);

    let peer = peers.read().await.values().next().unwrap().clone();
    let mut waiter = wallet
        .client
        .connection
        .read()
        .await
        .register_guarded_request()
        .unwrap();
    let peak = NewPeakWallet {
        header_hash: Default::default(),
        height: 1,
        weight: 1,
        fork_point_with_previous_peak: 0,
    };
    let msg = ChiaMessage::new(P::NewPeakWallet, Default::default(), &peak, None).unwrap();
    // The genuine greeting used the first of 200 slots. Send directly on the test peer's socket
    // so its outbound self-throttle does not pace this scripted peer.
    let mut socket = peer.websocket.write().await;
    for _ in 0..200 {
        socket.send(msg.clone().into()).await.unwrap();
    }
    drop(socket);
    assert!(
        tokio::time::timeout(NETWORK_TIMEOUT, waiter.recv())
            .await
            .unwrap()
            .is_err()
    );
    assert!(matches!(
        wallet.client.disconnect_reason(),
        Some(DisconnectReason::InboundRateLimit {
            msg_type: P::NewPeakWallet,
            ..
        })
    ));
}
