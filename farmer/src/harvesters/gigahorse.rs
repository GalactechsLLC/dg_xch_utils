use super::FarmingKeys;
use super::discovery::{PlotFormat, PlotInventory};
use crate::farmer::PathInfo;
use crate::farmer::config::{GigahorseBackend, GigahorseHarvesterConfig};
use blst::min_pk::{PublicKey, SecretKey};
use dg_xch_core::blockchain::proof_of_space::{
    ProofBytes, ProofOfSpace, calculate_plot_id_public_key, calculate_plot_id_puzzle_hash,
    calculate_pos_challenge, generate_plot_public_key, is_proof_eligible, passes_plot_filter,
    v1_cut_off_height,
};
use dg_xch_core::blockchain::sized_bytes::{Bytes32, Bytes48};
use dg_xch_core::clvm::bls_bindings::sign_prepend;
use dg_xch_core::consensus::constants::ConsensusConstants;
use dg_xch_core::consensus::pot_iterations::{
    calculate_iterations_quality, calculate_sp_interval_iters,
};
use dg_xch_core::protocols::harvester::{
    NewProofOfSpace, NewSignagePointHarvester, RequestSignatures, RespondSignatures,
};
use dg_xch_keys::master_sk_to_local_sk;
use dg_xch_pos::gigahorse::{Gh3Header, Gh3Memo, Gh3Reader};
use dg_xch_pos::gigahorse_cpu::{
    C30Table5Entry, c30_quality_candidate, c30_quality_entries_in_buckets,
    finish_c30_proofs_checked, reconstruct_gh3_table5_checked, retain_bucket_entries,
};
use log::warn;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::File;
use std::io::{Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{RwLock, Semaphore, mpsc};
use zeroize::Zeroizing;

struct FarmingPlot {
    path: PathInfo,
    header: Gh3Header,
    local_secret: SecretKey,
    farmer_public_key: Bytes48,
    pool_public_key: Option<Bytes48>,
    pool_contract_puzzle_hash: Option<Bytes32>,
    plot_public_key: PublicKey,
}

impl FarmingPlot {
    fn open(path: &Path, keys: &FarmingKeys) -> Result<Self, Error> {
        let header = Gh3Header::read(&mut File::open(path)?)?;
        header.compression()?;
        let (master_bytes, farmer_public_key, pool_public_key, pool_contract_puzzle_hash) =
            match header.decrypt_memo()? {
                Gh3Memo::Og(memo) => (
                    Zeroizing::new(memo.local_master_secret_key),
                    Bytes48::from(memo.farmer_public_key),
                    Some(Bytes48::from(memo.pool_public_key)),
                    None,
                ),
                Gh3Memo::Portable(memo) => (
                    Zeroizing::new(memo.local_master_secret_key),
                    Bytes48::from(memo.farmer_public_key),
                    None,
                    Some(Bytes32::from(memo.pool_contract_puzzle_hash)),
                ),
            };
        if !keys.farmer_public_keys.contains(&farmer_public_key)
            || pool_public_key.is_some_and(|pool| !keys.pool_public_keys.contains(&pool))
            || pool_contract_puzzle_hash
                .is_some_and(|contract| !keys.pool_contract_hashes.contains(&contract))
        {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "missing GigaHorse farming keys",
            ));
        }
        let master = SecretKey::from_bytes(master_bytes.as_ref())
            .map_err(|_| Error::new(ErrorKind::InvalidData, "invalid local master key"))?;
        let local_secret = master_sk_to_local_sk(&master)?;
        let farmer = PublicKey::key_validate(farmer_public_key.as_ref())
            .map_err(|_| Error::new(ErrorKind::InvalidData, "invalid farmer public key"))?;
        if let Some(pool) = pool_public_key {
            PublicKey::key_validate(pool.as_ref())
                .map_err(|_| Error::new(ErrorKind::InvalidData, "invalid pool public key"))?;
        }
        let plot_public_key = generate_plot_public_key(
            &local_secret.sk_to_pk(),
            &farmer,
            pool_contract_puzzle_hash.is_some(),
        )?;
        let identity = match (pool_public_key, pool_contract_puzzle_hash) {
            (Some(pool), None) => {
                calculate_plot_id_public_key(pool, plot_public_key.to_bytes().into())
            }
            (None, Some(contract)) => {
                calculate_plot_id_puzzle_hash(contract, plot_public_key.to_bytes().into())
            }
            _ => unreachable!("memo has exactly one pool identity"),
        };
        if identity.as_ref() != header.plot_id {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "GigaHorse memo does not match plot ID",
            ));
        }
        Ok(Self {
            path: PathInfo::new(path.to_path_buf()),
            header,
            local_secret,
            farmer_public_key,
            pool_public_key,
            pool_contract_puzzle_hash,
            plot_public_key,
        })
    }

    fn proof(&self, challenge: Bytes32, proof: Vec<u8>) -> ProofOfSpace {
        ProofOfSpace {
            challenge,
            pool_public_key: self.pool_public_key,
            pool_contract_puzzle_hash: self.pool_contract_puzzle_hash,
            plot_public_key: self.plot_public_key.to_bytes().into(),
            size: 32,
            proof: ProofBytes::from(proof),
            version: 0,
            plot_index: 0,
            meta_group: 0,
            strength: 0,
        }
    }
}

struct CancelOnDrop(Arc<AtomicBool>);

enum ReconstructionBackend {
    Cpu {
        memory_bytes: u64,
    },
    #[cfg(any(feature = "cuda", feature = "vulkan"))]
    Gpu {
        engine: std::sync::Mutex<dg_xch_pos::gigahorse_gpu::Engine>,
        backend: GigahorseBackend,
        memory_bytes: u64,
    },
}

impl ReconstructionBackend {
    fn new(config: &GigahorseHarvesterConfig) -> Result<Self, Error> {
        if config.backend == GigahorseBackend::Auto {
            for backend in [
                GigahorseBackend::Cuda,
                GigahorseBackend::Vulkan,
                GigahorseBackend::Cpu,
            ] {
                let mut candidate = config.clone();
                candidate.backend = backend;
                // Optional GPU loaders may panic when a driver library is absent.
                // Automatic discovery must still reach the next backend.
                let initialized = std::panic::catch_unwind(|| Self::new(&candidate))
                    .unwrap_or_else(|_| Err(Error::other("GPU backend initialization panicked")));
                match initialized {
                    Ok(engine) => {
                        log::info!("GigaHorse automatic backend selected {backend:?}");
                        return Ok(engine);
                    }
                    Err(error) => log::warn!("GigaHorse {backend:?} unavailable: {error}"),
                }
            }
            return Err(Error::other(
                "No GigaHorse reconstruction backend available",
            ));
        }
        match config.backend {
            GigahorseBackend::Cpu => Ok(Self::Cpu {
                memory_bytes: config.memory_mib * 1024 * 1024,
            }),
            #[cfg(any(feature = "cuda", feature = "vulkan"))]
            backend => {
                let engine = match backend {
                    GigahorseBackend::Cuda => {
                        dg_xch_pos::gigahorse_gpu::Engine::cuda(config.device)?
                    }
                    GigahorseBackend::Vulkan => {
                        dg_xch_pos::gigahorse_gpu::Engine::vulkan(config.device)?
                    }
                    GigahorseBackend::Auto | GigahorseBackend::Cpu => unreachable!(),
                };
                Ok(Self::Gpu {
                    engine: std::sync::Mutex::new(engine),
                    backend,
                    memory_bytes: config.memory_mib * 1024 * 1024,
                })
            }
            #[cfg(not(any(feature = "cuda", feature = "vulkan")))]
            _ => Err(Error::new(
                ErrorKind::Unsupported,
                "GigaHorse GPU support not compiled; enable cuda or vulkan",
            )),
        }
    }

