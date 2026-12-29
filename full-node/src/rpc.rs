use crate::config::RpcTlsMode;
use dg_xch_core::blockchain::block_record::BlockRecord;
use dg_xch_core::blockchain::coin_record::CoinRecord;
use dg_xch_core::blockchain::coin_spend::CoinSpend;
use dg_xch_core::blockchain::full_block::FullBlock;
use dg_xch_core::blockchain::mempool_item::MempoolItem as MempoolItemJson;
use dg_xch_core::blockchain::npc_result::NPCResult;
use dg_xch_core::blockchain::proof_of_space::{
    base_plot_filter_bits_v2, calculate_prefix_bits, v1_cut_off_height,
};
use dg_xch_core::blockchain::sized_bytes::Bytes32;
use dg_xch_core::consensus::block_generator::{
    BlockGeneratorFlags, BlockGeneratorInput, GeneratorReference, additions_for_conditions,
    coin_spend_from_generator,
};
use dg_xch_core::consensus::constants::ConsensusConstants;
use dg_xch_core::constants::{CHIA_CA_CRT, CHIA_CA_KEY};
use dg_xch_core::protocols::PeerMap;
pub use dg_xch_core::protocols::full_node::CoinQueryWindow;
use dg_xch_core::protocols::full_node::NewTransaction;
use dg_xch_core::ssl::{
    generate_ca_signed_cert_data_for_host, load_certs_from_bytes, load_ssl_cert_and_key,
    make_ca_cert,
};
use dg_xch_core::traits::SizedBytes;
use dg_xch_core::utils::hash_256;
use dg_xch_node::slots::SlotState;
use dg_xch_node::unfinished::UnfinishedCache;
use dg_xch_node::{Mempool, MempoolError};
use dg_xch_stores::{BlockStore, CoinStore, StoreError};
use portfu::prelude::{
    ClientAuthConfig, ClientCertificateMode, TlsConfig, TlsIdentity, TlsVersionPolicy, TrustStore,
};
use std::error::Error;
use std::fmt;
use std::io::Error as IoError;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32};
use std::sync::{Arc, OnceLock};
use tokio::sync::Mutex;

// ---- bounds (every range is bounded LOUDLY — an over-cap request errors, it is never silently
// truncated) ------------------------------------------------------------------------------------

/// Most block records one `get_block_records` call may return — one full mainnet day (4608
/// blocks), the window the `get_blockchain_state` netspace math reads.
pub const MAX_BLOCK_RECORDS_PER_REQUEST: u32 = 4608;
/// Most FULL blocks (bodies included) one `get_blocks` call may return.
pub const MAX_BLOCKS_PER_REQUEST: u32 = 128;
/// Most ids (names / parent ids / puzzle hashes / hints) one coin query may carry.
pub const MAX_IDS_PER_REQUEST: usize = 32_690;
/// Request-body cap (1 MiB). An oversize body is refused with HTTP 413.
pub const MAX_RPC_BODY_BYTES: usize = 1024 * 1024;
/// Transaction JSON expands the binary witness (byte arrays can take four times
/// their wire size). Keep this allowance scoped to authenticated transaction submission.
pub const MAX_PUSH_TX_BODY_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const RPC_TRUST_STORE: &str = "rpc-clients";
// Chia's UI converts theoretical PoS1 bytes to actual bytes. PoS2 already uses actual bytes.
const UI_ACTUAL_SPACE_CONSTANT_FACTOR: f64 = 0.78;

#[derive(Debug)]
pub enum RpcError {
    Store(StoreError),
    Mempool(MempoolError),
    BadRequest(String),
    Corrupt(String),
}

impl fmt::Display for RpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RpcError::Store(e) => write!(f, "store error: {e}"),
            RpcError::Mempool(e) => write!(f, "mempool rejected: {e}"),
            RpcError::BadRequest(s) => write!(f, "{s}"),
            RpcError::Corrupt(s) => write!(f, "inconsistent store: {s}"),
        }
    }
}

impl Error for RpcError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            RpcError::Store(e) => Some(e),
            RpcError::Mempool(e) => Some(e),
            RpcError::BadRequest(_) | RpcError::Corrupt(_) => None,
        }
    }
}

impl From<StoreError> for RpcError {
    fn from(e: StoreError) -> Self {
        RpcError::Store(e)
    }
}

impl From<MempoolError> for RpcError {
    fn from(e: MempoolError) -> Self {
        RpcError::Mempool(e)
    }
}

