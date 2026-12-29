use crate::address_manager::{AddressBook, Endpoint};
use crate::config::P2pSettings;
use crate::peer::{
    DialIdentity, HandlerFactory, OutboundPeer, PeerRegistry, dial_handlers, dial_with_identity,
    empty_handlers,
};
use dg_xch_clients::websocket::oneshot;
use dg_xch_core::blockchain::peer_info::TimestampedPeerInfo;
use dg_xch_core::protocols::full_node::{RequestPeers, RespondPeers};
use dg_xch_core::protocols::introducer::{RequestPeersIntroducer, RespondPeersIntroducer};
use dg_xch_core::protocols::{ChiaMessage, ProtocolMessageTypes};
use dg_xch_serialize::ChiaProtocolVersion;
use std::collections::HashSet;
use std::io::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Mutex;
use tokio::task::JoinSet;
use tokio::time::sleep;

const WATCH: std::time::Duration = std::time::Duration::from_millis(50);
const HEALTHY_SESSION_MIN: std::time::Duration = std::time::Duration::from_secs(30);

/// Fired once per successful outbound/manual dial, after the handshake completes and the peer is
/// registered. The hook is awaited inline before the hold loop starts, so implementations must
/// be short (a few sends, no long waits).
pub type OnConnectHook = Arc<
    dyn Fn(Arc<OutboundPeer>) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

async fn keepalive_ok(
    peer: &OutboundPeer,
    settings: &P2pSettings,
    book: &Arc<Mutex<AddressBook>>,
) -> bool {
    let version = ChiaProtocolVersion::default();
    let Ok(msg) = ChiaMessage::new(
        ProtocolMessageTypes::RequestPeers,
        version,
        &RequestPeers {},
        None,
    ) else {
        return false;
    };
    let response = oneshot::<RespondPeers>(
        peer.client.connection.clone(),
        msg,
        Some(ProtocolMessageTypes::RespondPeers),
        version,
        None,
        Some(settings.pong_deadline.as_millis() as u64),
    )
    .await;
    match response {
        Ok(response) => {
            let accepted = book.lock().await.insert_many(&response.peer_list);
            log::debug!(
                "peer discovery endpoint={}:{} received={} accepted={accepted}",
                peer.endpoint.0,
                peer.endpoint.1,
                response.peer_list.len()
            );
            true
        }
        Err(_) => false,
    }
}

// Hold a live channel until it closes or a stop is requested. is_closed is checked every
// WATCH tick (never trust the socket) and a keepalive probe fires every heartbeat; a
// missed pong within the deadline tears the half-open peer down.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HoldExit {
    RemoteClosed,
    KeepaliveFailed,
    LocalStop,
    Shutdown,
}

async fn hold(
    peer: &OutboundPeer,
    run: &Arc<AtomicBool>,
    settings: &P2pSettings,
    book: &Arc<Mutex<AddressBook>>,
) -> HoldExit {
    let mut hb = tokio::time::interval(settings.heartbeat);
    // The immediate tick bootstraps peer discovery on connection; later heartbeats refresh it.
    hb.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let stopped = async {
        loop {
            if !run.load(Ordering::Relaxed) {
                return HoldExit::Shutdown;
            }
            if !peer.run.load(Ordering::Relaxed) {
                return HoldExit::LocalStop;
            }
            if peer.is_closed() {
                return HoldExit::RemoteClosed;
            }
            sleep(WATCH).await;
        }
    };
    tokio::pin!(stopped);
    loop {
        tokio::select! {
            exit = &mut stopped => return exit,
            _ = hb.tick() => {
                // Stop promptly even if the peer never answers discovery. Cancelling the
                // guarded request also frees its correlation id and any V3 reservation.
                tokio::select! {
                    exit = &mut stopped => return exit,
                    ok = keepalive_ok(peer, settings, book) => {
                        if !ok {
                            peer.stop();
                            return HoldExit::KeepaliveFailed;
                        }
                    }
                }
            }
        }
    }
}

struct SessionHooks {
    handlers: Option<HandlerFactory>,
    on_connect: Option<OnConnectHook>,
}

