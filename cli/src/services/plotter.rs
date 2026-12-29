use clap::{Parser, Subcommand};
use dg_xch_plotter::{PlotRequest, PoolBinding};
use dg_xch_pos2::{
    chainer::SearchLimits,
    compute::GPU_BACKEND,
    params::ProofParams,
    plotting::{NativePlot, PlotLimits},
    validator::ProofValidator,
};
use std::io::{Error, ErrorKind};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

mod create;

const DGXP_NOTICE: &str = "DGXP v1 requires a compatible DGX farmer. At k28 allow 256 MiB per active reader and up to 92 MiB of cold metadata reads per member. Use fast storage for large groups.";

#[derive(Parser)]
#[command(about = "Native PoS2 and CUDA Gigahorse 3 plotting (C29–C33)")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Args)]
struct Resources {
    /// Managed memory in MiB. CPU batches share a total budget. CUDA uses a per-worker budget.
    #[arg(env = "DGX_PLOTTER_MEMORY_MIB", long)]
    memory_mib: Option<u64>,
    /// Per-plot entry limit. CPU and CUDA select a default for standard k28 plots.
    #[arg(env = "DGX_PLOTTER_MAX_ENTRIES", long)]
    max_entries: Option<usize>,
    /// Per-plot work limit. CPU and CUDA default to 10000000000 for standard k28 strength-2 plots.
    #[arg(env = "DGX_PLOTTER_MAX_WORK", long)]
    max_work: Option<u64>,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum Backend {
    Cpu,
    #[value(name = GPU_BACKEND)]
    Gpu,
}

#[cfg(not(feature = "vulkan"))]
fn gpu_unavailable() -> Error {
    Error::new(
        ErrorKind::Unsupported,
        format!("rebuild dg_xch_cli with --features vulkan to enable --backend {GPU_BACKEND}"),
    )
}

#[derive(clap::Args)]
struct Engine {
    #[arg(env = "DGX_PLOTTER_BACKEND", long, value_enum, default_value = "cpu")]
    backend: Backend,
    #[arg(env = "DGX_PLOTTER_DEVICE", long, default_value_t = 0)]
    device: usize,
}

impl Engine {
    fn create(
        &self,
        request: &PlotRequest,
        destination: &std::path::Path,
        limits: PlotLimits,
        cancelled: &AtomicBool,
    ) -> Result<dg_xch_plotter::PlotInfo, Error> {
        #[cfg(feature = "vulkan")]
        if matches!(self.backend, Backend::Gpu) {
            return dg_xch_plotter::vulkan::create(
                request,
                destination,
                limits,
                cancelled,
                self.device,
            );
        }
        dg_xch_plotter::create_compact_with_engine(
            request,
            destination,
            limits,
            cancelled,
            |params, limits, cancelled| self.compact(params, limits, cancelled),
        )
    }

    fn compact(
        &self,
        params: ProofParams,
        limits: PlotLimits,
        cancelled: &AtomicBool,
    ) -> Result<dg_xch_pos2::compact::CompactPlot, Error> {
        if matches!(self.backend, Backend::Cpu) && self.device == 0 {
            return dg_xch_pos2::compact::CompactPlot::build(params, limits, cancelled);
        }
        let mut engine = self.hasher(&params)?;
        dg_xch_pos2::compact::CompactPlot::build_with_engine(params, limits, cancelled, &mut engine)
    }

    fn hasher(
        &self,
        params: &ProofParams,
    ) -> Result<Box<dyn dg_xch_pos2::compute::HashEngine>, Error> {
        match self.backend {
            Backend::Cpu if self.device == 0 => {
                Ok(Box::new(dg_xch_pos2::compute::CpuHasher::new(params)))
            }
            Backend::Cpu => Err(Error::new(
                ErrorKind::InvalidInput,
                format!("--device requires --backend {GPU_BACKEND}"),
            )),
            Backend::Gpu => {
                #[cfg(feature = "vulkan")]
                {
                    Ok(Box::new(dg_xch_pos2::vulkan::Hasher::for_params(
                        params,
                        self.device,
                    )?))
                }
                #[cfg(not(feature = "vulkan"))]
                {
                    Err(gpu_unavailable())
                }
            }
        }
    }

    fn build(
        &self,
        params: ProofParams,
        limits: PlotLimits,
        cancelled: &AtomicBool,
    ) -> Result<NativePlot, Error> {
        match self.backend {
            Backend::Cpu => {
                if self.device != 0 {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        format!("--device requires --backend {GPU_BACKEND}"),
                    ));
                }
                NativePlot::build(params, limits, cancelled)
            }
            Backend::Gpu => {
                #[cfg(feature = "vulkan")]
                {
                    dg_xch_pos2::vulkan::build(params, limits, cancelled, self.device)
                }
                #[cfg(not(feature = "vulkan"))]
                {
                    Err(gpu_unavailable())
                }
            }
        }
    }
}

