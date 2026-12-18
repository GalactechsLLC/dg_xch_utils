use super::DiskHarvester;
use crate::farmer::PathInfo;
use crate::farmer::config::{Pos2Backend, Pos2HarvesterConfig};
use crate::harvesters::FarmingKeys;
use crate::harvesters::discovery::{PlotFormat, PlotInventory};
use blst::min_pk::{PublicKey, SecretKey};
use dg_xch_core::blockchain::proof_of_space::{
    ProofOfSpace, calculate_plot_id_v2, calculate_pos_challenge, calculate_prefix_bits_v2,
    generate_plot_public_key, generate_plot_public_key_v2, passes_plot_filter,
    passes_plot_filter_v2, plot_filter_bits_v2,
};
use dg_xch_core::blockchain::sized_bytes::{Bytes32, Bytes48};
use dg_xch_core::clvm::bls_bindings::sign_prepend;
use dg_xch_core::consensus::constants::ConsensusConstants;
use dg_xch_core::consensus::pot_iterations::{
    calculate_iterations_quality_v2_at_height, calculate_sp_interval_iters,
};
use dg_xch_core::protocols::harvester::{
    NewProofOfSpace, NewSignagePointHarvester, RequestSignatures, RespondSignatures,
};
use dg_xch_keys::master_sk_to_local_sk;
use dg_xch_plotter::backend::{GpuBackend, GpuDevice, GpuPreference, parse_cuda_probe, select_gpu};
use dg_xch_pos::pos2::chainer::{Chain, SearchLimits};
use dg_xch_pos::pos2::compute::{CpuHasher, check_cancelled};
use dg_xch_pos::pos2::params::ProofParams;
use dg_xch_pos::pos2::plotting::PlotLimits;
use dg_xch_pos::pos2::quality::quality_hash;
use dg_xch_pos::pos2::validator::ProofValidator;
use log::{info, warn};
use std::collections::HashMap;
#[cfg(test)]
use std::fs::File;
use std::io::{Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::{RwLock, Semaphore};

const MAX_HELPER_OUTPUT: usize = 8192;
const MAX_DISCOVERED_PLOTS: usize = 100_000;

#[derive(Debug, Clone, serde::Serialize)]
pub struct Pos2Status {
    pub backend: Pos2Backend,
    pub device: usize,
    pub loaded_plots: u64,
    pub filter_passes: u64,
    pub eligible_qualities: u64,
    pub recovered_proofs: u64,
    pub recovery_errors: u64,
    pub deadlines_exceeded: u64,
}

#[derive(Default)]
struct Counters {
    loaded_plots: AtomicU64,
    filter_passes: AtomicU64,
    eligible_qualities: AtomicU64,
    recovered_proofs: AtomicU64,
    recovery_errors: AtomicU64,
    deadlines_exceeded: AtomicU64,
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

struct FarmingPlot {
    path: PathInfo,
    info: dg_xch_plotter::PlotInfo,
    local_secret: Option<SecretKey>,
    #[cfg(feature = "falcon")]
    falcon_signer: Option<Arc<dg_xch_core::signatures::falcon::FalconSigner>>,
    #[cfg(feature = "falcon")]
    genesis: Bytes32,
    farmer_public_key: Bytes48,
    pool_public_key: Option<Bytes48>,
    pool_contract_puzzle_hash: Option<Bytes32>,
    plot_public_key: Bytes48,
}

impl FarmingPlot {
    fn open(
        path: PathBuf,
        keys: &FarmingKeys,
        constants: &ConsensusConstants,
    ) -> Result<Self, Error> {
        let dg_xch_plotter::PlotMetadata { info, memo } = dg_xch_plotter::read_metadata(&path)?;
        let grouped = info.group_id.is_some();
        let allowed = if grouped {
            constants.uses_chia_hf2()
        } else {
            !constants.uses_chia_pos2_at(0)
        };
        if !allowed
            || info.k != constants.plot_size_v2
            || info.strength < constants.min_plot_strength
            || info.strength > constants.max_plot_strength
        {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "PoS2 plot parameters do not match this chain",
            ));
        }
        if info.signature_profile != constants.signature_profile {
            return Err(Error::other(
                "plot signature profile does not match the chain",
            ));
        }
        if !constants.signature_profile.is_bls() {
            #[cfg(feature = "falcon")]
            {
                use dg_xch_core::signatures::SignatureSigner;
                use dg_xch_core::signatures::falcon_block::public_key_id;
                let keyring = keys
                    .falcon
                    .as_ref()
                    .ok_or_else(|| Error::other("missing Falcon plot keys"))?;
                let (pool, contract, offset) = if info.portable {
                    (
                        None,
                        Some(Bytes32::from(
                            <[u8; 32]>::try_from(&memo[32..64]).map_err(Error::other)?,
                        )),
                        64,
                    )
                } else {
                    (
                        Some(Bytes48::from(
                            <[u8; 48]>::try_from(&memo[32..80]).map_err(Error::other)?,
                        )),
                        None,
                        80,
                    )
                };
                let plot =
                    Bytes48::from(<[u8; 48]>::try_from(&memo[offset..]).map_err(Error::other)?);
                let signer = keyring
                    .plot(plot)
                    .ok_or_else(|| Error::other("unknown Falcon plot key"))?;
                if pool.is_some_and(|pool| keyring.pool(pool).is_none())
                    || public_key_id(&signer.public_key()) != plot
                    || calculate_plot_id_v2(
                        info.strength,
                        plot,
                        pool,
                        contract,
                        info.index,
                        info.meta_group,
                    )
                    .const_bytes()
                        != info.plot_id
                {
                    return Err(Error::other("Falcon plot signing identity mismatch"));
                }
                return Ok(Self {
                    path: PathInfo::new(path),
                    info,
                    local_secret: None,
                    falcon_signer: Some(signer),
                    genesis: constants.genesis_challenge,
                    farmer_public_key: plot,
                    pool_public_key: pool,
                    pool_contract_puzzle_hash: contract,
                    plot_public_key: plot,
                });
            }
            #[cfg(not(feature = "falcon"))]
            return Err(Error::other("Falcon support is not compiled"));
        }
        let pool_size = if info.portable { 32 } else { 48 };
        let farmer = PublicKey::key_validate(&memo[pool_size..pool_size + 48])
            .map_err(|_| Error::new(ErrorKind::InvalidData, "invalid plot farmer key"))?;
        let farmer_public_key = Bytes48::from(farmer.to_bytes());
        if !keys.farmer_public_keys.contains(&farmer_public_key) {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "missing PoS2 farmer key",
            ));
        }
        let (pool_public_key, pool_contract_puzzle_hash) = if info.portable {
            (
                None,
                Some(Bytes32::from(
                    <[u8; 32]>::try_from(&memo[..32]).map_err(Error::other)?,
                )),
            )
        } else {
            let pool = PublicKey::key_validate(&memo[..48])
                .map_err(|_| Error::new(ErrorKind::InvalidData, "invalid plot pool key"))?;
            let public_key = Bytes48::from(pool.to_bytes());
            if !keys.pool_public_keys.contains(&public_key) {
                return Err(Error::new(
                    ErrorKind::PermissionDenied,
                    "missing PoS2 pool signing key",
                ));
            }
            (Some(public_key), None)
        };
        let master = SecretKey::from_bytes(&memo[pool_size + 48..])
            .map_err(|_| Error::new(ErrorKind::InvalidData, "invalid plot local secret"))?;
        let local_secret = master_sk_to_local_sk(&master)?;
        let public_key = if info.group_id.is_some() {
            generate_plot_public_key_v2(&local_secret.sk_to_pk(), &farmer)?
        } else {
            generate_plot_public_key(&local_secret.sk_to_pk(), &farmer, info.portable)?
        };
        let plot_public_key = Bytes48::from(public_key.to_bytes());
        if calculate_plot_id_v2(
            info.strength,
            plot_public_key,
            pool_public_key,
            pool_contract_puzzle_hash,
            info.index,
            info.meta_group,
        )
        .as_ref()
            != info.plot_id
        {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "PoS2 signing identity does not match plot ID",
            ));
        }
        Ok(Self {
            path: PathInfo::new(path),
            info,
            local_secret: Some(local_secret),
            #[cfg(feature = "falcon")]
            falcon_signer: None,
            #[cfg(feature = "falcon")]
            genesis: constants.genesis_challenge,
            farmer_public_key,
            pool_public_key,
            pool_contract_puzzle_hash,
            plot_public_key,
        })
    }

    fn proof(&self, index: u16, challenge: Bytes32, proof: Vec<u8>) -> ProofOfSpace {
        ProofOfSpace::v2(
            challenge,
            self.pool_public_key,
            self.pool_contract_puzzle_hash,
            self.plot_public_key,
            index,
            self.info.meta_group,
            self.info.strength,
            proof.into(),
        )
    }

    fn sign(&self, request: RequestSignatures) -> Result<RespondSignatures, Error> {
        if request.messages.len() != 2
            && !(request.messages.len() == 1 && self.pool_contract_puzzle_hash.is_some())
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "expected two block messages or one portable-pool partial message",
            ));
        }
        #[cfg(feature = "falcon")]
        if let Some(signer) = &self.falcon_signer {
            use dg_xch_core::signatures::{
                extension::FalconAuthorization, falcon_block::FalconHeaderAuthorization,
            };
            let mut authorization = FalconAuthorization {
                labrador: None,
                genesis: self.genesis,
                header: Vec::new(),
                transactions: Vec::new(),
            };
            let mut message_signatures = Vec::new();
            for message in request.messages {
                let proof =
                    FalconHeaderAuthorization::sign(signer, self.genesis, &message.const_bytes())
                        .map_err(Error::other)?;
                message_signatures.push((message, proof.reference(self.genesis)));
                authorization.header.push(proof);
            }
            authorization.canonicalize();
            return Ok(RespondSignatures {
                authorization: authorization.into(),
                plot_identifier: request.plot_identifier,
                challenge_hash: request.challenge_hash,
                sp_hash: request.sp_hash,
                local_pk: self.plot_public_key,
                farmer_pk: self.farmer_public_key,
                message_signatures,
                include_source_signature_data: false,
                farmer_reward_address_override: None,
            });
        }
        let local_secret = self
            .local_secret
            .as_ref()
            .ok_or_else(|| Error::other("missing BLS plot key"))?;
        let public_key = PublicKey::key_validate(self.plot_public_key.as_ref())
            .map_err(|_| Error::new(ErrorKind::InvalidData, "invalid aggregate plot key"))?;
        Ok(RespondSignatures {
            authorization: Default::default(),
            plot_identifier: request.plot_identifier,
            challenge_hash: request.challenge_hash,
            sp_hash: request.sp_hash,
            local_pk: local_secret.sk_to_pk().to_bytes().into(),
            farmer_pk: self.farmer_public_key,
            message_signatures: request
                .messages
                .into_iter()
                .map(|message| {
                    (
                        message,
                        sign_prepend(local_secret, message.as_ref(), &public_key)
                            .to_bytes()
                            .into(),
                    )
                })
                .collect(),
            include_source_signature_data: false,
            farmer_reward_address_override: None,
        })
    }
}

