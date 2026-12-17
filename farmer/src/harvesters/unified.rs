use super::discovery::{PlotFormat, PlotInventory, read_classic_headers};
use crate::PROTOCOL_VERSION;
use crate::farmer::config::{Config, GigahorseHarvesterConfig, Pos2HarvesterConfig};
use crate::farmer::{PathInfo, PlotInfo};
use crate::harvesters::bladebit::BladebitHarvester;
use crate::harvesters::gigahorse::GigahorseHarvester;
use crate::harvesters::pos2::Pos2Harvester;
use crate::harvesters::{FarmingKeys, Harvester, ProofHandler, SignatureHandler};
use crate::utils::load_client_id;
use async_trait::async_trait;
use blst::min_pk::{PublicKey, SecretKey};
use dg_xch_core::blockchain::proof_of_space::{
    ProofBytes, ProofOfSpace, calculate_pos_challenge, generate_plot_public_key, passes_plot_filter,
};
use dg_xch_core::blockchain::sized_bytes::{Bytes32, Bytes48};
use dg_xch_core::clvm::bls_bindings::sign_prepend;
use dg_xch_core::consensus::constants::ConsensusConstants;
use dg_xch_core::consensus::pot_iterations::{
    calculate_iterations_quality, calculate_sp_interval_iters,
};
use dg_xch_core::plots::{PlotFile, PlotHeader};
use dg_xch_core::protocols::farmer::{FarmerSharedState, PlotPassCounts};
use dg_xch_core::protocols::harvester::{
    NewProofOfSpace, NewSignagePointHarvester, RequestSignatures, RespondSignatures,
};
use dg_xch_keys::master_sk_to_local_sk;
use dg_xch_pos::plots::decompressor::DecompressorPool;
use dg_xch_pos::plots::disk_plot::DiskPlot;
use dg_xch_pos::verifier::proof_to_bytes;
use dg_xch_serialize::ChiaSerialize;
use futures_util::stream::FuturesUnordered;
use futures_util::{StreamExt, TryStreamExt};
use hex::encode;
use log::{debug, error, info, warn};
use rand::random;
use std::collections::{HashMap, HashSet};
use std::io::{Error, ErrorKind};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::available_parallelism;
use std::time::{Duration, Instant, SystemTime};
use time::OffsetDateTime;
use tokio::sync::{Mutex, RwLock};
use tokio::time::timeout;

struct AbortTask<T>(tokio::task::JoinHandle<T>);

impl<T> std::future::Future for AbortTask<T> {
    type Output = Result<T, tokio::task::JoinError>;
    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.0).poll(context)
    }
}

impl<T> Drop for AbortTask<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

// Reject plots before allocating a task, timeout and cloned path for them.
// Counts still include every plot and retain the legacy OG/compressed precedence.
fn select_classic_plot(
    header: &PlotHeader,
    is_og: bool,
    point: &NewSignagePointHarvester,
    counts: &PlotPassCounts,
) -> bool {
    let (plot_id, compression) = match header {
        PlotHeader::V1(header) => (header.id, 0),
        PlotHeader::V2(header) => (header.id, header.compression_level),
        // Keep the existing worker error for accidentally routed GH plots.
        PlotHeader::GHv2_5(_) => return true,
    };
    let (total, passed) = if is_og {
        (&counts.og_total, &counts.og_passed)
    } else if compression > 0 {
        (&counts.compressed_total, &counts.compressed_passed)
    } else {
        (&counts.pool_total, &counts.pool_passed)
    };
    total.fetch_add(1, Ordering::Relaxed);
    let selected = passes_plot_filter(
        point.filter_prefix_bits,
        plot_id,
        point.challenge_hash,
        point.sp_hash,
    );
    if selected {
        passed.fetch_add(1, Ordering::Relaxed);
    }
    selected
}