impl Resources {
    fn limits(&self) -> Result<PlotLimits, Error> {
        self.with_defaults(PlotLimits::default())
    }

    fn with_defaults(&self, defaults: PlotLimits) -> Result<PlotLimits, Error> {
        Ok(PlotLimits {
            memory_bytes: self
                .memory_mib
                .unwrap_or(defaults.memory_bytes >> 20)
                .checked_mul(1024 * 1024)
                .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "memory limit overflow"))?,
            max_entries: self.max_entries.unwrap_or(defaults.max_entries),
            max_work: self.max_work.unwrap_or(defaults.max_work),
        })
    }
}

#[derive(Subcommand)]
enum Command {
    #[command(hide = true)]
    CpuWorker(dg_xch_plotter::cpu::Worker),
    #[command(
        name = "create-gh3",
        visible_alias = "create-c30",
        about = "Create a Gigahorse 3.0 C29–C33 k32 OG plot with CUDA"
    )]
    CreateC30 {
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u8).range(29..=33))]
        level: u8,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        scratch: PathBuf,
        #[arg(long)]
        fast_scratch: Option<PathBuf>,
        #[arg(long, requires = "fast_scratch")]
        secondary_scratch: Option<PathBuf>,
        #[arg(long)]
        farmer_key: String,
        #[arg(long)]
        pool_key: String,
        #[arg(long)]
        cuda_helper: Option<PathBuf>,
        /// RAM cache in MiB; defaults to available RAM minus 6 GiB, capped at 38 GiB.
        /// Only overflow spills to disk. Set 0 for the resumable disk pipeline.
        #[arg(long)]
        memory_mib: Option<u64>,
        #[arg(long, default_value_t = 0)]
        device: usize,
    },
    #[command(
        name = "check-gh3",
        visible_alias = "check-c30",
        about = "Recover and independently verify C29–C33 k32 proofs"
    )]
    CheckC30 {
        path: PathBuf,
        #[arg(long, default_value_t = 0)]
        device: usize,
        #[arg(long, default_value_t = 32)]
        challenges: u64,
    },
    #[command(about = "List hardware GPUs and their plotting backend")]
    Devices,
    /// Convert a standard .gplot group to DGXP v1 (.dgplot) or restore it to .gplot.
    ///
    /// DGXP encoding uses up to 12 GiB of managed memory. For multiple members,
    /// allow temporary space beside the output roughly equal to the input size.
    /// Restoring large groups may also need temporary space.
    Transcode {
        /// Set the .gplot restore cache in MiB (default 1072). At k28, allow 256 MiB
        /// per member to avoid staging. The output encoder needs additional memory.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        restore_memory_mib: Option<u64>,
        source: PathBuf,
        destination: PathBuf,
    },
    #[command(
        about = "Read challenge fragments and reconstruct independently verified proofs with bounded memory"
    )]
    ProvePlot {
        path: PathBuf,
        /// Select a member of a .gplot or .dgplot group (defaults to its first member).
        #[arg(env = "DGX_PLOTTER_INDEX", long)]
        index: Option<u16>,
        #[arg(env = "DGX_PLOTTER_CHALLENGE", long)]
        challenge: String,
        #[arg(env = "DGX_PLOTTER_TESTNET", long)]
        testnet: bool,
        #[command(flatten)]
        resources: Resources,
        #[command(flatten)]
        engine: Engine,
    },
    /// Create plots using available CPU and CUDA resources by default.
    Create {
        /// Write separate .gplot files using the CPU or GPU backend. Counts above one require
        /// BLS, k28, strength 2, index 0, group size 1 and an existing output directory.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..))]
        count: u32,
        /// Select CPU-only batch plotting with up to 32 physical cores per worker.
        /// An explicit width keeps all stages on the same cores. Automatic
        /// placement can also use SMT for matching.
        #[arg(long)]
        cpu_threads_per_worker: Option<std::num::NonZeroUsize>,
        /// Number of plots in a .gplot or .dgplot group.
        #[arg(long, default_value_t = 1)]
        group_size: u16,
        /// Write a Chia group (.gplot), DGXP v1 group (.dgplot), or legacy file (.plot).
        #[arg(env = "DGX_PLOTTER_OUTPUT", long)]
        output: PathBuf,
        #[arg(
            env = "DGX_PLOTTER_FARMER_KEY",
            long,
            required_unless_present = "falcon_key_file",
            conflicts_with = "falcon_key_file"
        )]
        farmer_key: Option<String>,
        /// Read an existing owner-only Falcon keyring; only public IDs enter the plot.
        #[arg(long, conflicts_with_all = ["farmer_key", "pool_key"])]
        falcon_key_file: Option<PathBuf>,
        /// Select a plot key pair from the Falcon keyring.
        #[arg(long, requires = "falcon_key_file", conflicts_with_all = ["farmer_key", "pool_key"])]
        plot_key_index: Option<usize>,
        #[arg(
            env = "DGX_PLOTTER_POOL_KEY",
            long,
            required_unless_present_any = ["contract", "falcon_key_file"],
            conflicts_with = "contract"
        )]
        pool_key: Option<String>,
        #[arg(env = "DGX_PLOTTER_CONTRACT", long)]
        contract: Option<String>,
        #[arg(env = "DGX_PLOTTER_K", long, default_value_t = 28)]
        k: u8,
        #[arg(env = "DGX_PLOTTER_STRENGTH", long, default_value_t = 2)]
        strength: u8,
        #[arg(env = "DGX_PLOTTER_INDEX", long, default_value_t = 0)]
        index: u16,
        #[arg(env = "DGX_PLOTTER_META_GROUP", long, default_value_t = 0)]
        meta_group: u8,
        #[arg(env = "DGX_PLOTTER_TESTNET", long)]
        testnet: bool,
        #[arg(env = "DGX_PLOTTER_EXPERIMENTAL_SIZE", long)]
        experimental_size: bool,
        #[command(flatten)]
        resources: Resources,
        #[command(flatten)]
        hardware: create::Hardware,
    },
    Inspect {
        path: PathBuf,
    },
    #[command(
        about = "Build native tables in memory, search a challenge and prove using retained witnesses"
    )]
    SelfTest {
        #[arg(env = "DGX_PLOTTER_PLOT_ID", long)]
        plot_id: String,
        #[arg(env = "DGX_PLOTTER_K", long, default_value_t = 18)]
        k: u8,
        #[arg(env = "DGX_PLOTTER_STRENGTH", long, default_value_t = 2)]
        strength: u8,
        #[arg(env = "DGX_PLOTTER_CHALLENGE", long)]
        challenge: String,
        #[arg(env = "DGX_PLOTTER_TESTNET", long)]
        testnet: bool,
        #[command(flatten)]
        resources: Resources,
        #[command(flatten)]
        engine: Engine,
    },
    #[command(about = "Verify proof validity natively; does not check block eligibility")]
    Verify {
        /// Legacy single-plot ID.
        #[arg(
            env = "DGX_PLOTTER_PLOT_ID",
            long,
            required_unless_present = "group_id",
            conflicts_with_all = ["group_id", "index", "meta_group"]
        )]
        plot_id: Option<String>,
        /// Chia v2 group ID. The member ID is derived from this ID, index and meta group.
        #[arg(env = "DGX_PLOTTER_GROUP_ID", long, conflicts_with = "testnet")]
        group_id: Option<String>,
        /// Member index within the group (default 0).
        #[arg(env = "DGX_PLOTTER_INDEX", long, requires = "group_id")]
        index: Option<u16>,
        /// Meta group from the plot header (default 0).
        #[arg(env = "DGX_PLOTTER_META_GROUP", long, requires = "group_id")]
        meta_group: Option<u8>,
        #[arg(env = "DGX_PLOTTER_K", long, default_value_t = 28)]
        k: u8,
        #[arg(env = "DGX_PLOTTER_STRENGTH", long, default_value_t = 2)]
        strength: u8,
        #[arg(env = "DGX_PLOTTER_CHALLENGE", long)]
        challenge: String,
        #[arg(env = "DGX_PLOTTER_PROOF", long)]
        proof: String,
        #[arg(env = "DGX_PLOTTER_TESTNET", long)]
        testnet: bool,
    },
}