pub struct Pos2Harvester {
    plots: RwLock<HashMap<String, Arc<FarmingPlot>>>,
    directories: Vec<PathBuf>,
    keys: Arc<FarmingKeys>,
    constants: ConsensusConstants,
    config: Pos2HarvesterConfig,
    slots: Arc<Semaphore>,
    running: Arc<AtomicBool>,
    counters: Counters,
}

impl Pos2Harvester {
    pub async fn new(
        config: Pos2HarvesterConfig,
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
            inventory.paths(PlotFormat::Pos2),
        )
        .await
    }

    pub(crate) async fn new_from_paths(
        mut config: Pos2HarvesterConfig,
        inherited_directories: &[PathBuf],
        keys: Arc<FarmingKeys>,
        constants: ConsensusConstants,
        running: Arc<AtomicBool>,
        paths: Vec<PathBuf>,
    ) -> Result<Arc<Self>, Error> {
        if config.cuda_helper.is_none() && config.backend == Pos2Backend::Auto {
            // Search beside the installed application, never in the current directory.
            if let Ok(executable) = std::env::current_exe()
                && let Some(directory) = executable.parent()
            {
                let helper = directory.join(if cfg!(windows) {
                    "dg_xch_plotter_cuda.exe"
                } else {
                    "dg_xch_plotter_cuda"
                });
                if helper.is_file() {
                    config.cuda_helper = Some(helper);
                }
            }
        }
        config.validate()?;
        if matches!(
            config.backend,
            Pos2Backend::Auto | Pos2Backend::Cuda | Pos2Backend::Vulkan
        ) {
            let (backend, device) = select_backend(&config).await?;
            config.backend = backend;
            config.device = device;
        }
        let directories = if config.plot_directories.is_empty() {
            inherited_directories.to_vec()
        } else {
            config.plot_directories.iter().map(PathBuf::from).collect()
        };
        let harvester = Arc::new(Self {
            plots: RwLock::new(HashMap::new()),
            directories,
            keys,
            constants,
            slots: Arc::new(Semaphore::new(config.parallelism)),
            config,
            running,
            counters: Counters::default(),
        });
        harvester.refresh_paths(paths).await?;
        Ok(harvester)
    }

    pub async fn paths(&self) -> Vec<PathBuf> {
        self.plots
            .read()
            .await
            .values()
            .map(|plot| plot.path.path.clone())
            .collect()
    }

    pub async fn file_bytes(&self) -> u64 {
        self.plots
            .read()
            .await
            .values()
            .map(|plot| plot.info.file_bytes)
            .sum()
    }

    pub fn status(&self) -> Pos2Status {
        Pos2Status {
            backend: self.config.backend,
            device: self.config.device,
            loaded_plots: self.counters.loaded_plots.load(Ordering::Relaxed),
            filter_passes: self.counters.filter_passes.load(Ordering::Relaxed),
            eligible_qualities: self.counters.eligible_qualities.load(Ordering::Relaxed),
            recovered_proofs: self.counters.recovered_proofs.load(Ordering::Relaxed),
            recovery_errors: self.counters.recovery_errors.load(Ordering::Relaxed),
            deadlines_exceeded: self.counters.deadlines_exceeded.load(Ordering::Relaxed),
        }
    }

    pub async fn refresh(&self) -> Result<(), Error> {
        let inventory = PlotInventory::scan(self.directories.clone()).await?;
        self.refresh_paths(inventory.paths(PlotFormat::Pos2)).await
    }

    fn memory_bytes(&self) -> Result<u64, Error> {
        self.config
            .memory_mib
            .checked_mul(1 << 20)
            .ok_or_else(|| Error::other("PoS2 memory budget overflow"))
    }

    pub(crate) async fn refresh_paths(&self, paths: Vec<PathBuf>) -> Result<(), Error> {
        let keys = self.keys.clone();
        let constants = self.constants;
        let running = self.running.clone();
        let memory_bytes = self.memory_bytes()?;
        let plots = tokio::task::spawn_blocking(move || {
            discover(&paths, &keys, &constants, memory_bytes, &running)
        })
        .await
        .map_err(Error::other)??;
        let count = plots.len();
        *self.plots.write().await = plots;
        self.counters
            .loaded_plots
            .store(count as u64, Ordering::Relaxed);
        if count > 0 {
            info!(
                "Loaded {count} PoS2 plots using {:?} device {}",
                self.config.backend, self.config.device
            );
        }
        Ok(())
    }

    pub async fn sign(
        &self,
        request: &RequestSignatures,
    ) -> Result<Option<RespondSignatures>, Error> {
        let identifier = request
            .plot_identifier
            .get(64..)
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "malformed plot identifier"))?;
        let plot = self.plots.read().await.get(identifier).cloned();
        plot.map(|plot| plot.sign(request.clone())).transpose()
    }

    pub async fn farm(
        &self,
        point: Arc<NewSignagePointHarvester>,
        height: u32,
        proofs: tokio::sync::mpsc::Sender<NewProofOfSpace>,
    ) -> Result<(), Error> {
        if point.last_tx_height < self.constants.hard_fork2_height {
            return Ok(());
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let _cancel = CancelOnDrop(cancelled.clone());
        let operation = self.farm_inner(point, height, cancelled, proofs);
        tokio::select! {
            result = tokio::time::timeout(Duration::from_millis(self.config.deadline_ms), operation) => {
                result.map_err(|_| {
                    self.counters.deadlines_exceeded.fetch_add(1, Ordering::Relaxed);
                    Error::new(ErrorKind::TimedOut, "PoS2 signage recovery deadline exceeded")
                })?
            }
            () = wait_for_shutdown(&self.running) => Err(Error::new(ErrorKind::Interrupted, "farmer stopped")),
        }
    }

    async fn farm_inner(
        &self,
        point: Arc<NewSignagePointHarvester>,
        height: u32,
        cancelled: Arc<AtomicBool>,
        proofs: tokio::sync::mpsc::Sender<NewProofOfSpace>,
    ) -> Result<(), Error> {
        let permit = Arc::new(
            self.slots
                .clone()
                .acquire_owned()
                .await
                .map_err(Error::other)?,
        );
        let plots: Vec<_> = self.plots.read().await.values().cloned().collect();
        let prefix_bits = calculate_prefix_bits_v2(&self.constants, height);
        let limits = PlotLimits {
            memory_bytes: self.memory_bytes()?,
            max_entries: self.config.max_entries,
            max_work: self.config.max_work,
        };
        let search = SearchLimits {
            max_hashes: self.config.search_hashes,
            max_results: self.config.max_qualities,
        };
        let mut emitted = 0usize;
        for plot in plots {
            check_cancelled(&cancelled)?;
            if plot.info.group_id.is_some()
                != self.constants.uses_chia_pos2_at(point.last_tx_height)
            {
                continue;
            }
            let challenge_id = if let Some(group_id) = plot.info.group_id {
                let Some((filter, bits)) =
                    grouped_filter(&self.constants, &point, plot.info.strength)
                else {
                    continue;
                };
                let group_id = Bytes32::from(group_id);
                if !passes_plot_filter_v2(
                    group_id,
                    plot.info.meta_group,
                    bits,
                    filter,
                    point.signage_point_index,
                    self.constants.filter_window_size,
                ) {
                    continue;
                }
                group_id
            } else {
                let plot_id = Bytes32::from(plot.info.plot_id);
                if !passes_plot_filter(prefix_bits, plot_id, point.challenge_hash, point.sp_hash) {
                    continue;
                }
                plot_id
            };
            self.counters.filter_passes.fetch_add(1, Ordering::Relaxed);
            let challenge =
                calculate_pos_challenge(challenge_id, point.challenge_hash, point.sp_hash);
            let work_plot = plot.clone();
            let work_cancelled = cancelled.clone();
            let work_permit = permit.clone();
            let testnet = self.constants.is_testnet;
            let selection = tokio::task::spawn_blocking(move || {
                let _permit = work_permit;
                let mut disk =
                    DiskHarvester::open(&work_plot.path.path, testnet, limits, &work_cancelled)?;
                if disk.info() != &work_plot.info {
                    return Err(Error::other("PoS2 plot changed since discovery"));
                }
                disk.prepare_group_challenge(challenge, &work_cancelled)?;
                Ok::<_, Error>(disk)
            })
            .await
            .map_err(Error::other)?;
            let mut disk = match selection {
                Ok(selection) => selection,
                Err(error) => {
                    self.counters
                        .recovery_errors
                        .fetch_add(1, Ordering::Relaxed);
                    warn!(
                        "PoS2 quality search failed for {}: {error}",
                        plot.path.path.display()
                    );
                    continue;
                }
            };
            for offset in 0..plot.info.group_size {
                let index = plot
                    .info
                    .index
                    .checked_add(offset)
                    .ok_or_else(|| Error::other("invalid plot group member index"))?;
                let work_cancelled = cancelled.clone();
                let work_permit = permit.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let _permit = work_permit;
                    let chains = disk
                        .select_group_member(index)
                        .and_then(|()| disk.qualities(challenge, search, &work_cancelled));
                    (disk, chains)
                })
                .await
                .map_err(Error::other)?;
                disk = result.0;
                let chains = match result.1 {
                    Ok(chains) => chains,
                    Err(error) => {
                        self.counters
                            .recovery_errors
                            .fetch_add(1, Ordering::Relaxed);
                        warn!(
                            "PoS2 quality search failed for {} member {index}: {error}",
                            plot.path.path.display()
                        );
                        continue;
                    }
                };
                for chain in chains {
                    check_cancelled(&cancelled)?;
                    let quality = quality_hash(&chain.fragments, plot.info.strength);
                    if !eligible(
                        &self.constants,
                        &point,
                        plot.pool_contract_puzzle_hash,
                        plot.info.strength,
                        quality,
                    )? {
                        continue;
                    }
                    self.counters
                        .eligible_qualities
                        .fetch_add(1, Ordering::Relaxed);
                    let recovered = if self.config.backend == Pos2Backend::Cuda {
                        // The helper opens and checks the selected plot itself.
                        disk.plot.release_challenge_buffers();
                        recover_cuda(
                            &self.config,
                            &plot.path.path,
                            disk.params(),
                            index,
                            &chain,
                            challenge,
                            &cancelled,
                        )
                        .await
                    } else {
                        let work_cancelled = cancelled.clone();
                        let work_permit = permit.clone();
                        let backend = self.config.backend;
                        let device = self.config.device;
                        let result = tokio::task::spawn_blocking(move || {
                            let _permit = work_permit;
                            let result = recover_local(
                                &mut disk,
                                &chain,
                                challenge,
                                backend,
                                device,
                                &work_cancelled,
                            );
                            (disk, result)
                        })
                        .await
                        .map_err(Error::other)?;
                        disk = result.0;
                        result.1
                    };
                    let proof = match recovered {
                        Ok(proof) => proof,
                        Err(error) => {
                            self.counters
                                .recovery_errors
                                .fetch_add(1, Ordering::Relaxed);
                            warn!(
                                "PoS2 proof recovery failed for {}: {error}",
                                plot.path.path.display()
                            );
                            continue;
                        }
                    };
                    let proof = plot.proof(index, challenge, proof);
                    let verified = if let Some(filter) = point.filter_challenge {
                        dg_xch_pos::verify_and_get_quality_string_with_filter(
                            &proof,
                            &self.constants,
                            point.challenge_hash,
                            point.sp_hash,
                            height,
                            point.last_tx_height,
                            filter,
                            point.signage_point_index,
                        )
                    } else {
                        dg_xch_pos::verify_and_get_quality_string_with_context(
                            &proof,
                            &self.constants,
                            point.challenge_hash,
                            point.sp_hash,
                            height,
                            point.last_tx_height,
                        )
                    };
                    if verified != Some(quality) {
                        self.counters
                            .recovery_errors
                            .fetch_add(1, Ordering::Relaxed);
                        return Err(Error::new(
                            ErrorKind::InvalidData,
                            "recovered PoS2 proof failed consensus verification",
                        ));
                    }
                    self.counters
                        .recovered_proofs
                        .fetch_add(1, Ordering::Relaxed);
                    proofs
                        .send(NewProofOfSpace {
                            challenge_hash: point.challenge_hash,
                            sp_hash: point.sp_hash,
                            plot_identifier: format!(
                                "{}{}",
                                hex::encode(quality),
                                plot.path.identifier()
                            ),
                            proof,
                            signage_point_index: point.signage_point_index,
                            include_source_signature_data: false,
                            farmer_reward_address_override: None,
                            fee_info: None,
                        })
                        .await
                        .map_err(|_| {
                            Error::new(ErrorKind::BrokenPipe, "PoS2 proof consumer stopped")
                        })?;
                    emitted += 1;
                    if self
                        .config
                        .max_proofs_per_signage_point
                        .is_some_and(|limit| emitted >= limit)
                    {
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }
}

fn grouped_filter(
    constants: &ConsensusConstants,
    point: &NewSignagePointHarvester,
    strength: u8,
) -> Option<(Bytes32, u8)> {
    let challenge = point.filter_challenge?;
    // Scheduled private upgrades can lower the legacy strength cap.
    let rules = constants.proof_rules_at_height(point.last_tx_height);
    let bits = plot_filter_bits_v2(&rules, point.last_tx_height, strength)?;
    Some((challenge, bits))
}

fn eligible(
    constants: &ConsensusConstants,
    point: &NewSignagePointHarvester,
    contract: Option<Bytes32>,
    strength: u8,
    quality: Bytes32,
) -> Result<bool, Error> {
    let iters = |difficulty| {
        calculate_iterations_quality_v2_at_height(
            constants,
            strength,
            quality,
            difficulty,
            point.sp_hash,
            point.last_tx_height,
        )
    };
    if iters(point.difficulty) < calculate_sp_interval_iters(constants, point.sub_slot_iters)? {
        return Ok(true);
    }
    for difficulty in &point.pool_difficulties {
        if Some(difficulty.pool_contract_puzzle_hash) == contract
            && iters(difficulty.difficulty)
                < calculate_sp_interval_iters(constants, difficulty.sub_slot_iters)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn recover_local(
    disk: &mut DiskHarvester,
    chain: &Chain,
    challenge: Bytes32,
    backend: Pos2Backend,
    device: usize,
    cancelled: &AtomicBool,
) -> Result<Vec<u8>, Error> {
    check_cancelled(cancelled)?;
    match backend {
        Pos2Backend::Cpu => {
            let mut engine = CpuHasher::new(disk.params());
            disk.prove_with_engine(chain, challenge, cancelled, &mut engine)
                .map(|candidate| candidate.proof)
        }
        Pos2Backend::Vulkan => {
            #[cfg(feature = "vulkan")]
            {
                let mut engine =
                    dg_xch_pos::pos2::vulkan::Hasher::for_params(disk.params(), device)?;
                disk.prove_with_engine(chain, challenge, cancelled, &mut engine)
                    .map(|candidate| candidate.proof)
            }
            #[cfg(not(feature = "vulkan"))]
            {
                let _ = device;
                Err(Error::new(
                    ErrorKind::Unsupported,
                    "rebuild dg_xch_farmer with feature vulkan",
                ))
            }
        }
        _ => Err(Error::new(
            ErrorKind::InvalidInput,
            "unresolved PoS2 proof backend",
        )),
    }
}

fn discover(
    paths: &[PathBuf],
    keys: &FarmingKeys,
    constants: &ConsensusConstants,
    memory_bytes: u64,
    running: &AtomicBool,
) -> Result<HashMap<String, Arc<FarmingPlot>>, Error> {
    let mut by_id = HashMap::<_, Arc<FarmingPlot>>::new();
    for path in paths {
        if !running.load(Ordering::Acquire) {
            return Err(Error::new(ErrorKind::Interrupted, "farmer stopped"));
        }
        match FarmingPlot::open(path.clone(), keys, constants) {
            Ok(plot) => {
                // A ranked copy that cannot be opened must not hide a usable duplicate.
                if plot.info.is_ranked() {
                    let required = if plot.info.is_layered() {
                        dg_xch_plotter::packed::layered_reader_bytes
                    } else if plot.info.is_rectangular() {
                        dg_xch_plotter::packed::rectangle_reader_bytes
                    } else {
                        dg_xch_plotter::packed::ranked_reader_bytes
                    };
                    let required = required(plot.info.k, plot.info.group_size);
                    if memory_bytes < required {
                        warn!(
                            "Skipping ranked PoS2 group {}. Set PoS2 memory_mib to at least {} (configured {}).",
                            path.display(),
                            required.div_ceil(1 << 20),
                            memory_bytes >> 20
                        );
                        continue;
                    }
                    // Header inspection alone cannot catch a corrupt member
                    // trailer. Opening the reader checks all offsets and
                    // leaves the individual bitmaps and rectangles on disk.
                    match dg_xch_plotter::reader::PlotReader::open_for_challenge(
                        path,
                        constants.is_testnet,
                        memory_bytes,
                    ) {
                        Ok(reader) if reader.info == plot.info => {}
                        Ok(_) => {
                            warn!("PoS2 plot {} changed during discovery", path.display());
                            continue;
                        }
                        Err(error) => {
                            warn!("Cannot open ranked PoS2 group {}: {error}", path.display());
                            continue;
                        }
                    }
                }
                let id = (plot.info.group_id.is_some(), plot.info.plot_id);
                if let Some(kept) = by_id.get_mut(&id) {
                    if kept.info.group_size == plot.info.group_size {
                        warn!(
                            "Skipping duplicate PoS2 plot {}. Only one copy of a plot identity can farm.",
                            path.display()
                        );
                        continue;
                    }
                    // Groups start at member zero, so the smaller group is a prefix.
                    let mut skipped = Arc::new(plot);
                    if skipped.info.group_size > kept.info.group_size {
                        std::mem::swap(kept, &mut skipped);
                    }
                    warn!(
                        "Skipping overlapping PoS2 group {} ({} members). Farming {} ({} members).",
                        skipped.path.path.display(),
                        skipped.info.group_size,
                        kept.path.path.display(),
                        kept.info.group_size
                    );
                    continue;
                }
                if by_id.len() == MAX_DISCOVERED_PLOTS {
                    return Err(Error::other("PoS2 plot registry limit exceeded"));
                }
                by_id.try_reserve(1).map_err(Error::other)?;
                by_id.insert(id, Arc::new(plot));
            }
            Err(error) => warn!("Cannot farm PoS2 plot {}: {error}", path.display()),
        }
    }
    let mut plots = HashMap::new();
    plots.try_reserve(by_id.len()).map_err(Error::other)?;
    for plot in by_id.into_values() {
        plots.insert(plot.path.identifier().to_owned(), plot);
    }
    Ok(plots)
}

async fn wait_for_shutdown(running: &AtomicBool) {
    while running.load(Ordering::Acquire) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn read_bounded(input: impl AsyncRead + Unpin, maximum: usize) -> Result<Vec<u8>, Error> {
    let mut result = Vec::new();
    result
        .try_reserve_exact(maximum + 1)
        .map_err(Error::other)?;
    input
        .take(maximum as u64 + 1)
        .read_to_end(&mut result)
        .await?;
    if result.len() > maximum {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "CUDA helper output limit exceeded",
        ));
    }
    Ok(result)
}

async fn helper_output(mut command: Command) -> Result<Vec<u8>, Error> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::other("missing CUDA helper stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| Error::other("missing CUDA helper stderr"))?;
    let completed = tokio::try_join!(
        child.wait(),
        read_bounded(stdout, MAX_HELPER_OUTPUT),
        read_bounded(stderr, MAX_HELPER_OUTPUT)
    );
    match completed {
        Ok((status, output, _)) if status.success() => Ok(output),
        Ok((status, _, _)) => Err(Error::other(format!(
            "CUDA proof helper exited with {status}"
        ))),
        Err(error) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            Err(error)
        }
    }
}

async fn select_backend(config: &Pos2HarvesterConfig) -> Result<(Pos2Backend, usize), Error> {
    let cuda = if matches!(config.backend, Pos2Backend::Auto | Pos2Backend::Cuda) {
        if let Some(helper) = &config.cuda_helper {
            let mut command = Command::new(helper);
            command
                .arg("--probe-device")
                .arg("--device")
                .arg(config.device.to_string());
            match tokio::time::timeout(Duration::from_secs(15), helper_output(command)).await {
                Ok(Ok(output)) => {
                    let probe = std::str::from_utf8(&output)
                        .map_err(Error::other)
                        .and_then(|text| parse_cuda_probe(text, config.device));
                    match probe {
                        Ok(device) => Some(device),
                        Err(error) if config.backend == Pos2Backend::Cuda => return Err(error),
                        Err(error) => {
                            log::warn!("PoS2 CUDA probe failed: {error}");
                            None
                        }
                    }
                }
                Ok(Err(error)) if config.backend == Pos2Backend::Cuda => return Err(error),
                Err(_) if config.backend == Pos2Backend::Cuda => {
                    return Err(Error::new(
                        ErrorKind::TimedOut,
                        "CUDA device probe timed out",
                    ));
                }
                _ => None,
            }
        } else {
            None
        }
    } else {
        None
    };
    if let Some(device) = &cuda {
        log::info!(
            "PoS2 automatic selection found CUDA device {}",
            device.ordinal
        );
        return Ok((Pos2Backend::Cuda, device.ordinal));
    }
    #[cfg(feature = "vulkan")]
    let vulkan: Vec<GpuDevice> = tokio::task::spawn_blocking(|| {
        dg_xch_pos::pos2::vulkan::adapters()
            .into_iter()
            .filter(|adapter| {
                let initialized = std::panic::catch_unwind(|| {
                    let params = ProofParams::new(Bytes32::default(), 28, 2, false)?;
                    dg_xch_pos::pos2::vulkan::Hasher::for_params(&params, adapter.ordinal)
                });
                match initialized {
                    Ok(Ok(_)) => true,
                    Ok(Err(error)) => {
                        log::warn!(
                            "PoS2 Vulkan device {} unavailable: {error}",
                            adapter.ordinal
                        );
                        false
                    }
                    Err(_) => {
                        log::warn!(
                            "PoS2 Vulkan device {} initialization panicked",
                            adapter.ordinal
                        );
                        false
                    }
                }
            })
            .map(|adapter| GpuDevice {
                ordinal: adapter.ordinal,
                vendor: adapter.vendor,
                name: adapter.name,
            })
            .collect()
    })
    .await
    .or_else(|error| {
        if config.backend == Pos2Backend::Auto {
            log::warn!("PoS2 Vulkan discovery failed: {error}");
            Ok(Vec::new())
        } else {
            Err(error)
        }
    })
    .map_err(Error::other)?;
    #[cfg(not(feature = "vulkan"))]
    let vulkan: Vec<GpuDevice> = Vec::new();
    let preference = match config.backend {
        Pos2Backend::Auto => GpuPreference::Auto,
        Pos2Backend::Cuda => GpuPreference::Cuda(config.device),
        Pos2Backend::Vulkan => GpuPreference::Vulkan(config.device),
        Pos2Backend::Cpu => return Ok((Pos2Backend::Cpu, 0)),
    };
    let selection = match select_gpu(preference, cuda.as_ref(), &vulkan) {
        Ok(selection) => selection,
        Err(error) if config.backend == Pos2Backend::Auto => {
            log::warn!("PoS2 GPU selection unavailable; using CPU: {error}");
            return Ok((Pos2Backend::Cpu, 0));
        }
        Err(error) => return Err(error),
    };
    Ok((
        match selection.backend {
            GpuBackend::Cuda => Pos2Backend::Cuda,
            GpuBackend::Vulkan => Pos2Backend::Vulkan,
        },
        selection.device.ordinal,
    ))
}

async fn recover_cuda(
    config: &Pos2HarvesterConfig,
    path: &Path,
    params: &ProofParams,
    index: u16,
    chain: &Chain,
    challenge: Bytes32,
    cancelled: &AtomicBool,
) -> Result<Vec<u8>, Error> {
    check_cancelled(cancelled)?;
    let quality = quality_hash(&chain.fragments, params.strength());
    let mut command = Command::new(
        config
            .cuda_helper
            .as_ref()
            .ok_or_else(|| Error::other("CUDA proof helper is not configured"))?,
    );
    command
        .arg("--prove-plot")
        .arg(path)
        .arg("--challenge")
        .arg(hex::encode(challenge))
        .arg("--quality")
        .arg(hex::encode(quality))
        .arg("--device")
        .arg(config.device.to_string())
        .arg("--memory-mib")
        .arg(config.memory_mib.to_string())
        .arg("--max-entries")
        .arg(config.max_entries.to_string())
        .arg("--max-work")
        .arg(config.max_work.to_string());
    if params.group_id().is_some() {
        command.arg("--index").arg(index.to_string());
    }
    if params.is_testnet() {
        command.arg("--testnet");
    }
    let output = helper_output(command).await?;
    check_cancelled(cancelled)?;
    decode_cuda_proof(&output, params, chain, challenge)
}

fn decode_cuda_proof(
    output: &[u8],
    params: &ProofParams,
    chain: &Chain,
    challenge: Bytes32,
) -> Result<Vec<u8>, Error> {
    if output.len() > MAX_HELPER_OUTPUT {
        return Err(Error::other("CUDA helper output limit exceeded"));
    }
    let text = std::str::from_utf8(output)
        .map_err(Error::other)?
        .trim_end_matches(['\r', '\n']);
    let (quality, proof) = text
        .strip_prefix("quality=")
        .and_then(|text| text.split_once(" proof="))
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "invalid CUDA proof response"))?;
    let expected = quality_hash(&chain.fragments, params.strength());
    let quality = quality.strip_prefix("0x").unwrap_or(quality);
    if quality != hex::encode(expected) || proof.len() != usize::from(params.k()) * 32 {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "CUDA returned an unexpected quality or proof length",
        ));
    }
    let proof = hex::decode(proof).map_err(Error::other)?;
    let fragments = ProofValidator::new(params.clone())?
        .validate_packed_proof(&proof, challenge)
        .ok_or_else(|| Error::new(ErrorKind::InvalidData, "CUDA returned an invalid proof"))?;
    if fragments != chain.fragments {
        return Err(Error::new(
            ErrorKind::InvalidData,
            "CUDA proof does not recover the requested chain",
        ));
    }
    Ok(proof)
}