// session_outbound slot: take a random address, dial, hold, and on ANY stop reclaim the
// address and re-dial from the top — the reconnection loop lives OUTSIDE the dead channel.
async fn outbound_slot(
    book: Arc<Mutex<AddressBook>>,
    registry: Arc<PeerRegistry>,
    settings: P2pSettings,
    run: Arc<AtomicBool>,
    identity: DialIdentity,
    hooks: SessionHooks,
    manual_peers: Arc<HashSet<Endpoint>>,
) {
    while run.load(Ordering::Relaxed) {
        let Some(addr) = book.lock().await.take() else {
            nap(settings.retry_timeout, &run).await;
            continue;
        };
        let endpoint = (addr.host.clone(), addr.port);
        // A configured peer can also arrive through gossip. Leave its dial and retry
        // schedule to its own slot even when that slot is backing off.
        if manual_peers.contains(&endpoint) || registry.reserve_outbound(&endpoint).await.is_err() {
            book.lock().await.reclaim(&addr, true);
            continue;
        }
        let peer_run = Arc::new(AtomicBool::new(true));
        let dial_started = std::time::Instant::now();
        let dial = dial_with_identity(
            &addr.host,
            addr.port,
            dial_handlers(hooks.handlers.as_ref()),
            peer_run.clone(),
            &settings,
            &identity,
        );
        let Some(result) = while_running(&run, dial).await else {
            registry.release_outbound(&endpoint).await;
            book.lock().await.reclaim(&addr, false);
            return;
        };
        match result {
            Ok(client) => {
                let connected_at = std::time::Instant::now();
                let peer_version = client
                    .handshake
                    .as_ref()
                    .map_or("unknown", |handshake| handshake.protocol_version.as_str());
                let peer_software = client
                    .handshake
                    .as_ref()
                    .map_or("unknown", |handshake| handshake.software_version.as_str());
                log::debug!(
                    "outbound peer connected endpoint={}:{} stage=established dial_ms={} protocol={} software={:?}",
                    addr.host,
                    addr.port,
                    dial_started.elapsed().as_millis(),
                    peer_version,
                    peer_software
                );
                let peer = Arc::new(OutboundPeer {
                    endpoint: endpoint.clone(),
                    client,
                    run: peer_run,
                });
                registry.register_outbound(peer.clone()).await;
                // On-connect greetings: after the handshake, before the hold loop.
                if let Some(hook) = &hooks.on_connect {
                    let _ = while_running(&run, hook(peer.clone())).await;
                }
                let exit = hold(&peer, &run, &settings, &book).await;
                peer.stop();
                registry.release_outbound(&endpoint).await;
                let lifetime = connected_at.elapsed();
                if exit == HoldExit::Shutdown {
                    book.lock().await.reclaim(&addr, false);
                } else if exit == HoldExit::RemoteClosed && lifetime >= HEALTHY_SESSION_MIN {
                    book.lock().await.reclaim(&addr, false);
                    log::debug!(
                        "outbound peer disconnected endpoint={}:{} stage=established reason={exit:?} lifetime_ms={} action=reclaim",
                        addr.host,
                        addr.port,
                        lifetime.as_millis()
                    );
                } else {
                    let retry = book.lock().await.cooldown(&addr, settings.retry_timeout);
                    log::debug!(
                        "outbound peer disconnected endpoint={}:{} stage=established reason={exit:?} lifetime_ms={} action=cooldown failures={} retry_ms={}",
                        addr.host,
                        addr.port,
                        lifetime.as_millis(),
                        retry.failures,
                        retry.delay.as_millis()
                    );
                }
            }
            Err(error) => {
                registry.release_outbound(&endpoint).await;
                let retry = book.lock().await.cooldown(&addr, settings.retry_timeout);
                if error.to_string().starts_with("Chia handshake failed") {
                    log::debug!(
                        "outbound dial failed endpoint={}:{} stage=handshake elapsed_ms={} failures={} retry_ms={} error={}",
                        addr.host,
                        addr.port,
                        dial_started.elapsed().as_millis(),
                        retry.failures,
                        retry.delay.as_millis(),
                        error
                    );
                } else {
                    log::debug!(
                        "outbound dial failed endpoint={}:{} stage=connect elapsed_ms={} failures={} retry_ms={} error={}",
                        addr.host,
                        addr.port,
                        dial_started.elapsed().as_millis(),
                        retry.failures,
                        retry.delay.as_millis(),
                        error
                    );
                }
            }
        }
        // Pace each slot even when other candidates are immediately available; per-endpoint
        // cooldown above prevents a saturated address from cycling through another slot.
        if run.load(Ordering::Relaxed) {
            nap(settings.jittered_backoff(0), &run).await;
        }
    }
}