pub struct UnifiedHarvester<T: Send + Sync + 'static> {
    pub plots: Arc<Mutex<HashMap<PathInfo, Arc<PlotInfo>>>>,
    pub plot_dirs: Arc<Vec<PathBuf>>,
    pub decompressor_pool: Arc<DecompressorPool>,
    pub plots_ready: Arc<AtomicBool>,
    pub farming_keys: Arc<FarmingKeys>,
    pub constants: ConsensusConstants,
    pub uuid: Bytes32,
    pub client_id: Bytes32,
    pub shared_state: Arc<FarmerSharedState<T>>,
    pub(crate) pos2: Arc<Pos2Harvester>,
    pub(crate) gigahorse: Option<Arc<GigahorseHarvester>>,
}
#[async_trait]
impl<T: Send + Sync + 'static, C: Send + Sync + Clone + 'static>
    Harvester<T, UnifiedHarvester<T>, C> for UnifiedHarvester<T>
{
    async fn load(
        shared_state: Arc<FarmerSharedState<T>>,
        config: Arc<RwLock<Config<C>>>,
    ) -> Result<Arc<UnifiedHarvester<T>>, Error> {
        let mut farmer_public_keys = vec![];
        let mut pool_public_keys = vec![];
        let client_id = load_client_id::<C>(config.clone()).await?;
        let config = config.read().await;
        for farmer_info in &config.farmer_info {
            let f_sk: SecretKey = farmer_info.farmer_secret_key.into();
            farmer_public_keys.push(f_sk.sk_to_pk().to_bytes().into());
            if let Some(pk) = farmer_info.pool_secret_key {
                let p_sk: SecretKey = pk.into();
                pool_public_keys.push(p_sk.sk_to_pk().to_bytes().into());
            }
        }
        let pool_contract_hashes = config
            .pool_info
            .iter()
            .map(|w| w.p2_singleton_puzzle_hash)
            .collect::<Vec<Bytes32>>();
        let farming_keys = Arc::new(FarmingKeys {
            #[cfg(feature = "falcon")]
            falcon: config.falcon_keys()?,
            farmer_public_keys,
            pool_public_keys,
            pool_contract_hashes,
        });
        let harvester = UnifiedHarvester::new_with_backends(
            config.harvester_configs.directories(),
            farming_keys.clone(),
            shared_state.signal.clone(),
            config.constants()?,
            client_id,
            shared_state.clone(),
            (
                config.harvester_configs.pos2.clone().unwrap_or_default(),
                config.harvester_configs.gigahorse.clone(),
            ),
        )
        .await?;
        Ok(Arc::new(harvester))
    }
    async fn new_signage_point<O>(
        &self,
        signage_point: Arc<NewSignagePointHarvester>,
        proof_handle: O,
    ) -> Result<(), Error>
    where
        O: ProofHandler<T, UnifiedHarvester<T>, C> + Sync + Send + 'static,
    {
        let proof_handle = Arc::new(proof_handle);
        let pos2 = self.pos2.clone();
        let gigahorse = self.gigahorse.clone();
        let pos2_point = signage_point.clone();
        let shared_state = self.shared_state.clone();
        let pos2_proof_handle = proof_handle.clone();
        tokio::spawn(async move {
            let height = shared_state
                .signage_points
                .read()
                .await
                .get(&pos2_point.sp_hash)
                .and_then(|points| {
                    points.iter().find(|point| {
                        point.challenge_hash == pos2_point.challenge_hash
                            && point.signage_point_index == pos2_point.signage_point_index
                    })
                })
                .map(|point| point.peak_height);
            let Some(height) = height else {
                return;
            };
            let (sender, mut proofs) = tokio::sync::mpsc::channel(4);
            let farming = pos2.farm(pos2_point.clone(), height, sender.clone());
            let gigahorse_farming = async move {
                if let Some(backend) = gigahorse {
                    backend.farm(pos2_point, height, sender).await
                } else {
                    Ok(())
                }
            };
            let submission = async move {
                while let Some(proof) = proofs.recv().await {
                    if let Err(error) = pos2_proof_handle.handle_proof(proof).await {
                        error!("Harvester backend proof submission failed: {error}");
                    }
                }
            };
            let (result, gigahorse_result, ()) =
                tokio::join!(farming, gigahorse_farming, submission);
            if let Err(error) = result {
                warn!("PoS2 signage processing failed: {error}");
            }
            if let Err(error) = gigahorse_result {
                warn!("GigaHorse signage processing failed: {error}");
            }
        });
        let start = self
            .shared_state
            .metrics
            .read()
            .await
            .as_ref()
            .map(|m| m.signage_point_processing_latency.start_timer());
        let plot_counts = Arc::new(PlotPassCounts {
            og_passed: Arc::new(Default::default()),
            og_total: Arc::new(Default::default()),
            pool_total: Arc::new(Default::default()),
            pool_passed: Arc::new(Default::default()),
            compressed_passed: Arc::new(Default::default()),
            compressed_total: Arc::new(Default::default()),
            proofs_found: Arc::new(Default::default()),
            timestamp: OffsetDateTime::now_utc(),
        });
        let harvester_point = Arc::new(signage_point);
        let constants = Arc::new(self.constants);
        let mut jobs = FuturesUnordered::new();
        self.plots.lock().await.iter().filter(|(_, plot_info)| {
            select_classic_plot(plot_info.reader.header(), plot_info.pool_public_key.is_some(), &harvester_point, &plot_counts)
        }).map(|(path_info, plot_info)| {
            (path_info.clone(), plot_info.clone())
        }).for_each(|(path, plot_info)| {
            let data_arc = harvester_point.clone();
            let constants_arc = constants.clone();
            let metrics = self.shared_state.metrics.clone();
            let mut responses = vec![];
            let plot_handle = timeout(Duration::from_secs(20), AbortTask(tokio::spawn(async move {
                let (plot_id, k, memo, c_level) = match plot_info.reader.header() {
                    PlotHeader::V1(h) => (h.id, h.k, h.memo, 0),
                    PlotHeader::V2(h) => (h.id, h.k, h.memo, h.compression_level),
                    PlotHeader::GHv2_5(_) => {
                        return Err(Error::new(
                            ErrorKind::InvalidInput,
                            "To Farm Gigahorse Plots you need to enable the Gigahorse Harvester",
                        ));
                    }
                };
                let sp_challenge_hash = calculate_pos_challenge(
                    plot_id,
                    data_arc.challenge_hash,
                    data_arc.sp_hash,
                );
                debug!("Starting Search for challenge {sp_challenge_hash} in plot {}", path.file_name);
                let qualities = match plot_info
                    .reader
                    .fetch_qualities_for_challenge(sp_challenge_hash.as_ref()).await {
                    Ok(qualities) => {
                        qualities
                    }
                    Err(e) => {
                        debug!("Plot({:?}) - Error for Hash: {}", path.file_name, sp_challenge_hash);
                        return Err(e);
                    }
                };
                if !qualities.is_empty() {
                    debug!("Plot: {} Qualities Found: {}", path.file_name, qualities.len());
                    let mut dif = data_arc.difficulty;
                    let mut sub_slot_iters = data_arc.sub_slot_iters;
                    let mut is_partial = false;
                    if let Some(pool_contract_puzzle_hash) =
                        &memo.pool_contract_puzzle_hash
                    {
                        if let Some(p_dif) = data_arc.pool_difficulties.iter().find(|p| {
                            p.pool_contract_puzzle_hash == *pool_contract_puzzle_hash
                        }) {
                            debug!("Setting Difficulty for pool: {dif}");
                            dif = p_dif.difficulty;
                            sub_slot_iters = p_dif.sub_slot_iters;
                            is_partial = true;
                        } else if memo.pool_contract_puzzle_hash.is_some() {
                            warn!("Failed to find Pool Contract Difficulties for PH: {pool_contract_puzzle_hash} ");
                        }
                    }
                    for (index, quality) in qualities.into_iter() {
                        let start = metrics
                            .read()
                            .await
                            .as_ref()
                            .map(|m| m.qualities_latency
                                .start_timer());
                        let required_iters = calculate_iterations_quality(
                            constants_arc.difficulty_constant_factor,
                            quality,
                            k,
                            dif,
                            data_arc.sp_hash,
                        );
                        if let Some(start) = start {
                            start.stop_and_record();
                        }
                        if let Ok(sp_interval_iters) =
                            calculate_sp_interval_iters(&constants_arc, sub_slot_iters)
                        {
                            if required_iters < sp_interval_iters {
                                let start = metrics
                                    .read()
                                    .await
                                    .as_ref()
                                    .map(|m| m.proof_latency
                                        .start_timer());
                                match plot_info.reader.fetch_ordered_proof(index).await {
                                    Ok(proof) => {
                                        let proof_bytes = proof_to_bytes(&proof);
                                        debug!(
                                            "File: {:?} Plot ID: {}, challenge: {sp_challenge_hash}, Quality Str: {}, proof_xs: {}",
                                            path,
                                            plot_id,
                                            encode(quality.to_bytes(PROTOCOL_VERSION)?),
                                            encode(&proof_bytes)
                                        );
                                        responses.push((
                                            quality,
                                            ProofOfSpace {
                                                challenge: sp_challenge_hash,
                                                pool_contract_puzzle_hash: plot_info
                                                    .pool_contract_puzzle_hash,
                                                plot_public_key: plot_info
                                                    .plot_public_key,
                                                pool_public_key: plot_info
                                                    .pool_public_key,
                                                proof: ProofBytes::from(proof_bytes),
                                                size: k,
                                                version: 0,
                                                plot_index: 0,
                                                meta_group: 0,
                                                strength: 0,
                                            },
                                            (is_partial, c_level)
                                        ));
                                    }
                                    Err(e) => {
                                        error!("Failed to read Proof: {e:?}");
                                    }
                                }
                                if let Some(start) = start {
                                    start.stop_and_record();
                                }
                            } else {
                                debug!(
                                    "Not Enough Iterations: {required_iters} > {sp_interval_iters}"
                                );
                            }
                        }
                    }
                }
                Ok((path, responses))
            })));
            jobs.push(plot_handle);
        });
        let nft_partials = AtomicU64::new(0);
        let compressed_partials = AtomicU64::new(0);
        while let Some(timeout_result) = jobs.next().await {
            match timeout_result {
                Ok(join_result) => match join_result {
                    Ok(read_result) => match read_result {
                        Ok((path, responses)) => {
                            for (quality, proof, (is_partial, c_level)) in responses {
                                if let Err(e) = proof_handle
                                    .handle_proof(NewProofOfSpace {
                                        challenge_hash: harvester_point.challenge_hash,
                                        sp_hash: harvester_point.sp_hash,
                                        plot_identifier: encode(
                                            quality.to_bytes(PROTOCOL_VERSION)?,
                                        ) + path.identifier(),
                                        proof,
                                        signage_point_index: harvester_point.signage_point_index,
                                        include_source_signature_data: false,
                                        farmer_reward_address_override: None,
                                        fee_info: None,
                                    })
                                    .await
                                {
                                    error!("Failed to send proof to handler: {e:?}");
                                } else if is_partial {
                                    if c_level > 0 {
                                        compressed_partials.fetch_add(1, Ordering::Relaxed);
                                    } else {
                                        nft_partials.fetch_add(1, Ordering::Relaxed);
                                    }
                                } else {
                                    plot_counts.proofs_found.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                        Err(e) => {
                            debug!("Failed to read plot: {e:?}");
                        }
                    },
                    Err(e) => {
                        error!("Failed to join reader thread: {e:?}");
                    }
                },
                Err(e) => {
                    error!("Failed to read qualities due to Timeout: {e:?}");
                }
            }
        }
        let finished = if let Some(start) = start {
            start.stop_and_record()
        } else {
            0.0
        };
        debug!(
            "Finished Processing SP({}/{}) in {:.3} seconds",
            harvester_point.signage_point_index, harvester_point.sp_hash, finished
        );
        info!(
            "Index: {}, Passed Filter - OG: {}/{}. NFT: {}/{}. Compressed: {}/{}. Proofs Found: {}. Partials Found: NFT({}), Compressed({}), Took: {:.3} seconds",
            harvester_point.signage_point_index,
            plot_counts.og_passed.load(Ordering::Relaxed),
            plot_counts.og_total.load(Ordering::Relaxed),
            plot_counts.pool_passed.load(Ordering::Relaxed),
            plot_counts.pool_total.load(Ordering::Relaxed),
            plot_counts.compressed_passed.load(Ordering::Relaxed),
            plot_counts.compressed_total.load(Ordering::Relaxed),
            plot_counts.proofs_found.load(Ordering::Relaxed),
            nft_partials.load(Ordering::Relaxed),
            compressed_partials.load(Ordering::Relaxed),
            finished
        );
        self.shared_state
            .metrics
            .read()
            .await
            .as_ref()
            .inspect(|m| {
                m.total_proofs_found
                    .inc_by(plot_counts.proofs_found.load(Ordering::Relaxed));
            });
        self.shared_state
            .metrics
            .read()
            .await
            .as_ref()
            .inspect(|m| {
                m.last_proofs_found
                    .set(plot_counts.proofs_found.load(Ordering::Relaxed))
            });
        let total_partials =
            nft_partials.load(Ordering::Relaxed) + compressed_partials.load(Ordering::Relaxed);
        self.shared_state
            .metrics
            .read()
            .await
            .as_ref()
            .inspect(|m| m.total_partials_found.inc_by(total_partials));
        self.shared_state
            .metrics
            .read()
            .await
            .as_ref()
            .inspect(|m| m.last_partials_found.set(total_partials));
        let total_passed = plot_counts.og_passed.load(Ordering::Relaxed)
            + plot_counts.pool_passed.load(Ordering::Relaxed)
            + plot_counts.compressed_passed.load(Ordering::Relaxed);
        self.shared_state
            .metrics
            .read()
            .await
            .as_ref()
            .inspect(|m| m.total_passed_filter.inc_by(total_passed));
        self.shared_state
            .metrics
            .read()
            .await
            .as_ref()
            .inspect(|m| m.last_passed_filter.set(total_passed));
        self.shared_state.recent_plot_stats.write().await.insert(
            (harvester_point.sp_hash, harvester_point.challenge_hash),
            plot_counts.as_ref().into(),
        );
        Ok(())
    }

    async fn request_signatures<H>(
        &self,
        request_signatures: RequestSignatures,
        response_handle: H,
    ) -> Result<(), Error>
    where
        H: SignatureHandler<T, UnifiedHarvester<T>, C> + Sync + Send,
    {
        if let Some(response) = self.pos2.sign(&request_signatures).await? {
            return response_handle.handle_signature(response).await;
        }
        if let Some(backend) = &self.gigahorse
            && let Some(response) = backend.sign(&request_signatures).await?
        {
            return response_handle
                .handle_gigahorse_signature(response, backend.counters())
                .await;
        }
        let file_name = request_signatures
            .plot_identifier
            .get(64..)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "malformed plot identifier"))?;
        let memo = match self.plots.lock().await.get(file_name) {
            None => {
                error!("Failed to find plot info for plot: {file_name}");
                return Err(Error::new(
                    ErrorKind::NotFound,
                    format!("Failed to find plot info for plot: {file_name}"),
                ));
            }
            Some(info) => match info.reader.header() {
                PlotHeader::V1(h) => h.memo,
                PlotHeader::V2(h) => h.memo,
                PlotHeader::GHv2_5(_) => {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        format!(
                            "To Farm Gigahorse Plots you need to enable the Gigahorse Harvester: {file_name}"
                        ),
                    ));
                }
            },
        };
        let local_master_secret = SecretKey::from_bytes(memo.local_master_secret_key.as_ref())
            .map_err(|e| Error::new(ErrorKind::InvalidInput, format!("{e:?}")))?;
        let local_sk = master_sk_to_local_sk(&local_master_secret)?;
        let agg_pk = generate_plot_public_key(
            &local_sk.sk_to_pk(),
            &PublicKey::from_bytes(memo.farmer_public_key.as_ref())
                .map_err(|e| Error::new(ErrorKind::InvalidInput, format!("{e:?}")))?,
            memo.pool_contract_puzzle_hash.is_some(),
        )?;
        let mut message_signatures = vec![];
        for msg in request_signatures.messages {
            let sig = sign_prepend(&local_sk, msg.as_ref(), &agg_pk);
            let sig_bytes = sig.to_bytes().into();
            message_signatures.push((msg, sig_bytes));
        }
        response_handle
            .handle_signature(RespondSignatures {
                authorization: Default::default(),
                plot_identifier: request_signatures.plot_identifier,
                challenge_hash: request_signatures.challenge_hash,
                sp_hash: request_signatures.sp_hash,
                local_pk: local_sk.sk_to_pk().to_bytes().into(),
                farmer_pk: memo.farmer_public_key,
                message_signatures,
                include_source_signature_data: false,
                farmer_reward_address_override: None,
            })
            .await
    }

    fn uuid(&self) -> Bytes32 {
        self.uuid
    }
}