#[cfg(test)]
mod tests {
    use super::*;
    use blst::BLST_ERROR;
    use blst::min_pk::{AggregateSignature, Signature};
    use dg_xch_core::blockchain::proof_of_space::generate_taproot_sk;
    use dg_xch_core::consensus::chain_definition::ChainDefinition;
    use dg_xch_core::constants::AUG_SCHEME_DST;
    use dg_xch_core::protocols::harvester::PoolDifficulty;
    use dg_xch_pos::pos2::compact::{CompactPlot, PackedChunk};
    use zeroize::Zeroizing;

    fn constants() -> ConsensusConstants {
        ChainDefinition::development("farmer-pos2-unit-fixture".into())
            .constants()
            .unwrap()
    }

    fn fixture(
        directory: &Path,
        strength: u8,
        portable: bool,
    ) -> (PathBuf, FarmingKeys, SecretKey) {
        let farmer = SecretKey::key_gen(&[3u8; 32], &[]).unwrap();
        let pool = SecretKey::key_gen(&[4u8; 32], &[]).unwrap();
        let contract = Bytes32::from([5; 32]);
        let master = SecretKey::key_gen(&[6u8; 32], &[]).unwrap();
        let local = master_sk_to_local_sk(&master).unwrap();
        let plot_key =
            generate_plot_public_key(&local.sk_to_pk(), &farmer.sk_to_pk(), portable).unwrap();
        let plot_id = calculate_plot_id_v2(
            strength,
            plot_key.to_bytes().into(),
            (!portable).then(|| pool.sk_to_pk().to_bytes().into()),
            portable.then_some(contract),
            513,
            7,
        );
        let params = ProofParams::new(plot_id, 28, strength, constants().is_testnet).unwrap();
        let mut memo = Zeroizing::new(Vec::new());
        if portable {
            memo.extend_from_slice(contract.as_ref());
        } else {
            memo.extend_from_slice(&pool.sk_to_pk().to_bytes());
        }
        memo.extend_from_slice(&farmer.sk_to_pk().to_bytes());
        memo.extend_from_slice(&master.to_bytes());
        let path = directory.join("fixture.plot");
        let mut output = File::create(&path).unwrap();
        dg_xch_plotter::format::write_packed_chunks(
            &mut output,
            &params,
            4096,
            513,
            7,
            &memo,
            &AtomicBool::new(false),
            |_| {
                Ok(PackedChunk {
                    count: 0,
                    deltas: Vec::new(),
                    stubs: Vec::new(),
                })
            },
        )
        .unwrap();
        (
            path,
            FarmingKeys {
                #[cfg(feature = "falcon")]
                falcon: None,
                farmer_public_keys: vec![farmer.sk_to_pk().to_bytes().into()],
                pool_public_keys: vec![pool.sk_to_pk().to_bytes().into()],
                pool_contract_hashes: vec![contract],
            },
            farmer,
        )
    }

