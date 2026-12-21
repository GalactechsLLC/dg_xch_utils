use crate::config::{AppPaths, GpuBackend, Settings};
use dg_xch_clients::rpc::full_node::FullnodeAPI;
use dg_xch_core::blockchain::blockchain_state::BlockchainState;
use dg_xch_core::blockchain::sized_bytes::Bytes32;
use dg_xch_farmer::FarmerService;
use dg_xch_farmer::farmer::config::{Config, GigahorseBackend};
use dg_xch_farmer::harvesters::gigahorse::GigahorseStatus;
use dg_xch_plotter::PlotRequest;
use dg_xch_plotter::backend::{
    GpuBackend as SelectedGpuBackend, GpuDevice, GpuPreference, GpuSelection, parse_cuda_probe,
    select_gpu,
};
use dg_xch_pos2::plotting::PlotLimits;
use dg_xch_wallet::accounts::{Account, AccountSecret, WalletSession, WalletSnapshot};
use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::io::Error;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

const SNAPSHOT_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone)]
pub struct AccountView {
    pub account: Account,
    pub unlocked: bool,
    pub snapshot: Option<WalletSnapshot>,
    pub error: Option<String>,
    pub updated: Option<Instant>,
}

#[derive(Clone, Default)]
pub struct State {
    pub chain_profile: Option<&'static str>,
    pub settings: Option<Settings>,
    pub accounts: Vec<AccountView>,
    pub node: Option<BlockchainState>,
    pub node_error: Option<String>,
    pub node_updated: Option<Instant>,
    pub node_metrics: String,
    pub node_details: String,
    pub farmer_running: bool,
    pub farmer_stats: String,
    pub pool_settings: Vec<dg_xch_farmer::pool_management::PoolSettings>,
    pub plot_job: Option<String>,
    pub plot_active: bool,
    pub plot_queued: usize,
    pub plot_history: Vec<String>,
    pub payout_address: Option<(String, u32, String)>,
    pub inventory: Vec<(PathBuf, String)>,
    pub notice: String,
    pub notice_error: bool,
    pub notice_revision: u64,
    pub import_result: Option<Result<String, String>>,
    pub plotting_keys: Option<(String, String, String)>,
    pub offers: HashMap<String, Vec<(Bytes32, String, bool)>>,
}

#[derive(Clone)]
pub enum OfferAction {
    Create {
        give: dg_xch_wallet::offers::OfferAmount,
        receive: dg_xch_wallet::offers::OfferAmount,
    },
    Take(String),
    Cancel(Bytes32),
}

pub enum Command {
    BatchPlots(Vec<Command>),
    PayoutAddress {
        id: String,
        index: u32,
    },
    Offer {
        id: String,
        genesis: Bytes32,
        action: OfferAction,
        fee: u64,
    },
    PlottingKeys {
        id: String,
        password: Zeroizing<String>,
    },
    Import {
        name: String,
        mnemonic: Zeroizing<String>,
        password: Zeroizing<String>,
    },
    Unlock {
        id: String,
        password: Zeroizing<String>,
    },
    Lock(String),
    Send {
        id: String,
        address: String,
        amount: u64,
        fee: u64,
    },
    Asset {
        id: String,
        genesis: Bytes32,
        action: dg_xch_wallet::assets::AssetAction,
        fee: u64,
    },
    WatchCat {
        id: String,
        asset_id: Bytes32,
    },
    Settings(Settings),
    StartFarmer,
    StartAccountFarmer {
        id: String,
        password: Zeroizing<String>,
    },
    StopFarmer,
    LoadPools,
    UpdatePool {
        expected: Box<dg_xch_farmer::pool_management::PoolSettings>,
        payout: String,
        difficulty: u64,
    },
    ScanPlots,
    Plot {
        request: PlotRequest,
        output: PathBuf,
        limits: PlotLimits,
        gpu: bool,
    },
    ProvePlot {
        path: PathBuf,
        challenge: Bytes32,
        testnet: bool,
        gpu: bool,
        memory_bytes: u64,
        max_work: u64,
    },
    CancelPlot,
}

enum WalletCommand {
    Offer {
        action: OfferAction,
        fee: u64,
    },
    Asset {
        action: dg_xch_wallet::assets::AssetAction,
        fee: u64,
    },
    WatchCat(Bytes32),
    Send {
        destination: Bytes32,
        amount: u64,
        fee: u64,
    },
}

pub struct Backend {
    _instance_lock: std::fs::File,
    runtime: Option<Runtime>,
    pub state: Arc<Mutex<State>>,
    commands: mpsc::Sender<Command>,
    cancelled: Arc<AtomicBool>,
    snapshot_cache: Mutex<Option<(Instant, Arc<State>)>>,
}

impl Backend {
    pub fn new(paths: AppPaths, settings: Settings) -> Result<Self, Error> {
        Self::new_inner(paths, settings, true)
    }

    pub fn for_smoke_test(paths: AppPaths, settings: Settings) -> Result<Self, Error> {
        Self::new_inner(paths, settings, false)
    }