    fn reconstruct(
        &self,
        plot_id: &[u8; 32],
        bitmap: &[u64],
        check: &(impl Fn() -> Result<(), Error> + Sync),
    ) -> Result<Vec<C30Table5Entry>, Error> {
        match self {
            Self::Cpu { memory_bytes } => {
                reconstruct_gh3_table5_checked(plot_id, bitmap, *memory_bytes, check)
            }
            #[cfg(any(feature = "cuda", feature = "vulkan"))]
            Self::Gpu {
                engine,
                memory_bytes,
                ..
            } => engine
                .lock()
                .map_err(|_| Error::other("GigaHorse GPU lock poisoned"))?
                .reconstruct_gh3(plot_id, bitmap, *memory_bytes, check),
        }
    }

    fn finish(
        &self,
        entries: Vec<C30Table5Entry>,
        challenge: &[u8; 32],
        check: &(impl Fn() -> Result<(), Error> + Sync),
    ) -> Result<Vec<Vec<u8>>, Error> {
        check()?;
        match self {
            Self::Cpu { .. } => finish_c30_proofs_checked(entries, challenge, check),
            #[cfg(any(feature = "cuda", feature = "vulkan"))]
            Self::Gpu {
                engine,
                memory_bytes,
                ..
            } => engine
                .lock()
                .map_err(|_| Error::other("GigaHorse GPU lock poisoned"))?
                .finish_gh3(entries, challenge, *memory_bytes, check),
        }
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

async fn send_proof_checked<Proof>(
    sender: &mpsc::Sender<Proof>,
    proof: Proof,
    check: &(impl Fn() -> Result<(), Error> + Sync),
) -> Result<(), Error> {
    // Keep our place in the channel's reservation queue while polling shutdown
    // and the signage deadline. A full queue must not discard a winning proof.
    let reservation = sender.reserve();
    tokio::pin!(reservation);
    loop {
        check()?;
        tokio::select! {
            permit = &mut reservation => {
                let permit = permit.map_err(|_| {
                    Error::new(ErrorKind::BrokenPipe, "GigaHorse proof receiver closed")
                })?;
                check()?;
                permit.send(proof);
                return Ok(());
            }
            _ = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct GigahorseStatus {
    pub backend: GigahorseBackend,
    pub device: usize,
    pub loaded_plots: u64,
    pub file_bytes: u64,
    pub developer_fee: u8,
    pub plots_by_compression: BTreeMap<u8, u64>,
    pub results: GigahorseResults,
}

/// Cumulative results since harvester startup and the duration of the last signage attempt.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct GigahorseResults {
    pub signage_points: u64,
    pub plots_checked: u64,
    pub plots_passing_filter: u64,
    pub proofs_phased_out: u64,
    pub proofs_found: u64,
    pub proofs_forwarded: u64,
    pub plot_errors: u64,
    pub signage_timeouts: u64,
    pub last_signage_ms: u64,
    pub block_proofs_declared: u64,
    pub pool_partials_submitted: u64,
    pub pool_partials_accepted: u64,
    pub pool_partials_failed: u64,
}

#[derive(Default)]
pub struct GigahorseCounters {
    signage_points: AtomicU64,
    plots_checked: AtomicU64,
    plots_passing_filter: AtomicU64,
    proofs_phased_out: AtomicU64,
    proofs_found: AtomicU64,
    proofs_forwarded: AtomicU64,
    plot_errors: AtomicU64,
    signage_timeouts: AtomicU64,
    last_signage_ms: AtomicU64,
    block_proofs_declared: AtomicU64,
    pool_partials_submitted: AtomicU64,
    pool_partials_accepted: AtomicU64,
    pool_partials_failed: AtomicU64,
}

impl GigahorseCounters {
    pub(crate) fn snapshot(&self) -> GigahorseResults {
        GigahorseResults {
            signage_points: self.signage_points.load(Ordering::Relaxed),
            plots_checked: self.plots_checked.load(Ordering::Relaxed),
            plots_passing_filter: self.plots_passing_filter.load(Ordering::Relaxed),
            proofs_phased_out: self.proofs_phased_out.load(Ordering::Relaxed),
            proofs_found: self.proofs_found.load(Ordering::Relaxed),
            proofs_forwarded: self.proofs_forwarded.load(Ordering::Relaxed),
            plot_errors: self.plot_errors.load(Ordering::Relaxed),
            signage_timeouts: self.signage_timeouts.load(Ordering::Relaxed),
            last_signage_ms: self.last_signage_ms.load(Ordering::Relaxed),
            block_proofs_declared: self.block_proofs_declared.load(Ordering::Relaxed),
            pool_partials_submitted: self.pool_partials_submitted.load(Ordering::Relaxed),
            pool_partials_accepted: self.pool_partials_accepted.load(Ordering::Relaxed),
            pool_partials_failed: self.pool_partials_failed.load(Ordering::Relaxed),
        }
    }

    pub(crate) fn record_block_proof_declared(&self) {
        self.block_proofs_declared.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_pool_partial_submitted(&self) {
        self.pool_partials_submitted.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_pool_partial_accepted(&self) {
        self.pool_partials_accepted.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_pool_partial_failed(&self) {
        self.pool_partials_failed.fetch_add(1, Ordering::Relaxed);
    }
}

pub struct GigahorseHarvester {
    plots: RwLock<HashMap<String, Arc<FarmingPlot>>>,
    directories: Vec<PathBuf>,
    keys: Arc<FarmingKeys>,
    constants: ConsensusConstants,
    config: GigahorseHarvesterConfig,
    workers: Arc<rayon::ThreadPool>,
    slot: Arc<Semaphore>,
    running: Arc<AtomicBool>,
    reconstruction: Arc<ReconstructionBackend>,
    counters: Arc<GigahorseCounters>,
}

impl GigahorseHarvester {
    pub async fn new(
        config: GigahorseHarvesterConfig,
        inherited_directories: &[PathBuf],
        keys: Arc<FarmingKeys>,
        constants: ConsensusConstants,
        running: Arc<AtomicBool>,
    ) -> Result<Arc<Self>, Error> {
        let directories = if config.plot_directories.is_empty() {
            inherited_directories.to_vec()
        } else {
            config.plot_directories.iter().map(PathBuf::from).collect()
        };
        let inventory = PlotInventory::scan(directories).await?;
        Self::new_from_paths(
            config,
            inherited_directories,
            keys,
            constants,
            running,
            inventory.paths(PlotFormat::Gigahorse),
        )
        .await
    }

    pub(crate) async fn new_from_paths(
        config: GigahorseHarvesterConfig,
        inherited_directories: &[PathBuf],
        keys: Arc<FarmingKeys>,
        constants: ConsensusConstants,
        running: Arc<AtomicBool>,
        paths: Vec<PathBuf>,
    ) -> Result<Arc<Self>, Error> {
        config.validate()?;
        let backend_config = config.clone();
        let reconstruction =
            tokio::task::spawn_blocking(move || ReconstructionBackend::new(&backend_config))
                .await
                .map_err(Error::other)??;
        let directories = if config.plot_directories.is_empty() {
            inherited_directories.to_vec()
        } else {
            config.plot_directories.iter().map(PathBuf::from).collect()
        };
        let workers = rayon::ThreadPoolBuilder::new()
            .num_threads(
                if matches!(reconstruction, ReconstructionBackend::Cpu { .. }) {
                    config.threads
                } else {
                    1
                },
            )
            .thread_name(|index| format!("gigahorse-{index}"))
            .build()
            .map_err(Error::other)?;
        let harvester = Arc::new(Self {
            plots: RwLock::new(HashMap::new()),
            directories,
            keys,
            constants,
            config,
            workers: Arc::new(workers),
            slot: Arc::new(Semaphore::new(1)),
            running,
            reconstruction: Arc::new(reconstruction),
            counters: Arc::new(GigahorseCounters::default()),
        });
        harvester.refresh_paths(paths).await?;
        Ok(harvester)
    }

    pub async fn inventory(&self) -> serde_json::Value {
        serde_json::json!(self.status().await)
    }

    pub async fn status(&self) -> GigahorseStatus {
        let plots = self.plots.read().await;
        let (backend, device) = match self.reconstruction.as_ref() {
            ReconstructionBackend::Cpu { .. } => (GigahorseBackend::Cpu, 0),
            #[cfg(any(feature = "cuda", feature = "vulkan"))]
            ReconstructionBackend::Gpu { backend, .. } => (*backend, self.config.device),
        };
        let mut plots_by_compression = BTreeMap::new();
        let mut file_bytes = 0;
        for plot in plots.values() {
            *plots_by_compression
                .entry(plot.header.compression_level)
                .or_default() += 1;
            file_bytes += plot.header.file_size;
        }
        GigahorseStatus {
            backend,
            device,
            loaded_plots: plots.len() as u64,
            file_bytes,
            developer_fee: 0,
            plots_by_compression,
            results: self.counters.snapshot(),
        }
    }

    pub(crate) fn counters(&self) -> &GigahorseCounters {
        &self.counters
    }

    pub async fn refresh(&self) -> Result<(), Error> {
        let inventory = PlotInventory::scan(self.directories.clone()).await?;
        self.refresh_paths(inventory.paths(PlotFormat::Gigahorse))
            .await
    }

    pub(crate) async fn refresh_paths(&self, paths: Vec<PathBuf>) -> Result<(), Error> {
        let keys = self.keys.clone();
        let running = self.running.clone();
        let plots = tokio::task::spawn_blocking(move || {
            let mut plots = HashMap::new();
            let mut identities = HashSet::new();
            for path in paths {
                if !running.load(Ordering::Relaxed) {
                    return Err(Error::new(ErrorKind::Interrupted, "farmer stopped"));
                }
                match FarmingPlot::open(&path, &keys) {
                    Ok(plot) => {
                        if identities.insert(plot.header.plot_id) {
                            plots.insert(plot.path.identifier().to_owned(), Arc::new(plot));
                        }
                    }
                    Err(error) => warn!("GigaHorse plot rejected {}: {error}", path.display()),
                }
            }
            Ok::<_, Error>(plots)
        })
        .await
        .map_err(Error::other)??;
        *self.plots.write().await = plots;
        Ok(())
    }

    pub async fn paths(&self) -> Vec<PathBuf> {
        self.plots
            .read()
            .await
            .values()
            .map(|plot| plot.path.path.clone())
            .collect()
    }

    pub async fn sign(
        &self,
        request: &RequestSignatures,
    ) -> Result<Option<RespondSignatures>, Error> {
        let identifier = request
            .plot_identifier
            .get(64..)
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "malformed plot identifier"))?;
        let plots = self.plots.read().await;
        let Some(plot) = plots.get(identifier) else {
            return Ok(None);
        };
        if request.messages.len() != 2
            && !(request.messages.len() == 1 && plot.pool_contract_puzzle_hash.is_some())
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "expected two block messages or one portable-pool partial message",
            ));
        }
        Ok(Some(RespondSignatures {
            authorization: Default::default(),
            plot_identifier: request.plot_identifier.clone(),
            challenge_hash: request.challenge_hash,
            sp_hash: request.sp_hash,
            local_pk: plot.local_secret.sk_to_pk().to_bytes().into(),
            farmer_pk: plot.farmer_public_key,
            message_signatures: request
                .messages
                .iter()
                .map(|message| {
                    (
                        *message,
                        sign_prepend(&plot.local_secret, message.as_ref(), &plot.plot_public_key)
                            .to_bytes()
                            .into(),
                    )
                })
                .collect(),
            include_source_signature_data: false,
            farmer_reward_address_override: None,
        }))
    }

    pub async fn farm(
        &self,
        point: Arc<NewSignagePointHarvester>,
        height: u32,
        proofs: mpsc::Sender<NewProofOfSpace>,
    ) -> Result<(), Error> {
        // GH3 produces only v1 proofs. During the transition each candidate has
        // its own retirement epoch. At the cutoff even the last one has expired.
        let rules = self.constants.proof_rules_at_height(point.last_tx_height);
        if u64::from(point.last_tx_height) >= v1_cut_off_height(&rules)
            || self.plots.try_read().is_ok_and(|plots| plots.is_empty())
        {
            return Ok(());
        }
        self.counters.signage_points.fetch_add(1, Ordering::Relaxed);
        let cancelled = Arc::new(AtomicBool::new(false));
        let _cancel = CancelOnDrop(cancelled.clone());
        let duration = Duration::from_millis(self.config.deadline_ms);
        let start = Instant::now();
        let deadline = start + duration;
        let operation = async {
            let permit = self
                .slot
                .clone()
                .acquire_owned()
                .await
                .map_err(Error::other)?;
            let plots: Vec<_> = self.plots.read().await.values().cloned().collect();
            let running = self.running.clone();
            let workers = self.workers.clone();
            let constants = self.constants;
            let reconstruction = self.reconstruction.clone();
            let counters = self.counters.clone();
            let runtime = tokio::runtime::Handle::current();
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let check = || {
                    if cancelled.load(Ordering::Relaxed) || !running.load(Ordering::Relaxed) {
                        Err(Error::new(
                            ErrorKind::Interrupted,
                            "GigaHorse farming cancelled",
                        ))
                    } else if Instant::now() >= deadline {
                        Err(Error::new(
                            ErrorKind::TimedOut,
                            "GigaHorse signage deadline exceeded",
                        ))
                    } else if proofs.is_closed() {
                        Err(Error::new(
                            ErrorKind::BrokenPipe,
                            "GigaHorse proof receiver closed",
                        ))
                    } else {
                        Ok(())
                    }
                };
                let send_proof =
                    |proof| runtime.block_on(send_proof_checked(&proofs, proof, &check));
                let signage = SignageRun {
                    point: &point,
                    height,
                    constants: &constants,
                    counters: &counters,
                };
                workers.install(|| {
                    for plot in plots {
                        check()?;
                        if let Err(error) =
                            farm_plot(&plot, &signage, &send_proof, &reconstruction, &check)
                        {
                            check()?;
                            counters.plot_errors.fetch_add(1, Ordering::Relaxed);
                            warn!(
                                "GigaHorse recovery failed for {}: {error}",
                                plot.path.path.display()
                            );
                        }
                    }
                    Ok(())
                })
            })
            .await
            .map_err(Error::other)?
        };
        let result = tokio::time::timeout_at(deadline.into(), operation)
            .await
            .unwrap_or_else(|_| {
                Err(Error::new(
                    ErrorKind::TimedOut,
                    "GigaHorse signage deadline exceeded",
                ))
            });
        self.counters
            .last_signage_ms
            .store(start.elapsed().as_millis() as u64, Ordering::Relaxed);
        if result
            .as_ref()
            .is_err_and(|e| e.kind() == ErrorKind::TimedOut)
        {
            self.counters
                .signage_timeouts
                .fetch_add(1, Ordering::Relaxed);
        }
        result
    }
}