// session_manual: a configured peer that reconnects forever on every drop, never aged out.
async fn manual_slot(
    endpoint: Endpoint,
    book: Arc<Mutex<AddressBook>>,
    registry: Arc<PeerRegistry>,
    settings: P2pSettings,
    run: Arc<AtomicBool>,
    identity: DialIdentity,
    hooks: SessionHooks,
) {
    let mut attempt = 0u32;
    while run.load(Ordering::Relaxed) {
        // Share endpoint reservations with the other outbound sessions.
        if registry.reserve_outbound(&endpoint).await.is_err() {
            nap(settings.jittered_backoff(0), &run).await;
            continue;
        }
        let peer_run = Arc::new(AtomicBool::new(true));
        let dial_started = std::time::Instant::now();
        let dial = dial_with_identity(
            &endpoint.0,
            endpoint.1,
            dial_handlers(hooks.handlers.as_ref()),
            peer_run.clone(),
            &settings,
            &identity,
        );
        let Some(result) = while_running(&run, dial).await else {
            registry.release_outbound(&endpoint).await;
            return;
        };
        match result {
            Ok(client) => {
                let connected_at = std::time::Instant::now();
                log::debug!(
                    "manual peer connected endpoint={}:{} stage=established dial_ms={}",
                    endpoint.0,
                    endpoint.1,
                    dial_started.elapsed().as_millis()
                );
                let peer = Arc::new(OutboundPeer {
                    endpoint: endpoint.clone(),
                    client,
                    run: peer_run,
                });
                registry.register_outbound(peer.clone()).await;
                // On-connect greetings, exactly as the outbound slot (a manual peer is a full node).
                if let Some(hook) = &hooks.on_connect {
                    let _ = while_running(&run, hook(peer.clone())).await;
                }
                let exit = hold(&peer, &run, &settings, &book).await;
                peer.stop();
                registry.release_outbound(&endpoint).await;
                let lifetime = connected_at.elapsed();
                if exit == HoldExit::Shutdown || lifetime >= HEALTHY_SESSION_MIN {
                    attempt = 0;
                } else {
                    attempt = attempt.saturating_add(1);
                }
                if exit != HoldExit::Shutdown {
                    log::debug!(
                        "manual peer disconnected endpoint={}:{} stage=established reason={exit:?} lifetime_ms={} retry_attempt={attempt}",
                        endpoint.0,
                        endpoint.1,
                        lifetime.as_millis()
                    );
                }
            }
            Err(error) => {
                registry.release_outbound(&endpoint).await;
                attempt = attempt.saturating_add(1);
                if error.to_string().starts_with("Chia handshake failed") {
                    log::debug!(
                        "manual peer dial failed endpoint={}:{} stage=handshake elapsed_ms={} retry_attempt={attempt} error={error}",
                        endpoint.0,
                        endpoint.1,
                        dial_started.elapsed().as_millis()
                    );
                } else {
                    log::debug!(
                        "manual peer dial failed endpoint={}:{} stage=connect elapsed_ms={} retry_attempt={attempt} error={error}",
                        endpoint.0,
                        endpoint.1,
                        dial_started.elapsed().as_millis()
                    );
                }
            }
        }
        if run.load(Ordering::Relaxed) {
            nap(settings.jittered_backoff(attempt), &run).await;
        }
    }
}

// session_seed: one-shot bootstrap. Dial the introducer/seed, pull a peer list into the
// address book, then complete and exit — it holds no long-lived channel.
///
/// # Errors
/// Returns [`Error`] if the dial, handshake, or peer request fails.
pub async fn seed_once(
    host: &str,
    port: u16,
    book: Arc<Mutex<AddressBook>>,
    settings: &P2pSettings,
) -> Result<usize, Error> {
    seed_once_with_identity(host, port, book, settings, &DialIdentity::default()).await
}