    fn new_inner(
        paths: AppPaths,
        settings: Settings,
        network_enabled: bool,
    ) -> Result<Self, Error> {
        let instance_lock = paths.lock()?;
        let runtime = Runtime::new()?;
        let state = Arc::new(Mutex::new(State {
            chain_profile: settings
                .constants()
                .ok()
                .map(|constants| dg_xch_core::branding::consensus_label(&constants)),
            ..State::default()
        }));
        let (commands, receiver) = mpsc::channel(32);
        let (configuration, updates) = watch::channel(settings);
        let cancelled = Arc::new(AtomicBool::new(false));
        let mut accounts = Vec::new();
        match std::fs::read_dir(paths.accounts()) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry?;
                    if entry
                        .path()
                        .extension()
                        .and_then(|extension| extension.to_str())
                        != Some("json")
                    {
                        continue;
                    }
                    let id = entry
                        .path()
                        .file_stem()
                        .and_then(|name| name.to_str())
                        .unwrap_or_default()
                        .to_string();
                    let account = Account::load(&paths.accounts(), &id)?;
                    accounts.push(AccountView {
                        account,
                        unlocked: false,
                        snapshot: None,
                        error: None,
                        updated: None,
                    });
                    if accounts.len() > 64 {
                        return Err(Error::other("account limit exceeded"));
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        state
            .lock()
            .map_err(|_| Error::other("desktop state poisoned"))?
            .accounts = accounts;
        state
            .lock()
            .map_err(|_| Error::other("desktop state poisoned"))?
            .settings = Some(configuration.borrow().clone());
        if network_enabled {
            runtime.spawn(node_worker(updates, state.clone()));
        }
        runtime.spawn(command_worker(
            paths,
            configuration,
            receiver,
            state.clone(),
            cancelled.clone(),
        ));
        Ok(Self {
            _instance_lock: instance_lock,
            runtime: Some(runtime),
            state,
            commands,
            cancelled,
            snapshot_cache: Mutex::new(None),
        })
    }

    pub fn command(&self, command: Command) {
        let importing = matches!(&command, Command::Import { .. });
        let loading_payout = matches!(&command, Command::PayoutAddress { .. });
        update(&self.state, |state| {
            state.notice_revision = state.notice_revision.wrapping_add(1);
            state.notice = "Working…".into();
            state.notice_error = false;
            if loading_payout {
                state.payout_address = None;
            }
            if importing {
                state.import_result = None;
            }
        });
        if let Err(error) = self.commands.try_send(command) {
            update(&self.state, |state| {
                state.notice = format!("Command queue unavailable: {error}");
                state.notice_error = true;
                if importing {
                    state.import_result = Some(Err(state.notice.clone()));
                }
            });
        }
        // User actions should be reflected on the next frame even if the last
        // periodic snapshot is still fresh.
        *self
            .snapshot_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = None;
    }

    pub fn snapshot(&self) -> State {
        self.state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Share one UI snapshot per polling interval and schedule its next refresh.
    pub(crate) fn ui_snapshot(&self) -> (Arc<State>, Duration) {
        let mut cache = self
            .snapshot_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some((sampled, state)) = cache.as_ref()
            && let Some(remaining) = SNAPSHOT_INTERVAL.checked_sub(sampled.elapsed())
            && !remaining.is_zero()
        {
            return (Arc::clone(state), remaining);
        }
        // Release the previous payload before allocating its replacement.
        *cache = None;
        let state = Arc::new(self.snapshot());
        *cache = Some((Instant::now(), Arc::clone(&state)));
        (state, SNAPSHOT_INTERVAL)
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

fn update(state: &Arc<Mutex<State>>, action: impl FnOnce(&mut State)) {
    action(&mut state.lock().unwrap_or_else(|error| error.into_inner()));
}

async fn node_worker(mut configuration: watch::Receiver<Settings>, state: Arc<Mutex<State>>) {
    let mut client = None;
    loop {
        if configuration.has_changed().unwrap_or(false) {
            client = None;
        }
        let settings = configuration.borrow_and_update().clone();
        let result = async {
            if client.is_none() {
                client = Some(settings.client()?);
            }
            let client = client
                .as_ref()
                .ok_or_else(|| Error::other("node client unavailable"))?;
            let blockchain = client.get_blockchain_state().await?;
            let (metrics, details) =
                tokio::join!(client.get_block_count_metrics(), client.get_node_details(),);
            let metrics = match metrics {
                Ok(metrics) => serde_json::to_string_pretty(&metrics).map_err(Error::other)?,
                Err(error) => format!("Block counters unavailable: {error:?}"),
            };
            let details = match details {
                Ok(details) => serde_json::to_string_pretty(&details).map_err(Error::other)?,
                Err(error) => format!("Node internals unavailable: {error}"),
            };
            Ok::<_, Error>((blockchain, metrics, details))
        }
        .await;
        // Re-read credentials on connection failure, including certificates
        // that have been rotated without a settings change.
        if result.is_err() {
            client = None;
        }
        if configuration.has_changed().unwrap_or(false) {
            continue;
        }
        update(&state, |state| match result {
            Ok((node, metrics, details)) => {
                state.node = Some(node);
                state.node_metrics = metrics;
                state.node_details = details;
                state.node_updated = Some(Instant::now());
                state.node_error = None;
            }
            Err(error) => state.node_error = Some(error.to_string()),
        });
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(settings.poll_seconds)) => {},
            result = configuration.changed() => {
                if result.is_err() { break; }
                client = None;
            },
        }
    }
}

async fn wallet_worker(
    id: String,
    mut session: WalletSession,
    mut commands: mpsc::Receiver<WalletCommand>,
    state: Arc<Mutex<State>>,
    seconds: u64,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(seconds));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let result = tokio::select! {
            _ = interval.tick() => session.sync().await.map(|_| ()),
            command = commands.recv() => match command {
                Some(WalletCommand::Offer { action, fee }) => {
                    let result = match action {
                        OfferAction::Create { give, receive } => session.create_offer(give, receive, fee).await.map(|_| "Offer signed and saved. Its inputs remain reserved until spent. Copy it from the saved offers below.".to_string()),
                        OfferAction::Take(text) => session.take_offer(&text, fee).await.map(|id| format!("Offer acceptance submitted: {id}")),
                        OfferAction::Cancel(id) => session.cancel_offer(id, fee).await.map(|id| format!("On-chain cancellation submitted: {id}. The offer is not cancelled until this transaction confirms.")),
                    };
                    update(&state, |state| {
                        state.notice = match &result { Ok(message) => message.clone(), Err(error) => format!("Offer operation failed: {error}") };
                        state.notice_error = result.is_err();
                    });
                    result.map(|_| ())
                },
                Some(WalletCommand::WatchCat(asset_id)) => {
                    let result = session.watch_cat(asset_id).await;
                    update(&state, |state| { state.notice = match &result { Ok(_) => "CAT asset ID saved. Both CAT1 (read-only) and CAT2 addresses will be scanned.".into(), Err(error) => format!("Could not watch CAT: {error}") }; state.notice_error = result.is_err(); });
                    result
                },
                Some(WalletCommand::Asset { action, fee }) => {
                    let result = session.asset_transaction(action, fee).await;
                    update(&state, |state| {
                        state.notice = match &result { Ok(transaction) => format!("Asset transaction submitted: {transaction}"), Err(error) => format!("Asset transaction failed: {error}") };
                        state.notice_error = result.is_err();
                    });
                    result.map(|_| ())
                },
                Some(WalletCommand::Send { destination, amount, fee }) => {
                    let result = session.send(destination, amount, fee).await;
                    update(&state, |state| match &result {
                        Ok(transaction) => { state.notice = format!("Transaction submitted: {transaction}"); state.notice_error = false; }
                        Err(error) => { state.notice = format!("Payment failed: {error}"); state.notice_error = true; }
                    });
                    result.map(|_| ())
                },
                None => break,
            }
        };
        // Hashing offers and cloning wallet coins/assets can be expensive. Do
        // this before taking the mutex shared with the UI and other workers.
        let offers = session
            .transactions()
            .iter()
            .filter_map(|transaction| {
                transaction.offer.as_ref().and_then(|text| {
                    transaction.bundle.name().ok().map(|name| {
                        (
                            name,
                            text.clone(),
                            transaction.broadcast
                                == dg_xch_wallet::storage::BroadcastStatus::Offered
                                && !transaction.inputs_spent,
                        )
                    })
                })
            })
            .collect();
        let snapshot = session.snapshot();
        update(&state, |state| {
            state.offers.insert(id.clone(), offers);
            if let Some(account) = state
                .accounts
                .iter_mut()
                .find(|account| account.account.id == id)
            {
                account.snapshot = Some(snapshot);
                account.error = result.err().map(|error| error.to_string());
                account.updated = Some(Instant::now());
            }
        });
    }
}

fn plot_summary(classic: usize, pos2: u64, gigahorse: Option<&GigahorseStatus>) -> String {
    let mut summary = format!("Plots loaded: {classic} classic PoS1, {pos2} PoS2");
    if let Some(gh) = gigahorse
        && (gh.loaded_plots > 0 || gh.results.signage_points > 0)
    {
        let results = &gh.results;
        let backend = match gh.backend {
            GigahorseBackend::Auto => "Auto",
            GigahorseBackend::Cpu => "CPU",
            GigahorseBackend::Cuda => "CUDA",
            GigahorseBackend::Vulkan => "Vulkan",
        };
        let _ = write!(
            summary,
            "\nGigahorse ({backend}) · {} plots loaded",
            gh.loaded_plots
        );
        if !gh.plots_by_compression.is_empty() {
            let levels = gh
                .plots_by_compression
                .iter()
                .map(|(level, count)| format!("C{level}: {count}"))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = write!(summary, " ({levels})");
        }
        if results.signage_points > 0 {
            let _ = write!(
                summary,
                "\n{} of {} plots passed the filter across {} signage points (last {} ms)\
                 \nProofs: {} found, {} forwarded, {} phased out\
                 \nBlock proofs declared: {}\
                 \nPool partials: {} submitted, {} accepted, {} failed\
                 \n{} plot errors, {} signage timeouts",
                results.plots_passing_filter,
                results.plots_checked,
                results.signage_points,
                results.last_signage_ms,
                results.proofs_found,
                results.proofs_forwarded,
                results.proofs_phased_out,
                results.block_proofs_declared,
                results.pool_partials_submitted,
                results.pool_partials_accepted,
                results.pool_partials_failed,
                results.plot_errors,
                results.signage_timeouts,
            );
        }
    }
    summary
}

