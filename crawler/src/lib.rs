pub mod config;
pub mod geography;
pub mod metrics;
pub mod probe;
mod protocol;
mod routes;
pub mod state;
pub mod telemetry;
use config::Config;
use dg_xch_servers::discovery::{Policy, Role, Store};
use probe::Identity;
use state::{Summary, now};
use std::{
    io::Error,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{Mutex, watch},
    task::JoinSet,
};
pub struct App {
    pub config: Config,
    pub store: Store,
    pub geography: tokio::sync::RwLock<geography::Geography>,
    pub nodes: Vec<telemetry::Node>,
    pub observatory_error: Mutex<Option<String>>,
    summary_cache: Mutex<Option<(Instant, Summary)>>,
    chain_cache: Mutex<Option<(Instant, Arc<serde_json::Value>)>>,
    insights_cache: Mutex<std::collections::BTreeMap<u32, (Instant, Arc<serde_json::Value>)>>,
    seed_error: Mutex<Option<String>>,
    worker_tick: AtomicU64,
    started: Instant,
}
impl App {
    pub async fn connect(config: Config) -> Result<Arc<Self>, Error> {
        config.validate()?;
        let url = config
            .database_url
            .as_deref()
            .ok_or_else(|| Error::other("crawler requires PostgreSQL"))?;
        let store = Store::connect(url, config.network.clone()).await?;
        store
            .configure(
                Role::Crawler,
                Policy {
                    crawler: Some(config.crawler_policy()?),
                    concurrency: config.concurrency,
                    interval_ms: config.interval_ms,
                    timeout_seconds: config.timeout_seconds,
                    revisit_seconds: config.revisit_seconds,
                    cooldown_seconds: 600,
                    allow_private: config.allow_private_addresses,
                },
            )
            .await?;
        store.configure_controls(&config.controls).await?;
        let geography = tokio::sync::RwLock::new(geography::Geography::open(&config.geography)?);
        let nodes = config
            .telemetry
            .nodes
            .iter()
            .map(telemetry::Node::new)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Arc::new(Self {
            geography,
            nodes,
            observatory_error: Mutex::new(None),
            config,
            store,
            summary_cache: Mutex::new(None),
            chain_cache: Mutex::new(None),
            insights_cache: Mutex::new(Default::default()),
            seed_error: Mutex::new(None),
            worker_tick: AtomicU64::new(0),
            started: Instant::now(),
        }))
    }
    pub async fn summary(&self) -> Result<Summary, Error> {
        // Cache only small aggregates, never the peer catalog. Serialize refreshes per replica.
        let mut cache = self.summary_cache.lock().await;
        if let Some((at, value)) = &*cache
            && at.elapsed() < Duration::from_secs(5)
        {
            return Ok(value.clone());
        }
        let mut value = self.store.summary(self.config.recent_seconds).await?;
        value.seed_error = self.seed_error.lock().await.clone();
        *cache = Some((Instant::now(), value.clone()));
        Ok(value)
    }
    pub async fn chain(&self) -> Result<serde_json::Value, Error> {
        Ok((*self.chain_snapshot().await?).clone())
    }
    async fn chain_snapshot(&self) -> Result<Arc<serde_json::Value>, Error> {
        let mut cache = self.chain_cache.lock().await;
        if let Some((at, value)) = &*cache
            && at.elapsed() < Duration::from_secs(15)
        {
            return Ok(value.clone());
        }
        let value = Arc::new(
            telemetry::dashboard(&self.store, self.config.telemetry.interval_seconds).await?,
        );
        *cache = Some((Instant::now(), value.clone()));
        Ok(value)
    }
    pub async fn insights(&self, days: u32) -> Result<serde_json::Value, Error> {
        Ok((*self.insights_snapshot(days).await?).clone())
    }
    // Dashboard and metric readers share immutable snapshots; cloning a chain
    // history for every request would copy thousands of samples under the lock.
    async fn insights_snapshot(&self, days: u32) -> Result<Arc<serde_json::Value>, Error> {
        let days = match days {
            0..=1 => 1,
            2..=7 => 7,
            8..=30 => 30,
            _ => 90,
        };
        let mut cache = self.insights_cache.lock().await;
        if let Some((at, value)) = cache.get(&days)
            && at.elapsed() < Duration::from_secs(30)
        {
            return Ok(value.clone());
        }
        let chain = self.chain_snapshot().await?;
        let height = if chain["quorum"] == true {
            telemetry::integer(&chain["checkpoint_height"]).and_then(|n| u32::try_from(n).ok())
        } else {
            None
        };
        let mut value = self
            .store
            .insights(self.config.recent_seconds, days, height)
            .await?;
        value["geography"] = self.geography.read().await.status();
        value["error"] = serde_json::json!(self.observatory_error.lock().await.clone());
        let value = Arc::new(value);
        cache.insert(days, (Instant::now(), value.clone()));
        Ok(value)
    }
    pub fn live(&self) -> bool {
        self.started
            .elapsed()
            .as_secs()
            .saturating_sub(self.worker_tick.load(Ordering::Relaxed))
            < 90
    }
    fn storage_failure(&self, operation: &str, error: &Error) {
        eprintln!(
            "{}",
            serde_json::json!({"event":"crawler_storage_error","timestamp":now(),"network":self.config.network,"operation":operation,"error":error.to_string()})
        );
    }
}
fn log_probe(
    config: &Config,
    endpoint: std::net::SocketAddr,
    obs: &probe::Observation,
    tcp_connect_timeout_seconds: u64,
) {
    use config::ProbeLog;
    if config.probe_log == ProbeLog::Off
        || (config.probe_log == ProbeLog::Errors && obs.error.is_none())
    {
        return;
    }
    eprintln!(
        "{}",
        serde_json::json!({"event":"crawler_probe","timestamp":now(),"network":config.network,"endpoint":endpoint,"family":if endpoint.is_ipv6(){"ipv6"}else{"ipv4"},"result":if obs.error.is_some(){"error"}else{"success"},"phase":obs.phase,"reason":obs.error.as_deref().map(|error|dg_xch_servers::discovery::failure_reason(obs.phase,error)),"connected":obs.handshake.is_some(),"peer_response":obs.peer_request_ms.is_some(),"tcp_connect_timeout_seconds":tcp_connect_timeout_seconds,"peak_height":obs.peak_height,"connect_ms":obs.connect_ms,"peer_request_ms":obs.peer_request_ms,"received_peers":obs.peers.len(),"error":obs.error.as_ref().map(|e|e.chars().take(256).collect::<String>())})
    );
}
async fn bootstrap(app: Arc<App>) {
    let mut errors = Vec::new();
    for seed in app.config.seeds() {
        match tokio::time::timeout(Duration::from_secs(5), tokio::net::lookup_host(&seed)).await {
            Ok(Ok(addresses)) => {
                let mut admissible_addresses = 0;
                for endpoint in addresses.take(256) {
                    if (!app.config.enable_ipv6 && endpoint.is_ipv6())
                        || !config::admissible(endpoint, app.config.allow_private_addresses)
                    {
                        continue;
                    }
                    admissible_addresses += 1;
                    if let Err(error) = app
                        .store
                        .seen(endpoint, &format!("seed:{seed}"), None)
                        .await
                    {
                        errors.push(error.to_string());
                    }
                }
                if admissible_addresses == 0 {
                    errors.push(format!("{seed}: DNS returned no admissible peer addresses"));
                }
            }
            Ok(Err(error)) => errors.push(format!("{seed}: {error}")),
            Err(_) => errors.push(format!("{seed}: DNS lookup timed out")),
        }
    }
    *app.seed_error.lock().await = (!errors.is_empty()).then(|| errors.join("; "));
}
async fn crawl(app: Arc<App>, identity: Identity, mut stop: watch::Receiver<bool>) {
    let mut probes = JoinSet::new();
    let mut seeds = None;
    let mut poll = tokio::time::interval(Duration::from_millis(app.config.interval_ms));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut bootstrap_clock = tokio::time::interval(Duration::from_secs(3600));
    loop {
        app.worker_tick
            .store(app.started.elapsed().as_secs(), Ordering::Relaxed);
        tokio::select! {
            _=stop.changed()=>break,
            _=bootstrap_clock.tick()=>{if seeds.as_ref().is_none_or(|t:&tokio::task::JoinHandle<()>|t.is_finished()){seeds=Some(tokio::spawn(bootstrap(app.clone())));}},
            _=poll.tick()=>if probes.len()<app.config.concurrency{
                match app.store.claim(Role::Crawler).await{
                    Ok(Some(claim))=>{let app=app.clone();let identity=identity.clone();probes.spawn(async move{
                        let policy=claim.policy.crawler.expect("crawler policy configured");
                        let obs=probe::probe_controlled(claim.endpoint,&app.config.network,&identity,Duration::from_secs(claim.policy.timeout_seconds),&policy,Some((&app.store,&claim))).await;
                        log_probe(&app.config,claim.endpoint,&obs,policy.tcp_connect_timeout_seconds);
                        if let Err(error)=app.store.finish(claim,obs,None).await{app.storage_failure("completion",&error);}
                    });},Ok(None)=>{},Err(error)=>app.storage_failure("claim",&error),
                }
            },
            Some(result)=probes.join_next(),if !probes.is_empty()=>{if let Err(error)=result{eprintln!("crawler probe task failed: {error}");}},

        }
    }
    if let Some(task) = seeds {
        task.abort();
        let _ = task.await;
    }
    while let Some(result) = probes.join_next().await {
        if let Err(error) = result {
            eprintln!("crawler probe task failed: {error}");
        }
    }
}
pub async fn run(config: Config) -> Result<(), Error> {
    let app = App::connect(config).await?;
    let identity = tokio::task::spawn_blocking(Identity::generate)
        .await
        .map_err(Error::other)??;
    let server = portfu::prelude::ServerBuilder::new()
        .host(app.config.listen.ip().to_string())
        .port(app.config.listen.port())
        .global_state::<App>(app.clone())
        .service(routes::service(app.clone()))
        .build();
    eprintln!(
        "Chia crawler ({}) dashboard: http://{}/ ; storage: PostgreSQL",
        app.config.network, app.config.listen
    );
    let (stop_tx, stop_rx) = watch::channel(false);
    let observer = tokio::spawn(observe(app.clone(), stop_rx.clone()));
    let telemetry = tokio::spawn(collect_chain(app.clone(), stop_rx.clone()));
    let task = tokio::spawn(crawl(app, identity, stop_rx));
    let result = server.run().await;
    let _ = stop_tx.send(true);
    task.await.map_err(Error::other)?;
    observer.await.map_err(Error::other)?;
    telemetry.await.map_err(Error::other)?;
    result.map_err(|e| Error::other(e.to_string()))
}