async fn seed_once_with_identity(
    host: &str,
    port: u16,
    book: Arc<Mutex<AddressBook>>,
    settings: &P2pSettings,
    identity: &DialIdentity,
) -> Result<usize, Error> {
    let peer_run = Arc::new(AtomicBool::new(true));
    let mut client = dial_with_identity(
        host,
        port,
        empty_handlers(),
        peer_run.clone(),
        settings,
        identity,
    )
    .await?;
    // The introducer is NOT a full node — it speaks the introducer protocol
    // (RequestPeersIntroducer -> RespondPeersIntroducer), not full_node RequestPeers.
    // Sending RequestPeers makes the introducer protocol-close the connection.
    let version = ChiaProtocolVersion::default();
    let resp: RespondPeersIntroducer = oneshot(
        client.connection.clone(),
        ChiaMessage::new(
            ProtocolMessageTypes::RequestPeersIntroducer,
            version,
            &RequestPeersIntroducer {},
            Some(1),
        )?,
        Some(ProtocolMessageTypes::RespondPeersIntroducer),
        version,
        Some(1),
        Some(settings.handshake_timeout.as_millis() as u64),
    )
    .await?;
    let accepted = book.lock().await.insert_many(&resp.peer_list);
    peer_run.store(false, Ordering::Relaxed);
    let _ = client.shutdown().await;
    Ok(accepted)
}

// Introducer-retry backoff ceiling: doubles from `settings.retry_timeout` up to a 5-minute cap.
const INTRODUCER_BACKOFF_CAP: std::time::Duration = std::time::Duration::from_secs(300);

// Stop promptly even during a stalled connection, handshake or long retry delay.
// The supervisor drains every session, so one uninterruptible wait delays shutdown.
async fn while_running<T>(run: &AtomicBool, task: impl Future<Output = T>) -> Option<T> {
    let stopped = async {
        while run.load(Ordering::Relaxed) {
            sleep(WATCH).await;
        }
    };
    tokio::select! {
        biased;
        () = stopped => None,
        result = task => Some(result),
    }
}

async fn nap(total: std::time::Duration, run: &AtomicBool) {
    let _ = while_running(run, sleep(total)).await;
}

// session_introducer: retry the introducer seed while the node is peer-starved — below the
// outbound target with no address currently ready to dial. Doubling backoff, reset once the pool
// supplies an eligible address again.
async fn introducer_slot(
    host: String,
    port: u16,
    book: Arc<Mutex<AddressBook>>,
    registry: Arc<PeerRegistry>,
    settings: P2pSettings,
    run: Arc<AtomicBool>,
    identity: DialIdentity,
) {
    let mut backoff = settings.retry_timeout;
    while run.load(Ordering::Relaxed) {
        // Starved = below the outbound target AND no candidate ready to dial. Cooling addresses
        // do not suppress refresh: the introducer may provide different peers while they wait.
        let starving = registry.outbound_count().await < settings.target_outbound
            && !book.lock().await.has_ready();
        if !starving {
            backoff = settings.retry_timeout;
            nap(settings.retry_timeout, &run).await;
            continue;
        }
        let seed = seed_once_with_identity(&host, port, book.clone(), &settings, &identity);
        let Some(result) = while_running(&run, seed).await else {
            return;
        };
        match result {
            Ok(n) => log::info!("seeded {n} addresses from introducer {host}:{port}"),
            Err(e) => log::warn!(
                "introducer seed failed ({host}:{port}), retrying in {}s: {e}",
                backoff.as_secs_f32()
            ),
        }
        // Backoff after EVERY attempt (success included): a reachable introducer with an empty
        // peer list must not be hammered. Doubles to the 5-minute cap, resets when starvation
        // clears (the `!starving` arm above).
        nap(backoff, &run).await;
        backoff = (backoff * 2).min(INTRODUCER_BACKOFF_CAP);
    }
}

// The connection supervisor: owns the run flag and all session tasks in one JoinSet so a
// stop drains every task. Also the outbound-slot maintainer (target_outbound slots).
pub struct Supervisor {
    pub run: Arc<AtomicBool>,
    pub registry: Arc<PeerRegistry>,
    pub book: Arc<Mutex<AddressBook>>,
    settings: P2pSettings,
    identity: DialIdentity,
    tasks: JoinSet<()>,
    manual_peers: HashSet<Endpoint>,
    outbound_started: bool,
    // Per-connection handler map factory applied to every outbound/manual dial (the server's
    // full_node_handlers_client). None → bare connections (empty handler map).
    handlers: Option<HandlerFactory>,
    // Fired after each successful outbound/manual dial registers (the server's on-connect
    // greetings). None → no greeting.
    on_connect: Option<OnConnectHook>,
}