/// Server-owned live data beyond the store and mempool: the caches behind
/// `get_unfinished_block_headers` / `get_recent_signage_point_or_eos`, the inbound peer map
/// behind `get_connections`, and identity fields for `get_blockchain_state` /
/// `get_network_info`. Attached once during server construction; a `Node` without it (unit tests)
/// serves the store-backed endpoints and answers the live ones empty / not-in-cache.
pub struct NodeLive {
    /// sha256 of our RPC leaf certificate — the cert-hash node identity.
    pub node_id: Bytes32,
    /// The `--network` id (`selected_network`).
    pub network_id: String,
    pub local_port: u16,
    /// Forward sync target height, or zero when no live peer can advance the local peak.
    pub claimed_peak: Arc<AtomicU32>,
    /// Phase-2 slot state: recent signage points + finished sub-slots.
    pub slot_state: Arc<Mutex<SlotState>>,
    /// The unfinished-block cache.
    pub unfinished: Arc<Mutex<UnfinishedCache>>,
    /// The inbound peer sessions map.
    pub inbound_peers: PeerMap,
}

/// Backend-neutral store access held by the shared route state.
pub trait RpcStore: CoinStore + BlockStore + Send + Sync {}

impl<S> RpcStore for S where S: CoinStore + BlockStore + Send + Sync {}

/// Passive state shared by Portfu routes.
pub struct Node {
    pub store: Arc<dyn RpcStore>,
    pub mempool: Arc<Mutex<Mempool>>,
    pub constants: ConsensusConstants,
    pub synced: Arc<AtomicBool>,
    /// Accepted transactions waiting for `NewTransaction` gossip.
    pub tx_announce: Arc<Mutex<Vec<NewTransaction>>>,
    /// Live server data attached before Portfu starts.
    pub live: OnceLock<NodeLive>,
    /// Optional simulator block-production control.
    pub sim: OnceLock<Arc<dyn SimControl>>,
}

impl Node {
    #[must_use]
    pub fn new<S>(
        store: Arc<S>,
        mempool: Arc<Mutex<Mempool>>,
        constants: ConsensusConstants,
        synced: Arc<AtomicBool>,
        tx_announce: Arc<Mutex<Vec<NewTransaction>>>,
    ) -> Self
    where
        S: RpcStore + 'static,
    {
        Self {
            store,
            mempool,
            constants,
            synced,
            tx_announce,
            live: OnceLock::new(),
            sim: OnceLock::new(),
        }
    }

    /// Attach the server's live state (idempotent - the first attach wins).
    pub fn attach_live(&self, live: NodeLive) {
        let _ = self.live.set(live);
    }

    /// Attach a simulator's block-production control, enabling the `farm_block` / `set_auto_farming`
    /// / `get_auto_farming` endpoints (idempotent — the first attach wins).
    pub fn attach_sim(&self, sim: Arc<dyn SimControl>) {
        let _ = self.sim.set(sim);
    }
}

pub(crate) fn check_id_cap(len: usize) -> Result<(), RpcError> {
    if len > MAX_IDS_PER_REQUEST {
        return Err(RpcError::BadRequest(format!(
            "{len} ids exceeds the {MAX_IDS_PER_REQUEST}-id cap"
        )));
    }
    Ok(())
}

pub(crate) fn sp_not_in_cache(sp_hash: &Bytes32) -> RpcError {
    RpcError::BadRequest(format!("Did not find sp {} in cache", plain_hex(sp_hash)))
}

pub(crate) fn eos_not_in_cache(challenge_hash: &Bytes32) -> RpcError {
    RpcError::BadRequest(format!(
        "Did not find eos {} in cache",
        plain_hex(challenge_hash)
    ))
}

#[derive(Default, Debug, PartialEq, Eq)]
pub(crate) struct NetworkSpace {
    pub v1: u128,
    pub v2: u128,
}