async fn command_worker(
    paths: AppPaths,
    configuration: watch::Sender<Settings>,
    mut commands: mpsc::Receiver<Command>,
    state: Arc<Mutex<State>>,
    cancelled: Arc<AtomicBool>,
) {
    let mut wallets: HashMap<String, (mpsc::Sender<WalletCommand>, JoinHandle<()>)> =
        HashMap::new();
    let mut farming_keys = HashMap::new();
    let mut payout_keys: HashMap<String, PayoutKey> = HashMap::new();
    let mut plot_queue = VecDeque::new();
    let mut farmer: Option<FarmerService> = None;
    let mut plot: Option<JoinHandle<()>> = None;
    let mut inventory: Option<JoinHandle<()>> = None;
    let mut tick = tokio::time::interval(Duration::from_secs(2));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if plot.as_ref().is_some_and(|job| job.is_finished())
            && let Some(job) = plot.take()
        {
            let outcome = job.await;
            update(&state, |state| {
                state.plot_active = false;
                if let Err(error) = outcome {
                    state.plot_job = Some(format!("Job stopped: {error}"));
                }
                if let Some(job) = &state.plot_job {
                    state.plot_history.push(job.clone());
                }
                if state.plot_history.len() > 100 {
                    state.plot_history.remove(0);
                }
            });
        }
        let command = if plot.is_none() && !plot_queue.is_empty() {
            // Process pending commands before starting another plot.
            match commands.try_recv() {
                Ok(command) => command,
                Err(mpsc::error::TryRecvError::Disconnected) => break,
                Err(mpsc::error::TryRecvError::Empty) => {
                    let Some(command) = plot_queue.pop_front() else {
                        continue;
                    };
                    update(&state, |state| state.plot_queued = plot_queue.len());
                    command
                }
            }
        } else {
            tokio::select! {
                command = commands.recv() => match command { Some(command) => command, None => break },
                _ = tick.tick() => {
                    if let Some(error) = farmer.as_mut().and_then(FarmerService::failure) {
                        if let Some(service) = farmer.take() { service.stop().await; }
                        update(&state, |state| {
                            state.farmer_running = false;
                            state.farmer_stats.clear();
                            state.pool_settings.clear();
                            state.notice = error;
                            state.notice_error = true;
                        });
                    }
                    if let Some(service) = &farmer {
                        let (index, challenge, age) = {
                            let recent = service.state.most_recent_sp.read().await;
                            (recent.index, recent.hash, recent.timestamp.elapsed().as_secs())
                        };
                        let plots = plot_summary(
                            service.classic_plot_count().await,
                            service.pos2_status().loaded_plots,
                            service.gigahorse_status().await.as_ref(),
                        );
                        let summary = format!(
                            "Signage point: {index}\nChallenge: {challenge}\nLast point: {age} seconds ago\n{plots}"
                        );
                        update(&state, |state| state.farmer_stats = summary);
                    }
                    continue;
                }
            }
        };
        let settings = configuration.borrow().clone();
        let importing = matches!(&command, Command::Import { .. });
        update(&state, |state| {
            state.notice = "Working…".into();
            state.notice_error = false;
        });
        let result: Result<(), Error> = async {
            match command {
                Command::BatchPlots(jobs) => {
                    if jobs.is_empty() || plot_queue.len() + jobs.len() > 100 { return Err(Error::other("Choose a batch that fits the 100-plot queue")); }
                    if !jobs.iter().all(|job| matches!(job, Command::Plot { output, .. } if output.is_dir())) { return Err(Error::other("Choose an existing output directory")); }
                    plot_queue.extend(jobs);
                    update(&state, |state| { state.plot_queued = plot_queue.len(); state.notice = format!("{} plots queued", plot_queue.len()); });
                },
                Command::PayoutAddress { id, index } => {
                    if index >= 100_000 { return Err(Error::other("Derivation index must be below 100000")); }
                    let key = payout_keys.get(&id).ok_or_else(|| Error::other("Unlock the selected wallet first"))?;
                    let address = key.address(index, settings.constants()?.bech32_prefix)?;
                    update(&state, |state| { state.payout_address = Some((id, index, address)); state.notice = "Payout address loaded. Save settings to use it.".into(); });
                },
                Command::PlottingKeys { id, password } => {
                    update(&state, |state| state.plotting_keys = None);
                    let account = Account::load(&paths.accounts(), &id)?;
                    if account.network != settings.network { return Err(Error::other("account belongs to another network")); }
                    if (account.version == 1) != settings.constants()?.signature_profile.is_bls() { return Err(Error::other("account signature profile mismatch")); }
                    let keys = account_farming_keys(&account, password, &farming_keys).await?;
                    let (farmer, pool) = keys.plotting_keys();
                    update(&state, |state| { state.plotting_keys = Some((id, farmer, pool)); state.notice = "Public plotting keys loaded. No node connection or wallet sync is needed.".into(); });
                },
                Command::Import { name, mnemonic, password } => {
                    if state.lock().unwrap_or_else(|error| error.into_inner()).accounts.len() >= 64 { return Err(Error::other("account limit reached")); }
                    let profile = settings.constants()?.signature_profile;
                    let account = tokio::task::spawn_blocking(move || Account::import_for_profile(name, settings.network, &mnemonic, &password, profile)).await.map_err(Error::other)??;
                    account.save_new(&paths.accounts())?;
                    update(&state, |state| { state.import_result = Some(Ok(account.id.clone())); state.accounts.push(AccountView { account, unlocked: false, snapshot: None, error: None, updated: None }); state.notice = "Wallet created and encrypted. Unlock it to track its balance.".into(); });
                },
                Command::Unlock { id, password } => {
                    if wallets.contains_key(&id) { return Err(Error::other("wallet is already unlocked")); }
                    let account = Account::load(&paths.accounts(), &id)?;
                    if account.network != settings.network { return Err(Error::other("account belongs to another network")); }
                    let genesis = settings.trusted_genesis()?;
                    let profile = settings.constants()?.signature_profile;
                    let secret = tokio::task::spawn_blocking(move || account.unlock_for_profile(&password, profile)).await.map_err(Error::other)??;
                    let payout_key = PayoutKey::from_secret(&secret)?;
                    let keys = FarmingKeys::from_secret(&secret)?;
                    let session = WalletSession::new_with_secret_and_mode(secret, settings.client()?, Arc::new(settings.constants()?), genesis, paths.database(&id, genesis), settings.wallet_sync_mode).await?;
                    let (sender, receiver) = mpsc::channel(4);
                    let snapshot = session.snapshot();
                    update(&state, |state| if let Some(account) = state.accounts.iter_mut().find(|account| account.account.id == id) { account.unlocked = true; account.snapshot = Some(snapshot); account.error = None; });
                    let worker = tokio::spawn(wallet_worker(id.clone(), session, receiver, state.clone(), settings.poll_seconds));
                    payout_keys.insert(id.clone(), payout_key);
                    farming_keys.insert(id.clone(), keys);
                    wallets.insert(id, (sender, worker));
                    update(&state, |state| state.notice = "Wallet unlocked. Balance tracking is running in the background.".into());
                },
                Command::Lock(id) => {
                    payout_keys.remove(&id);
                    farming_keys.remove(&id);
                    if let Some((_, handle)) = wallets.remove(&id) { handle.abort(); let _ = handle.await; }
                    update(&state, |state| if let Some(account) = state.accounts.iter_mut().find(|account| account.account.id == id) { account.unlocked = false; account.snapshot = None; account.error = None; });
                    update(&state, |state| state.notice = "Wallet locked. An already-running farmer keeps its separate farming keys until stopped.".into());
                },
                Command::Send { id, address, amount, fee } => {
                    let destination = dg_xch_keys::decode_puzzle_hash(&address)?;
                    if dg_xch_keys::encode_puzzle_hash(&destination, settings.constants()?.bech32_prefix)? != address.to_lowercase() { return Err(Error::other("destination belongs to another network")); }
                    wallets.get(&id).ok_or_else(|| Error::other("wallet is locked"))?.0.try_send(WalletCommand::Send { destination, amount, fee }).map_err(Error::other)?;
                    update(&state, |state| state.notice = "Transaction queued for revalidation and signing.".into());
                },
                Command::WatchCat { id, asset_id } => {
                    wallets.get(&id).ok_or_else(|| Error::other("wallet is locked"))?.0.try_send(WalletCommand::WatchCat(asset_id)).map_err(Error::other)?;
                },
                Command::Offer { id, genesis, action, fee } => {
                    if settings.trusted_genesis()? != genesis { return Err(Error::other("network changed; review the offer again")); }
                    wallets.get(&id).ok_or_else(|| Error::other("wallet is locked"))?.0.try_send(WalletCommand::Offer { action, fee }).map_err(Error::other)?;
                    update(&state, |state| state.notice = "Offer operation queued for validation and signing.".into());
                }
                Command::Asset { id, genesis, action, fee } => {
                    if genesis != settings.trusted_genesis()? { return Err(Error::other("network changed since you reviewed this asset transaction")); }
                    wallets.get(&id).ok_or_else(|| Error::other("wallet is locked"))?.0.try_send(WalletCommand::Asset { action, fee }).map_err(Error::other)?;
                    update(&state, |state| state.notice = "Asset transaction queued for fresh synchronization, validation and signing.".into());
                },
                Command::Settings(mut settings) => {
                    settings.normalize_network()?;
                    let mut appearance_only = configuration.borrow().clone();
                    appearance_only.theme = settings.theme;
                    if appearance_only == settings {
                        paths.save(&settings)?;
                        configuration.send(settings.clone()).map_err(Error::other)?;
                        update(&state, |state| { state.settings = Some(settings); state.notice = "Appearance saved.".into(); });
                        return Ok(());
                    }
                    let mut payout_only = appearance_only.clone();
                    payout_only.farmer_payout_address = settings.farmer_payout_address.clone();
                    if payout_only == settings && farmer.is_none() {
                        if !settings.farmer_payout_address.trim().is_empty() {
                            let hash = dg_xch_keys::decode_puzzle_hash(&settings.farmer_payout_address)?;
                            if dg_xch_keys::encode_puzzle_hash(&hash, settings.constants()?.bech32_prefix)? != settings.farmer_payout_address.to_lowercase() { return Err(Error::other("payout address belongs to another network")); }
                        }
                        paths.save(&settings)?;
                        configuration.send(settings.clone()).map_err(Error::other)?;
                        update(&state, |state| { state.settings = Some(settings); state.notice = "Payout address saved.".into(); });
                        return Ok(());
                    }
                    if !wallets.is_empty() || farmer.is_some() || plot.is_some() || !plot_queue.is_empty() { return Err(Error::other("lock wallets, stop farming and finish or cancel plotting before changing connection settings")); }
                    paths.save(&settings)?;
                    configuration.send(settings.clone()).map_err(Error::other)?;
                    let chain_profile = dg_xch_core::branding::consensus_label(&settings.constants()?);
                    update(&state, |state| { state.chain_profile = Some(chain_profile); state.settings = Some(settings); });
                    update(&state, |state| { state.node = None; state.node_updated = None; state.plotting_keys = None; state.notice = "Settings saved.".into(); });
                },
                Command::StartFarmer => {
                    if farmer.is_some() { return Err(Error::other("farmer is already running")); }
                    let config: Config<()> = Config::try_from(PathBuf::from(&settings.farmer_config).as_path())?;
                    if config.selected_network != settings.network || config.constants()? != settings.constants()? { return Err(Error::other("farmer and desktop consensus settings differ")); }
                    farmer = Some(FarmerService::start(config).await?);
                    update(&state, |state| { state.farmer_running = true; state.notice = "Farmer started; waiting for full-node signage points.".into(); });
                },
                Command::StartAccountFarmer { id, password } => {
                    if farmer.is_some() { return Err(Error::other("farmer is already running")); }
                    let account = Account::load(&paths.accounts(), &id)?;
                    if account.network != settings.network { return Err(Error::other("farming account belongs to another network")); }
                    if (account.version == 1) != settings.constants()?.signature_profile.is_bls() { return Err(Error::other("account signature profile mismatch")); }
                    let keys = account_farming_keys(&account, password, &farming_keys).await?;
                    if settings.farmer_payout_address.trim().is_empty() { return Err(Error::other("Set a farmer payout address in Settings before starting the farmer.")); }
                    let constants = settings.constants()?;
                    let payout = dg_xch_keys::decode_puzzle_hash(&settings.farmer_payout_address)?;
                    if dg_xch_keys::encode_puzzle_hash(&payout, constants.bech32_prefix)? != settings.farmer_payout_address.to_lowercase() { return Err(Error::other("farmer payout address belongs to another network")); }
                    let mut config: Config<()> = Config { selected_network: settings.network, ..Default::default() };
                    if !settings.chain_definition_path.is_empty() {
                        config.chain_definition = Some(serde_json::from_reader(std::fs::File::open(settings.chain_definition_path)?).map_err(Error::other)?);
                    }
                    config.fullnode_ws_host = settings.farmer_ws_host;
                    config.fullnode_ws_port = settings.farmer_ws_port;
                    config.fullnode_rpc_host = settings.node_host;
                    config.fullnode_rpc_port = settings.node_port;
                    config.ssl_root_path = if settings.farmer_ssl_root.is_empty() { None } else { Some(settings.farmer_ssl_root) };
                    config.payout_address = settings.farmer_payout_address;
                    match keys {
                        FarmingKeys::Bls(farmer, pool) => config.farmer_info.push(dg_xch_farmer::farmer::config::FarmingInfo {
                            farmer_secret_key: farmer.to_bytes().into(), pool_secret_key: Some(pool.to_bytes().into()), ..Default::default()
                        }),
                        #[cfg(feature = "falcon")]
                        FarmingKeys::Falcon(keys) => config.runtime_falcon_keys = Some(keys),
                    }
                    config.harvester_configs.plot_directories = settings.plot_directories.iter().map(|path| path.to_string_lossy().into_owned()).collect();
                    farmer = Some(FarmerService::start(config).await?);
                    update(&state, |state| { state.farmer_running = true; state.notice = "Account farmer started. Derived farming keys are not written to disk.".into(); });
                },
                Command::StopFarmer => {
                    if let Some(service) = farmer.take() { service.stop().await; }
                    update(&state, |state| { state.farmer_running = false; state.pool_settings.clear(); state.farmer_stats.clear(); state.notice = "Farmer stopped.".into(); });
                },
                Command::LoadPools => {
                    let service = farmer.as_ref().ok_or_else(|| Error::other("start your configured farmer first"))?;
                    let pools = service.pool_settings().await?;
                    update(&state, |state| {
                        state.notice = if pools.is_empty() { "No pool accounts configured. Select a farmer configuration containing your pool and owner/authentication keys.".into() } else { "Current settings loaded from the pools. No values were changed.".into() };
                        state.pool_settings = pools;
                    });
                },
                Command::UpdatePool { expected, payout, difficulty } => {
                    let service = farmer.as_ref().ok_or_else(|| Error::other("farmer is stopped"))?;
                    let current = service.update_pool_settings(&expected, &payout, difficulty).await?;
                    update(&state, |state| {
                        state.pool_settings.retain(|pool| pool.config.launcher_id != current.config.launcher_id);
                        state.pool_settings.push(current);
                        state.notice = "Pool changes accepted; current values reloaded from the pool.".into();
                    });
                },
                Command::Plot { request, output, limits, gpu } => {
                    let profile = settings.constants()?.signature_profile;
                    if !output.is_dir() { return Err(Error::other("choose an existing output directory")); }
                    if plot.is_some() {
                        if plot_queue.len() >= 100 { return Err(Error::other("Plot queue is full (100 pending plots)")); }
                        plot_queue.push_back(Command::Plot { request, output, limits, gpu });
                        update(&state, |state| { state.plot_queued = plot_queue.len(); state.notice = format!("Plot queued. {} waiting.", plot_queue.len()); });
                        return Ok(());
                    }
                    let started = time::OffsetDateTime::now_utc();
                    let staging = tempfile::Builder::new().prefix(".dgx-plot-").tempdir_in(&output)?;
                    let grouped = settings.constants()?.uses_chia_hf2();
                    let output = staging.path().join(if grouped {"plot.gplot"} else {"plot.partial"});
                    cancelled.store(false, Ordering::Release);
                    let cancelled = cancelled.clone();
                    let state = state.clone();
                    update(&state, |state| state.plot_job = Some("Selecting plotting backend".into()));
                    let (selection, job_label) = resolve_execution(&settings, gpu, &cancelled).await?;
                    update(&state, |state| state.plot_active = true);
                    if selection.as_ref().is_some_and(|selection| selection.backend == SelectedGpuBackend::Cuda) {
                        use std::ffi::OsString;
                        let mut args: Vec<OsString> = vec!["--output".into(), output.clone().into_os_string(), "--farmer-key".into(), hex::encode(request.farmer_public_key).into(),
                            "--k".into(), request.k.to_string().into(), "--strength".into(), request.strength.to_string().into(),
                            "--index".into(), request.index.to_string().into(), "--meta-group".into(), request.meta_group.to_string().into(),
                            "--memory-mib".into(), (limits.memory_bytes / 1024 / 1024).to_string().into(), "--max-work".into(), limits.max_work.to_string().into()];
                        // The helper can size k28 strength-2 tables after selecting the CUDA device.
                        if request.k != 28 || request.strength != 2 {
                            args.extend(["--max-entries".into(), limits.max_entries.to_string().into()]);
                        }
                        match request.pool {
                            dg_xch_plotter::PoolBinding::Contract(hash) => args.extend(["--contract".into(), hex::encode(hash).into()]),
                            dg_xch_plotter::PoolBinding::PublicKey(key) => args.extend(["--pool-key".into(), hex::encode(key).into()]),
                        }
                        if request.testnet { args.push("--testnet".into()); }
                        if !profile.is_bls() { args.push("--falcon".into()); }
                        update(&state, |state| state.plot_job = Some(format!("Running {job_label}")));
                        plot = Some(tokio::spawn(async move {
                            let result = run_cuda(&settings, args, &cancelled, Duration::from_secs(3600)).await;
                            let result = result.and_then(|_| {
                                let info = dg_xch_plotter::inspect(&output)?;
                                publish_plot(staging, &info, started).map(|path| format!("complete: {} ({} bytes)", path.display(), info.file_bytes))
                            });
                            update(&state, |state| state.plot_job = Some(format!("{job_label}: {}", result.unwrap_or_else(|error| format!("GPU job stopped: {error}")))));
                        }));
                        return Ok(());
                    }
                    update(&state, |state| state.plot_job = Some(format!("Running {job_label}")));
                    plot = Some(tokio::task::spawn_blocking(move || {
                        let result = if let Some(selection) = selection {
                            dg_xch_plotter::vulkan::create_for_profile(&request, profile, &output, limits, &cancelled, selection.device.ordinal)
                        } else {
                            dg_xch_plotter::create_for_profile(&request, profile, &output, limits, &cancelled)
                        };
                        update(&state, |state| state.plot_job = Some(match result {
                            Ok(info) => match publish_plot(staging, &info, started) {
                                Ok(path) => format!("{job_label}: complete: {} ({} bytes)", path.display(), info.file_bytes),
                                Err(error) => format!("{job_label}: stopped: {error}"),
                            },
                            Err(error) => format!("{job_label}: stopped: {error}"),
                        }));
                    }));
                },
                Command::CancelPlot => { plot_queue.clear(); update(&state, |state| state.plot_queued = 0); cancelled.store(true, Ordering::Release); update(&state, |state| state.notice = "Queue cleared. The active job will stop at its next cancellation checkpoint.".into()); },
                Command::ProvePlot { path, challenge, testnet, gpu, memory_bytes, max_work } => {
                    if plot.as_ref().is_some_and(|job| !job.is_finished()) { return Err(Error::other("a plot job is already running")); }
                    let info = dg_xch_plotter::inspect(&path)?;
                    let proof_limits = PlotLimits { memory_bytes, max_work, max_entries: 256usize << (info.k / 2) };
                    cancelled.store(false, Ordering::Release);
                    let cancelled = cancelled.clone();
                    let state = state.clone();
                    update(&state, |state| state.plot_job = Some("Selecting development proof-check backend".into()));
                    let (selection, job_label) = resolve_execution(&settings, gpu, &cancelled).await?;
                    update(&state, |state| { state.plot_active = true; state.plot_job = Some(format!("{job_label}: reading challenge fragments and reconstructing candidate proofs")); });
                    if selection.as_ref().is_some_and(|selection| selection.backend == SelectedGpuBackend::Cuda) {
                        let mut args = vec!["--prove-plot".into(), path.into_os_string(), "--challenge".into(), hex::encode(challenge).into(),
                            "--memory-mib".into(), (memory_bytes / 1024 / 1024).to_string().into(),
                            "--max-entries".into(), proof_limits.max_entries.to_string().into(), "--max-work".into(), max_work.to_string().into()];
                        if testnet { args.push("--testnet".into()); }
                        plot = Some(tokio::spawn(async move {
                            let result = run_cuda(&settings, args, &cancelled, Duration::from_secs(3600)).await;
                            update(&state, |state| state.plot_job = Some(format!("{job_label}: {}", result.unwrap_or_else(|error| format!("GPU proof check stopped: {error}")))));
                        }));
                    } else {
                        plot = Some(tokio::task::spawn_blocking(move || {
                            let result = (|| {
                                let mut harvester = dg_xch_farmer::harvesters::pos2::DiskHarvester::open(&path, testnet, proof_limits, &cancelled)?;
                                let limits = dg_xch_pos2::chainer::SearchLimits { max_hashes: 100_000_000, max_results: 1024 };
                                let proofs = if let Some(selection) = selection {
                                    let mut engine = dg_xch_pos2::vulkan::Hasher::for_params(harvester.params(), selection.device.ordinal)?;
                                    harvester.challenge_with_engine(challenge, limits, &cancelled, &mut engine)?
                                } else {
                                    harvester.challenge(challenge, limits, &cancelled)?
                                };
                                Ok::<_, Error>(format!("{} independently validated candidate proofs from stored fragments; not submitted to the network.", proofs.len()))
                            })();
                            update(&state, |state| state.plot_job = Some(format!("{job_label}: {}", result.unwrap_or_else(|error| error.to_string()))));
                        }));
                    }
                },
                Command::ScanPlots => {
                    if inventory.as_ref().is_some_and(|job| !job.is_finished()) { return Err(Error::other("plot scan is already running")); }
                    let state = state.clone();
                    inventory = Some(tokio::task::spawn_blocking(move || {
                        let mut plots = Vec::new();
                        for directory in settings.plot_directories {
                            match std::fs::read_dir(&directory) {
                                Ok(entries) => for entry in entries.flatten().take(100_000) {
                                    let path = entry.path();
                                    if !matches!(path.extension().and_then(|value| value.to_str()), Some("plot" | "gplot")) && !dg_xch_plotter::packed::destination(&path) { continue; }
                                    let description = match dg_xch_plotter::inspect(&path) {
                                        Ok(info) => format!("PoS2 · k{} · strength {} · {} bytes", info.k, info.strength, info.file_bytes),
                                        Err(_) => "Legacy plot or invalid PoS2 header; farmer validates legacy plots on load".into(),
                                    };
                                    plots.push((path, description));
                                },
                                Err(error) => plots.push((directory, format!("Directory error: {error}"))),
                            }
                        }
                        update(&state, |state| { state.notice = format!("Plot scan finished: {} entries. Directory errors, if any, appear in the inventory.", plots.len()); state.notice_error = false; state.inventory = plots; });
                    }));
                },
            }
            Ok(())
        }.await;
        if let Err(error) = result {
            update(&state, |state| {
                state.notice = error.to_string();
                state.notice_error = true;
                if importing {
                    state.import_result = Some(Err(state.notice.clone()));
                }
            });
        } else {
            update(&state, |state| {
                if state.notice == "Working…" {
                    state.notice =
                        "Request accepted. Check the job status below for progress.".into();
                }
            });
        }
    }
    cancelled.store(true, Ordering::Release);
    for (_, (_, handle)) in wallets {
        handle.abort();
    }
    if let Some(service) = farmer {
        service.stop().await;
    }
}