fn quality_eligible(
    constants: &ConsensusConstants,
    point: &NewSignagePointHarvester,
    contract: Option<Bytes32>,
    quality: Bytes32,
) -> Result<bool, Error> {
    if calculate_iterations_quality(
        constants.difficulty_constant_factor,
        quality,
        32,
        point.difficulty,
        point.sp_hash,
    ) < calculate_sp_interval_iters(constants, point.sub_slot_iters)?
    {
        return Ok(true);
    }
    for difficulty in &point.pool_difficulties {
        if Some(difficulty.pool_contract_puzzle_hash) == contract
            && calculate_iterations_quality(
                constants.difficulty_constant_factor,
                quality,
                32,
                difficulty.difficulty,
                point.sp_hash,
            ) < calculate_sp_interval_iters(constants, difficulty.sub_slot_iters)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn verify_candidate(
    proof: &ProofOfSpace,
    point: &NewSignagePointHarvester,
    height: u32,
    constants: &ConsensusConstants,
) -> Result<Option<Bytes32>, Error> {
    if !is_proof_eligible(proof, point.last_tx_height, constants) {
        return Ok(None);
    }
    dg_xch_pos::verify_and_get_quality_string_with_context(
        proof,
        constants,
        point.challenge_hash,
        point.sp_hash,
        height,
        point.last_tx_height,
    )
    .map(Some)
    .ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidData,
            "GigaHorse proof failed consensus verification",
        )
    })
}