    #[test]
    fn portable_partial_signatures_accept_one_message_only_for_pool_plots() {
        for portable in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let (path, keys, _) = fixture(directory.path(), 5, portable);
            let plot = FarmingPlot::open(path, &keys, &constants()).unwrap();
            for count in [0, 1, 2, 3] {
                let request = RequestSignatures {
                    plot_identifier: plot.path.identifier().to_string(),
                    challenge_hash: [10; 32].into(),
                    sp_hash: [11; 32].into(),
                    messages: vec![[12; 32].into(); count],
                    message_data: None,
                    rc_block_unfinished: None,
                };
                assert_eq!(
                    plot.sign(request).is_ok(),
                    count == 2 || portable && count == 1
                );
            }
        }
    }

    #[cfg(feature = "falcon")]
    #[test]
    fn falcon_portable_plots_bind_contract_and_sign_with_existing_plot_identity() {
        use dg_xch_core::signatures::{
            SignatureSigner, falcon_block::public_key_id, falcon_keys::FalconKeyring,
        };
        let constants = ChainDefinition::falcon_development("Falcon portable fixture".into())
            .constants()
            .unwrap();
        let keys = Arc::new(FalconKeyring::generate(1).unwrap());
        let key = public_key_id(&keys.plots[0].plot.public_key());
        let contract = Bytes32::from([5; 32]);
        for portable in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let pool = (!portable).then(|| public_key_id(&keys.plots[0].pool.public_key()));
            let binding = portable.then_some(contract);
            let id = calculate_plot_id_v2(2, key, pool, binding, 0, 0);
            let params =
                ProofParams::new(id, constants.plot_size_v2, 2, constants.is_testnet).unwrap();
            let mut memo = b"DGXFAL02".to_vec();
            memo.resize(32, 0);
            if let Some(pool) = pool {
                memo.extend_from_slice(pool.as_ref());
            }
            if let Some(contract) = binding {
                memo.extend_from_slice(contract.as_ref());
            }
            memo.extend_from_slice(key.as_ref());
            let path = directory.path().join("falcon.plot");
            let native = dg_xch_pos::pos2::compact::CompactPlot::build(
                params,
                dg_xch_pos::pos2::plotting::PlotLimits {
                    memory_bytes: 64 * 1024 * 1024,
                    max_entries: 1 << 20,
                    max_work: 10_000_000,
                },
                &AtomicBool::new(false),
            )
            .unwrap();
            dg_xch_plotter::format::write_compact(
                &mut File::create(&path).unwrap(),
                &native,
                0,
                0,
                &memo,
                &AtomicBool::new(false),
            )
            .unwrap();
            let farming_keys = FarmingKeys {
                falcon: Some(keys.clone()),
                farmer_public_keys: Vec::new(),
                pool_public_keys: Vec::new(),
                pool_contract_hashes: vec![contract],
            };
            let plot = FarmingPlot::open(path.clone(), &farming_keys, &constants).unwrap();
            assert_eq!(plot.info.portable, portable);
            assert_eq!(
                plot.proof(plot.info.index, [6; 32].into(), Vec::new())
                    .pool_contract_puzzle_hash,
                binding
            );
            let messages = vec![[7; 32].into(); if portable { 1 } else { 2 }];
            let signed = plot
                .sign(RequestSignatures {
                    plot_identifier: plot.path.identifier().to_string(),
                    challenge_hash: [8; 32].into(),
                    sp_hash: [9; 32].into(),
                    messages: messages.clone(),
                    message_data: None,
                    rc_block_unfinished: None,
                })
                .unwrap();
            let expected = signed
                .message_signatures
                .iter()
                .map(|(message, signature)| (key, message.const_bytes().to_vec(), *signature))
                .collect::<Vec<_>>();
            assert!(
                signed
                    .authorization
                    .as_ref()
                    .unwrap()
                    .verify_messages(constants.genesis_challenge, &expected)
            );
            let wrong = FarmingKeys {
                falcon: Some(Arc::new(FalconKeyring::generate(1).unwrap())),
                ..farming_keys
            };
            assert!(FarmingPlot::open(path, &wrong, &constants).is_err());
        }
    }

    #[test]
    fn k28_discovery_preserves_metadata_and_signs_with_the_memo_identity() {
        for portable in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let (path, keys, farmer) = fixture(directory.path(), 5, portable);
            let plot = FarmingPlot::open(path, &keys, &constants()).unwrap();
            let proof = plot.proof(plot.info.index, Bytes32::from([7; 32]), Vec::new());
            assert_eq!(
                (
                    proof.version,
                    proof.size,
                    proof.strength,
                    proof.plot_index,
                    proof.meta_group
                ),
                (1, 0, 5, 513, 7)
            );
            assert_eq!(proof.get_plot_id(), Some(Bytes32::from(plot.info.plot_id)));
            let messages = vec![Bytes32::from([8; 32]), Bytes32::from([9; 32])];
            let response = plot
                .sign(RequestSignatures {
                    plot_identifier: format!("{}{}", "00".repeat(32), plot.path.identifier()),
                    challenge_hash: Bytes32::from([10; 32]),
                    sp_hash: messages[0],
                    messages: messages.clone(),
                    message_data: None,
                    rc_block_unfinished: None,
                })
                .unwrap();
            let aggregate_key = PublicKey::from_bytes(plot.plot_public_key.as_ref()).unwrap();
            for (message, signature) in response.message_signatures {
                let local = Signature::from_bytes(signature.as_ref()).unwrap();
                let farmer_signature = sign_prepend(&farmer, message.as_ref(), &aggregate_key);
                let taproot = portable.then(|| {
                    sign_prepend(
                        &generate_taproot_sk(
                            &plot.local_secret.as_ref().unwrap().sk_to_pk(),
                            &farmer.sk_to_pk(),
                        )
                        .unwrap(),
                        message.as_ref(),
                        &aggregate_key,
                    )
                });
                let mut signatures = vec![&local, &farmer_signature];
                if let Some(signature) = &taproot {
                    signatures.push(signature);
                }
                let aggregate = AggregateSignature::aggregate(&signatures, true)
                    .unwrap()
                    .to_signature();
                assert_eq!(
                    aggregate.verify(
                        true,
                        message.as_ref(),
                        AUG_SCHEME_DST,
                        &aggregate_key.to_bytes(),
                        &aggregate_key,
                        true
                    ),
                    BLST_ERROR::BLST_SUCCESS
                );
            }
        }
    }

    #[test]
    fn k28_discovery_rejects_wrong_keys_and_network_parameters() {
        let directory = tempfile::tempdir().unwrap();
        let (path, mut keys, _) = fixture(directory.path(), 2, false);
        let mut wrong_constants = constants();
        wrong_constants.plot_size_v2 = 30;
        assert!(FarmingPlot::open(path.clone(), &keys, &wrong_constants).is_err());
        keys.pool_public_keys.clear();
        assert!(FarmingPlot::open(path.clone(), &keys, &constants()).is_err());
        keys.farmer_public_keys.clear();
        assert!(FarmingPlot::open(path, &keys, &constants()).is_err());
    }

    #[tokio::test]
    async fn k28_discovery_deduplicates_plot_ids_and_honors_shutdown() {
        let directory = tempfile::tempdir().unwrap();
        let (path, keys, _) = fixture(directory.path(), 2, true);
        std::fs::copy(&path, directory.path().join("duplicate.plot")).unwrap();
        let directories = vec![directory.path().to_path_buf()];
        let inventory = PlotInventory::scan(directories).await.unwrap();
        let paths = inventory.paths(PlotFormat::Pos2);
        assert_eq!(
            discover(
                &paths,
                &keys,
                &constants(),
                256 << 20,
                &AtomicBool::new(true)
            )
            .unwrap()
            .len(),
            1
        );
        assert!(
            discover(
                &paths,
                &keys,
                &constants(),
                256 << 20,
                &AtomicBool::new(false)
            )
            .is_err()
        );
    }

    fn synthetic_member(params: ProofParams) -> Result<CompactPlot, Error> {
        // Eight evenly spaced values per k18 region suffice for these encoders.
        CompactPlot::from_sorted_fragments(
            params,
            (0..1u64 << 15).map(|i| i << 21).collect(),
            [1 << 18, 0, 0, 1 << 15],
            &AtomicBool::new(false),
        )
    }

    fn single_group(directory: &Path) -> (PathBuf, FarmingKeys, ConsensusConstants) {
        let (_, keys, _) = fixture(directory, 2, true);
        let mut constants = dg_xch_core::consensus::constants::MAINNET;
        constants.plot_size_v2 = 18;
        let request = dg_xch_plotter::PlotRequest {
            farmer_public_key: keys.farmer_public_keys[0].const_bytes(),
            pool: dg_xch_plotter::PoolBinding::Contract(keys.pool_contract_hashes[0].const_bytes()),
            k: 18,
            strength: constants.min_plot_strength,
            index: 0,
            meta_group: 0,
            testnet: false,
        };
        let single = directory.join("single.GPLOT");
        dg_xch_plotter::create_compact_with_engine(
            &request,
            &single,
            PlotLimits::default(),
            &AtomicBool::new(false),
            |params, _, _| synthetic_member(params),
        )
        .unwrap();
        (single, keys, constants)
    }

    #[test]
    fn discovery_checks_ranked_memory_before_deduplicating() {
        check_ranked_discovery(GroupStorage::Ranked);
    }

    #[test]
    fn discovery_checks_rectangle_memory_before_deduplicating() {
        check_ranked_discovery(GroupStorage::Rectangles);
    }

    #[test]
    fn discovery_checks_layered_memory_before_deduplicating() {
        check_ranked_discovery(GroupStorage::Layered);
    }

    #[test]
    fn damaged_ranked_trailer_cannot_hide_a_healthy_duplicate() {
        let directory = tempfile::tempdir().unwrap();
        let (standard, keys, constants) = single_group(directory.path());
        let running = AtomicBool::new(true);
        type Transcode = fn(
            &std::path::Path,
            &std::path::Path,
            &AtomicBool,
        ) -> std::io::Result<dg_xch_plotter::PlotInfo>;
        for (name, convert) in [
            (
                "ranked",
                dg_xch_plotter::packed::transcode_ranked as Transcode,
            ),
            ("rectangles", dg_xch_plotter::packed::transcode_rectangles),
            ("layered", dg_xch_plotter::packed::transcode_layered),
        ] {
            let corrupt = directory.path().join(format!("corrupt-{name}.dgplot"));
            convert(&standard, &corrupt, &AtomicBool::new(false)).unwrap();
            let mut bytes = std::fs::read(&corrupt).unwrap();
            let trailer = bytes.len() - 8;
            bytes[trailer..].fill(0);
            std::fs::write(&corrupt, bytes).unwrap();
            let mut paths = [corrupt, standard.clone()];
            for _ in 0..2 {
                let plots = discover(&paths, &keys, &constants, 256 << 20, &running).unwrap();
                assert_eq!(plots.len(), 1);
                assert_eq!(plots.values().next().unwrap().path.path, standard);
                paths.reverse();
            }
        }
    }

    fn check_ranked_discovery(storage: GroupStorage) {
        let directory = tempfile::tempdir().unwrap();
        let (single, keys, constants) = single_group(directory.path());
        let ranked = directory.path().join("ranked.dgplot");
        let convert = if storage == GroupStorage::Layered {
            dg_xch_plotter::packed::transcode_layered
        } else if storage == GroupStorage::Rectangles {
            dg_xch_plotter::packed::transcode_rectangles
        } else {
            dg_xch_plotter::packed::transcode_ranked
        };
        let info = convert(&single, &ranked, &AtomicBool::new(false)).unwrap();
        assert!(info.is_ranked() && info.is_packed());
        assert_eq!(info.is_rectangular(), storage != GroupStorage::Ranked);
        assert_eq!(info.is_layered(), storage == GroupStorage::Layered);
        let required = if storage == GroupStorage::Layered {
            dg_xch_plotter::packed::layered_reader_bytes(info.k, info.group_size)
        } else if storage == GroupStorage::Rectangles {
            dg_xch_plotter::packed::rectangle_reader_bytes(info.k, info.group_size)
        } else {
            dg_xch_plotter::packed::ranked_reader_bytes(info.k, info.group_size)
        };
        let paths = [ranked, single];
        let running = AtomicBool::new(true);
        let scan = |paths: &[PathBuf], budget| {
            discover(paths, &keys, &constants, budget, &running).unwrap()
        };
        assert!(scan(&paths[..1], required - 1).is_empty());
        for (budget, expected) in [(required - 1, &paths[1]), (required, &paths[0])] {
            let plots = scan(&paths, budget);
            assert_eq!(plots.len(), 1);
            assert_eq!(&plots.values().next().unwrap().path.path, expected);
        }
    }

    #[test]
    fn discovery_keeps_the_largest_overlapping_group_in_either_order() {
        let directory = tempfile::tempdir().unwrap();
        let (single, keys, constants) = single_group(directory.path());
        let metadata = dg_xch_plotter::read_metadata(&single).unwrap();
        let group = metadata.info.group_id.unwrap().into();
        let members = [0, 1].map(|index| {
            synthetic_member(
                ProofParams::for_group(group, index, 0, 18, metadata.info.strength).unwrap(),
            )
            .unwrap()
        });
        let larger = directory.path().join("larger.dgplot");
        dg_xch_plotter::packed::write_indexed_compact(
            &mut File::create(&larger).unwrap(),
            &members,
            0,
            &metadata.memo,
            &AtomicBool::new(false),
        )
        .unwrap();
        let mut paths = [single, larger.clone()];
        for _ in 0..2 {
            let plots =
                discover(&paths, &keys, &constants, 256 << 20, &AtomicBool::new(true)).unwrap();
            assert_eq!(plots.len(), 1);
            let kept = plots.values().next().unwrap();
            assert_eq!(kept.path.path, larger);
            assert_eq!(kept.info.group_size, 2);
            paths.reverse();
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum GroupStorage {
        Standard,
        Packed,
        Dense,
        Indexed,
        Ranked,
        Rectangles,
        Layered,
    }

    #[tokio::test]
    #[ignore = "creates and farms a two-member k18 beta plot group in release mode"]
    async fn farms_public_grouped_signage_point() {
        farm_public_group(GroupStorage::Standard).await;
    }

    #[tokio::test]
    #[ignore = "creates and farms an experimental k18 packed group in release mode"]
    async fn farms_packed_signage_point() {
        farm_public_group(GroupStorage::Packed).await;
    }

    #[tokio::test]
    #[ignore = "creates and farms a dense k18 group in release mode"]
    async fn farms_dense_signage_point() {
        farm_public_group(GroupStorage::Dense).await;
    }

    #[tokio::test]
    #[ignore = "creates, indexes and farms a two-member k18 group in release mode"]
    async fn farms_indexed_signage_point() {
        farm_public_group(GroupStorage::Indexed).await;
    }

    #[tokio::test]
    #[ignore = "creates, ranks and farms a two-member k18 group in release mode"]
    async fn farms_ranked_signage_point() {
        farm_public_group(GroupStorage::Ranked).await;
    }

    #[tokio::test]
    #[ignore = "creates, converts and farms a two-member k18 rectangle test group in release mode"]
    async fn farms_rectangles_signage_point() {
        farm_public_group(GroupStorage::Rectangles).await;
    }

    #[tokio::test]
    #[ignore = "creates, converts and farms a two-member k18 DGXP v1 group in release mode"]
    async fn farms_layered_signage_point() {
        farm_public_group(GroupStorage::Layered).await;
    }

    async fn farm_public_group(storage: GroupStorage) {
        let farmer = SecretKey::key_gen(&[3; 32], &[]).unwrap();
        let pool = SecretKey::key_gen(&[4; 32], &[]).unwrap();
        let mut constants = dg_xch_core::consensus::constants::MAINNET;
        constants.hard_fork2_height = 0;
        constants.plot_size_v2 = 18;
        constants.number_zero_bits_plot_filter_v2 = 0;
        let keys = FarmingKeys {
            #[cfg(feature = "falcon")]
            falcon: None,
            farmer_public_keys: vec![farmer.sk_to_pk().to_bytes().into()],
            pool_public_keys: vec![pool.sk_to_pk().to_bytes().into()],
            pool_contract_hashes: Vec::new(),
        };
        farm_grouped_signage_point(
            constants,
            keys,
            farmer.sk_to_pk().to_bytes(),
            pool.sk_to_pk().to_bytes(),
            storage,
        )
        .await;
    }

    #[cfg(feature = "falcon")]
    #[tokio::test]
    #[ignore = "creates and farms a two-member k18 Falcon group in release mode"]
    async fn farms_private_grouped_falcon_signage_point() {
        use dg_xch_core::signatures::{
            SignatureSigner, falcon_block::public_key_id, falcon_keys::FalconKeyring,
        };
        let mut definition = ChainDefinition::falcon_development("falcon grouped farming".into());
        definition.chia_hf2_activation_height = Some(99);
        let constants = definition.constants().unwrap();
        let keyring = Arc::new(FalconKeyring::generate(1).unwrap());
        let farmer = public_key_id(&keyring.plots[0].plot.public_key()).const_bytes();
        let pool = public_key_id(&keyring.plots[0].pool.public_key()).const_bytes();
        let keys = FarmingKeys {
            falcon: Some(keyring),
            farmer_public_keys: Vec::new(),
            pool_public_keys: Vec::new(),
            pool_contract_hashes: Vec::new(),
        };
        farm_grouped_signage_point(constants, keys, farmer, pool, GroupStorage::Standard).await;
    }

    async fn farm_grouped_signage_point(
        constants: ConsensusConstants,
        keys: FarmingKeys,
        farmer: [u8; 48],
        pool: [u8; 48],
        storage: GroupStorage,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let request = dg_xch_plotter::PlotRequest {
            farmer_public_key: farmer,
            pool: dg_xch_plotter::PoolBinding::PublicKey(pool),
            k: constants.plot_size_v2,
            strength: constants.min_plot_strength,
            index: 0,
            meta_group: 0,
            testnet: constants.is_testnet,
        };
        let (name, members) = match storage {
            GroupStorage::Packed | GroupStorage::Dense => ("fixture.gplot", 1),
            GroupStorage::Standard
            | GroupStorage::Indexed
            | GroupStorage::Ranked
            | GroupStorage::Rectangles
            | GroupStorage::Layered => ("fixture.gplot", 2),
        };
        let source = directory.path().join(name);
        let cancelled = AtomicBool::new(false);
        let info = dg_xch_plotter::create_group_for_profile_with_engine(
            &request,
            constants.signature_profile,
            &source,
            members,
            PlotLimits::default(),
            &cancelled,
            dg_xch_pos::pos2::compact::CompactPlot::build,
        )
        .unwrap();
        let info = match storage {
            GroupStorage::Packed
            | GroupStorage::Dense
            | GroupStorage::Indexed
            | GroupStorage::Ranked
            | GroupStorage::Rectangles
            | GroupStorage::Layered => {
                let target = directory.path().join("converted.dgplot");
                let convert = if storage == GroupStorage::Layered {
                    dg_xch_plotter::packed::transcode_layered
                } else if storage == GroupStorage::Rectangles {
                    dg_xch_plotter::packed::transcode_rectangles
                } else if storage == GroupStorage::Ranked {
                    dg_xch_plotter::packed::transcode_ranked
                } else if storage == GroupStorage::Indexed {
                    dg_xch_plotter::packed::transcode_indexed
                } else if storage == GroupStorage::Packed {
                    dg_xch_plotter::packed::transcode_golomb
                } else {
                    dg_xch_plotter::packed::transcode_dense
                };
                let converted = convert(&source, &target, &cancelled).unwrap();
                assert_eq!(converted.group_id, info.group_id);
                // Only the converted plot should be available for discovery and recovery.
                std::fs::remove_file(source).unwrap();
                converted
            }
            GroupStorage::Standard => info,
        };
        assert_eq!(info.group_size, members);
        assert_eq!(info.is_packed(), storage != GroupStorage::Standard);
        assert_eq!(info.is_dense(), storage == GroupStorage::Dense);
        assert_eq!(info.is_indexed(), storage == GroupStorage::Indexed);
        assert_eq!(
            info.is_ranked(),
            matches!(
                storage,
                GroupStorage::Ranked | GroupStorage::Rectangles | GroupStorage::Layered
            )
        );
        assert_eq!(
            info.is_rectangular(),
            matches!(storage, GroupStorage::Rectangles | GroupStorage::Layered)
        );
        assert_eq!(info.is_layered(), storage == GroupStorage::Layered);
        let backend = match std::env::var("POS2_TEST_BACKEND").as_deref() {
            Ok("vulkan") => Pos2Backend::Vulkan,
            Ok("cuda") => Pos2Backend::Cuda,
            Ok("cpu") | Err(_) => Pos2Backend::Cpu,
            Ok(other) => panic!("unknown PoS2 test backend {other}"),
        };
        let config = Pos2HarvesterConfig {
            backend,
            cuda_helper: std::env::var_os("DGX_PLOTTER_CUDA").map(PathBuf::from),
            deadline_ms: 120_000,
            max_proofs_per_signage_point: Some(1),
            ..Default::default()
        };
        let harvester = Pos2Harvester::new(
            config,
            &[directory.path().to_path_buf()],
            Arc::new(keys),
            constants,
            Arc::new(AtomicBool::new(true)),
        )
        .await
        .unwrap();
        assert_eq!(harvester.status().loaded_plots, 1);
        let mut point = NewSignagePointHarvester {
            challenge_hash: [0; 32].into(),
            sp_hash: [7; 32].into(),
            difficulty: 0,
            sub_slot_iters: constants.sub_slot_iters_starting,
            signage_point_index: 17,
            pool_difficulties: Vec::new(),
            filter_prefix_bits: 0,
            peak_height: 100,
            last_tx_height: 99,
            filter_challenge: None,
        };
        let (send, mut recv) = tokio::sync::mpsc::channel(1);
        harvester
            .farm(Arc::new(point.clone()), point.peak_height, send)
            .await
            .unwrap();
        assert!(recv.recv().await.is_none());
        point.filter_challenge = Some([8; 32].into());
        if let Some(at) = constants.chia_hf2_activation_height {
            let mut earlier = point.clone();
            earlier.last_tx_height = at - 1;
            let (send, mut recv) = tokio::sync::mpsc::channel(1);
            harvester
                .farm(Arc::new(earlier), point.peak_height, send)
                .await
                .unwrap();
            assert!(recv.recv().await.is_none());
            assert_eq!(harvester.status().filter_passes, 0);
        }
        for counter in 0u32..128 {
            point.challenge_hash = dg_xch_core::utils::hash_256(counter.to_le_bytes()).into();
            let (send, mut recv) = tokio::sync::mpsc::channel(1);
            harvester
                .farm(Arc::new(point.clone()), point.peak_height, send)
                .await
                .unwrap();
            if let Some(found) = recv.recv().await
                && found.proof.plot_index == members - 1
            {
                assert!(
                    dg_xch_pos::verify_and_get_quality_string_with_filter(
                        &found.proof,
                        &constants,
                        point.challenge_hash,
                        point.sp_hash,
                        point.peak_height,
                        point.last_tx_height,
                        point.filter_challenge.unwrap(),
                        point.signage_point_index,
                    )
                    .is_some()
                );
                return;
            }
        }
        panic!(
            "no proof farmed for the last member: {:?}",
            harvester.status()
        );
    }

    #[test]
    fn scheduled_group_filter_uses_the_transaction_height_and_upgraded_strength_cap() {
        let mut definition = ChainDefinition::dgx();
        definition.chia_hf2_activation_height = Some(100);
        let constants = definition.constants().unwrap();
        let adjustment = 100 + constants.plot_filter_v2_relative_height[8];
        let filter = Bytes32::from([8; 32]);
        let mut point = NewSignagePointHarvester {
            peak_height: adjustment,
            filter_challenge: Some(filter),
            challenge_hash: [1; 32].into(),
            sp_hash: [2; 32].into(),
            difficulty: 1,
            sub_slot_iters: constants.sub_slot_iters_starting,
            signage_point_index: 1,
            pool_difficulties: Vec::new(),
            filter_prefix_bits: 0,
            last_tx_height: adjustment - 1,
        };
        assert_eq!(grouped_filter(&constants, &point, 12), Some((filter, 13)));
        assert_eq!(grouped_filter(&constants, &point, 13), None);
        point.last_tx_height = adjustment;
        assert_eq!(grouped_filter(&constants, &point, 13), Some((filter, 13)));
    }

    #[test]
    fn k28_eligibility_checks_block_and_matching_pool_difficulty() {
        let mut constants = constants();
        constants.difficulty_constant_factor = 1u128 << 127;
        let contract = Bytes32::from([13; 32]);
        let mut point = NewSignagePointHarvester {
            peak_height: 0,
            filter_challenge: None,
            challenge_hash: Bytes32::from([11; 32]),
            sp_hash: Bytes32::from([12; 32]),
            difficulty: u64::MAX,
            sub_slot_iters: constants.sub_slot_iters_starting,
            signage_point_index: 0,
            pool_difficulties: Vec::new(),
            filter_prefix_bits: 0,
            last_tx_height: 0,
        };
        let quality = Bytes32::from([14; 32]);
        assert!(!eligible(&constants, &point, Some(contract), 2, quality).unwrap());
        point.pool_difficulties.push(PoolDifficulty {
            pool_contract_puzzle_hash: contract,
            difficulty: 0,
            sub_slot_iters: constants.sub_slot_iters_starting,
        });
        assert!(eligible(&constants, &point, Some(contract), 2, quality).unwrap());
        assert!(!eligible(&constants, &point, None, 2, quality).unwrap());
        point.difficulty = 0;
        assert!(eligible(&constants, &point, None, 2, quality).unwrap());
    }

    #[test]
    fn k28_cuda_response_requires_one_exact_verified_chain() {
        let params = ProofParams::new(Bytes32::from([1; 32]), 28, 5, false).unwrap();
        let chain = Chain { fragments: [0; 16] };
        let challenge = Bytes32::from([2; 32]);
        assert!(
            decode_cuda_proof(
                &vec![b'x'; MAX_HELPER_OUTPUT + 1],
                &params,
                &chain,
                challenge
            )
            .is_err()
        );
        let line = format!(
            "quality={} proof={}\n",
            quality_hash(&chain.fragments, 5),
            "00".repeat(448)
        );
        assert!(decode_cuda_proof(line.as_bytes(), &params, &chain, challenge).is_err());
        assert!(
            decode_cuda_proof(
                format!("{line}{line}").as_bytes(),
                &params,
                &chain,
                challenge
            )
            .is_err()
        );
        assert!(decode_cuda_proof(b"quality=00 proof=00", &params, &chain, challenge).is_err());
    }

    #[tokio::test]
    async fn helper_streams_are_bounded_and_cancellation_is_signalled() {
        assert_eq!(read_bounded(&b"abc"[..], 3).await.unwrap(), b"abc");
        assert!(read_bounded(&b"abcd"[..], 3).await.is_err());
        let cancelled = Arc::new(AtomicBool::new(false));
        {
            let _guard = CancelOnDrop(cancelled.clone());
        }
        assert!(cancelled.load(Ordering::Acquire));
        wait_for_shutdown(&AtomicBool::new(false)).await;
    }

    #[test]
    fn k28_local_recovery_checks_cancellation_before_any_work() {
        let directory = tempfile::tempdir().unwrap();
        let (path, _, _) = fixture(directory.path(), 2, true);
        let mut disk = DiskHarvester::open(
            &path,
            constants().is_testnet,
            PlotLimits::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        let result = recover_local(
            &mut disk,
            &Chain { fragments: [0; 16] },
            Bytes32::from([1; 32]),
            Pos2Backend::Cpu,
            0,
            &AtomicBool::new(true),
        );
        assert_eq!(result.unwrap_err().kind(), ErrorKind::Interrupted);
    }
}