#[derive(Clone)]
enum FarmingKeys {
    Bls(blst::min_pk::SecretKey, blst::min_pk::SecretKey),
    #[cfg(feature = "falcon")]
    Falcon(Arc<dg_xch_core::signatures::falcon_keys::FalconKeyring>),
}
impl FarmingKeys {
    fn from_secret(secret: &AccountSecret) -> Result<Self, Error> {
        match secret {
            AccountSecret::Bls(secret) => Ok(Self::Bls(
                dg_xch_keys::master_sk_to_farmer_sk(secret)?,
                dg_xch_keys::master_sk_to_pool_sk(secret)?,
            )),
            #[cfg(feature = "falcon")]
            AccountSecret::Falcon(seed) => {
                use dg_xch_core::signatures::{
                    falcon::FalconSigner,
                    falcon_keys::{FalconKeyring, FalconPlotKeyPair},
                };
                Ok(Self::Falcon(Arc::new(FalconKeyring {
                    plots: vec![FalconPlotKeyPair {
                        plot: Arc::new(
                            FalconSigner::from_seed(seed, 1, 0, false).map_err(Error::other)?,
                        ),
                        pool: Arc::new(
                            FalconSigner::from_seed(seed, 2, 0, false).map_err(Error::other)?,
                        ),
                    }],
                    wallet: Arc::new(
                        FalconSigner::from_seed(seed, 0, 0, false).map_err(Error::other)?,
                    ),
                })))
            }
        }
    }
    fn plotting_keys(&self) -> (String, String) {
        match self {
            Self::Bls(farmer, pool) => (
                hex::encode(farmer.sk_to_pk().to_bytes()),
                hex::encode(pool.sk_to_pk().to_bytes()),
            ),
            #[cfg(feature = "falcon")]
            Self::Falcon(keys) => {
                use dg_xch_core::signatures::{SignatureSigner, falcon_block::public_key_id};
                (
                    hex::encode(public_key_id(&keys.plots[0].plot.public_key())),
                    hex::encode(public_key_id(&keys.plots[0].pool.public_key())),
                )
            }
        }
    }
}
enum PayoutKey {
    Bls(blst::min_pk::PublicKey),
    #[cfg(feature = "falcon")]
    Falcon(Zeroizing<[u8; 64]>),
}
impl PayoutKey {
    fn from_secret(secret: &AccountSecret) -> Result<Self, Error> {
        match secret {
            AccountSecret::Bls(secret) => Ok(Self::Bls(
                dg_xch_keys::master_sk_to_wallet_sk_unhardened_intermediate(secret)?.sk_to_pk(),
            )),
            #[cfg(feature = "falcon")]
            AccountSecret::Falcon(seed) => Ok(Self::Falcon(seed.clone())),
        }
    }
    fn address(&self, index: u32, prefix: &str) -> Result<String, Error> {
        match self {
            Self::Bls(key) => payout_address(key, index, prefix),
            #[cfg(feature = "falcon")]
            Self::Falcon(seed) => {
                use dg_xch_core::signatures::{SignatureSigner, falcon::FalconSigner};
                let key = FalconSigner::from_seed(seed, 0, index, false).map_err(Error::other)?;
                dg_xch_keys::encode_puzzle_hash(
                    &dg_xch_wallet::falcon::puzzle(&key.public_key()).tree_hash(),
                    prefix,
                )
            }
        }
    }
}

