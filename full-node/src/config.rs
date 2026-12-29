use dg_xch_core::consensus::block_brand::BlockBrand;
use dg_xch_core::consensus::chain_definition::{ChainDefinition, ChainSelection, ResolvedChain};
use dg_xch_core::consensus::constants::ConsensusConstants;
use dg_xch_p2p::P2pSettings;
pub use dg_xch_stores::sqlite::SqliteIndexes;
use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::str::FromStr;

// Storage backend selected by --db; optional backends require their Cargo feature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Backend {
    Sqlite(PathBuf),
    Postgres(String),
    Mmap(PathBuf),
    Rocksdb(PathBuf),
}

impl Backend {
    /// Parse a `--db` value: RocksDB/mmap directories, SQLite files, or PostgreSQL URLs.
    /// A bare path selects RocksDB, unless it names a SQLite file: an existing regular file, or
    /// a path ending in `.db`, `.sqlite` or `.sqlite3`.
    #[must_use]
    pub fn parse(db: &str) -> Self {
        if let Some(rest) = db
            .strip_prefix("rocksdb://")
            .or_else(|| db.strip_prefix("rocksdb:"))
        {
            Backend::Rocksdb(PathBuf::from(rest))
        } else if let Some(rest) = db.strip_prefix("mmap://") {
            Backend::Mmap(PathBuf::from(rest))
        } else if let Some(rest) = db.strip_prefix("sqlite://") {
            Backend::Sqlite(PathBuf::from(rest))
        } else if let Some(rest) = db.strip_prefix("sqlite:") {
            Backend::Sqlite(PathBuf::from(rest))
        } else if db.starts_with("postgres://") || db.starts_with("postgresql://") {
            Backend::Postgres(db.to_string())
        } else if Path::new(db).is_file()
            || Path::new(db).extension().is_some_and(|extension| {
                ["db", "sqlite", "sqlite3"]
                    .iter()
                    .any(|known| extension.eq_ignore_ascii_case(known))
            })
        {
            Backend::Sqlite(PathBuf::from(db))
        } else {
            Backend::Rocksdb(PathBuf::from(db))
        }
    }

    /// The store a node opens when none is named: RocksDB in `<data_dir>/rocks`. A data
    /// directory that holds a legacy SQLite `chain.db` and no RocksDB store keeps running on
    /// the SQLite file, so an upgraded node never starts over from genesis on its own.
    #[must_use]
    pub fn default_url(data_dir: &Path) -> String {
        let rocks = data_dir.join(DEFAULT_ROCKSDB_DIR);
        let legacy = data_dir.join(LEGACY_SQLITE_FILE);
        if legacy.is_file() && !rocks.join("CURRENT").exists() {
            format!("sqlite://{}", legacy.display())
        } else {
            format!("rocksdb://{}", rocks.display())
        }
    }

    /// A legacy SQLite database this node is running on, or one left beside its RocksDB store.
    /// Either way the node does not convert it; the caller reports it.
    #[must_use]
    pub fn legacy_sqlite(&self) -> Option<LegacySqlite> {
        match self {
            Backend::Sqlite(path) => Some(LegacySqlite::InUse(path.clone())),
            Backend::Rocksdb(directory) => {
                let beside = directory.parent()?.join(LEGACY_SQLITE_FILE);
                beside.is_file().then_some(LegacySqlite::Unused(beside))
            }
            Backend::Postgres(_) | Backend::Mmap(_) => None,
        }
    }
}

/// Directory name of the default RocksDB store inside a data directory.
pub const DEFAULT_ROCKSDB_DIR: &str = "rocks";
/// File name of the SQLite store that was the default before RocksDB.
pub const LEGACY_SQLITE_FILE: &str = "chain.db";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LegacySqlite {
    /// The node is running on this SQLite file.
    InUse(PathBuf),
    /// The node runs on RocksDB and this SQLite file beside it is not read.
    Unused(PathBuf),
}

#[derive(Clone, Debug, Default)]
pub enum RpcTlsMode {
    PrivateCa {
        ssl_dir: PathBuf,
    },
    #[default]
    Local,
}

impl RpcTlsMode {
    /// Parse `--rpc-tls`: `private-ca` or `local`.
    ///
    /// # Errors
    /// Returns an error string for an unrecognized mode.
    pub fn parse(mode: &str, ssl_dir: &str) -> Result<Self, String> {
        match mode.trim().to_ascii_lowercase().as_str() {
            "private" | "private-ca" => Ok(RpcTlsMode::PrivateCa {
                ssl_dir: PathBuf::from(ssl_dir),
            }),
            "" | "local" | "none" | "loopback" => Ok(RpcTlsMode::Local),
            other => Err(format!(
                "bad --rpc-tls {other:?} (expected `private-ca` or `local`)"
            )),
        }
    }
}