#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
pub(crate) fn network_space_between(
    constants: &ConsensusConstants,
    older: &BlockRecord,
    newer: &BlockRecord,
) -> Option<NetworkSpace> {
    let delta_weight = newer.weight.checked_sub(older.weight)?;
    let delta_iters = newer.total_iters.checked_sub(older.total_iters)?;
    if delta_iters == 0 {
        return None;
    }
    let v1_bits = calculate_prefix_bits(constants, newer.height);
    let rate = delta_weight as f64 / delta_iters as f64;
    let factor = constants.difficulty_constant_factor as f64;
    let v1 = UI_ACTUAL_SPACE_CONSTANT_FACTOR * rate * factor * 2f64.powi(i32::from(v1_bits));

    // Match Chia's display estimate. The phase-out schedule approximates the
    // mix of proofs without scanning every block in the measurement window.
    let height = newer.prev_transaction_block_height;
    let rules = constants.proof_rules_at_height(height);
    if !rules.uses_chia_hf2() || height <= rules.hard_fork2_height {
        return Some(NetworkSpace {
            v1: v1 as u128,
            v2: 0,
        });
    }
    let duration = v1_cut_off_height(&rules) - u64::from(rules.hard_fork2_height);
    let progress = (f64::from(height - rules.hard_fork2_height) / duration as f64).min(1.0);
    let v2_bits = base_plot_filter_bits_v2(&rules, height);
    let v2 = rate * factor * 2f64.powi(i32::from(v2_bits));
    Some(NetworkSpace {
        v1: ((1.0 - progress) * v1) as u128,
        v2: (progress * v2) as u128,
    })
}

// The MempoolItem JSON shape (spend_bundle / fee / cost / npc_result / spend_bundle_name /
// additions / removals), built from the node's internal item.
pub(crate) fn mempool_item_json(item: &dg_xch_node::MempoolItem) -> MempoolItemJson {
    MempoolItemJson {
        spend_bundle: item.bundle.clone(),
        fee: item.fee,
        cost: item.cost,
        npc_result: NPCResult {
            error: None,
            conds: Some(item.conds.clone()),
        },
        spend_bundle_name: item.name,
        additions: additions_for_conditions(&item.conds, &[]),
        removals: item.bundle.removals(),
        ..Default::default()
    }
}

// Resolve a block's generator back-references from the confirmed chain and assemble the CLVM
// runner input (shared by get_puzzle_and_solution and the get_block_spends pair).
pub(crate) async fn generator_input_for_block<S: CoinStore + BlockStore + ?Sized>(
    store: &S,
    constants: &ConsensusConstants,
    block: &FullBlock,
) -> Result<BlockGeneratorInput, RpcError> {
    let Some(generator) = block.generator_program().cloned() else {
        return Err(RpcError::BadRequest(
            "block carries no transactions generator".to_string(),
        ));
    };
    let mut generator_refs = Vec::with_capacity(block.transactions_generator_ref_list.len());
    for (index, ref_height) in block.transactions_generator_ref_list.iter().enumerate() {
        let g = store
            .get_generator_at_height(*ref_height)
            .await?
            .ok_or_else(|| {
                RpcError::Corrupt(format!("missing generator ref at height {ref_height}"))
            })?;
        generator_refs.push(GeneratorReference {
            height: *ref_height,
            index: u32::try_from(index).unwrap_or(u32::MAX),
            generator: g,
        });
    }
    let pre_sp = dg_xch_node::engine::generator_rule_height(constants, block, |hash| async move {
        Ok(store.get_block_record(&hash).await?)
    })
    .await
    .map_err(|err| match err {
        dg_xch_node::NodeError::Store(e) => RpcError::Store(e),
        other => RpcError::Corrupt(other.to_string()),
    })?;
    Ok(BlockGeneratorInput {
        transactions_generator: generator,
        generator_refs,
        constants: *constants,
        height: block.height(),
        flags: BlockGeneratorFlags::for_block(constants, block.height(), pre_sp),
    })
}

/// Recover the [`CoinSpend`] (coin + puzzle reveal + solution) of a coin spent at exactly `height` by
/// re-running that block's generator through the existing CLVM runner —
/// `get_puzzle_and_solution`. Shared by the HTTP RPC and the light-wallet p2p handler
/// (`RequestPuzzleSolution`) so both paths run the one tested extraction, never a second VM.
///
/// # Errors
/// Returns [`RpcError::BadRequest`] if the coin is unknown, not spent at `height`, or its block or
/// generator is missing; [`RpcError::Store`] on a query failure; [`RpcError::Corrupt`] if a confirmed
/// generator back-reference is absent.
pub async fn puzzle_and_solution_coin_spend<S: CoinStore + BlockStore + ?Sized>(
    store: &S,
    constants: &ConsensusConstants,
    coin_id: &Bytes32,
    height: u32,
) -> Result<CoinSpend, RpcError> {
    let coin_record = store
        .get_coin_record(coin_id)
        .await?
        .ok_or_else(|| RpcError::BadRequest(format!("coin {coin_id} not found")))?;
    if !coin_record.spent || coin_record.spent_block_index != height {
        return Err(RpcError::BadRequest(format!(
            "invalid height {height} for coin {coin_id} (spent at {})",
            coin_record.spent_block_index
        )));
    }
    let record = store
        .get_block_record_by_height(height)
        .await?
        .ok_or_else(|| RpcError::BadRequest(format!("no confirmed block at height {height}")))?;
    let block = store
        .get_block(&record.header_hash)
        .await?
        .ok_or_else(|| RpcError::BadRequest(format!("block {} has no body", record.header_hash)))?;
    if block.generator_program().is_none() {
        return Err(RpcError::BadRequest(format!(
            "block at height {height} carries no transactions generator"
        )));
    }
    let input = generator_input_for_block(store, constants, &block).await?;
    coin_spend_from_generator(&input, coin_id)
        .map_err(|e| RpcError::BadRequest(format!("failed to extract puzzle and solution: {e:?}")))?
        .ok_or_else(|| {
            RpcError::BadRequest(format!(
                "coin {coin_id} is not spent by the generator at height {height}"
            ))
        })
}