fn payout_address(
    key: &blst::min_pk::PublicKey,
    index: u32,
    prefix: &str,
) -> Result<String, Error> {
    let key = dg_xch_keys::derive_child_pk_unhardened(key, index)?;
    let hash = dg_xch_puzzles::p2_delegated_puzzle_or_hidden_puzzle::puzzle_hash_for_pk(
        key.to_bytes().into(),
    )?;
    dg_xch_keys::encode_puzzle_hash(&hash, prefix)
}

async fn account_farming_keys(
    account: &Account,
    password: Zeroizing<String>,
    unlocked: &HashMap<String, FarmingKeys>,
) -> Result<FarmingKeys, Error> {
    if let Some(keys) = unlocked.get(&account.id) {
        return Ok(keys.clone());
    }
    let account = account.clone();
    tokio::task::spawn_blocking(move || {
        let profile = if account.version == 1 {
            dg_xch_core::signatures::SignatureProfile::Bls12381Aug
        } else {
            dg_xch_core::signatures::SignatureProfile::FnDsa512V2
        };
        let secret = account.unlock_for_profile(&password, profile)?;
        FarmingKeys::from_secret(&secret)
    })
    .await
    .map_err(Error::other)?
}

async fn resolve_execution(
    settings: &Settings,
    gpu: bool,
    cancelled: &AtomicBool,
) -> Result<(Option<GpuSelection>, String), Error> {
    if !gpu {
        return Ok((None, "native Rust CPU".into()));
    }
    let preference = match settings.gpu_backend {
        GpuBackend::Auto => GpuPreference::Auto,
        GpuBackend::Cuda => GpuPreference::Cuda(settings.cuda_device),
        GpuBackend::Vulkan => GpuPreference::Vulkan(settings.vulkan_device),
    };
    let mut cuda_note = String::new();
    let cuda = if preference == GpuPreference::Auto || matches!(preference, GpuPreference::Cuda(_))
    {
        let probe = run_cuda(
            settings,
            vec!["--probe-device".into()],
            cancelled,
            Duration::from_secs(5),
        )
        .await
        .and_then(|output| parse_cuda_probe(&output, settings.cuda_device));
        match probe {
            Ok(device) => Some(device),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => return Err(error),
            Err(error) if preference == GpuPreference::Auto => {
                cuda_note = format!(
                    "; CUDA unavailable: {}",
                    error.to_string().chars().take(256).collect::<String>()
                );
                None
            }
            Err(error) => return Err(error),
        }
    } else {
        None
    };
    let vulkan = if cuda.is_some() {
        Vec::new()
    } else {
        tokio::task::spawn_blocking(|| {
            dg_xch_pos2::vulkan::adapters()
                .into_iter()
                .map(|device| GpuDevice {
                    ordinal: device.ordinal,
                    vendor: device.vendor,
                    name: device.name,
                })
                .collect::<Vec<_>>()
        })
        .await
        .map_err(Error::other)?
    };
    let selection = select_gpu(preference, cuda.as_ref(), &vulkan)
        .map_err(|error| Error::other(format!("{error}{cuda_note}")))?;
    let backend = match selection.backend {
        SelectedGpuBackend::Cuda => "native Rust CUDA",
        SelectedGpuBackend::Vulkan => "Vulkan",
    };
    let automatic = if preference == GpuPreference::Auto {
        "Auto (vendor preference, not a benchmark): "
    } else {
        ""
    };
    let label = format!(
        "{automatic}{backend} #{} {} (vendor {:#06x}){cuda_note}",
        selection.device.ordinal, selection.device.name, selection.device.vendor,
    );
    Ok((Some(selection), label))
}

