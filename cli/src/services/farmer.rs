use clap::{Parser, Subcommand};
use dg_xch_farmer::FarmerService;
use dg_xch_farmer::farmer::config::Config;
use std::io::Error;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Parser)]
#[command(version, about, after_help = super::config::ENV_HELP, args_conflicts_with_subcommands = true)]
struct Args {
    #[command(subcommand)]
    command: Option<Command>,
    #[arg(long)]
    config: Option<PathBuf>,
    /// Atomically publish public farm status for a local service manager.
    #[arg(long)]
    status_file: Option<PathBuf>,
    #[arg(long, env = "DGX_FARMER_NODE_HOST")]
    node_host: Option<String>,
    #[arg(long, env = "DGX_FARMER_NODE_PORT", value_parser = clap::value_parser!(u16).range(1..))]
    node_port: Option<u16>,
    /// Reconnect after this many seconds without a signage point.
    #[arg(long, env = "DGX_FARMER_SIGNAGE_POINT_TIMEOUT_SECONDS", value_parser = clap::value_parser!(u64).range(1..))]
    signage_point_timeout_seconds: Option<u64>,
    /// Override PoS2 recovery memory without changing farmer credentials.
    #[arg(long, env = "DGX_FARMER_POS2_MEMORY_MIB", value_parser = clap::value_parser!(u64).range(1..))]
    pos2_memory_mib: Option<u64>,
    #[arg(long, env = "DGX_FARMER_POS2_DEADLINE_MS", value_parser = clap::value_parser!(u64).range(1..=120_000))]
    pos2_deadline_ms: Option<u64>,
}

#[derive(Subcommand)]
enum Command {
    /// Generate stable farmer credentials and public plotting keys for a custom chain.
    Init(super::farmer_setup::InitArgs),
    /// Create a Falcon-signed, single-use pool website login link.
    PoolLogin(super::pool_login::LoginArgs),
}

pub async fn run(arguments: &[std::ffi::OsString]) -> Result<(), Error> {
    let args = Args::parse_from(
        std::iter::once(std::ffi::OsString::from("dgx farmer")).chain(arguments.iter().cloned()),
    );
    if let Some(Command::Init(args)) = &args.command {
        return super::farmer_setup::initialize(args);
    }
    if let Some(Command::PoolLogin(args)) = &args.command {
        return super::pool_login::run(args).await;
    }
    let level = std::env::var("RUST_LOG")
        .ok()
        .and_then(|value| value.parse::<log::Level>().ok())
        .unwrap_or(log::Level::Info);
    let _logger = dg_logger::DruidGardenLogger::build()
        .use_colors(false)
        .current_level(level)
        .init()
        .map_err(|error| Error::other(format!("{error:?}")))?;
    let mut config = super::config::load::<Config>(
        "FARMER",
        args.config.as_deref(),
        super::config::Format::Yaml,
        1024 * 1024,
    )?;
    if let Some(timeout) = args.signage_point_timeout_seconds {
        config.signage_point_timeout_seconds = timeout;
    }
    if let Some(host) = args.node_host {
        config.fullnode_ws_host = host.clone();
        config.fullnode_rpc_host = host;
    }
    if let Some(port) = args.node_port {
        config.fullnode_ws_port = port;
        config.fullnode_rpc_port = port;
    }
    if args.pos2_memory_mib.is_some() || args.pos2_deadline_ms.is_some() {
        let pos2 = config.harvester_configs.pos2.as_mut().ok_or_else(|| {
            Error::other("PoS2 resource overrides require a configured PoS2 harvester")
        })?;
        if let Some(memory) = args.pos2_memory_mib {
            pos2.memory_mib = memory;
        }
        if let Some(deadline) = args.pos2_deadline_ms {
            pos2.deadline_ms = deadline;
        }
        pos2.validate()?;
    }
    let mut service = FarmerService::start(config).await?;
    let shutdown = dg_xch_servers::transport::shutdown_signal();
    tokio::pin!(shutdown);
    let mut health = tokio::time::interval(Duration::from_secs(1));
    let mut diagnostics = tokio::time::interval(Duration::from_secs(30));
    let result = loop {
        tokio::select! {
            biased;
            result = &mut shutdown => break result,
            _ = health.tick() => {
                if let Some(path) = &args.status_file
                    && let Err(error) = write_status(&service, path).await
                {
                    log::warn!("Cannot publish farmer status: {error}");
                }
                if let Some(failure) = service.failure() {
                    log::error!("{failure}");
                    break Err(Error::other(failure));
                }
            }
            _ = diagnostics.tick() => {
                log::info!("PoS2 farmer status: {}", serde_json::to_string(&service.pos2_status()).map_err(Error::other)?);
                if let Some(status) = service.gigahorse_status().await
                    && (status.loaded_plots > 0 || status.results.signage_points > 0)
                {
                    log::info!("Gigahorse farmer status: {}", serde_json::to_string(&status).map_err(Error::other)?);
                }
            }
        }
    };
    service.stop().await;
    result
}

async fn write_status(service: &FarmerService, path: &std::path::Path) -> Result<(), Error> {
    use dg_xch_core::protocols::farmer::FarmerStats;
    use std::sync::atomic::Ordering;
    use tokio::io::AsyncWriteExt;
    let state = &service.state;
    let blockchain = state.fullnode_state.read().await.clone();
    let running = state.signal.load(Ordering::Relaxed);
    let mut stats = Vec::new();
    let recent = state.recent_plot_stats.read().await;
    for (key, value) in recent.keys().iter().zip(recent.values()) {
        if let (Some(key), Some(value)) = (key, value) {
            stats.push(FarmerStats {
                challenge_hash: key.1,
                sp_hash: key.0,
                running,
                og_passed_filter: value.og_passed,
                og_plot_count: value.og_total,
                nft_passed_filter: value.pool_passed,
                nft_plot_count: value.pool_total,
                compressed_passed_filter: value.compressed_passed,
                compressed_plot_count: value.compressed_total,
                invalid_plot_count: state.plot_counts.invalid_plot_count.load(Ordering::Relaxed),
                proofs_found: value.proofs_found,
                total_plot_space: state.plot_counts.total_plot_space.load(Ordering::Relaxed),
                full_node_height: blockchain
                    .as_ref()
                    .and_then(|b| b.peak.as_ref())
                    .map_or(0, |p| i64::from(p.height)),
                full_node_difficulty: blockchain.as_ref().map_or(0, |b| b.difficulty as i64),
                full_node_synced: blockchain.as_ref().is_some_and(|b| b.sync.synced),
                gathered: value.timestamp,
            });
        }
    }
    drop(recent);
    let metrics = match state.metrics.read().await.as_ref() {
        Some(metrics) => dg_xch_servers::observability::encode(&*metrics.registry.read().await)?,
        None => String::new(),
    };
    let snapshot = serde_json::json!({
        "state": {"running": running, "blockchain_state": blockchain, "inventory": service.inventory().await, "signage_statistics_scope": "classic_pos1"},
        "stats": stats, "metrics": metrics, "pos2": service.pos2_status(),
    });
    let parent = path
        .parent()
        .ok_or_else(|| Error::other("status file needs a parent directory"))?;
    let temporary = tempfile::NamedTempFile::new_in(parent)?;
    let mut output = tokio::fs::File::from_std(temporary.reopen()?);
    output.write_all(&serde_json::to_vec(&snapshot)?).await?;
    output.flush().await?;
    drop(output);
    temporary.persist(path).map_err(Error::other)?;
    Ok(())
}