// The server's runtime configuration. The full node requires `listen == rpc` because Portfu owns
// one unified listener; `rpc` remains in this shared config for simulator compatibility.
#[derive(Clone, Debug)]
pub struct Config {
    pub chain_definition: Option<ChainDefinition>,
    pub performance: PerformanceConfig,
    pub listen: SocketAddr,
    pub rpc: SocketAddr,
    pub rpc_tls: RpcTlsMode,
    pub debug_endpoints: bool,
    /// `--block-brand`: the brand written into the blocks this node produces for its farmers.
    /// [`Config::build`] sets the standard brand; `None` leaves blocks unbranded. Blocks from other
    /// nodes are never touched.
    pub block_brand: Option<BlockBrand>,
    pub introducer: Option<(String, u16)>,
    pub manual_peers: Vec<(String, u16)>,
    pub advertise: Option<SocketAddr>,
    pub backend: Backend,
    pub network_id: String,
    // Debug: directory to capture real sync data into for offline replay — the fetched weight proof
    // (`weight_proof_<tip_height>.bin`) and every downloaded block range (`blocks_<start>_<end>.bin`).
    // Lets the whole fast-sync pipeline be validated + profiled offline with no live peer.
    pub capture_dir: Option<PathBuf>,
    // Legacy --genesis-sync diagnostic: skip weight-proof fork anchoring during catch-up.
    // Ordinary empty stores already validate from genesis without this flag.
    pub genesis_sync: bool,
    // `--sync-from <height>`: anchor mid-chain and validate forward from there. 0 = off.
    // Composes the weight-proof summaries (whole-chain epoch schedule) with a headers-first pass
    // over a fetched span just below the anchor. Mutually exclusive with fast sync; independent
    // nodes can each take a disjoint chain segment.
    pub sync_from: u32,
    // `--uncompact`: enable the compact-VDF solicitation scan. OFF by default, matching the
    // network-wide `send_uncompact_interval: 0` default. With the flag on, the scan hands bulky
    // proofs to connected bluebox TIMELORDS via RequestCompactProofOfTime and consumes their
    // RespondCompactProofOfTime through the same validate/swap/re-gossip path as compact-VDF
    // gossip. With no timelord peer the scan runs and sends nothing.
    pub uncompact: bool,
    // `--prefetch-memory-mb <N>`: RAM budget (MiB) for resident sync-window block bodies.
    // `None` = 256 MiB. The full-node fetch width defaults to two requests per configured outbound
    // peer; `Some(N)` raises only the resident ceiling so a fetch-starved, large-RAM node can sustain
    // a deeper lookahead. At huge block sizes the byte budget collapses depth toward one window.
    pub prefetch_memory_mb: Option<u64>,
    // `--prefetch-max-inflight <N>`: optional cap on the AGGREGATE outstanding block-range requests
    // (the concurrency knob, a COUNT — distinct from the byte budget above). `None` = two requests
    // per configured outbound peer. Explicit values are spread across peers as `ceil(N / peers)`,
    // within the hard aggregate and per-peer ceilings.
    pub prefetch_max_inflight: Option<usize>,
    pub p2p: P2pSettings,
    // `--trusted-peer <node-id-hex>` (repeatable): the cert-hash node ids granted the trusted tier —
    // the `trusted_peers` map, keyed on `node_id.hex()`. A trusted peer gets the larger
    // subscription / response-item caps and high-priority transaction-queue placement.
    // Empty (the default) → no peer trusted by node id.
    pub trusted_peers: Vec<String>,
    pub trusted_cidrs: Vec<String>,
}