struct SignageRun<'a> {
    point: &'a NewSignagePointHarvester,
    height: u32,
    constants: &'a ConsensusConstants,
    counters: &'a GigahorseCounters,
}

fn farm_plot(
    plot: &FarmingPlot,
    signage: &SignageRun<'_>,
    send_proof: &(impl Fn(NewProofOfSpace) -> Result<(), Error> + Sync),
    reconstruction: &ReconstructionBackend,
    check: &(impl Fn() -> Result<(), Error> + Sync),
) -> Result<(), Error> {
    let SignageRun {
        point,
        height,
        constants,
        counters,
    } = *signage;
    counters.plots_checked.fetch_add(1, Ordering::Relaxed);
    let plot_id = plot.header.plot_id.into();
    if !passes_plot_filter(
        point.filter_prefix_bits,
        plot_id,
        point.challenge_hash,
        point.sp_hash,
    ) {
        return Ok(());
    }
    counters
        .plots_passing_filter
        .fetch_add(1, Ordering::Relaxed);
    let challenge = calculate_pos_challenge(plot_id, point.challenge_hash, point.sp_hash);
    let challenge_bytes = *AsRef::<[u8; 32]>::as_ref(&challenge);
    let layout = plot.header.compression()?;
    let mut reader = Gh3Reader::new(File::open(&plot.path.path)?)?;
    if reader.header() != &plot.header {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "GigaHorse plot changed since discovery",
        ));
    }
    let mut cache: HashMap<u64, Vec<C30Table5Entry>> = HashMap::new();
    let mut emitted = HashSet::new();
    for index in reader.matching_f7_indices(&challenge_bytes)? {
        check()?;
        if cache.len() > 64 {
            cache.clear();
        }
        let quality_buckets = reader.quality_bucket_indices(index, &challenge_bytes)?;
        for bucket in &quality_buckets {
            check()?;
            if let std::collections::hash_map::Entry::Vacant(entry) = cache.entry(*bucket) {
                let bitmap = reader.bitmap(*bucket)?;
                let mut recovered =
                    reconstruction.reconstruct(&plot.header.plot_id, &bitmap, check)?;
                retain_bucket_entries(&mut recovered, layout, *bucket)?;
                entry.insert(recovered);
            }
        }
        let mut eligible = false;
        for entry in c30_quality_entries_in_buckets(
            quality_buckets
                .iter()
                .map(|bucket| cache[bucket].as_slice()),
            &challenge_bytes,
            check,
        )? {
            if quality_eligible(
                constants,
                point,
                plot.pool_contract_puzzle_hash,
                c30_quality_candidate(entry, &challenge_bytes).into(),
            )? {
                eligible = true;
                break;
            }
        }
        if !eligible {
            continue;
        }
        let mut entries = Vec::new();
        for bucket in reader.bucket_indices(index)? {
            check()?;
            if let std::collections::hash_map::Entry::Vacant(entry) = cache.entry(bucket) {
                let bitmap = reader.bitmap(bucket)?;
                let mut recovered =
                    reconstruction.reconstruct(&plot.header.plot_id, &bitmap, check)?;
                retain_bucket_entries(&mut recovered, layout, bucket)?;
                entry.insert(recovered);
            }
            entries.extend_from_slice(&cache[&bucket]);
        }
        for proof_bytes in reconstruction.finish(entries, &challenge_bytes, check)? {
            check()?;
            if !emitted.insert(proof_bytes.clone()) {
                continue;
            }
            let proof = plot.proof(challenge, proof_bytes);
            let Some(quality) = verify_candidate(&proof, point, height, constants)? else {
                counters.proofs_phased_out.fetch_add(1, Ordering::Relaxed);
                continue;
            };
            if !quality_eligible(constants, point, plot.pool_contract_puzzle_hash, quality)? {
                continue;
            }
            counters.proofs_found.fetch_add(1, Ordering::Relaxed);
            send_proof(NewProofOfSpace {
                challenge_hash: point.challenge_hash,
                sp_hash: point.sp_hash,
                plot_identifier: format!("{}{}", hex::encode(quality), plot.path.identifier()),
                proof,
                signage_point_index: point.signage_point_index,
                include_source_signature_data: false,
                farmer_reward_address_override: None,
                fee_info: None,
            })?;
            counters.proofs_forwarded.fetch_add(1, Ordering::Relaxed);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use blst::min_pk::{AggregateSignature, Signature};
    use dg_xch_core::blockchain::proof_of_space::{calculate_prefix_bits, generate_taproot_sk};
    use dg_xch_core::clvm::bls_bindings::verify_signature;
    use dg_xch_core::protocols::harvester::PoolDifficulty;
    use dg_xch_core::utils::hash_256;
    use dg_xch_pos::gigahorse::Gh3Compression;
    use dg_xch_pos::gigahorse::{encode_og_memo, encode_portable_memo};

    // Header-only fixtures exercise discovery and signing without reconstructing proofs.
    fn header_fixture(
        directory: &Path,
        level: u8,
        portable: bool,
        wrong_identity: bool,
    ) -> (PathBuf, FarmingKeys, SecretKey) {
        let farmer = SecretKey::key_gen(&[1; 32], &[]).unwrap();
        let pool = SecretKey::key_gen(&[2; 32], &[]).unwrap();
        let master = SecretKey::key_gen(&[level; 32], &[]).unwrap();
        let local = master_sk_to_local_sk(&master).unwrap();
        let plot_key =
            generate_plot_public_key(&local.sk_to_pk(), &farmer.sk_to_pk(), portable).unwrap();
        let contract = [5; 32];
        let mut identity = if portable {
            contract.to_vec()
        } else {
            pool.sk_to_pk().to_bytes().to_vec()
        };
        identity.extend_from_slice(&plot_key.to_bytes());
        let mut plot_id = hash_256(identity);
        if wrong_identity {
            plot_id[0] ^= 1;
        }
        let encrypted_memo = if portable {
            let mut memo = [0; 112];
            memo[..32].copy_from_slice(&contract);
            memo[32..80].copy_from_slice(&farmer.sk_to_pk().to_bytes());
            memo[80..].copy_from_slice(&master.to_bytes());
            encode_portable_memo(&plot_id, &memo).to_vec()
        } else {
            let mut memo = [0; 128];
            memo[..48].copy_from_slice(&pool.sk_to_pk().to_bytes());
            memo[48..96].copy_from_slice(&farmer.sk_to_pk().to_bytes());
            memo[96..].copy_from_slice(&master.to_bytes());
            encode_og_memo(&plot_id, &memo).to_vec()
        };
        let mut bytes = b"Proof of Space Plot".to_vec();
        bytes.extend_from_slice(&plot_id);
        bytes.push(32);
        bytes.extend_from_slice(&8_u16.to_be_bytes());
        bytes.extend_from_slice(b"mmx-v3.0");
        bytes.extend_from_slice(&(encrypted_memo.len() as u16).to_be_bytes());
        bytes.extend_from_slice(&encrypted_memo);
        bytes.extend_from_slice(&Gh3Compression::from_level(level).unwrap().parameters());
        bytes.extend_from_slice(&[0; 14]);
        for offset in [256_u64, 512, 768, 1024, 1280] {
            bytes.extend_from_slice(&offset.to_be_bytes());
        }
        bytes.resize(1536, 0);
        let path = directory.join(format!("c{level}.plot"));
        std::fs::write(&path, bytes).unwrap();
        let keys = FarmingKeys {
            #[cfg(feature = "falcon")]
            falcon: None,
            farmer_public_keys: vec![farmer.sk_to_pk().to_bytes().into()],
            pool_public_keys: if portable {
                Vec::new()
            } else {
                vec![pool.sk_to_pk().to_bytes().into()]
            },
            pool_contract_hashes: if portable {
                vec![contract.into()]
            } else {
                Vec::new()
            },
        };
        (path, keys, farmer)
    }

    #[test]
    fn c29_through_c33_memos_require_owned_keys_and_matching_plot_identity() {
        for (level, portable) in (29..=33).flat_map(|level| [(level, false), (level, true)]) {
            let directory = tempfile::tempdir().unwrap();
            let (path, mut keys, _) = header_fixture(directory.path(), level, portable, false);
            let plot = FarmingPlot::open(&path, &keys).unwrap();
            assert_eq!(plot.header.compression_level, level);
            let proof = plot.proof([9; 32].into(), Vec::new());
            assert_eq!(proof.get_plot_id(), Some(plot.header.plot_id.into()));
            assert_eq!(proof.pool_contract_puzzle_hash.is_some(), portable);
            assert_eq!(proof.pool_public_key.is_some(), !portable);
            let farmer_key = keys.farmer_public_keys.pop().unwrap();
            assert_eq!(
                FarmingPlot::open(&path, &keys).err().unwrap().kind(),
                ErrorKind::PermissionDenied
            );
            keys.farmer_public_keys.push(farmer_key);
            keys.pool_public_keys.clear();
            keys.pool_contract_hashes.clear();
            assert_eq!(
                FarmingPlot::open(&path, &keys).err().unwrap().kind(),
                ErrorKind::PermissionDenied
            );
            let (path, keys, _) = header_fixture(directory.path(), level, portable, true);
            let error = FarmingPlot::open(&path, &keys).err().unwrap();
            assert_eq!(error.kind(), ErrorKind::InvalidData);
            assert_eq!(error.to_string(), "GigaHorse memo does not match plot ID");
        }
    }

    #[tokio::test]
    async fn c29_through_c33_discovery_and_signing_preserve_plot_identity_and_payout() {
        for (level, portable) in (29..=33).flat_map(|level| [(level, false), (level, true)]) {
            let directory = tempfile::tempdir().unwrap();
            let (path, keys, farmer) = header_fixture(directory.path(), level, portable, false);
            std::fs::copy(&path, directory.path().join("duplicate.plot")).unwrap();
            let harvester = GigahorseHarvester::new(
                GigahorseHarvesterConfig {
                    threads: 1,
                    backend: GigahorseBackend::Cpu,
                    ..Default::default()
                },
                &[directory.path().to_path_buf()],
                Arc::new(keys),
                ConsensusConstants::default(),
                Arc::new(AtomicBool::new(true)),
            )
            .await
            .unwrap();
            assert_eq!(harvester.paths().await.len(), 1);
            let inventory = harvester.inventory().await;
            assert_eq!(inventory["developer_fee"], 0);
            assert_eq!(inventory["plots_by_compression"][level.to_string()], 1);
            assert_eq!(inventory["results"]["signage_points"], 0);
            let plot = harvester
                .plots
                .read()
                .await
                .values()
                .next()
                .unwrap()
                .clone();
            let mut request = RequestSignatures {
                plot_identifier: format!("{}{}", "00".repeat(32), plot.path.identifier()),
                challenge_hash: [10; 32].into(),
                sp_hash: [11; 32].into(),
                messages: vec![[12; 32].into(), [13; 32].into()],
                message_data: None,
                rc_block_unfinished: None,
            };
            for count in 0..=3 {
                request.messages = (0..count)
                    .map(|index| [12 + index as u8; 32].into())
                    .collect();
                if count != 2 && !(count == 1 && portable) {
                    assert_eq!(
                        harvester.sign(&request).await.unwrap_err().kind(),
                        ErrorKind::InvalidInput
                    );
                    continue;
                }
                let response = harvester.sign(&request).await.unwrap().unwrap();
                assert!(response.farmer_reward_address_override.is_none());
                assert_eq!(
                    response.local_pk,
                    plot.local_secret.sk_to_pk().to_bytes().into()
                );
                assert_eq!(response.farmer_pk, farmer.sk_to_pk().to_bytes().into());
                assert_eq!(response.plot_identifier, request.plot_identifier);
                for (message, signature) in response.message_signatures {
                    let local_signature = Signature::from_bytes(signature.as_ref()).unwrap();
                    let farmer_signature =
                        sign_prepend(&farmer, message.as_ref(), &plot.plot_public_key);
                    let taproot_signature = portable.then(|| {
                        let taproot =
                            generate_taproot_sk(&plot.local_secret.sk_to_pk(), &farmer.sk_to_pk())
                                .unwrap();
                        sign_prepend(&taproot, message.as_ref(), &plot.plot_public_key)
                    });
                    let mut signatures = vec![&local_signature, &farmer_signature];
                    if let Some(taproot) = &taproot_signature {
                        signatures.push(taproot);
                    }
                    let aggregate = AggregateSignature::aggregate(&signatures, true)
                        .unwrap()
                        .to_signature();
                    assert!(verify_signature(
                        &plot.plot_public_key,
                        message.as_ref(),
                        &aggregate
                    ));
                }
            }
        }
    }

    #[test]
    fn retired_candidate_can_be_skipped_before_a_valid_candidate() {
        let block: dg_xch_core::blockchain::full_block::FullBlock = serde_json::from_str(
            include_str!("../../../node/tests/fixtures/full_block_4999999.json"),
        )
        .unwrap();
        let reward = block.reward_chain_block;
        let last_tx_height = reward.height - 1;
        let constants = ConsensusConstants {
            hard_fork2_height: last_tx_height - 12_800,
            epoch_blocks: 100,
            ..Default::default()
        };
        let sp_hash = reward
            .challenge_chain_sp_vdf
            .unwrap()
            .output
            .hash()
            .unwrap();
        let point = NewSignagePointHarvester {
            peak_height: reward.height,
            filter_challenge: None,
            challenge_hash: reward.pos_ss_cc_challenge_hash,
            sp_hash,
            difficulty: 1,
            sub_slot_iters: constants.sub_slot_iters_starting,
            signage_point_index: reward.signage_point_index,
            pool_difficulties: Vec::new(),
            filter_prefix_bits: calculate_prefix_bits(&constants, reward.height),
            last_tx_height,
        };
        let valid = reward.proof_of_space;
        let retired = ProofOfSpace {
            proof: vec![1; 256].into(),
            ..valid.clone()
        };
        let qualities = [retired, valid.clone()]
            .iter()
            .map(|proof| verify_candidate(proof, &point, point.peak_height, &constants))
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(qualities[0], None);
        assert!(qualities[1].is_some());

        let invalid = ProofOfSpace {
            challenge: Bytes32::default(),
            ..valid
        };
        assert_eq!(
            verify_candidate(&invalid, &point, point.peak_height, &constants)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidData
        );
    }

    #[test]
    fn quality_qualification_accepts_blocks_or_matching_pool_partials() {
        let constants = ConsensusConstants {
            difficulty_constant_factor: 1_u128 << 127,
            ..Default::default()
        };
        let contract = Bytes32::from([13; 32]);
        let quality = Bytes32::from([14; 32]);
        let mut point = NewSignagePointHarvester {
            peak_height: 0,
            filter_challenge: None,
            challenge_hash: [11; 32].into(),
            sp_hash: [12; 32].into(),
            difficulty: u64::MAX,
            sub_slot_iters: constants.sub_slot_iters_starting,
            signage_point_index: 0,
            pool_difficulties: Vec::new(),
            filter_prefix_bits: 0,
            last_tx_height: 0,
        };
        assert!(!quality_eligible(&constants, &point, Some(contract), quality).unwrap());
        point.pool_difficulties.push(PoolDifficulty {
            pool_contract_puzzle_hash: contract,
            difficulty: 0,
            sub_slot_iters: constants.sub_slot_iters_starting,
        });
        assert!(quality_eligible(&constants, &point, Some(contract), quality).unwrap());
        assert!(!quality_eligible(&constants, &point, None, quality).unwrap());
        assert!(!quality_eligible(&constants, &point, Some([15; 32].into()), quality).unwrap());
        // The pool's interval is independent of the block interval; equality
        // with the one-iteration minimum does not qualify.
        point.pool_difficulties[0].sub_slot_iters = u64::from(constants.num_sps_sub_slot);
        assert!(!quality_eligible(&constants, &point, Some(contract), quality).unwrap());
        point.difficulty = 0;
        assert!(quality_eligible(&constants, &point, None, quality).unwrap());
        assert!(quality_eligible(&constants, &point, Some(contract), quality).unwrap());
    }

    #[test]
    fn reconstructed_t5_entries_belong_only_to_the_requested_bucket() {
        for level in 29..=33 {
            let layout = Gh3Compression::from_level(level).unwrap();
            let shift = u32::from(layout.parameters()[2]) + 6;
            for bucket in [0, 1, layout.bucket_count() - 1] {
                let lower = bucket << shift;
                let upper = (bucket + 1) << shift;
                let mut values = vec![lower, upper - 1, upper];
                if lower != 0 {
                    values.push(lower - 1);
                }
                let mut entries: Vec<_> = values
                    .into_iter()
                    .map(|f_value| C30Table5Entry {
                        f_value,
                        metadata: [0; 16],
                        xs: [0; 16],
                    })
                    .collect();
                retain_bucket_entries(&mut entries, layout, bucket).unwrap();
                assert_eq!(
                    entries
                        .iter()
                        .map(|entry| entry.f_value)
                        .collect::<Vec<_>>(),
                    [lower, upper - 1]
                );
            }
            assert_eq!(
                retain_bucket_entries(&mut Vec::new(), layout, layout.bucket_count())
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidInput
            );
        }
    }

    #[tokio::test]
    async fn proof_submission_waits_for_capacity_without_losing_the_proof() {
        let (sender, mut receiver) = mpsc::channel(1);
        sender.send(1_u8).await.unwrap();
        let runtime = tokio::runtime::Handle::current();
        let submit = tokio::task::spawn_blocking(move || {
            let workers = rayon::ThreadPoolBuilder::new()
                .num_threads(1)
                .build()
                .unwrap();
            workers.install(|| runtime.block_on(send_proof_checked(&sender, 2, &|| Ok(()))))
        });
        let consume = async {
            assert_eq!(receiver.recv().await, Some(1));
            assert_eq!(receiver.recv().await, Some(2));
        };
        let (result, ()) = tokio::join!(submit, consume);
        result.unwrap().unwrap();
    }

    #[tokio::test]
    async fn blocked_proof_submission_observes_deadlines_and_receiver_shutdown() {
        use std::sync::atomic::AtomicUsize;
        let (sender, mut receiver) = mpsc::channel(1);
        sender.send(1_u8).await.unwrap();
        let checks = AtomicUsize::new(0);
        let error = send_proof_checked(&sender, 2, &|| {
            if checks.fetch_add(1, Ordering::Relaxed) == 0 {
                Ok(())
            } else {
                Err(Error::new(ErrorKind::TimedOut, "signage deadline exceeded"))
            }
        })
        .await
        .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert_eq!(receiver.recv().await, Some(1));
        assert_eq!(receiver.try_recv(), Err(mpsc::error::TryRecvError::Empty));
        drop(receiver);
        let error = send_proof_checked(&sender, 3, &|| Ok(()))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::BrokenPipe);
    }

    #[test]
    fn gigahorse_configuration_round_trips() {
        use crate::farmer::config::HarvesterConfig;
        let config: HarvesterConfig = serde_json::from_str(
            r#"{"gigahorse":{"backend":"cuda","plot_directories":["/plots"]}}"#,
        )
        .unwrap();
        let backend = config.gigahorse.as_ref().unwrap();
        assert_eq!(backend.backend, GigahorseBackend::Cuda);
        assert_eq!(backend.plot_directories, ["/plots"]);
        assert!(config.custom_config.is_none());
        let serialized = serde_json::to_value(&config).unwrap();
        assert_eq!(serialized["gigahorse"]["backend"], "cuda");
        assert_eq!(
            serde_json::from_value::<HarvesterConfig>(serialized).unwrap(),
            config
        );
    }

    #[test]
    fn accepts_legacy_configuration_and_validates_limits() {
        use crate::farmer::config::HarvesterConfig;
        let legacy: HarvesterConfig =
            serde_json::from_str(r#"{"druid_garden":{"plot_directories":["/plots"]}}"#).unwrap();
        let modern: HarvesterConfig =
            serde_json::from_str(r#"{"pos1":{"plot_directories":["/plots"]}}"#).unwrap();
        assert_eq!(legacy, modern);
        assert!(serde_json::to_value(&modern).unwrap().get("pos1").is_some());
        assert!(modern.gigahorse.is_none());
        let mut config = GigahorseHarvesterConfig::default();
        assert!(config.validate().is_ok());
        config.threads = 0;
        assert!(config.validate().is_err());
        config.threads = 2;
        config.deadline_ms = 0;
        assert!(config.validate().is_err());
        config.deadline_ms = 20_000;
        config.memory_mib = u64::MAX;
        assert!(config.validate().is_err());
        config.memory_mib = 12288;
        config.device = 1;
        assert_eq!(config.backend, GigahorseBackend::Auto);
        assert!(config.validate().is_ok());
        config.backend = GigahorseBackend::Cpu;
        assert!(config.validate().is_err());
        config.backend = GigahorseBackend::Cuda;
        assert!(config.validate().is_ok());
        config.backend = GigahorseBackend::Vulkan;
        assert!(config.validate().is_ok());
    }

    #[test]
    #[cfg(not(any(feature = "cuda", feature = "vulkan")))]
    fn explicit_gpu_selection_never_silently_falls_back_to_cpu() {
        for backend in [GigahorseBackend::Cuda, GigahorseBackend::Vulkan] {
            let config = GigahorseHarvesterConfig {
                backend,
                ..Default::default()
            };
            assert_eq!(
                ReconstructionBackend::new(&config).err().unwrap().kind(),
                ErrorKind::Unsupported
            );
        }
    }

    #[tokio::test]
    #[cfg(not(any(feature = "cuda", feature = "vulkan")))]
    async fn auto_fallback_reports_the_cpu_instead_of_the_requested_gpu_device() {
        let directory = tempfile::tempdir().unwrap();
        let (_, keys, _) = header_fixture(directory.path(), 30, false, false);
        let backend = GigahorseHarvester::new(
            GigahorseHarvesterConfig {
                threads: 1,
                device: 2,
                ..Default::default()
            },
            &[directory.path().to_path_buf()],
            Arc::new(keys),
            ConsensusConstants::default(),
            Arc::new(AtomicBool::new(true)),
        )
        .await
        .unwrap();
        let status = backend.status().await;
        assert_eq!(status.backend, GigahorseBackend::Cpu);
        assert_eq!(status.device, 0);
    }

    async fn signage_fixture(
        constants: ConsensusConstants,
        deadline_ms: u64,
    ) -> (
        tempfile::TempDir,
        Arc<GigahorseHarvester>,
        NewSignagePointHarvester,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let (_, keys, _) = header_fixture(directory.path(), 30, false, false);
        let backend = GigahorseHarvester::new(
            GigahorseHarvesterConfig {
                threads: 1,
                backend: GigahorseBackend::Cpu,
                deadline_ms,
                ..Default::default()
            },
            &[directory.path().to_path_buf()],
            Arc::new(keys),
            constants,
            Arc::new(AtomicBool::new(true)),
        )
        .await
        .unwrap();
        let point = NewSignagePointHarvester {
            peak_height: 0,
            filter_challenge: None,
            challenge_hash: [1; 32].into(),
            sp_hash: [2; 32].into(),
            difficulty: 1,
            sub_slot_iters: 64,
            signage_point_index: 0,
            pool_difficulties: Vec::new(),
            filter_prefix_bits: 9,
            last_tx_height: 0,
        };
        (directory, backend, point)
    }

    #[tokio::test]
    async fn v1_cutoff_skips_recovery_at_the_scheduled_transaction_height() {
        let constants = ConsensusConstants {
            hard_fork2_height: u32::MAX,
            chia_hf2_activation_height: Some(100),
            plot_v1_phase_out_epoch_bits: 1,
            epoch_blocks: 10,
            ..Default::default()
        };
        let (_directory, backend, mut point) = signage_fixture(constants, 5).await;
        let _permit = backend.slot.clone().acquire_owned().await.unwrap();
        point.peak_height = 121;
        point.last_tx_height = 119;
        let (sender, _receiver) = mpsc::channel(1);
        let error = backend
            .farm(Arc::new(point.clone()), 121, sender.clone())
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        point.last_tx_height = 120;
        backend.farm(Arc::new(point), 121, sender).await.unwrap();
        let status = backend.status().await;
        assert_eq!(status.results.signage_points, 1);
        assert_eq!(status.results.signage_timeouts, 1);
    }

    #[tokio::test]
    async fn a_closed_proof_receiver_stops_recovery_without_a_plot_error() {
        let (_directory, backend, point) =
            signage_fixture(ConsensusConstants::default(), 5_000).await;
        let (sender, receiver) = mpsc::channel(1);
        drop(receiver);
        let error = backend.farm(Arc::new(point), 0, sender).await.unwrap_err();
        assert_eq!(error.kind(), ErrorKind::BrokenPipe);
        let status = backend.status().await;
        assert_eq!(status.results.plot_errors, 0);
        assert_eq!(status.results.plots_checked, 0);
        assert_eq!(status.results.signage_timeouts, 0);
    }

    #[tokio::test]
    async fn queued_work_expires_without_releasing_an_active_workers_slot() {
        let (_directory, backend, point) = signage_fixture(ConsensusConstants::default(), 5).await;
        let permit = backend.slot.clone().acquire_owned().await.unwrap();
        let point = Arc::new(point);
        let (sender, _receiver) = mpsc::channel(1);
        assert_eq!(
            backend
                .farm(point.clone(), 0, sender)
                .await
                .unwrap_err()
                .kind(),
            ErrorKind::TimedOut
        );
        let status = backend.status().await;
        assert_eq!(status.results.signage_points, 1);
        assert_eq!(status.results.signage_timeouts, 1);
        assert!(status.results.last_signage_ms >= 5);
        assert_eq!(status.results.plots_checked, 0);
        assert_eq!(status.results.plot_errors, 0);
        assert_eq!(backend.slot.available_permits(), 0);
        drop(permit);
        assert_eq!(backend.slot.available_permits(), 1);

        let inventory_guard = backend.plots.write().await;
        let (sender, _receiver) = mpsc::channel(1);
        let result = tokio::time::timeout(Duration::from_secs(1), backend.farm(point, 0, sender))
            .await
            .expect("the signage deadline also bounds a wait for the plot inventory");
        assert_eq!(result.unwrap_err().kind(), ErrorKind::TimedOut);
        drop(inventory_guard);
        assert_eq!(backend.status().await.results.signage_timeouts, 2);

        let cancelled = Arc::new(AtomicBool::new(false));
        drop(CancelOnDrop(cancelled.clone()));
        assert!(cancelled.load(Ordering::Relaxed));
    }

    #[tokio::test]
    #[ignore = "requires GH3_PLOT, release mode, several GiB of RAM and up to two minutes"]
    async fn farms_real_gh3_signage_point_without_archives() {
        let path = PathBuf::from(
            std::env::var_os("GH3_PLOT")
                .or_else(|| std::env::var_os("GH_C30_PLOT"))
                .expect("set GH3_PLOT to a C29-C33 plot"),
        );
        let memo = Gh3Header::read(&mut File::open(&path).unwrap())
            .unwrap()
            .decrypt_memo()
            .unwrap();
        let (farmer_public_key, pool_public_keys, pool_contract_hashes) = match memo {
            Gh3Memo::Og(memo) => (
                memo.farmer_public_key,
                vec![memo.pool_public_key.into()],
                Vec::new(),
            ),
            Gh3Memo::Portable(memo) => (
                memo.farmer_public_key,
                Vec::new(),
                vec![memo.pool_contract_puzzle_hash.into()],
            ),
        };
        let keys = Arc::new(FarmingKeys {
            #[cfg(feature = "falcon")]
            falcon: None,
            farmer_public_keys: vec![farmer_public_key.into()],
            pool_public_keys,
            pool_contract_hashes,
        });
        let constants = ConsensusConstants::default();
        let selected_backend = match std::env::var("GH_TEST_BACKEND").as_deref() {
            Ok("cuda") => GigahorseBackend::Cuda,
            Ok("vulkan") => GigahorseBackend::Vulkan,
            Ok("cpu") | Err(_) => GigahorseBackend::Cpu,
            Ok(other) => panic!("unknown GigaHorse test backend: {other}"),
        };
        let memory_mib = std::env::var("GH3_MEMORY_MIB")
            .map(|value| {
                value
                    .parse::<u64>()
                    .expect("GH3_MEMORY_MIB must be an integer")
            })
            .unwrap_or(GigahorseHarvesterConfig::default().memory_mib);
        let deadline_ms = std::env::var("GH3_DEADLINE_SECONDS")
            .map(|value| {
                value
                    .parse::<u64>()
                    .expect("GH3_DEADLINE_SECONDS must be an integer")
            })
            .unwrap_or(120)
            .checked_mul(1000)
            .expect("GH3_DEADLINE_SECONDS overflows milliseconds");
        let backend = GigahorseHarvester::new_from_paths(
            GigahorseHarvesterConfig {
                threads: 16,
                backend: selected_backend,
                memory_mib,
                deadline_ms,
                ..Default::default()
            },
            &[],
            keys,
            constants,
            Arc::new(AtomicBool::new(true)),
            vec![path.clone()],
        )
        .await
        .unwrap();
        let plot = backend
            .plots
            .read()
            .await
            .values()
            .find(|plot| plot.path.path == path)
            .unwrap()
            .clone();
        let mut reader = Gh3Reader::new(File::open(&path).unwrap()).unwrap();
        let point = (0_u64..100_000)
            .find_map(|counter| {
                let challenge_hash = Bytes32::from(hash_256(counter.to_le_bytes()));
                let sp_hash = Bytes32::from([42; 32]);
                let filter_prefix_bits = calculate_prefix_bits(&constants, 0);
                if !passes_plot_filter(
                    filter_prefix_bits,
                    plot.header.plot_id.into(),
                    challenge_hash,
                    sp_hash,
                ) {
                    return None;
                }
                let challenge =
                    calculate_pos_challenge(plot.header.plot_id.into(), challenge_hash, sp_hash);
                if reader
                    .matching_f7_indices(challenge.as_ref())
                    .unwrap()
                    .len()
                    != 1
                {
                    return None;
                }
                Some(NewSignagePointHarvester {
                    peak_height: 0,
                    filter_challenge: None,
                    challenge_hash,
                    sp_hash,
                    difficulty: 0,
                    sub_slot_iters: constants.sub_slot_iters_starting,
                    signage_point_index: 0,
                    pool_difficulties: Vec::new(),
                    filter_prefix_bits,
                    last_tx_height: 0,
                })
            })
            .expect("find a signage point with one match");
        let point = Arc::new(point);
        let (sender, mut receiver) = mpsc::channel(16);
        backend.farm(point.clone(), 0, sender).await.unwrap();
        let proof = receiver
            .recv()
            .await
            .expect("a verified proof from the real plot");
        assert!(proof.fee_info.is_none());
        assert!(proof.farmer_reward_address_override.is_none());
        let status = backend.status().await;
        assert!(status.results.plots_passing_filter >= 1);
        assert!(status.results.proofs_found >= 1);
        assert!(status.results.proofs_forwarded >= 1);
        assert!(
            dg_xch_pos::verify_and_get_quality_string_with_context(
                &proof.proof,
                &constants,
                point.challenge_hash,
                point.sp_hash,
                0,
                0,
            )
            .is_some()
        );
        assert!(proof.plot_identifier.ends_with(plot.path.identifier()));
        let mut rejected = (*point).clone();
        rejected.difficulty = u64::MAX;
        let started = Instant::now();
        let (sender, mut receiver) = mpsc::channel(16);
        backend.farm(Arc::new(rejected), 0, sender).await.unwrap();
        assert!(receiver.recv().await.is_none());
        eprintln!(
            "GigaHorse rejected-candidate lookup: {:.3}s",
            started.elapsed().as_secs_f64()
        );
    }
}