async fn run_cuda(
    settings: &Settings,
    mut args: Vec<std::ffi::OsString>,
    cancelled: &AtomicBool,
    timeout: Duration,
) -> Result<String, Error> {
    use tokio::io::AsyncReadExt;
    let executable = PathBuf::from(&settings.cuda_executable);
    if !executable.is_absolute() || !executable.is_file() {
        return Err(Error::other(
            "set an absolute path to the trusted cuda-oxide executable in Preferences",
        ));
    }
    args.extend(["--device".into(), settings.cuda_device.to_string().into()]);
    let mut child = tokio::process::Command::new(executable)
        .args(args)
        .kill_on_drop(true)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::other("missing GPU stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| Error::other("missing GPU stderr"))?;
    async fn bounded(reader: impl tokio::io::AsyncRead + Unpin) -> Result<Vec<u8>, Error> {
        let mut bytes = Vec::new();
        reader.take(65_537).read_to_end(&mut bytes).await?;
        if bytes.len() > 65_536 {
            return Err(Error::other("GPU process output limit exceeded"));
        }
        Ok(bytes)
    }
    let execution = async {
        let (status, stdout, stderr) =
            tokio::try_join!(child.wait(), bounded(stdout), bounded(stderr))?;
        if !status.success() {
            return Err(Error::other(format!(
                "GPU process {status}: {}",
                String::from_utf8_lossy(&stderr)
            )));
        }
        let output = String::from_utf8_lossy(&stdout).into_owned();
        Ok(if output.trim().is_empty() {
            "GPU job complete; no candidate proofs for this challenge.".into()
        } else {
            output
        })
    };
    tokio::select! {
        result = execution => result,
        _ = async { while !cancelled.load(Ordering::Acquire) { tokio::time::sleep(Duration::from_millis(100)).await; } } => Err(Error::new(std::io::ErrorKind::Interrupted, "GPU job cancelled")),
        _ = tokio::time::sleep(timeout) => Err(Error::new(std::io::ErrorKind::TimedOut, "GPU process timed out")),
    }
}

fn publish_plot(
    staging: tempfile::TempDir,
    info: &dg_xch_plotter::PlotInfo,
    started: time::OffsetDateTime,
) -> Result<PathBuf, Error> {
    let directory = staging
        .path()
        .parent()
        .ok_or_else(|| Error::other("plot staging directory has no parent"))?;
    let filename = if let Some(group) = info.group_id {
        format!("plot-k{}-{}.gplot", info.k, hex::encode(group))
    } else {
        format!(
            "plot-k{}-{:04}-{:02}-{:02}-{:02}-{:02}-{}.plot",
            info.k,
            started.year(),
            u8::from(started.month()),
            started.day(),
            started.hour(),
            started.minute(),
            hex::encode(info.plot_id)
        )
    };
    let destination = directory.join(filename);
    let staged_name = if info.group_id.is_some() {
        "plot.gplot"
    } else {
        "plot.partial"
    };
    let mut temporary = tempfile::TempPath::try_from_path(staging.path().join(staged_name))?;
    temporary.disable_cleanup(true);
    if let Err(error) = temporary.persist_noclobber(&destination) {
        let recovery = staging.keep();
        return Err(Error::new(
            error.error.kind(),
            format!(
                "could not publish plot: {error}; completed plot retained at {}",
                recovery.join(staged_name).display()
            ),
        ));
    }
    Ok(destination)
}

#[cfg(test)]
mod tests {
    #[test]
    fn plot_summary_distinguishes_live_counts_from_cumulative_results() {
        let mut gh = GigahorseStatus {
            backend: GigahorseBackend::Cuda,
            device: 0,
            loaded_plots: 0,
            file_bytes: 0,
            developer_fee: 0,
            plots_by_compression: Default::default(),
            results: Default::default(),
        };
        assert_eq!(plot_summary(2, 3, None), plot_summary(2, 3, Some(&gh)));
        gh.loaded_plots = 5;
        gh.plots_by_compression = [(33, 4), (29, 1)].into();
        let loaded = plot_summary(2, 3, Some(&gh));
        assert!(loaded.contains("2 classic PoS1, 3 PoS2"));
        assert!(loaded.contains("Gigahorse (CUDA) · 5 plots loaded (C29: 1, C33: 4)"));
        assert!(!loaded.contains("Proofs:"));
        gh.loaded_plots = 0;
        gh.plots_by_compression.clear();
        gh.results.signage_points = 1;
        gh.results.proofs_found = 2;
        gh.results.proofs_forwarded = 1;
        gh.results.proofs_phased_out = 3;
        let results = plot_summary(2, 3, Some(&gh));
        assert!(results.contains("Gigahorse (CUDA) · 0 plots loaded"));
        assert!(results.contains("Proofs: 2 found, 1 forwarded, 3 phased out"));
    }

    #[test]
    fn ui_snapshots_share_large_payloads_and_refresh_after_commands_or_expiry() {
        let directory = tempfile::tempdir().unwrap();
        let paths = AppPaths {
            config: directory.path().join("config"),
            data: directory.path().join("data"),
        };
        let backend = Backend::for_smoke_test(paths, Settings::default()).unwrap();
        super::update(&backend.state, |state| {
            state.inventory = vec![("/plots/test.plot".into(), "plot".into()); 10_000];
        });
        let (first, first_refresh) = backend.ui_snapshot();
        assert_eq!(first_refresh, super::SNAPSHOT_INTERVAL);
        for _ in 0..100 {
            let (same, remaining) = backend.ui_snapshot();
            assert!(Arc::ptr_eq(&first, &same));
            assert!(remaining <= first_refresh);
        }
        super::update(&backend.state, |state| state.inventory.clear());
        assert_eq!(first.inventory.len(), 10_000);
        assert!(backend.snapshot().inventory.is_empty());

        backend.snapshot_cache.lock().unwrap().as_mut().unwrap().0 =
            Instant::now() - super::SNAPSHOT_INTERVAL;
        let (refreshed, _) = backend.ui_snapshot();
        assert!(!Arc::ptr_eq(&first, &refreshed));
        assert!(refreshed.inventory.is_empty());

        backend.command(Command::CancelPlot);
        assert!(!Arc::ptr_eq(&refreshed, &backend.ui_snapshot().0));
    }

    #[test]
    fn payout_public_derivation_matches_wallet_addresses() {
        let phrase = bip39::Mnemonic::from_entropy(&[23; 32])
            .unwrap()
            .to_string();
        let secret = dg_xch_keys::key_from_mnemonic_str(&phrase).unwrap();
        let public = dg_xch_keys::master_sk_to_wallet_sk_unhardened_intermediate(&secret)
            .unwrap()
            .sk_to_pk();
        for index in [0, 1, 42, 99_999] {
            let private = dg_xch_keys::master_sk_to_wallet_sk_unhardened(&secret, index).unwrap();
            let hash = dg_xch_puzzles::p2_delegated_puzzle_or_hidden_puzzle::puzzle_hash_for_pk(
                private.sk_to_pk().to_bytes().into(),
            )
            .unwrap();
            for prefix in ["xch", "txch"] {
                assert_eq!(
                    super::payout_address(&public, index, prefix).unwrap(),
                    dg_xch_keys::encode_puzzle_hash(&hash, prefix).unwrap()
                );
            }
        }
    }

    fn small_plot_batch(directory: &std::path::Path, count: u16) -> Command {
        Command::BatchPlots(
            (0..count)
                .map(|index| Command::Plot {
                    request: dg_xch_plotter::PlotRequest {
                        farmer_public_key: [1; 48],
                        pool: dg_xch_plotter::PoolBinding::PublicKey([2; 48]),
                        k: 18,
                        strength: 2,
                        index,
                        meta_group: 0,
                        testnet: true,
                    },
                    output: directory.into(),
                    // Deliberately fail the resource check without allocating plot memory.
                    limits: dg_xch_pos2::plotting::PlotLimits {
                        memory_bytes: 1,
                        max_entries: 1,
                        max_work: 1,
                    },
                    gpu: false,
                })
                .collect(),
        )
    }

    #[test]
    fn plot_batch_advances_after_failures_and_retains_history() {
        let directory = tempfile::tempdir().unwrap();
        let paths = AppPaths {
            config: directory.path().join("config"),
            data: directory.path().join("data"),
        };
        let backend = Backend::for_smoke_test(paths, Settings::default()).unwrap();
        backend.command(small_plot_batch(directory.path(), 3));
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let state = backend.snapshot();
            if state.plot_history.len() == 3 {
                assert_eq!(state.plot_queued, 0);
                assert!(!state.plot_active);
                assert!(
                    state
                        .plot_history
                        .iter()
                        .all(|job| job.contains("stopped:"))
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "Queue did not drain: {:?}",
                state.plot_history
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[tokio::test]
    async fn cancel_clears_pending_plots_before_starting_another() {
        let directory = tempfile::tempdir().unwrap();
        let paths = AppPaths {
            config: directory.path().join("config"),
            data: directory.path().join("data"),
        };
        let (configuration, _) = tokio::sync::watch::channel(Settings::default());
        let (sender, receiver) = tokio::sync::mpsc::channel(4);
        sender
            .send(small_plot_batch(directory.path(), 3))
            .await
            .unwrap();
        sender.send(Command::CancelPlot).await.unwrap();
        drop(sender);
        let state = Arc::new(Mutex::new(State::default()));
        super::command_worker(
            paths,
            configuration,
            receiver,
            state.clone(),
            Arc::new(AtomicBool::new(false)),
        )
        .await;
        let state = state.lock().unwrap();
        assert_eq!(state.plot_queued, 0);
        assert!(!state.plot_active);
        assert!(state.plot_history.is_empty());
        assert!(state.notice.contains("Queue cleared"));
    }

    #[test]
    fn generated_plot_name_preserves_identity_and_never_overwrites() {
        let root = tempfile::tempdir().unwrap();
        let info = dg_xch_plotter::PlotInfo {
            signature_profile: Default::default(),
            plot_id: [0xab; 32],
            group_id: None,
            group_size: 1,
            k: 28,
            strength: 2,
            index: 0,
            meta_group: 0,
            portable: true,
            chunks: 0,
            file_bytes: 5,
        };
        let started = time::OffsetDateTime::UNIX_EPOCH;
        let staging = tempfile::tempdir_in(root.path()).unwrap();
        std::fs::write(staging.path().join("plot.partial"), b"first").unwrap();
        let output = super::publish_plot(staging, &info, started).unwrap();
        assert_eq!(
            output.file_name().unwrap().to_str().unwrap(),
            format!("plot-k28-1970-01-01-00-00-{}.plot", "ab".repeat(32))
        );
        assert_eq!(output.parent().unwrap(), root.path());
        let duplicate = tempfile::tempdir_in(root.path()).unwrap();
        let recovery = duplicate.path().join("plot.partial");
        std::fs::write(&recovery, b"second").unwrap();
        assert!(super::publish_plot(duplicate, &info, started).is_err());
        assert_eq!(std::fs::read(output).unwrap(), b"first");
        assert_eq!(std::fs::read(recovery).unwrap(), b"second");
    }

    use super::*;

    #[test]
    fn imports_report_failures_success_and_duplicates_without_overwriting() {
        let directory = tempfile::tempdir().unwrap();
        let paths = AppPaths {
            config: directory.path().join("config"),
            data: directory.path().join("data"),
        };
        let backend = Backend::for_smoke_test(paths.clone(), Settings::default()).unwrap();
        let mnemonic = bip39::Mnemonic::from_entropy(&[19; 32])
            .unwrap()
            .to_string();
        let wait = || {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let snapshot = backend.snapshot();
                if let Some(result) = snapshot.import_result {
                    return result;
                }
                assert!(Instant::now() < deadline, "import timed out");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        for (password, succeeds) in [
            ("short", false),
            ("temporary-wallet-password", true),
            ("temporary-wallet-password", false),
        ] {
            backend.command(Command::Import {
                name: "Temporary wallet".into(),
                mnemonic: Zeroizing::new(mnemonic.clone()),
                password: Zeroizing::new(password.into()),
            });
            assert_eq!(wait().is_ok(), succeeds);
            assert_eq!(backend.snapshot().notice_error, !succeeds);
        }
        assert_eq!(backend.snapshot().accounts.len(), 1);
        let id = backend.snapshot().accounts[0].account.id.clone();
        assert!(
            Account::load(&paths.accounts(), &id)
                .unwrap()
                .unlock("temporary-wallet-password")
                .is_ok()
        );
    }

    #[tokio::test]
    async fn unlocked_farming_keys_do_not_need_another_password() {
        let phrase = bip39::Mnemonic::from_entropy(&[21; 32])
            .unwrap()
            .to_string();
        let account = Account::import(
            "Temporary wallet".into(),
            "mainnet".into(),
            &phrase,
            "temporary-wallet-password",
        )
        .unwrap();
        let mut unlocked = HashMap::new();
        let keys = account_farming_keys(
            &account,
            Zeroizing::new("temporary-wallet-password".into()),
            &unlocked,
        )
        .await
        .unwrap();
        let public_key = keys.plotting_keys();
        unlocked.insert(account.id.clone(), keys);
        assert_eq!(
            account_farming_keys(&account, Zeroizing::new(String::new()), &unlocked)
                .await
                .unwrap()
                .plotting_keys(),
            public_key
        );
        unlocked.remove(&account.id);
        assert!(
            account_farming_keys(&account, Zeroizing::new(String::new()), &unlocked)
                .await
                .is_err()
        );
    }

    #[test]
    fn plotting_keys_load_without_a_node_or_wallet_session() {
        let directory = tempfile::tempdir().unwrap();
        let paths = AppPaths {
            config: directory.path().join("config"),
            data: directory.path().join("data"),
        };
        let mnemonic = bip39::Mnemonic::from_entropy(&[7; 32]).unwrap().to_string();
        let password = "local-test-password";
        let account = Account::import(
            "Plotting fixture".into(),
            "mainnet".into(),
            &mnemonic,
            password,
        )
        .unwrap();
        account.save_new(&paths.accounts()).unwrap();
        let secret = dg_xch_keys::key_from_mnemonic_str(&mnemonic).unwrap();
        let farmer = hex::encode(
            dg_xch_keys::master_sk_to_farmer_sk(&secret)
                .unwrap()
                .sk_to_pk()
                .to_bytes(),
        );
        let pool = hex::encode(
            dg_xch_keys::master_sk_to_pool_sk(&secret)
                .unwrap()
                .sk_to_pk()
                .to_bytes(),
        );
        let backend = Backend::for_smoke_test(paths.clone(), Settings::default()).unwrap();
        backend.command(Command::PlottingKeys {
            id: account.id.clone(),
            password: Zeroizing::new(password.into()),
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let state = backend.snapshot();
            if let Some(keys) = state.plotting_keys {
                assert_eq!(keys, (account.id.clone(), farmer, pool));
                assert!(state.node.is_none());
                assert!(state.accounts.iter().all(|account| !account.unlocked));
                assert!(!paths.data.join("wallets").exists());
                break;
            }
            assert!(
                Instant::now() < deadline,
                "public-key derivation timed out: {}",
                state.notice
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[tokio::test]
    async fn explicit_cpu_does_not_probe_configured_helper() {
        let settings = Settings {
            cuda_executable: "untrusted-relative-helper".into(),
            ..Default::default()
        };
        let (selection, label) = resolve_execution(&settings, false, &AtomicBool::new(false))
            .await
            .unwrap();
        assert!(selection.is_none());
        assert_eq!(label, "native Rust CPU");
    }

    #[tokio::test]
    async fn cuda_probe_rejects_relative_executable_paths() {
        let settings = Settings {
            cuda_executable: "dg_xch_plotter_cuda".into(),
            gpu_backend: GpuBackend::Cuda,
            ..Default::default()
        };
        let error = resolve_execution(&settings, true, &AtomicBool::new(false))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("absolute path"));
    }
}