impl Config {
    pub fn bind_chain_identity(&self) -> Result<(), std::io::Error> {
        use std::io::{Error, ErrorKind};
        let constants = self.consensus_constants().map_err(Error::other)?;
        let custom = self.allows_chain_bootstrap();
        let (marker, occupied) = match &self.backend {
            Backend::Sqlite(path) => {
                let mut marker = path.as_os_str().to_os_string();
                marker.push(".chain-identity");
                let occupied = match std::fs::metadata(path) {
                    Ok(metadata) => metadata.len() != 0,
                    Err(error) if error.kind() == ErrorKind::NotFound => false,
                    Err(error) => return Err(error),
                };
                (PathBuf::from(marker), occupied)
            }
            Backend::Mmap(path) | Backend::Rocksdb(path) => {
                let occupied = match std::fs::read_dir(path) {
                    Ok(mut entries) => entries.next().transpose()?.is_some(),
                    Err(error) if error.kind() == ErrorKind::NotFound => false,
                    Err(error) => return Err(error),
                };
                (path.join("chain-identity"), occupied)
            }
            Backend::Postgres(_) if custom => {
                return Err(Error::new(
                    ErrorKind::Unsupported,
                    "custom chains currently require SQLite, RocksDB or mmap storage for persisted chain identity",
                ));
            }
            Backend::Postgres(_) => return Ok(()),
        };
        let identity = constants.genesis_challenge.to_string();
        match std::fs::read_to_string(&marker) {
            Ok(stored) if stored == identity => return Ok(()),
            Ok(_) => {
                return Err(Error::other(
                    "database belongs to a different chain definition; use a separate database",
                ));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        if !custom {
            return Ok(());
        }
        if occupied {
            return Err(Error::other(
                "custom chain requires an empty database or an existing matching chain-identity marker",
            ));
        }
        dg_xch_servers::chain_config::write_new(&marker, identity.as_bytes())
    }

    pub fn consensus_constants(&self) -> Result<ConsensusConstants, String> {
        self.resolved_chain().map(|chain| chain.constants)
    }

    pub fn resolved_chain(&self) -> Result<ResolvedChain, String> {
        ChainSelection::from_config(&self.network_id, self.chain_definition.as_ref())?.resolve()
    }

    pub fn handshake_network_id(&self) -> Result<String, String> {
        self.resolved_chain()
            .map(|chain| chain.handshake_network_id)
    }

    pub fn allows_chain_bootstrap(&self) -> bool {
        self.resolved_chain()
            .is_ok_and(|chain| chain.allows_bootstrap)
    }

    // Manual slots are reserved for the life of the node. Count each remote endpoint once,
    // including when a caller constructs Config directly instead of going through the CLI.
    pub(crate) fn normalize_manual_peers(&mut self) -> Result<(), String> {
        self.p2p.validate()?;
        let mut unique = HashSet::new();
        let mut peers = Vec::new();
        for (host, port) in &self.manual_peers {
            let host = host.trim();
            if host.is_empty() || *port == 0 {
                return Err("--peer requires a host and a nonzero port".into());
            }
            let ip = host
                .strip_prefix('[')
                .and_then(|h| h.strip_suffix(']'))
                .unwrap_or(host)
                .parse::<IpAddr>()
                .ok()
                .map(|ip| ip.to_canonical());
            let host = match ip {
                Some(IpAddr::V6(addr)) => format!("[{addr}]"),
                Some(addr) => addr.to_string(),
                None => host.to_ascii_lowercase(),
            };
            let local = [Some(self.listen), self.advertise]
                .into_iter()
                .flatten()
                .any(|addr| {
                    let own = addr.ip().to_canonical();
                    addr.port() == *port
                        && (ip == Some(own)
                            || (own.is_unspecified() && ip.is_some_and(|ip| ip.is_loopback()))
                            || (host == "localhost" && (own.is_loopback() || own.is_unspecified())))
                });
            if local {
                log::warn!("ignoring local --peer {host}:{port}");
            } else if unique.insert((host.clone(), *port)) {
                peers.push((host, *port));
            }
        }
        if peers.len() > self.p2p.target_outbound {
            return Err(format!(
                "{} distinct --peer endpoints exceed --target-outbound {}",
                peers.len(),
                self.p2p.target_outbound
            ));
        }
        self.manual_peers = peers;
        Ok(())
    }

    /// Build a config from the parsed CLI strings.
    ///
    /// # Errors
    /// Returns an error string if `--listen`, `--rpc`, `--introducer`, `--peer`, or `--advertise` fail to
    /// parse, or if the configured peers exceed the outbound target.
    #[allow(clippy::too_many_arguments)]
    pub fn build(
        listen: &str,
        rpc: &str,
        introducer: Option<&str>,
        peers: &[String],
        advertise: Option<&str>,
        db: &str,
        network: &str,
        capture_dir: Option<&str>,
        genesis_sync: bool,
        sync_from: u32,
        uncompact: bool,
        prefetch_memory_mb: Option<u64>,
        prefetch_max_inflight: Option<usize>,
        p2p: P2pSettings,
        trusted_peers: &[String],
        trusted_cidrs: &[String],
    ) -> Result<Self, String> {
        let listen = SocketAddr::from_str(listen).map_err(|e| format!("bad --listen: {e}"))?;
        let rpc = SocketAddr::from_str(rpc).map_err(|e| format!("bad --rpc: {e}"))?;
        let introducer = introducer.map(parse_host_port).transpose()?;
        let manual_peers = peers
            .iter()
            .map(|p| parse_host_port(p))
            .collect::<Result<Vec<_>, _>>()?;
        let advertise = advertise
            .map(|a| SocketAddr::from_str(a).map_err(|e| format!("bad --advertise: {e}")))
            .transpose()?;
        let mut config = Self {
            chain_definition: None,
            performance: PerformanceConfig::default(),
            listen,
            rpc,
            introducer,
            manual_peers,
            advertise,
            backend: Backend::parse(db),
            network_id: network.to_string(),
            capture_dir: capture_dir.map(PathBuf::from),
            genesis_sync,
            sync_from,
            uncompact,
            prefetch_memory_mb,
            prefetch_max_inflight,
            p2p,
            trusted_peers: trusted_peers.to_vec(),
            trusted_cidrs: trusted_cidrs.to_vec(),
            rpc_tls: RpcTlsMode::default(),
            debug_endpoints: false,
            block_brand: Some(BlockBrand::standard()),
        };
        config.normalize_manual_peers()?;
        Ok(config)
    }
}

#[derive(Clone, Debug)]
pub struct PerformanceConfig {
    pub compute_workers: Option<usize>,
    pub validation_window_blocks: Option<u32>,
    pub validation_window_mb: u64,
    pub confirm_transaction_blocks: Option<usize>,
    pub confirm_transaction_coin_changes: Option<usize>,
    pub confirm_transaction_coin_mb: Option<u64>,
    pub sqlite_writer_cache_mb: Option<u64>,
    pub rocksdb_cache_mb: Option<u64>,
    pub sqlite_indexes: SqliteIndexes,
    pub sqlite_shed_indexes: bool,
    pub coalesce_coin_writes: bool,
}

impl Default for PerformanceConfig {
    fn default() -> Self {
        Self {
            compute_workers: None,
            validation_window_blocks: None,
            validation_window_mb: 128,
            confirm_transaction_blocks: None,
            confirm_transaction_coin_changes: None,
            confirm_transaction_coin_mb: None,
            sqlite_writer_cache_mb: None,
            rocksdb_cache_mb: None,
            sqlite_indexes: SqliteIndexes::Full,
            sqlite_shed_indexes: false,
            coalesce_coin_writes: true,
        }
    }
}

impl PerformanceConfig {
    pub fn validate(&self) -> Result<(), String> {
        if self.sqlite_shed_indexes && self.sqlite_indexes == SqliteIndexes::Off {
            return Err("--sqlite-shed-indexes requires automatic SQLite index building".into());
        }
        if self
            .confirm_transaction_coin_changes
            .is_some_and(|value| !(1..=100_000_000).contains(&value))
        {
            return Err("confirmation coin changes must be between 1 and 100000000".into());
        }
        if self.confirm_transaction_coin_mb.is_some_and(|value| {
            !(1..=65536).contains(&value)
                || usize::try_from(value.saturating_mul(1024 * 1024)).is_err()
        }) {
            return Err(
                "confirmation coin MiB must be between 1 and 65536 and fit this platform".into(),
            );
        }
        if self
            .compute_workers
            .is_some_and(|workers| workers == 0 || workers > 1024)
        {
            return Err("--compute-workers must be between 1 and 1024".into());
        }
        if self
            .validation_window_blocks
            .is_some_and(|blocks| !(1..=4096).contains(&blocks))
        {
            return Err("--validation-window-blocks must be between 1 and 4096".into());
        }
        if !(1..=65536).contains(&self.validation_window_mb) {
            return Err("--validation-window-mb must be between 1 and 65536".into());
        }
        if self
            .confirm_transaction_blocks
            .is_some_and(|blocks| !(1..=4096).contains(&blocks))
        {
            return Err("--confirm-transaction-blocks must be between 1 and 4096".into());
        }
        if self
            .sqlite_writer_cache_mb
            .is_some_and(|size| !(1..=1048576).contains(&size))
        {
            return Err("--sqlite-writer-cache-mb must be between 1 and 1048576".into());
        }
        if self
            .rocksdb_cache_mb
            .is_some_and(|size| !(64..=1048576).contains(&size))
        {
            return Err("--rocksdb-cache-mb must be between 64 and 1048576".into());
        }
        Ok(())
    }
}

fn parse_host_port(s: &str) -> Result<(String, u16), String> {
    let (host, port) = s
        .rsplit_once(':')
        .ok_or_else(|| format!("expected host:port, got {s}"))?;
    let port = port
        .parse::<u16>()
        .map_err(|e| format!("bad host:port port in {s}: {e}"))?;
    Ok((host.to_string(), port))
}

#[cfg(test)]
#[path = "../tests/unit/config.rs"]
mod tests;