async fn observe(app: Arc<App>, mut stop: watch::Receiver<bool>) {
    let mut tick = tokio::time::interval(Duration::from_secs(30));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut reload = Instant::now();
    loop {
        tokio::select! {
            _=stop.changed()=>break,
            _=tick.tick()=>{
                let mut errors=Vec::new();
                if reload.elapsed()>Duration::from_secs(3600) {
                    let config=app.config.geography.clone();
                    match tokio::task::spawn_blocking(move||geography::Geography::open(&config)).await {
                        Ok(Ok(geo))=>{*app.geography.write().await=geo;reload=Instant::now();},
                        Ok(Err(e))=>errors.push(e.to_string()),Err(e)=>errors.push(e.to_string()),
                    }
                }
                if let Err(e)=app.geography.read().await.enrich(&app.store).await {errors.push(e.to_string());}
                if let Err(e)=app.store.observatory_maintenance(app.config.recent_seconds).await {errors.push(e.to_string());}
                let maintenance=async {
                    app.store.maintenance(Role::Crawler,app.config.retention_days).await?;
                    let summary=app.summary().await?;app.store.sample(&summary).await?;
                    eprintln!("{}",serde_json::json!({"event":"crawler_summary","data":summary}));Ok::<_,Error>(())
                }.await;
                if let Err(e)=maintenance {errors.push(e.to_string());}
                *app.observatory_error.lock().await=(!errors.is_empty()).then(||errors.join("; "));
            }
        }
    }
}
async fn collect_chain(app: Arc<App>, mut stop: watch::Receiver<bool>) {
    let mut tick =
        tokio::time::interval(Duration::from_secs(app.config.telemetry.interval_seconds));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _=stop.changed()=>break,
            _=tick.tick()=>{
                let result=tokio::time::timeout(Duration::from_secs(90),telemetry::collect(&app.store,&app.config.telemetry,&app.nodes)).await;
                match result {
                    Ok(Ok(()))=>{},
                    Ok(Err(e))=>app.storage_failure("node telemetry",&e),
                    Err(_)=>app.storage_failure("node telemetry",&Error::other("collection deadline exceeded")),
                }
            }
        }
    }
}