// ---- TLS ---------------------------------------------------------------------------------------

/// TLS configuration consumed by the shared Portfu HTTP/WebSocket listener.
pub struct PortfuRpcTlsContext {
    pub tls_config: TlsConfig,
    pub node_id: Bytes32,
}

/// Build TLS for the unified Portfu listener.
///
/// Certificate presentation is optional at the TLS layer so public health and metrics routes
/// remain usable. Protected routes select one of these named stores and require a matching cert:
/// `chia-peers` for the Chia protocol and `rpc-clients` for administrative APIs.
pub fn build_portfu_rpc_tls_context(mode: &RpcTlsMode) -> Result<PortfuRpcTlsContext, IoError> {
    let server_name =
        std::env::var("DGX_FULL_NODE_TLS_SERVER_NAME").unwrap_or_else(|_| "localhost".into());
    build_portfu_rpc_tls_context_for_host(mode, &server_name)
}

/// Use the real service DNS name for TLS hostname verification in distributed deployments.
pub fn build_portfu_rpc_tls_context_for_host(
    mode: &RpcTlsMode,
    server_name: &str,
) -> Result<PortfuRpcTlsContext, IoError> {
    rustls::pki_types::ServerName::try_from(server_name.to_owned()).map_err(IoError::other)?;
    let (rpc_ca, identity_key) = match mode {
        RpcTlsMode::PrivateCa { ssl_dir } => {
            let (ca_crt, ca_key) = resolve_private_ca(ssl_dir)?;
            if dg_xch_core::ssl::contains_chia_ca(&ca_crt)? {
                return Err(IoError::other(
                    "refusing to root RPC client-auth at the public network CA; supply a private CA",
                ));
            }
            (ca_crt, ca_key)
        }
        RpcTlsMode::Local => (
            CHIA_CA_CRT.as_bytes().to_vec(),
            CHIA_CA_KEY.as_bytes().to_vec(),
        ),
    };
    let client_auth = ClientAuthConfig {
        presentation: ClientCertificateMode::Optional,
        trust_stores: vec![
            TrustStore::new("chia-peers", CHIA_CA_CRT.as_bytes()),
            TrustStore::new(RPC_TRUST_STORE, &rpc_ca),
        ],
    };
    let (cert_bytes, key_bytes) =
        generate_ca_signed_cert_data_for_host(&rpc_ca, &identity_key, server_name)?;
    let certs = load_certs_from_bytes(&cert_bytes)?;
    let node_id = Bytes32::new(hash_256(
        certs.first().map(AsRef::as_ref).unwrap_or_default(),
    ));
    let tls_config = TlsConfig::new(TlsIdentity::new(server_name, cert_bytes, key_bytes))
        .client_auth(client_auth)
        .versions(TlsVersionPolicy::Tls13Only);
    Ok(PortfuRpcTlsContext {
        tls_config,
        node_id,
    })
}

/// Resolve the RPC private CA: inline-PEM env override, else load-or-generate under `<ssl_dir>/ca`.
fn resolve_private_ca(ssl_dir: &Path) -> Result<(Vec<u8>, Vec<u8>), IoError> {
    if let (Ok(crt), Ok(key)) = (
        std::env::var("PRIVATE_CA_CRT"),
        std::env::var("PRIVATE_CA_KEY"),
    ) {
        return Ok((crt.into_bytes(), key.into_bytes()));
    }
    let ca_dir = ssl_dir.join("ca");
    let crt_path = ca_dir.join("private_ca.crt");
    let key_path = ca_dir.join("private_ca.key");
    if crt_path.try_exists()? || key_path.try_exists()? {
        return load_ssl_cert_and_key(&crt_path, &key_path);
    }
    std::fs::create_dir_all(&ca_dir)?;
    // Generate a unique private CA ONCE and persist it. Distribute <ssl_dir>/ca/private_ca.crt to
    // RPC tooling and sign client certs with the paired key.
    make_ca_cert(&crt_path, &key_path)
}