impl Supervisor {
    #[must_use]
    pub fn new(settings: P2pSettings) -> Self {
        Self::with_identity(settings, DialIdentity::default())
    }

    #[must_use]
    pub fn with_identity(settings: P2pSettings, identity: DialIdentity) -> Self {
        Self {
            run: Arc::new(AtomicBool::new(true)),
            registry: Arc::new(PeerRegistry::new(settings)),
            book: Arc::new(Mutex::new(AddressBook::new(&settings))),
            settings,
            identity,
            tasks: JoinSet::new(),
            manual_peers: HashSet::new(),
            outbound_started: false,
            handlers: None,
            on_connect: None,
        }
    }

    // Install the handler-map factory used for every outbound/manual dial. Call before start_outbound.
    pub fn set_handlers(&mut self, handlers: HandlerFactory) {
        self.handlers = Some(handlers);
    }

    // Install the on-connect hook fired after each successful outbound/manual dial registers.
    // Call before start_outbound/start_manual.
    pub fn set_on_connect(&mut self, hook: OnConnectHook) {
        self.on_connect = Some(hook);
    }

    pub async fn seed_addresses(&self, peers: &[TimestampedPeerInfo]) -> usize {
        self.book.lock().await.insert_many(peers)
    }

    /// Fill any outbound slots left after assigning manual peers.
    pub fn start_outbound(&mut self) {
        if self.outbound_started {
            return;
        }
        self.outbound_started = true;
        let manual = Arc::new(std::mem::take(&mut self.manual_peers));
        for _ in manual.len()..self.settings.target_outbound {
            self.tasks.spawn(outbound_slot(
                self.book.clone(),
                self.registry.clone(),
                self.settings,
                self.run.clone(),
                self.identity.clone(),
                SessionHooks {
                    handlers: self.handlers.clone(),
                    on_connect: self.on_connect.clone(),
                },
                manual.clone(),
            ));
        }
    }

    // session_introducer: re-queries the introducer whenever the node still needs peers.
    pub fn start_introducer(&mut self, host: &str, port: u16) {
        self.tasks.spawn(introducer_slot(
            host.to_string(),
            port,
            self.book.clone(),
            self.registry.clone(),
            self.settings,
            self.run.clone(),
            self.identity.clone(),
        ));
    }

    pub fn start_introducer_registration(&mut self, host: &str, port: u16) {
        self.start_introducer(host, port);
        let host = host.to_owned();
        let book = self.book.clone();
        let settings = self.settings;
        let identity = self.identity.clone();
        let run = self.run.clone();
        self.tasks.spawn(async move {
            while run.load(Ordering::Relaxed) {
                let seed = seed_once_with_identity(&host, port, book.clone(), &settings, &identity);
                if let Some(Err(error)) = while_running(&run, seed).await {
                    log::warn!("introducer registration failed ({host}:{port}): {error}");
                }
                nap(std::time::Duration::from_secs(900), &run).await;
            }
        });
    }

    /// Assign a persistent endpoint to one outbound slot. Call before `start_outbound`.
    pub fn start_manual(&mut self, host: &str, port: u16) {
        let endpoint = (host.to_string(), port);
        if self.manual_peers.contains(&endpoint) {
            return;
        }
        if self.outbound_started || self.manual_peers.len() >= self.settings.target_outbound {
            log::warn!("no free outbound slot for manual peer {host}:{port}");
            return;
        }
        self.manual_peers.insert(endpoint.clone());
        self.tasks.spawn(manual_slot(
            endpoint,
            self.book.clone(),
            self.registry.clone(),
            self.settings,
            self.run.clone(),
            self.identity.clone(),
            SessionHooks {
                handlers: self.handlers.clone(),
                on_connect: self.on_connect.clone(),
            },
        ));
    }

    // Flip the run flag and drain every session task — no leaked tasks on shutdown.
    pub async fn stop(&mut self) {
        self.run.store(false, Ordering::Relaxed);
        for peer in self.registry.outbound_peers().await {
            peer.stop();
        }
        while self.tasks.join_next().await.is_some() {}
    }
}