fn bytes<const SIZE: usize>(value: &str) -> Result<[u8; SIZE], Error> {
    let decoded =
        hex::decode(value).map_err(|_| Error::new(ErrorKind::InvalidInput, "invalid hex"))?;
    decoded
        .try_into()
        .map_err(|_| Error::new(ErrorKind::InvalidInput, format!("expected {SIZE} bytes")))
}

fn prove_plot(
    plot: &mut dg_xch_plotter::reader::PlotReader,
    challenge: dg_xch_core::blockchain::sized_bytes::Bytes32,
    limits: PlotLimits,
    cancelled: &AtomicBool,
    hasher: &mut impl dg_xch_pos2::compute::HashEngine,
) -> Result<(), Error> {
    let search = SearchLimits {
        max_hashes: limits.max_work,
        max_results: 1024,
    };
    for chain in plot.qualities(challenge, search, cancelled)? {
        let proof = plot.prove_with_engine(&chain, challenge, limits, cancelled, hasher)?;
        println!(
            "quality={} proof={}",
            dg_xch_pos2::quality::quality_hash(&chain.fragments, plot.info.strength),
            hex::encode(proof)
        );
    }
    Ok(())
}

pub fn run(arguments: &[std::ffi::OsString]) -> Result<(), Error> {
    let command = Cli::parse_from(
        std::iter::once(std::ffi::OsString::from("dgx plotter")).chain(arguments.iter().cloned()),
    )
    .command;
    // Set by Ctrl-C or a request to terminate, so partial files are removed.
    // The Gigahorse commands do not check it and keep the default handling.
    static UNWATCHED: AtomicBool = AtomicBool::new(false);
    let cancelled: &AtomicBool = match command {
        Command::CreateC30 { .. } | Command::CheckC30 { .. } => &UNWATCHED,
        _ => dg_xch_plotter::interrupt::flag(),
    };
    match command {
        Command::CpuWorker(worker) => return worker.run(),
        Command::CreateC30 {
            level,
            output,
            scratch,
            fast_scratch,
            secondary_scratch,
            farmer_key,
            pool_key,
            cuda_helper,
            memory_mib,
            device,
        } => {
            dg_xch_plotter::gh3::create(
                level,
                &dg_xch_plotter::c30::Request {
                    farmer_public_key: bytes(&farmer_key)?,
                    pool_public_key: bytes(&pool_key)?,
                    output,
                    scratch,
                    fast_scratch,
                    secondary_scratch,
                    cuda_helper,
                    memory_mib: match memory_mib {
                        Some(value) => value,
                        None => dg_xch_plotter::gh3::default_memory_mib()?,
                    },
                    device,
                },
            )?;
        }
        Command::CheckC30 {
            path,
            device,
            challenges,
        } => {
            println!(
                "Verified {} GH3 k32 proofs",
                dg_xch_plotter::gh3::check(&path, device, challenges)?
            );
        }
        Command::Transcode {
            restore_memory_mib,
            source,
            destination,
        } => {
            let info = if let Some(mib) = restore_memory_mib {
                let bytes = mib.checked_mul(1 << 20).ok_or_else(|| {
                    Error::new(
                        ErrorKind::InvalidInput,
                        "restore reader budget overflows bytes",
                    )
                })?;
                dg_xch_plotter::packed::restore_with_memory(
                    &source,
                    &destination,
                    bytes,
                    cancelled,
                )?
            } else {
                if dg_xch_plotter::packed::destination(&destination) {
                    eprintln!("{DGXP_NOTICE} Conversion uses up to 12 GiB of managed memory.");
                    eprintln!(
                        "For multi-member groups allow temporary space beside the output roughly equal to the input size, in addition to the output."
                    );
                }
                dg_xch_plotter::packed::transcode(&source, &destination, cancelled)?
            };
            println!("{info:?}");
        }
        Command::Devices => {
            #[cfg(feature = "vulkan")]
            {
                let adapters = dg_xch_pos2::vulkan::adapters();
                if adapters.is_empty() {
                    eprintln!("No hardware adapters found for --backend {GPU_BACKEND}");
                }
                for adapter in adapters {
                    println!(
                        "{}: {} vendor={:#06x} device={:#06x} backend={GPU_BACKEND}",
                        adapter.ordinal, adapter.name, adapter.vendor, adapter.device
                    );
                }
            }
            #[cfg(not(feature = "vulkan"))]
            {
                return Err(gpu_unavailable());
            }
        }
        Command::ProvePlot {
            path,
            index,
            challenge,
            testnet,
            resources,
            engine,
        } => {
            let mut plot = dg_xch_plotter::reader::PlotReader::open_for_challenge(
                &path,
                testnet,
                resources.limits()?.memory_bytes,
            )?;
            if let Some(index) = index {
                plot.select_group_member(index)?;
            }
            let challenge = bytes::<32>(&challenge)?.into();
            let limits = resources.limits()?;
            // The scan callback needs a concrete engine to hash pairing batches.
            #[cfg(feature = "vulkan")]
            if matches!(engine.backend, Backend::Gpu) {
                let mut gpu =
                    dg_xch_pos2::vulkan::Hasher::for_params(plot.params(), engine.device)?;
                return prove_plot(&mut plot, challenge, limits, cancelled, &mut gpu);
            }
            let mut hasher = engine.hasher(plot.params())?;
            prove_plot(&mut plot, challenge, limits, cancelled, &mut hasher)?;
        }
        Command::Create {
            count,
            cpu_threads_per_worker,
            group_size,
            output,
            farmer_key,
            falcon_key_file,
            plot_key_index,
            pool_key,
            contract,
            k,
            strength,
            index,
            meta_group,
            testnet,
            experimental_size,
            resources,
            hardware,
        } => {
            if count > 1 && (group_size != 1 || falcon_key_file.is_some()) {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "--count above one requires BLS and --group-size 1",
                ));
            }
            let packed_group = count == 1 && dg_xch_plotter::packed::destination(&output);
            let gplot = output
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("gplot"));
            if packed_group && index != 0 {
                return Err(Error::other("DGXP v1 groups must start at member zero"));
            }
            if group_size == 0 || (group_size != 1 && !packed_group && !gplot) {
                return Err(Error::other(
                    "specify a positive group size and use .gplot or .dgplot for multiple members",
                ));
            }
            if k != 28 && !experimental_size {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "non-k28 plots require --experimental-size",
                ));
            }
            let standard = falcon_key_file.is_none()
                && (k, strength, index) == (28, 2, 0)
                && (count > 1 || gplot);
            if testnet && (gplot || packed_group || count > 1) {
                eprintln!(
                    "Warning: --testnet has no effect on group files. Their plot IDs do not depend on the network."
                );
            }
            let selection = hardware.select(count, cpu_threads_per_worker.is_some(), standard)?;
            let bls_request = || -> Result<PlotRequest, Error> {
                let pool = match (pool_key.as_deref(), contract.as_deref()) {
                    (Some(key), None) => PoolBinding::PublicKey(bytes(key)?),
                    (None, Some(hash)) => PoolBinding::Contract(bytes(hash)?),
                    _ => {
                        return Err(Error::new(
                            ErrorKind::InvalidInput,
                            "provide exactly one pool binding",
                        ));
                    }
                };
                Ok(PlotRequest {
                    farmer_public_key: bytes(
                        farmer_key
                            .as_deref()
                            .ok_or_else(|| Error::other("missing farmer public key"))?,
                    )?,
                    pool,
                    k,
                    strength,
                    index,
                    meta_group,
                    testnet,
                })
            };
            let engine = match selection {
                create::Selection::Native(engine) => engine,
                create::Selection::Cuda(helper) => {
                    return hardware.run_cuda(
                        &helper,
                        &bls_request()?,
                        &output,
                        count,
                        group_size,
                        &resources,
                    );
                }
            };
            let build_group = |request: &PlotRequest, profile| {
                if packed_group {
                    eprintln!("{DGXP_NOTICE}");
                    #[cfg(feature = "vulkan")]
                    if matches!(engine.backend, Backend::Gpu) {
                        return dg_xch_plotter::vulkan::create_layered(
                            request,
                            profile,
                            &output,
                            group_size,
                            resources.limits()?,
                            cancelled,
                            engine.device,
                        );
                    }
                }
                // K28 strength-2 groups get automatic budgets like single plots.
                let limits = if (k, strength) == (28, 2) && !packed_group {
                    hardware.group_limits(&resources, group_size, &output)?
                } else {
                    resources.limits()?
                };
                #[cfg(feature = "vulkan")]
                if matches!(engine.backend, Backend::Gpu) && !packed_group {
                    return dg_xch_plotter::vulkan::create_group(
                        request,
                        profile,
                        &output,
                        group_size,
                        limits,
                        cancelled,
                        engine.device,
                    );
                }
                if matches!(engine.backend, Backend::Cpu) && engine.device == 0 {
                    return dg_xch_plotter::create_group_for_profile(
                        request, profile, &output, group_size, limits, cancelled,
                    );
                }
                dg_xch_plotter::create_group_for_profile_with_engine(
                    request,
                    profile,
                    &output,
                    group_size,
                    limits,
                    cancelled,
                    |params, limits, cancelled| engine.compact(params, limits, cancelled),
                )
            };
            if let Some(path) = falcon_key_file {
                #[cfg(not(feature = "falcon"))]
                {
                    let _ = (path, plot_key_index);
                    return Err(Error::other("Falcon plotting requires the falcon feature"));
                }
                #[cfg(feature = "falcon")]
                {
                    use dg_xch_core::signatures::{
                        SignatureSigner, falcon_block::public_key_id, falcon_keys::FalconKeyring,
                    };
                    let keys = FalconKeyring::load(&path)?;
                    let pair = keys.plots.get(plot_key_index.unwrap_or(0)).ok_or_else(|| {
                        Error::other("plot key index exceeds Falcon keyring size")
                    })?;
                    let pool = match contract.as_deref() {
                        Some(hash) => PoolBinding::Contract(bytes(hash)?),
                        None => PoolBinding::PublicKey(
                            public_key_id(&pair.pool.public_key()).const_bytes(),
                        ),
                    };
                    let request = dg_xch_plotter::falcon::FalconPlotRequest {
                        plot_public_key_id: public_key_id(&pair.plot.public_key()).const_bytes(),
                        pool,
                        k,
                        strength,
                        index,
                        meta_group,
                        testnet,
                    };
                    let info = if group_size > 1 || packed_group {
                        let request = PlotRequest {
                            farmer_public_key: request.plot_public_key_id,
                            pool: request.pool,
                            k,
                            strength,
                            index,
                            meta_group,
                            testnet,
                        };
                        build_group(&request, dg_xch_plotter::SignatureProfile::FnDsa512V2)?
                    } else {
                        dg_xch_plotter::falcon::create_with_engine(
                            &request,
                            &output,
                            resources.limits()?,
                            cancelled,
                            |params, limits, cancelled| engine.compact(params, limits, cancelled),
                        )?
                    };
                    println!("{info:?}");
                    return Ok(());
                }
            }
            let request = bls_request()?;
            if !standard || matches!(engine.backend, Backend::Gpu) {
                eprintln!(
                    "Compact in-memory pipeline; set explicit memory, entry and work budgets for large plots. Network mode is not stored in the plot."
                );
            }
            if count > 1 {
                let started = std::time::Instant::now();
                let report =
                    |number: u32, path: &std::path::Path, info: &dg_xch_plotter::PlotInfo| {
                        println!(
                            "plot={number} elapsed={:.6} bytes={} path={}",
                            started.elapsed().as_secs_f64(),
                            info.file_bytes,
                            path.display()
                        );
                    };
                if matches!(engine.backend, Backend::Cpu) {
                    return dg_xch_plotter::cpu::create_batch(
                        &request,
                        &output,
                        count,
                        hardware.cpu_limits(&resources, count)?,
                        cancelled,
                        cpu_threads_per_worker.map(std::num::NonZeroUsize::get),
                        |number, path, info| {
                            report(number, path, info);
                            Ok(())
                        },
                    );
                }
                #[cfg(feature = "vulkan")]
                {
                    return dg_xch_plotter::vulkan::create_batch(
                        &request,
                        &output,
                        count,
                        resources.limits()?,
                        cancelled,
                        engine.device,
                        report,
                    );
                }
                #[cfg(not(feature = "vulkan"))]
                return Err(gpu_unavailable());
            }
            let info = if group_size > 1 || packed_group {
                build_group(&request, dg_xch_plotter::SignatureProfile::Bls12381Aug)?
            } else {
                let limits = if standard && matches!(engine.backend, Backend::Cpu) {
                    hardware.cpu_limits(&resources, 1)?
                } else {
                    resources.limits()?
                };
                engine.create(&request, &output, limits, cancelled)?
            };
            println!("{info:?}");
        }
        Command::Inspect { path } => {
            let info = dg_xch_plotter::inspect(&path)?;
            if info.is_packed() {
                println!("layout=dgxp-v1 {info:?}");
            } else {
                println!("{info:?}");
            }
        }
        Command::SelfTest {
            plot_id,
            k,
            strength,
            challenge,
            testnet,
            resources,
            engine,
        } => {
            let plot = engine.build(
                ProofParams::new(bytes::<32>(&plot_id)?.into(), k, strength, testnet)?,
                resources.limits()?,
                cancelled,
            )?;
            let challenge = bytes::<32>(&challenge)?.into();
            let chains = plot.qualities(
                challenge,
                SearchLimits {
                    max_hashes: resources.limits()?.max_work,
                    max_results: 1024,
                },
                cancelled,
            )?;
            println!("tables={:?} qualities={}", plot.table_counts, chains.len());
            for chain in chains {
                println!("proof={}", hex::encode(plot.prove(&chain, challenge)?));
            }
        }
        Command::Verify {
            plot_id,
            group_id,
            index,
            meta_group,
            k,
            strength,
            challenge,
            proof,
            testnet,
        } => {
            let params = match (plot_id, group_id) {
                (Some(plot_id), None) => {
                    ProofParams::new(bytes::<32>(&plot_id)?.into(), k, strength, testnet)?
                }
                (None, Some(group_id)) => ProofParams::for_group(
                    bytes::<32>(&group_id)?.into(),
                    index.unwrap_or(0),
                    meta_group.unwrap_or(0),
                    k,
                    strength,
                )?,
                _ => {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        "provide exactly one plot or group ID",
                    ));
                }
            };
            if proof.len() != usize::from(k) * 32 {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "incorrect proof length",
                ));
            }
            let packed = hex::decode(proof)
                .map_err(|_| Error::new(ErrorKind::InvalidInput, "invalid proof hex"))?;
            let fragments = ProofValidator::new(params)?
                .validate_packed_proof(&packed, bytes::<32>(&challenge)?.into())
                .ok_or_else(|| Error::new(ErrorKind::InvalidData, "invalid proof"))?;
            let quality = dg_xch_pos2::quality::quality_hash(&fragments, strength);
            println!("quality={}", hex::encode(AsRef::<[u8]>::as_ref(&quality)));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transcode_accepts_both_directions_and_an_optional_positive_restore_budget() {
        for (source, destination) in [("in.gplot", "out.dgplot"), ("in.dgplot", "out.gplot")] {
            assert!(matches!(
                Cli::try_parse_from(["plotter", "transcode", source, destination])
                    .unwrap()
                    .command,
                Command::Transcode {
                    restore_memory_mib: None,
                    ..
                }
            ));
        }
        let args = [
            "plotter",
            "transcode",
            "in.dgplot",
            "out.gplot",
            "--restore-memory-mib",
            "8192",
        ];
        assert!(matches!(
            Cli::try_parse_from(args).unwrap().command,
            Command::Transcode {
                restore_memory_mib: Some(8192),
                ..
            }
        ));
        let mut zero = args;
        zero[5] = "0";
        assert!(Cli::try_parse_from(zero).is_err());
    }

    #[test]
    fn plot_creation_selects_the_native_gpu_backend() {
        let (native, other) = if cfg!(target_vendor = "apple") {
            ("metal", "vulkan")
        } else {
            ("vulkan", "metal")
        };
        let parse = |backend: &str| {
            Cli::try_parse_from([
                "plotter",
                "create",
                "--output",
                "group.gplot",
                "--farmer-key",
                "ff",
                "--contract",
                "ff",
                "--backend",
                backend,
            ])
        };
        assert!(matches!(
            parse(native).unwrap().command,
            Command::Create {
                hardware: create::Hardware {
                    backend: create::Backend::Gpu,
                    ..
                },
                ..
            }
        ));
        assert!(parse(other).is_err());
    }

    #[test]
    fn batch_count_is_independent_of_group_size() {
        let base = [
            "plotter",
            "create",
            "--output",
            "plots",
            "--farmer-key",
            "ff",
            "--contract",
            "ff",
        ];
        let parse =
            |extra: &[&str]| Cli::try_parse_from(base.into_iter().chain(extra.iter().copied()));
        assert!(matches!(
            parse(&[]).unwrap().command,
            Command::Create { count: 1, .. }
        ));
        assert!(parse(&["--count", "0"]).is_err());
        for backend in ["cpu", GPU_BACKEND] {
            assert!(matches!(
                parse(&["--count", "3", "--backend", backend])
                    .unwrap()
                    .command,
                Command::Create {
                    count: 3,
                    group_size: 1,
                    cpu_threads_per_worker: None,
                    ..
                }
            ));
            let args = base[1..]
                .iter()
                .copied()
                .chain(["--count", "2", "--backend", backend, "--group-size", "2"])
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>();
            assert!(
                run(&args)
                    .unwrap_err()
                    .to_string()
                    .contains("--count above one")
            );
        }
    }

    #[test]
    fn cpu_batch_defaults_respect_explicit_resource_limits() {
        let mut resources = Resources {
            memory_mib: None,
            max_entries: None,
            max_work: None,
        };
        let batch = dg_xch_plotter::cpu::batch_limits(8);
        let limits = resources.with_defaults(batch).unwrap();
        assert_eq!(limits.max_entries, 310_000_000);
        assert_eq!(limits.max_work, 10_000_000_000);
        assert_eq!(resources.limits().unwrap().memory_bytes, 512 << 20);
        resources.memory_mib = Some(512);
        resources.max_entries = Some(4_194_304);
        resources.max_work = Some(1_000_000_000);
        let limits = resources.with_defaults(batch).unwrap();
        assert_eq!(limits.memory_bytes, 512 << 20);
        assert_eq!(limits.max_entries, 4_194_304);
        assert_eq!(limits.max_work, 1_000_000_000);
    }

    #[test]
    fn cpu_batch_worker_width_must_be_positive_and_cpu_only() {
        let args = [
            "create",
            "--output",
            "plots",
            "--farmer-key",
            "ff",
            "--contract",
            "ff",
            "--cpu-threads-per-worker",
        ];
        let parse = |width| {
            Cli::try_parse_from(std::iter::once("plotter").chain(args).chain([
                width,
                "--count",
                "2",
                "--backend",
                "cpu",
            ]))
        };
        assert!(parse("0").is_err());
        assert!(matches!(
            parse("4").unwrap().command,
            Command::Create { cpu_threads_per_worker: Some(width), .. } if width.get() == 4
        ));

        // Stop at pool key validation so no plot is built.
        let check = |count, backend, device| {
            let args = args
                .into_iter()
                .chain([
                    "4",
                    "--count",
                    count,
                    "--backend",
                    backend,
                    "--device",
                    device,
                ])
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>();
            run(&args).unwrap_err().to_string()
        };
        assert_eq!(check("2", "cpu", "0"), "expected 32 bytes");
        assert!(check("1", "cpu", "0").contains("--cpu-threads-per-worker"));
        assert!(check("2", GPU_BACKEND, "0").contains("--cpu-threads-per-worker"));
        assert_eq!(
            check("2", "cpu", "1"),
            format!("--device requires --backend {GPU_BACKEND}")
        );
    }

    #[test]
    fn group_creation_accepts_mixed_case_extensions_without_layout_flags() {
        for output in ["group.gplot", "group.GpLoT", "group.dgplot", "group.DgPlOt"] {
            // Stop at key validation so neither invocation starts plotting.
            let args = [
                "create",
                "--output",
                output,
                "--group-size",
                "2",
                "--farmer-key",
                "ff",
                "--pool-key",
                "ff",
            ];
            let error = run(&args.map(std::ffi::OsString::from)).unwrap_err();
            assert_eq!(error.to_string(), "expected 48 bytes");
        }
    }

    #[test]
    fn dgxp_creation_requires_member_zero() {
        let args = [
            "create",
            "--output",
            "group.dgplot",
            "--group-size",
            "3",
            "--index",
            "1",
            "--farmer-key",
            "ff",
            "--pool-key",
            "ff",
        ];
        let error = run(&args.map(std::ffi::OsString::from)).unwrap_err();
        assert!(error.to_string().contains("member zero"));
    }

    #[test]
    fn verify_accepts_a_chia_group_proof_only_for_its_member() {
        let proof = hex::encode(include_bytes!(
            "../../../proof_of_space/tests/fixtures/chia-rs-0.56.1-k18.proof"
        ));
        let args = [
            "plotter",
            "verify",
            "--challenge",
            "2ed9750184c9491249809a1dd612541a0d22e4808418f815b4b1278dd5d9df9f",
            "--proof",
            &proof,
            "--k",
            "18",
        ];
        let group = "537a21fe31f4f3d23c032dddd11d0173819e267c1509e039692ec978d3486166";
        let parse =
            |extra: &[&str]| Cli::try_parse_from(args.into_iter().chain(extra.iter().copied()));
        assert!(parse(&[]).is_err());
        assert!(parse(&["--plot-id", group]).is_ok());
        assert!(parse(&["--plot-id", group, "--group-id", group]).is_err());
        assert!(parse(&["--plot-id", group, "--index", "1"]).is_err());
        assert!(parse(&["--plot-id", group, "--meta-group", "2"]).is_err());
        assert!(parse(&["--group-id", group, "--testnet"]).is_err());
        let verify = |index: &str| {
            let args = args[1..]
                .iter()
                .copied()
                .chain(["--group-id", group, "--index", index, "--meta-group", "3"])
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>();
            run(&args)
        };
        verify("0").unwrap();
        assert_eq!(verify("1").unwrap_err().kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn falcon_plotting_selects_existing_keys_and_rejects_mixed_signature_arguments() {
        let base = ["plotter", "create", "--output", "farm.plot"];
        let parse =
            |extra: &[&str]| Cli::try_parse_from(base.into_iter().chain(extra.iter().copied()));
        assert!(parse(&["--falcon-key-file", "keys.bin"]).is_ok());
        assert!(
            parse(&[
                "--falcon-key-file",
                "keys.bin",
                "--plot-key-index",
                "2",
                "--contract",
                "00"
            ])
            .is_ok()
        );
        assert!(parse(&["--farmer-key", "public", "--pool-key", "public"]).is_ok());
        assert!(parse(&["--falcon-key-file", "keys.bin", "--farmer-key", "public"]).is_err());
        assert!(parse(&["--falcon-key-file", "keys.bin", "--pool-key", "public"]).is_err());
        assert!(
            parse(&[
                "--plot-key-index",
                "2",
                "--farmer-key",
                "public",
                "--pool-key",
                "public"
            ])
            .is_err()
        );
        assert!(parse(&[]).is_err());
    }
}
