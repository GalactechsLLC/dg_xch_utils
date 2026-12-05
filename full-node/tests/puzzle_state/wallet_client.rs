use super::{all_filters, common, serve_wallet, wallet_config};
use common::network::NETWORK_TIMEOUT;
use dg_xch_clients::websocket::wallet::{WalletClient, WalletRequestError};
use dg_xch_core::blockchain::sized_bytes::Bytes32;
use dg_xch_core::blockchain::tx_status::TXStatus;
use dg_xch_core::consensus::constants::MAINNET;
use dg_xch_core::protocols::rate_limits_v3::RlSettingsV3;
use dg_xch_core::protocols::wallet::*;
use dg_xch_core::protocols::{ChiaMessage, ProtocolMessageTypes};
use dg_xch_serialize::ChiaProtocolVersion;
use dg_xch_stores::CoinStore;
use std::collections::HashMap;
use std::io::ErrorKind;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

async fn dial(host: String, port: u16) -> WalletClient {
    WalletClient::new(
        wallet_config(host, port),
        Arc::new(AtomicBool::new(true)),
        NETWORK_TIMEOUT.as_secs(),
    )
    .await
    .expect("dial wallet peer")
}

async fn greeting(wallet: &WalletClient) -> NewPeakWallet {
    tokio::time::timeout(NETWORK_TIMEOUT, async {
        loop {
            if let Some(peak) = wallet.latest_peak() {
                return peak;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("peak greeting")
}

#[tokio::test]
async fn wallet_with_supplied_identity_pins_node_and_requests_a_header() {
    use dg_xch_clients::websocket::{
        ClientIdentity, ConnectError, ServerCertificate, WsClient, WsClientOptions,
    };
    use dg_xch_core::constants::{CHIA_CA_CRT, CHIA_CA_KEY};
    use dg_xch_core::protocols::NodeType;
    use dg_xch_core::ssl::generate_ca_signed_cert_data;
    use dg_xch_core::utils::hash_256;

    let (_, first, peers) = serve_wallet(true).await;
    let (_, second, _) = serve_wallet(true).await;
    let (cert, key) =
        generate_ca_signed_cert_data(CHIA_CA_CRT.as_bytes(), CHIA_CA_KEY.as_bytes()).unwrap();
    let identity = ClientIdentity::from_pem(&cert, &key).unwrap();
    let client_id = Bytes32::from(hash_256(&identity.cert_chain[0]));
    let mut cfg = wallet_config("127.0.0.1".into(), first);
    // A supplied identity bypasses the configured certificate paths.
    Arc::get_mut(&mut cfg).unwrap().ssl_info = Some(Default::default());
    let client = WsClient::connect(
        cfg,
        NodeType::Wallet,
        Default::default(),
        Arc::new(AtomicBool::new(true)),
        NETWORK_TIMEOUT.as_secs(),
        WsClientOptions {
            identity: Some(identity),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let pin = client.remote_node_id();
    assert!(peers.read().await.contains_key(&client_id));
    assert_ne!(pin, client_id);
    let other = dial("127.0.0.1".into(), second).await;
    assert_ne!(other.client.remote_node_id(), pin);

    let connect = |port| {
        let mut options = WsClientOptions {
            identity: Some(
                ClientIdentity::from_pem(CHIA_CA_CRT.as_bytes(), CHIA_CA_KEY.as_bytes()).unwrap(),
            ),
            server_certificate: ServerCertificate::Pinned(pin),
            ..Default::default()
        };
        options.send_client_cert_header = false;
        WalletClient::connect(
            wallet_config("127.0.0.1".into(), port),
            Arc::new(AtomicBool::new(true)),
            NETWORK_TIMEOUT.as_secs(),
            options,
        )
    };
    let wallet = connect(first).await.unwrap();
    assert_eq!(wallet.client.remote_node_id(), pin);
    let header = wallet
        .request_block_header(
            &RequestBlockHeader {
                height: common::PEAK_HEIGHT,
            },
            NETWORK_TIMEOUT,
        )
        .await
        .unwrap();
    assert_eq!(
        header.header_block.header_hash().unwrap(),
        common::peak_record().header_hash
    );
    let error = connect(second).await.err().unwrap();
    assert!(matches!(
        error
            .get_ref()
            .and_then(|e| e.downcast_ref::<ConnectError>()),
        Some(ConnectError::PinMismatch)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_wallet_queries_and_rejects() {
    let (node, port, peers) = serve_wallet(true).await;
    let wallet = dial("127.0.0.1".into(), port).await;
    let peak = greeting(&wallet).await;
    assert_eq!(peak.header_hash, common::peak_record().header_hash);
    let height = peak.height;
    let header_req = RequestBlockHeader { height };
    let missing = RequestBlockHeader { height: height + 1 };
    let (header, rejected) = tokio::join!(
        wallet.request_block_header(&header_req, NETWORK_TIMEOUT),
        wallet.request_block_header(&missing, NETWORK_TIMEOUT)
    );
    assert_eq!(
        header.unwrap().header_block.header_hash().unwrap(),
        peak.header_hash
    );
    assert!(matches!(rejected, Err(WalletRequestError::Rejected(r)) if r.height == missing.height));

    let range = RequestBlockHeaders {
        start_height: height,
        end_height: height,
        return_filter: false,
    };
    assert_eq!(
        wallet
            .request_block_headers(&range, NETWORK_TIMEOUT)
            .await
            .unwrap()
            .header_blocks[0]
            .height(),
        height
    );
    let invalid_range = RequestBlockHeaders {
        end_height: height - 1,
        ..range
    };
    assert!(
        matches!(wallet.request_block_headers(&invalid_range, NETWORK_TIMEOUT).await,
        Err(WalletRequestError::Rejected(r)) if r.start_height == height && r.end_height == height - 1)
    );

    let coin = common::additions()[0].coin;
    let coin_req = RequestCoinState {
        coin_ids: vec![coin.name()],
        previous_height: None,
        header_hash: MAINNET.genesis_challenge,
        subscribe: true,
    };
    let puzzle_req = RequestPuzzleState {
        puzzle_hashes: vec![coin.puzzle_hash],
        previous_height: None,
        header_hash: MAINNET.genesis_challenge,
        filters: all_filters(),
        subscribe_when_finished: true,
    };
    let (coins, puzzles) = tokio::join!(
        wallet.request_coin_state(&coin_req, NETWORK_TIMEOUT),
        wallet.request_puzzle_state(&puzzle_req, NETWORK_TIMEOUT)
    );
    assert_eq!(coins.unwrap().coin_states[0].coin, coin);
    assert!(puzzles.unwrap().coin_states.iter().any(|s| s.coin == coin));

    let bad_hash = Bytes32::from([0x99; 32]);
    let reorg_coin = RequestCoinState {
        previous_height: Some(height),
        header_hash: bad_hash,
        ..coin_req
    };
    let reorg_puzzle = RequestPuzzleState {
        previous_height: Some(height),
        header_hash: bad_hash,
        ..puzzle_req
    };
    assert!(
        matches!(wallet.request_coin_state(&reorg_coin, NETWORK_TIMEOUT).await,
        Err(WalletRequestError::Rejected(r)) if r.reason == RejectStateReason::REORG)
    );
    assert!(
        matches!(wallet.request_puzzle_state(&reorg_puzzle, NETWORK_TIMEOUT).await,
        Err(WalletRequestError::Rejected(r)) if r.reason == RejectStateReason::REORG as u8)
    );

    let children = wallet
        .request_children(
            &RequestChildren {
                coin_name: coin.parent_coin_info,
            },
            NETWORK_TIMEOUT,
        )
        .await
        .unwrap();
    assert!(children.coin_states.iter().any(|s| s.coin == coin));
    let removed = wallet
        .request_remove_coin_subscriptions(
            &RequestRemoveCoinSubscriptions { coin_ids: None },
            NETWORK_TIMEOUT,
        )
        .await
        .unwrap();
    assert_eq!(removed.coin_ids, vec![coin.name()]);
    let removed = wallet
        .request_remove_puzzle_subscriptions(
            &RequestRemovePuzzleSubscriptions {
                puzzle_hashes: None,
            },
            NETWORK_TIMEOUT,
        )
        .await
        .unwrap();
    assert_eq!(removed.puzzle_hashes, vec![coin.puzzle_hash]);

    let invalid = RequestPuzzleSolution {
        coin_name: coin.name(),
        height,
    };
    assert!(
        matches!(wallet.request_puzzle_solution(&invalid, NETWORK_TIMEOUT).await,
        Err(WalletRequestError::Rejected(r)) if r.coin_name == coin.name() && r.height == height)
    );
    let easy_coin = common::seed_easy_coin(node.store.as_ref(), 1000).await;
    node.mempool.lock().await.set_peak(height, 0);
    let tx = SendTransaction {
        transaction: common::easy_bundle(&easy_coin, 1),
    };
    let ack = wallet.send_transaction(&tx, NETWORK_TIMEOUT).await.unwrap();
    assert_eq!(
        (ack.txid, ack.status, ack.error),
        (tx.transaction.name().unwrap(), TXStatus::SUCCESS, None)
    );

    // A reorg may announce a lower height. A later correlated reply serves as a
    // barrier: every earlier notification has passed through the read loop.
    let peer = peers.read().await.values().next().unwrap().clone();
    let mut next = peak.clone();
    for offset in 1..=8u32 {
        next.height = height - offset;
        next.header_hash = Bytes32::from([offset as u8; 32]);
        next.fork_point_with_previous_peak = next.height - 1;
        next.weight += 1;
        peer.send(
            ChiaMessage::new(
                ProtocolMessageTypes::NewPeakWallet,
                ChiaProtocolVersion::default(),
                &next,
                None,
            )
            .unwrap(),
        )
        .await
        .unwrap();
    }
    wallet
        .request_block_header(&header_req, NETWORK_TIMEOUT)
        .await
        .unwrap();
    assert_eq!(wallet.latest_peak(), Some(next));
}

#[tokio::test]
async fn cancelled_and_timed_out_requests_release_the_only_window_slot() {
    let (_node, port, _) = serve_wallet(true).await;
    let wallet = dial("127.0.0.1".into(), port).await;
    let req = RequestBlockHeader {
        height: common::PEAK_HEIGHT,
    };
    let read = wallet.client.connection.read().await;
    let v3 = read.v3();
    let kind = ProtocolMessageTypes::RequestBlockHeader;
    v3.activate(HashMap::from([(
        kind,
        RlSettingsV3 {
            window_size: Some(1),
        },
    )]));

    // Holding a read guard permits registration and admission, but stops the
    // write. Poll once to cancel at exactly that point.
    let mut pending = Box::pin(wallet.request_block_header(&req, NETWORK_TIMEOUT));
    assert!(futures_util::poll!(&mut pending).is_pending());
    assert!(v3.out_acquire(kind, 0).is_err());
    drop(pending);
    assert_eq!(v3.out_acquire(kind, 0), Ok(true));
    v3.out_release(0);

    let result = wallet
        .request_block_header(&req, Duration::from_millis(10))
        .await;
    assert!(matches!(result, Err(WalletRequestError::Io(e)) if e.kind() == ErrorKind::TimedOut));
    assert_eq!(v3.out_acquire(kind, 0), Ok(true));
    v3.out_release(0);
    drop(read);
    assert_eq!(
        wallet
            .request_block_header(&req, NETWORK_TIMEOUT)
            .await
            .unwrap()
            .header_block
            .height(),
        req.height
    );
}

#[tokio::test]
async fn ordered_unsolicited_messages_exclude_peaks_handshake_and_late_replies() {
    use dg_xch_clients::websocket::{WsClient, WsClientOptions};
    use dg_xch_core::protocols::{ChiaMessageFilter, ChiaMessageHandler, NodeType};
    use tokio::sync::mpsc;
    use uuid::Uuid;

    let (_node, port, peers) = serve_wallet(true).await;
    let (tx, mut unsolicited) = mpsc::channel(16);
    let (subscriptions, mut pushes) = super::push_capture_handlers();
    let wallet = WalletClient {
        client: WsClient::connect(
            wallet_config("127.0.0.1".into(), port),
            NodeType::Wallet,
            subscriptions,
            Arc::new(AtomicBool::new(true)),
            NETWORK_TIMEOUT.as_secs(),
            WsClientOptions {
                unsolicited_handler: Some(Arc::new(super::PushCapture { tx })),
                ..Default::default()
            },
        )
        .await
        .unwrap(),
    };
    let mut peak = greeting(&wallet).await;
    let version = ChiaProtocolVersion::default();
    let peer = peers.read().await.values().next().unwrap().clone();
    let (tx, mut requests) = mpsc::channel(2);
    {
        let connection = peer.websocket.read().await;
        connection.clear().await;
        connection
            .subscribe(
                Uuid::new_v4(),
                Arc::new(ChiaMessageHandler::new(
                    Arc::new(ChiaMessageFilter {
                        msg_type: Some(ProtocolMessageTypes::RequestChildren),
                        id: None,
                        custom_fn: None,
                    }),
                    Arc::new(super::PushCapture { tx }),
                )),
            )
            .await;
    }
    let request = RequestChildren {
        coin_name: Bytes32::default(),
    };
    let exercise = async {
        assert_eq!(
            pushes.recv().await.unwrap().msg_type,
            ProtocolMessageTypes::NewPeakWallet
        );
        let deadline = Duration::from_secs(20);
        let mut waiting = Box::pin(wallet.request_children(&request, deadline));
        let id = tokio::select! {
            req = requests.recv() => req.unwrap().id.unwrap(),
            result = &mut waiting => panic!("request finished before peer saw it: {result:?}"),
        };
        tokio::time::pause();
        tokio::time::advance(deadline).await;
        assert!(
            matches!(waiting.await, Err(WalletRequestError::Io(e)) if e.kind() == ErrorKind::TimedOut)
        );
        tokio::time::resume();

        let children = RespondChildren {
            coin_states: Vec::new(),
        };
        peer.send(
            ChiaMessage::new(
                ProtocolMessageTypes::RespondChildren,
                version,
                &children,
                Some(id),
            )
            .unwrap(),
        )
        .await
        .unwrap();
        for (kind, correlation) in [
            (ProtocolMessageTypes::RequestChildren, Some(id)),
            (ProtocolMessageTypes::RespondCoinState, Some(id)),
            (ProtocolMessageTypes::CoinStateUpdate, None),
            // Only the handshake that satisfied the constructor was solicited.
            (ProtocolMessageTypes::Handshake, None),
        ] {
            peer.send(ChiaMessage::new(kind, version, &0u8, correlation).unwrap())
                .await
                .unwrap();
        }
        peak.height -= 1;
        peer.send(
            ChiaMessage::new(ProtocolMessageTypes::NewPeakWallet, version, &peak, None).unwrap(),
        )
        .await
        .unwrap();

        // A successful correlated exchange is a barrier for all preceding wire frames.
        let server = async {
            let req = requests.recv().await.unwrap();
            peer.send(
                ChiaMessage::new(
                    ProtocolMessageTypes::RespondChildren,
                    version,
                    &children,
                    req.id,
                )
                .unwrap(),
            )
            .await
            .unwrap();
        };
        let ((), reply) = tokio::join!(server, wallet.request_children(&request, NETWORK_TIMEOUT));
        assert!(reply.unwrap().coin_states.is_empty());
        assert_eq!(wallet.latest_peak(), Some(peak));
        let mut seen = Vec::new();
        while let Ok(msg) = unsolicited.try_recv() {
            seen.push((msg.msg_type, msg.id));
        }
        assert_eq!(
            seen,
            [
                (ProtocolMessageTypes::RequestChildren, Some(id)),
                (ProtocolMessageTypes::RespondCoinState, Some(id)),
                (ProtocolMessageTypes::CoinStateUpdate, None),
                (ProtocolMessageTypes::Handshake, None),
            ]
        );
        let mut ordinary = [
            pushes.recv().await.unwrap().msg_type,
            pushes.recv().await.unwrap().msg_type,
        ];
        ordinary.sort_by_key(|kind| *kind as u8);
        assert_eq!(
            ordinary,
            [
                ProtocolMessageTypes::NewPeakWallet,
                ProtocolMessageTypes::CoinStateUpdate
            ]
        );
    };
    tokio::time::timeout(NETWORK_TIMEOUT, exercise)
        .await
        .expect("wallet and loopback peer completed");
}

#[tokio::test]
#[ignore = "manual mainnet check; requires a current peer CA and DGX_WALLET_PEER_HOST"]
async fn mainnet_wallet_peer() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let host = std::env::var("DGX_WALLET_PEER_HOST").expect("set mainnet peer hostname");
    let wallet = dial(host, 8444).await;
    let peak = greeting(&wallet).await;
    let header = wallet
        .request_block_header(
            &RequestBlockHeader {
                height: peak.height,
            },
            NETWORK_TIMEOUT,
        )
        .await
        .unwrap();
    assert_eq!(header.header_block.header_hash().unwrap(), peak.header_hash);
}

#[tokio::test]
async fn correlated_alternate_replies_and_clean_close() {
    use dg_xch_core::protocols::shared::ErrorMessage;
    use dg_xch_core::protocols::{ChiaMessageFilter, ChiaMessageHandler};
    use tokio::sync::mpsc;
    use uuid::Uuid;

    let (_node, port, peers) = serve_wallet(true).await;
    // A caller can still wrap a wallet-role connection with custom handlers.
    let (handlers, _pushes) = super::push_capture_handlers();
    let wallet = WalletClient {
        client: super::dial_wallet(port, handlers).await,
    };
    assert_eq!(greeting(&wallet).await.height, common::PEAK_HEIGHT);
    let peer = peers.read().await.values().next().unwrap().clone();
    let (tx, mut rx) = mpsc::channel(1);
    {
        let connection = peer.websocket.read().await;
        connection.clear().await;
        connection
            .subscribe(
                Uuid::new_v4(),
                Arc::new(ChiaMessageHandler::new(
                    Arc::new(ChiaMessageFilter {
                        msg_type: None,
                        id: None,
                        custom_fn: None,
                    }),
                    Arc::new(super::PushCapture { tx }),
                )),
            )
            .await;
    }
    let range = RequestBlockHeaders {
        start_height: 2,
        end_height: 3,
        return_filter: false,
    };
    let children = RequestChildren {
        coin_name: Bytes32::default(),
    };
    let error = ErrorMessage {
        code: 17,
        message: "busy".into(),
        data: Some(vec![4]),
    };
    let version = ChiaProtocolVersion::default();

    let server = async {
        let req = rx.recv().await.unwrap();
        assert_eq!(req.msg_type, ProtocolMessageTypes::RequestBlockHeaders);
        peer.send(
            ChiaMessage::new(
                ProtocolMessageTypes::RejectHeaderBlocks,
                version,
                &RejectHeaderBlocks {
                    start_height: 2,
                    end_height: 3,
                },
                req.id,
            )
            .unwrap(),
        )
        .await
        .unwrap();
        for kind in [
            ProtocolMessageTypes::RequestBlockHeaders,
            ProtocolMessageTypes::RequestChildren,
        ] {
            let req = rx.recv().await.unwrap();
            assert_eq!(req.msg_type, kind);
            peer.send(
                ChiaMessage::new(ProtocolMessageTypes::Error, version, &error, req.id).unwrap(),
            )
            .await
            .unwrap();
        }
        let req = rx.recv().await.unwrap();
        assert_eq!(req.msg_type, ProtocolMessageTypes::RequestChildren);
        peer.websocket.write().await.shutdown().await.unwrap();
    };
    let client = async {
        let result = wallet.request_block_headers(&range, NETWORK_TIMEOUT).await;
        assert!(
            matches!(result, Err(WalletRequestError::Rejected(r)) if (r.start_height, r.end_height) == (2,3))
        );
        let result = wallet.request_block_headers(&range, NETWORK_TIMEOUT).await;
        assert!(matches!(result, Err(WalletRequestError::Peer(e)) if e == error));
        let result = wallet.request_children(&children, NETWORK_TIMEOUT).await;
        assert!(matches!(result, Err(WalletRequestError::Peer(e)) if e == error));
        let result = wallet.request_children(&children, NETWORK_TIMEOUT).await;
        assert!(
            matches!(result, Err(WalletRequestError::Io(e)) if e.kind() == ErrorKind::UnexpectedEof)
        );
        assert_eq!(
            wallet.client.disconnect_reason(),
            Some(&dg_xch_clients::websocket::DisconnectReason::Close {
                code: None,
                reason: String::new()
            })
        );
        let result = wallet.request_children(&children, NETWORK_TIMEOUT).await;
        assert!(
            matches!(result, Err(WalletRequestError::Io(e)) if e.kind() == ErrorKind::NotConnected)
        );
    };
    tokio::time::timeout(NETWORK_TIMEOUT, async {
        tokio::join!(server, client);
    })
    .await
    .expect("wallet and loopback peer completed");
}

#[tokio::test]
async fn puzzle_solution_for_a_post_fork_mainnet_spend() {
    use dg_xch_core::blockchain::coin_record::CoinRecord;
    use dg_xch_core::consensus::full_block_to_block_record::header_block_to_sub_block_record;
    use dg_xch_core::protocols::full_node::RespondBlocks;
    use dg_xch_serialize::ChiaSerialize;
    use dg_xch_stores::BlockStore;

    // Mainnet's simple generators expose the reveal and solution. The other
    // wallet tests use an earlier block whose ROM only outputs conditions.
    let captured = RespondBlocks::from_bytes_exact(
        include_bytes!("../../../core/tests/fixtures/respond_blocks_mainnet_9138873_9138904.bin"),
        ChiaProtocolVersion::default(),
    )
    .unwrap();
    let creation_height = 9_138_887;
    let spend_height = 9_138_900;
    let spent_id =
        Bytes32::const_hex("129a23b2f183863307ea317fc2c4ecfd0401fa058f0e34eb41ca46fecd61408a");
    let creation = &captured.blocks[(creation_height - captured.start_height) as usize];
    let coin = *creation
        .transactions_info
        .as_ref()
        .unwrap()
        .reward_claims_incorporated
        .iter()
        .find(|coin| coin.name() == spent_id)
        .expect("reward coin in captured block");
    let timestamp = creation
        .foliage_transaction_block
        .as_ref()
        .unwrap()
        .timestamp;
    let block = &captured.blocks[(spend_height - captured.start_height) as usize];

    // The server looks up the confirmed header hash, block body, and spent coin.
    // This read path does not need an ancestry window for difficulty validation.
    let header = dg_xch_node::header_block_from_full_block(block);
    let record =
        header_block_to_sub_block_record(&MAINNET, 0, &header, 0, false, 0, 9_138_895, None)
            .unwrap();
    let (node, port, _) = serve_wallet(true).await;
    node.store
        .add_block_records(std::slice::from_ref(&record))
        .await
        .unwrap();
    let mut batch = node.store.begin().await.unwrap();
    node.store
        .append_many(&mut batch, std::slice::from_ref(block))
        .await
        .unwrap();
    node.store.commit(batch).await.unwrap();
    node.store.set_peak(&record.header_hash).await.unwrap();
    let reward = CoinRecord {
        coin,
        confirmed_block_index: creation_height,
        spent_block_index: 0,
        coinbase: true,
        timestamp,
        spent: false,
    };
    node.store
        .apply_block(creation_height, timestamp, &[reward], &[])
        .await
        .unwrap();
    node.store
        .apply_block(
            spend_height,
            block.foliage_transaction_block.as_ref().unwrap().timestamp,
            &[],
            &[spent_id],
        )
        .await
        .unwrap();

    let wallet = dial("127.0.0.1".into(), port).await;
    let reply = wallet
        .request_puzzle_solution(
            &RequestPuzzleSolution {
                coin_name: spent_id,
                height: spend_height,
            },
            NETWORK_TIMEOUT,
        )
        .await
        .unwrap()
        .response;
    assert_eq!((reply.coin_name, reply.height), (spent_id, spend_height));
    assert_eq!(
        reply.puzzle.to_program().unwrap().tree_hash(),
        coin.puzzle_hash
    );
    // Independently extracted with chia_rs from the same wire capture.
    assert_eq!(
        reply.solution.to_program().unwrap().tree_hash(),
        Bytes32::const_hex("991a69e2a380a43f933f7801533e2aa263ae23d02553a0a682d167cd60386495")
    );
}