impl<T: Send + Sync + 'static> UnifiedHarvester<T> {
    pub async fn new(
        plot_dirs: Vec<PathBuf>,
        farming_keys: Arc<FarmingKeys>,
        shutdown_signal: Arc<AtomicBool>,
        constants: ConsensusConstants,
        client_id: Bytes32,
        shared_state: Arc<FarmerSharedState<T>>,
    ) -> Result<Self, Error> {
        Self::new_with_pos2(
            plot_dirs,
            farming_keys,
            shutdown_signal,
            constants,
            client_id,
            shared_state,
            Pos2HarvesterConfig::default(),
        )
        .await
    }

    pub async fn new_with_pos2(
        plot_dirs: Vec<PathBuf>,
        farming_keys: Arc<FarmingKeys>,
        shutdown_signal: Arc<AtomicBool>,
        constants: ConsensusConstants,
        client_id: Bytes32,
        shared_state: Arc<FarmerSharedState<T>>,
        pos2_config: Pos2HarvesterConfig,
    ) -> Result<Self, Error> {
        Self::new_with_backends(
            plot_dirs,
            farming_keys,
            shutdown_signal,
            constants,
            client_id,
            shared_state,
            (pos2_config, None),
        )
        .await
    }

    pub async fn new_with_backends(
        plot_dirs: Vec<PathBuf>,
        farming_keys: Arc<FarmingKeys>,
        shutdown_signal: Arc<AtomicBool>,
        constants: ConsensusConstants,
        client_id: Bytes32,
        shared_state: Arc<FarmerSharedState<T>>,
        configs: (Pos2HarvesterConfig, Option<GigahorseHarvesterConfig>),
    ) -> Result<Self, Error> {
        let (pos2_config, gigahorse_config) = configs;
        let gigahorse_config = gigahorse_config.unwrap_or_default();
        let mut plot_dirs = plot_dirs;
        plot_dirs.extend(pos2_config.plot_directories.iter().map(PathBuf::from));
        plot_dirs.extend(gigahorse_config.plot_directories.iter().map(PathBuf::from));
        plot_dirs.sort();
        plot_dirs.dedup();
        let inventory = PlotInventory::scan(plot_dirs.clone()).await?;
        let pos2 = Pos2Harvester::new_from_paths(
            pos2_config,
            &plot_dirs,
            farming_keys.clone(),
            constants,
            shutdown_signal.clone(),
            inventory.paths(PlotFormat::Pos2),
        )
        .await?;
        let gigahorse = Some(
            GigahorseHarvester::new_from_paths(
                gigahorse_config,
                &plot_dirs,
                farming_keys.clone(),
                constants,
                shutdown_signal.clone(),
                inventory.paths(PlotFormat::Gigahorse),
            )
            .await?,
        );
        let decompressor_pool = Arc::new(DecompressorPool::new(
            1,
            available_parallelism().map(|u| u.get()).unwrap_or(4) as u8,
        ));
        let plot_dirs = Arc::new(plot_dirs);
        let plots = Arc::new(Mutex::new(HashMap::new()));
        load_plots(
            inventory.classic_paths(),
            &farming_keys,
            &plots,
            decompressor_pool.clone(),
            &shared_state,
        )
        .await?;
        let plot_sync_mutex = plots.clone();
        let plot_sync_dirs = plot_dirs.clone();
        let plot_sync_farming_keys = farming_keys.clone();
        let plot_sync_decompressor_pool = decompressor_pool.clone();
        let plot_sync_shared_state = shared_state.clone();
        let plot_sync_pos2 = pos2.clone();
        let plot_sync_gigahorse = gigahorse.clone();
        let _plot_sync = tokio::spawn(async move {
            let mut last_sync = Instant::now();
            loop {
                if !shutdown_signal.load(Ordering::Relaxed) {
                    break;
                }
                if last_sync.elapsed() > Duration::from_secs(30) {
                    last_sync = Instant::now();
                    let inventory = match PlotInventory::scan(plot_sync_dirs.as_ref().clone()).await
                    {
                        Ok(inventory) => inventory,
                        Err(error) => {
                            warn!("Failed to discover plots: {error}");
                            continue;
                        }
                    };
                    if let Err(error) = plot_sync_pos2
                        .refresh_paths(inventory.paths(PlotFormat::Pos2))
                        .await
                    {
                        warn!("Failed to refresh PoS2 plots: {error}");
                    }
                    if let Some(backend) = &plot_sync_gigahorse
                        && let Err(error) = backend
                            .refresh_paths(inventory.paths(PlotFormat::Gigahorse))
                            .await
                    {
                        warn!("Failed to refresh GigaHorse plots: {error}");
                    }
                    match load_plots(
                        inventory.classic_paths(),
                        &plot_sync_farming_keys,
                        &plot_sync_mutex,
                        plot_sync_decompressor_pool.clone(),
                        &plot_sync_shared_state,
                    )
                    .await
                    {
                        Ok(()) => last_sync = Instant::now(),
                        Err(e) => {
                            error!("Failed to load plots: {e:?}");
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        });
        Ok(Self {
            farming_keys,
            plot_dirs,
            plots,
            plots_ready: Default::default(),
            decompressor_pool,
            constants,
            client_id,
            uuid: Bytes32::from(random::<[u8; 32]>()),
            shared_state,
            pos2,
            gigahorse,
        })
    }
}

async fn load_plots<T>(
    plot_paths: Vec<PathBuf>,
    keys: &FarmingKeys,
    plots: &Mutex<HashMap<PathInfo, Arc<PlotInfo>>>,
    decompressor_pool: Arc<DecompressorPool>,
    state: &FarmerSharedState<T>,
) -> Result<(), Error> {
    if !plot_paths.is_empty() && keys.farmer_public_keys.is_empty() {
        return Err(Error::new(
            ErrorKind::NotFound,
            "No classic farmer keys available",
        ));
    }
    let farmer_public_keys = Arc::new(keys.farmer_public_keys.clone());
    let pool_public_keys = Arc::new(keys.pool_public_keys.clone());
    let pool_contract_hashes = Arc::new(keys.pool_contract_hashes.clone());
    let available: HashSet<_> = plot_paths.into_iter().collect();
    let existing_paths: HashSet<_> = plots
        .lock()
        .await
        .keys()
        .map(|info| info.path.clone())
        .collect();
    let futures = FuturesUnordered::new();
    let mut directories: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    for path in available.difference(&existing_paths) {
        if let Some(parent) = path.parent() {
            directories
                .entry(parent.to_path_buf())
                .or_default()
                .push(path.clone());
        }
    }
    for (dir, paths) in directories {
        let farmer_public_keys = farmer_public_keys.clone();
        let pool_public_keys = pool_public_keys.clone();
        let pool_contract_hashes = pool_contract_hashes.clone();
        let decompressor_pool = decompressor_pool.clone();
        let metrics = state.metrics.clone();
        debug!("Validating Plot Directory: {:?}", dir);
        futures.push(timeout(
            Duration::from_secs(30),
            tokio::spawn(async move {
                match read_classic_headers(&paths, &[]).await {
                    Ok((headers, mut failed)) => {
                        debug!(
                            "Plot Headers Processed: {}, Failed: {}",
                            headers.len(),
                            failed.len()
                        );
                        let mut results = vec![];
                        let mut missing_keys = HashSet::new();
                        for (path, header) in headers.into_iter() {
                            let (
                                local_master_secret_key,
                                farmer_public_key,
                                pool_contract_puzzle_hash,
                                pool_public_key,
                            ) = match load_headers(
                                &header,
                                farmer_public_keys.as_ref(),
                                pool_public_keys.as_ref(),
                                &pool_contract_hashes,
                            )
                            .await
                            {
                                Ok(headers) => headers,
                                Err(e) => {
                                    error!("Error for Plot: {path:?}, {e:?}");
                                    if e.kind() == ErrorKind::NotFound {
                                        missing_keys.insert(path);
                                    } else {
                                        failed.insert(path);
                                    }
                                    continue;
                                }
                            };
                            let plot_load = metrics
                                .read()
                                .await
                                .as_ref()
                                .map(|v| v.plot_load_latency.start_timer());
                            let plot_file = match DiskPlot::new(&path).await {
                                Ok(plot_file) => plot_file,
                                Err(e) => {
                                    error!("Failed to load plot file {:?}: {:?}", path, e);
                                    results.push(Err(path));
                                    continue;
                                }
                            };
                            if let Some(v) = plot_load {
                                v.stop_and_record();
                            }
                            let reader = if BladebitHarvester::supports(&header) {
                                BladebitHarvester::open(plot_file, decompressor_pool.clone()).await
                            } else {
                                super::pos1::open(plot_file).await
                            };
                            match reader {
                                Ok(reader) => {
                                    let Ok(local_master_secret) =
                                        SecretKey::from_bytes(local_master_secret_key.as_ref())
                                    else {
                                        error!("Invalid local master key in plot {path:?}");
                                        results.push(Err(path));
                                        continue;
                                    };
                                    let size = *reader.plot_file().plot_size();
                                    let modified = tokio::fs::metadata(&path)
                                        .await
                                        .and_then(|metadata| metadata.modified())
                                        .unwrap_or_else(|_| SystemTime::now());
                                    let local_sk = match master_sk_to_local_sk(&local_master_secret)
                                    {
                                        Ok(key) => key,
                                        Err(e) => {
                                            error!("Failed to load local secret key: {e:?}");
                                            results.push(Err(path));
                                            continue;
                                        }
                                    };
                                    match generate_plot_public_key(
                                        &local_sk.sk_to_pk(),
                                        &farmer_public_key.into(),
                                        pool_contract_puzzle_hash.is_some(),
                                    ) {
                                        Ok(plot_public_key) => {
                                            let file_name = path
                                                .file_name()
                                                .map(|s| s.to_str().unwrap_or_default())
                                                .unwrap_or_default()
                                                .to_string();
                                            if file_name.is_empty() {
                                                error!(
                                                    "Failed to Load file_name for plot {:?}",
                                                    path
                                                );
                                                results.push(Err(path));
                                            } else {
                                                results.push(Ok((
                                                    PathInfo::new(path),
                                                    PlotInfo {
                                                        reader,
                                                        pool_public_key,
                                                        pool_contract_puzzle_hash,
                                                        plot_public_key: plot_public_key
                                                            .to_bytes()
                                                            .into(),
                                                        file_size: size,
                                                        time_modified: modified
                                                            .duration_since(SystemTime::UNIX_EPOCH)
                                                            .map(|d| d.as_secs())
                                                            .unwrap_or_default(),
                                                    },
                                                )));
                                            }
                                        }
                                        Err(e) => {
                                            error!("Failed to create plot public key: {e:?}");
                                            results.push(Err(path));
                                        }
                                    }
                                }
                                Err(e) => {
                                    error!("Failed to create disk prover: {e:?}");
                                    results.push(Err(path));
                                }
                            }
                        }
                        Some((results, failed, missing_keys))
                    }
                    Err(e) => {
                        error!("Failed to validate plot dir: {dir:?}, {e:?}");
                        None
                    }
                }
            }),
        ));
    }
    let mut stream = futures.into_stream();
    let mut new_plots = HashMap::new();
    let mut failed_count = 0;
    let mut missing_keys_count = 0;
    while let Some(join_handle) = stream.next().await {
        match join_handle {
            Ok(Ok(o)) => {
                if let Some((results, failed, missing_keys)) = o {
                    failed_count += failed.len();
                    missing_keys_count += missing_keys.len();
                    for result in results {
                        match result {
                            Ok((k, v)) => {
                                new_plots.insert(k, Arc::new(v));
                            }
                            Err(e) => {
                                failed_count += 1;
                                error!("Failed to read plot: {e:?}");
                            }
                        }
                    }
                }
            }
            Ok(Err(e)) => {
                error!("Failed to Join plot reader thread: {e:?}");
            }
            Err(e) => {
                error!("Timeout in plot reader thread: {e:?}");
            }
        }
    }
    // Publish the full inventory after each scan, including retained plots.
    let mut plots = plots.lock().await;
    plots.retain(|info, _| available.contains(&info.path));
    plots.extend(new_plots);
    let mut og_count = 0;
    let mut pool_count = 0;
    let mut compressed_count = 0;
    let mut total_bytes = 0_u64;
    for info in plots.values() {
        total_bytes = total_bytes.saturating_add(info.file_size);
        if info.pool_public_key.is_some() {
            og_count += 1;
        } else if info.reader.compression_level() > 0 {
            compressed_count += 1;
        } else {
            pool_count += 1;
        }
    }
    let counts = &state.plot_counts;
    counts.og_plot_count.store(og_count, Ordering::Relaxed);
    counts.nft_plot_count.store(pool_count, Ordering::Relaxed);
    counts
        .compressed_plot_count
        .store(compressed_count, Ordering::Relaxed);
    counts.invalid_plot_count.store(
        i64::try_from(failed_count).unwrap_or(i64::MAX),
        Ordering::Relaxed,
    );
    counts.total_plot_space.store(
        i64::try_from(total_bytes).unwrap_or(i64::MAX),
        Ordering::Relaxed,
    );
    drop(plots);
    info!(
        "Classic PoS1 inventory: {og_count} OG, {pool_count} pooling, {compressed_count} compressed, {total_bytes} bytes, {failed_count} invalid, {missing_keys_count} missing keys"
    );
    Ok(())
}

async fn load_headers(
    header: &PlotHeader,
    farmer_public_keys: &[Bytes48],
    pool_public_keys: &[Bytes48],
    pool_contract_hashes: &[Bytes32],
) -> Result<(Bytes32, Bytes48, Option<Bytes32>, Option<Bytes48>), Error> {
    let memo = match &header {
        PlotHeader::V1(header) => &header.memo,
        PlotHeader::V2(header) => &header.memo,
        PlotHeader::GHv2_5(_) => {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Use the Gigahorse Harvester to Farm Gigahorse Plots",
            ));
        }
    };
    if let Some(key) = &memo.pool_public_key
        && !pool_public_keys.contains(key)
    {
        return Err(Error::new(
            ErrorKind::NotFound,
            "Missing Pool key in provided keys",
        ));
    } else if let Some(pool_contract_hash) = &memo.pool_contract_puzzle_hash
        && !pool_contract_hashes.contains(pool_contract_hash)
    {
        return Err(Error::new(
            ErrorKind::NotFound,
            "Missing pool contract address in provided puzzle_hashes",
        ));
    }
    if !farmer_public_keys.contains(&memo.farmer_public_key) {
        return Err(Error::new(
            ErrorKind::NotFound,
            "Missing Farmer key in provided keys",
        ));
    }
    Ok((
        memo.local_master_secret_key,
        memo.farmer_public_key,
        memo.pool_contract_puzzle_hash,
        memo.pool_public_key,
    ))
}

#[cfg(test)]
mod profile_tests {
    use super::*;

    #[test]
    fn classic_prefilter_preserves_eligibility_and_all_format_counts() {
        use dg_xch_core::plots::{PlotHeaderV1, PlotHeaderV2};
        let counts = PlotPassCounts {
            og_passed: Arc::new(Default::default()),
            og_total: Arc::new(Default::default()),
            pool_total: Arc::new(Default::default()),
            pool_passed: Arc::new(Default::default()),
            compressed_passed: Arc::new(Default::default()),
            compressed_total: Arc::new(Default::default()),
            proofs_found: Arc::new(Default::default()),
            timestamp: OffsetDateTime::now_utc(),
        };
        let point = NewSignagePointHarvester {
            peak_height: 0,
            filter_challenge: None,
            challenge_hash: [1; 32].into(),
            sp_hash: [2; 32].into(),
            difficulty: 1,
            sub_slot_iters: 64,
            signage_point_index: 0,
            pool_difficulties: Vec::new(),
            filter_prefix_bits: 8,
            last_tx_height: 0,
        };
        let mut expected_passed = 0;
        for index in 0..10_000_u32 {
            let id = dg_xch_core::utils::hash_256(index.to_le_bytes()).into();
            let expected = passes_plot_filter(
                point.filter_prefix_bits,
                id,
                point.challenge_hash,
                point.sp_hash,
            );
            expected_passed += i64::from(expected);
            let plain = PlotHeader::V1(PlotHeaderV1 {
                id,
                ..Default::default()
            });
            let compressed = PlotHeader::V2(PlotHeaderV2 {
                id,
                compression_level: 7,
                ..Default::default()
            });
            assert_eq!(select_classic_plot(&plain, true, &point, &counts), expected);
            assert_eq!(
                select_classic_plot(&plain, false, &point, &counts),
                expected
            );
            assert_eq!(
                select_classic_plot(&compressed, false, &point, &counts),
                expected
            );
            // Compressed OG plots count as OG, matching the existing precedence.
            assert_eq!(
                select_classic_plot(&compressed, true, &point, &counts),
                expected
            );
        }
        assert!(expected_passed > 0 && expected_passed < 100);
        assert_eq!(counts.og_total.load(Ordering::Relaxed), 20_000);
        assert_eq!(counts.pool_total.load(Ordering::Relaxed), 10_000);
        assert_eq!(counts.compressed_total.load(Ordering::Relaxed), 10_000);
        assert_eq!(
            counts.og_passed.load(Ordering::Relaxed),
            expected_passed * 2
        );
        assert_eq!(counts.pool_passed.load(Ordering::Relaxed), expected_passed);
        assert_eq!(
            counts.compressed_passed.load(Ordering::Relaxed),
            expected_passed
        );
    }

    fn empty_keys() -> FarmingKeys {
        FarmingKeys {
            #[cfg(feature = "falcon")]
            falcon: None,
            farmer_public_keys: Vec::new(),
            pool_public_keys: Vec::new(),
            pool_contract_hashes: Vec::new(),
        }
    }

    #[tokio::test]
    async fn pos2_only_harvester_does_not_require_classic_bls_keys() {
        let keys = empty_keys();
        let plots = Mutex::new(HashMap::new());
        let state = FarmerSharedState::<()>::default();
        let pool = Arc::new(DecompressorPool::new(1, 1));
        load_plots(Vec::new(), &keys, &plots, pool.clone(), &state)
            .await
            .unwrap();
        assert!(plots.lock().await.is_empty());
        let result = load_plots(
            vec![PathBuf::from("classic.plot")],
            &keys,
            &plots,
            pool,
            &state,
        )
        .await;
        assert_eq!(result.unwrap_err().kind(), ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn classic_inventory_refresh_counts_retained_plots_and_separates_missing_keys() {
        let directory = tempfile::tempdir().unwrap();
        let farmer = SecretKey::key_gen(&[1; 32], &[]).unwrap().sk_to_pk();
        let master = SecretKey::key_gen(&[2; 32], &[]).unwrap();
        let keys = FarmingKeys {
            farmer_public_keys: vec![farmer.to_bytes().into()],
            pool_contract_hashes: vec![[3; 32].into(), [4; 32].into()],
            ..empty_keys()
        };
        // Header and checkpoint data are sufficient for discovery.
        let fixture = |name: &str, contract: u8, secret: [u8; 32], size: usize| {
            let path = directory.path().join(name);
            let mut bytes = b"Proof of Space Plot".to_vec();
            bytes.extend_from_slice(&[contract; 32]);
            bytes.extend_from_slice(b"\x12\x00\x04v1.0");
            bytes.extend_from_slice(&112_u16.to_be_bytes());
            bytes.extend_from_slice(&[contract; 32]);
            bytes.extend_from_slice(&farmer.to_bytes());
            bytes.extend_from_slice(&secret);
            for i in 0..10_u64 {
                bytes.extend_from_slice(&(512 + i * 64).to_be_bytes());
            }
            bytes.resize(size, 0);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        let first = fixture("first.plot", 3, master.to_bytes(), 1152);
        let second = fixture("second.plot", 4, master.to_bytes(), 1280);
        let foreign = fixture("foreign.plot", 5, master.to_bytes(), 1152);
        let invalid = fixture("invalid.plot", 3, [0; 32], 1152);
        let truncated = fixture("truncated.plot", 3, master.to_bytes(), 64);
        let plots = Mutex::new(HashMap::new());
        let state = FarmerSharedState::<()>::default();
        let pool = Arc::new(DecompressorPool::new(1, 1));
        let refresh = |paths| load_plots(paths, &keys, &plots, pool.clone(), &state);
        let counts = &state.plot_counts;
        refresh(vec![first.clone(), foreign.clone(), invalid, truncated])
            .await
            .unwrap();
        assert_eq!(counts.invalid_plot_count.load(Ordering::Relaxed), 2);
        assert_eq!(counts.nft_plot_count.load(Ordering::Relaxed), 1);
        assert_eq!(counts.total_plot_space.load(Ordering::Relaxed), 1152);
        refresh(vec![first, second.clone(), foreign]).await.unwrap();
        assert_eq!(counts.invalid_plot_count.load(Ordering::Relaxed), 0);
        assert_eq!(counts.nft_plot_count.load(Ordering::Relaxed), 2);
        assert_eq!(counts.total_plot_space.load(Ordering::Relaxed), 1152 + 1280);
        refresh(vec![second]).await.unwrap();
        assert_eq!(counts.total_plot_space.load(Ordering::Relaxed), 1280);
        refresh(Vec::new()).await.unwrap();
        assert_eq!(counts.nft_plot_count.load(Ordering::Relaxed), 0);
        assert_eq!(counts.total_plot_space.load(Ordering::Relaxed), 0);
    }
}