impl dg_xch_core::errors::ErrorCode for RpcError {
    fn band(&self) -> dg_xch_core::errors::ErrorBand {
        match self {
            RpcError::Store(inner) => inner.band(),
            RpcError::Mempool(inner) => inner.band(),
            _ => dg_xch_core::errors::ErrorBand::Rpc,
        }
    }
    fn variant(&self) -> u16 {
        match self {
            RpcError::Store(inner) => inner.variant(),
            RpcError::Mempool(inner) => inner.variant(),
            RpcError::BadRequest(_) => 1,
            RpcError::Corrupt(_) => 2,
        }
    }
}
use crate::routes::rpc::plain_hex;
pub use crate::routes::rpc::{SimControl, route_names};

pub(crate) fn apply_coin_query_window(
    window: CoinQueryWindow,
    records: Vec<CoinRecord>,
) -> Vec<CoinRecord> {
    records
        .into_iter()
        .filter(|record| {
            (window.include_spent_coins || !record.spent)
                && window
                    .start_height
                    .is_none_or(|start| record.confirmed_block_index >= start)
                && window
                    .end_height
                    .is_none_or(|end| record.confirmed_block_index < end)
        })
        .collect()
}

#[cfg(test)]
mod space_tests {
    use super::*;
    use dg_xch_core::consensus::constants::TESTNET_11;

    #[test]
    fn space_tracks_the_previous_transaction_through_testnet11_phase_out() {
        let records: Vec<BlockRecord> =
            serde_json::from_str(include_str!("../tests/fixtures/block_records.json")).unwrap();
        let older = &records[0];
        let mut newer = older.clone();
        let rules = ConsensusConstants {
            difficulty_constant_factor: 100,
            ..TESTNET_11
        };
        assert_eq!(network_space_between(&rules, older, &newer), None);
        newer.weight += 1;
        newer.total_iters += 1;
        // The filter drops one bit every 4,608 blocks during the first four reductions.
        let hf2 = rules.hard_fork2_height;
        for (elapsed, v1, v2) in [
            (0, 19_968, 0),
            (4_608, 16_224, 2_400),
            (12_288, 9_984, 3_200),
            (24_576, 0, 1_600),
            (24_577, 0, 1_600),
        ] {
            newer.height = hf2 + elapsed + 5;
            newer.prev_transaction_block_height = hf2 + elapsed;
            assert_eq!(
                network_space_between(&rules, older, &newer),
                Some(NetworkSpace { v1, v2 }),
                "elapsed {elapsed}"
            );
        }
    }
}

#[cfg(test)]
mod private_ca_tests {
    use super::resolve_private_ca;
    use dg_xch_core::constants::CHIA_CA_CRT;
    #[cfg(unix)]
    use dg_xch_core::constants::CHIA_CA_KEY;

    #[test]
    fn partial_private_ca_is_not_silently_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let ca_directory = directory.path().join("ca");
        std::fs::create_dir(&ca_directory).unwrap();
        let certificate = ca_directory.join("private_ca.crt");
        std::fs::write(&certificate, CHIA_CA_CRT.as_bytes()).unwrap();
        assert!(resolve_private_ca(directory.path()).is_err());
        assert_eq!(std::fs::read(certificate).unwrap(), CHIA_CA_CRT.as_bytes());
        assert!(!ca_directory.join("private_ca.key").exists());
    }

    #[cfg(unix)]
    #[test]
    fn private_ca_rejects_world_readable_existing_key() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let ca_directory = directory.path().join("ca");
        std::fs::create_dir(&ca_directory).unwrap();
        let certificate = ca_directory.join("private_ca.crt");
        let private_key = ca_directory.join("private_ca.key");
        std::fs::write(certificate, CHIA_CA_CRT.as_bytes()).unwrap();
        std::fs::write(&private_key, CHIA_CA_KEY.as_bytes()).unwrap();
        std::fs::set_permissions(&private_key, std::fs::Permissions::from_mode(0o644)).unwrap();
        let error = resolve_private_ca(directory.path()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    }
}
