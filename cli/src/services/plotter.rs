use clap::{Parser, Subcommand};
use dg_xch_plotter::{PlotRequest, PoolBinding};
use dg_xch_pos2::{
    chainer::SearchLimits,
    params::ProofParams,
    plotting::{NativePlot, PlotLimits},
    validator::ProofValidator,
};
use std::io::{Error, ErrorKind};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

const RANKED_NOTICE: &str = "The ranked test layout can save space at extra CPU cost. Each loaded k28 member map uses 32 MiB of RAM plus reader overhead. A cold group scan reads 32 MiB of maps per k28 member. Use fast storage for large groups.";
const RECTANGLES_NOTICE: &str = "The rectangles test layout can require 225 MiB per reader at k28. A cold scan reads a 32 MiB map and up to 64 MiB of rectangle data per k28 member. Use fast storage for large groups.";
const LAYERED_NOTICE: &str = "DGXP v1 requires a compatible DGX farmer. At k28 allow 256 MiB per active reader and up to 92 MiB of cold metadata reads per member. Use fast storage for large groups.";

fn layered_output(path: &std::path::Path, explicit: bool, test_layout: bool) -> bool {
    explicit || (!test_layout && dg_xch_plotter::packed::destination(path))
}

#[derive(Parser)]
#[command(about = "Native PoS2 and CUDA Gigahorse 3 plotting (C29–C33)")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::Args)]
struct Resources {
    #[arg(env = "DGX_PLOTTER_MEMORY_MIB", long, default_value_t = 512)]
    memory_mib: u64,
    #[arg(env = "DGX_PLOTTER_MAX_ENTRIES", long, default_value_t = 4_194_304)]
    max_entries: usize,
    #[arg(env = "DGX_PLOTTER_MAX_WORK", long, default_value_t = 1_000_000_000)]
    max_work: u64,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum Backend {
    Cpu,
    Vulkan,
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
        if matches!(self.backend, Backend::Vulkan) {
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
                "--device requires --backend vulkan",
            )),
            Backend::Vulkan => {
                #[cfg(feature = "vulkan")]
                {
                    Ok(Box::new(dg_xch_pos2::vulkan::Hasher::for_params(
                        params,
                        self.device,
                    )?))
                }
                #[cfg(not(feature = "vulkan"))]
                {
                    Err(Error::new(
                        ErrorKind::Unsupported,
                        "rebuild dg_xch_plotter with --features vulkan",
                    ))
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
                        "--device requires --backend vulkan",
                    ));
                }
                NativePlot::build(params, limits, cancelled)
            }
            Backend::Vulkan => {
                #[cfg(feature = "vulkan")]
                {
                    dg_xch_pos2::vulkan::build(params, limits, cancelled, self.device)
                }
                #[cfg(not(feature = "vulkan"))]
                {
                    Err(Error::new(
                        ErrorKind::Unsupported,
                        "rebuild dg_xch_plotter with --features vulkan",
                    ))
                }
            }
        }
    }
}

impl Resources {
    fn limits(&self) -> Result<PlotLimits, Error> {
        Ok(PlotLimits {
            memory_bytes: self
                .memory_mib
                .checked_mul(1024 * 1024)
                .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "memory limit overflow"))?,
            max_entries: self.max_entries,
            max_work: self.max_work,
        })
    }
}

#[derive(Subcommand)]
enum Command {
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
    #[command(about = "List hardware Vulkan devices; software adapters are excluded")]
    Devices,
    /// Convert a .gplot group to a layered DGXP v1 .dgplot or restore a .dgplot to .gplot.
    ///
    /// Layered conversion uses up to 12 GiB of managed memory. For multi-member layered,
    /// ranked or rectangles output, allow temporary space beside the output roughly equal
    /// to the input size. Restoring large groups may also need temporary space.
    Transcode {
        /// Write the dense test layout from a single-member .gplot or Golomb test plot.
        #[arg(long)]
        dense: bool,
        /// Write the indexed test layout from a .gplot with one or more members.
        #[arg(long, conflicts_with = "dense")]
        indexed: bool,
        /// Write the ranked test layout to save space at extra CPU cost.
        /// Cold scans read a 32 MiB map per k28 member. Use fast storage for large groups.
        #[arg(long, conflicts_with_all = ["dense", "indexed"])]
        ranked: bool,
        /// Write the rectangles test layout using up to 12 GiB of managed memory.
        /// At k28, allow 225 MiB per reader and up to 96 MiB of cold metadata reads per member.
        /// Use fast storage for large groups.
        #[arg(long, conflicts_with_all = ["dense", "indexed", "ranked"])]
        rectangles: bool,
        /// Explicitly select layered DGXP v1, the default for .dgplot output.
        /// At k28 allow 256 MiB per reader. Use fast storage for large groups.
        #[arg(long,conflicts_with_all=["dense","indexed","ranked","rectangles"])]
        layered: bool,
        /// Set the restore reader cache in MiB (default 1072). At k28, allow 256 MiB per
        /// layered member, 33 MiB per ranked member or 225 MiB per rectangles member to avoid staging.
        /// The output encoder needs additional working memory.
        #[arg(long, value_parser=clap::value_parser!(u64).range(1..), conflicts_with_all=["dense","indexed","ranked","rectangles","layered"])]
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
    Create {
        /// Number of plots in a .gplot or .dgplot group.
        #[arg(long, default_value_t = 1)]
        group_size: u16,
        /// Write the indexed test layout to .dgplot.
        #[arg(long)]
        indexed: bool,
        /// Write the ranked test layout to .dgplot to save space at extra CPU cost.
        /// Cold scans read a 32 MiB map per k28 member. Use fast storage for large groups.
        #[arg(long, conflicts_with = "indexed")]
        ranked: bool,
        /// Write the rectangles test layout to .dgplot.
        /// At k28, allow 225 MiB per reader and up to 96 MiB of cold metadata reads per member.
        /// Use fast storage for large groups.
        #[arg(long, conflicts_with_all = ["indexed", "ranked"])]
        rectangles: bool,
        /// Explicitly select layered DGXP v1, the default for .dgplot output.
        /// At k28 allow 256 MiB per reader. Use fast storage for large groups.
        #[arg(long,conflicts_with_all=["indexed","ranked","rectangles"])]
        layered: bool,
        /// Write a Chia group (.gplot), layered DGXP v1 group (.dgplot), or legacy file (.plot).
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
        engine: Engine,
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
    let cancelled = AtomicBool::new(false);
    match Cli::parse_from(
        std::iter::once(std::ffi::OsString::from("dgx plotter")).chain(arguments.iter().cloned()),
    )
    .command
    {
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
            dense,
            indexed,
            ranked,
            rectangles,
            layered,
            restore_memory_mib,
            source,
            destination,
        } => {
            if let Some(mib) = restore_memory_mib {
                let bytes = mib.checked_mul(1 << 20).ok_or_else(|| {
                    Error::new(
                        ErrorKind::InvalidInput,
                        "restore reader budget overflows bytes",
                    )
                })?;
                let info = dg_xch_plotter::packed::restore_ranked(
                    &source,
                    &destination,
                    bytes,
                    &cancelled,
                )?;
                println!("{info:?}");
                return Ok(());
            }
            let layered = layered_output(
                &destination,
                layered,
                dense || indexed || ranked || rectangles,
            );
            if ranked || rectangles || layered {
                eprintln!(
                    "For multi-member groups allow temporary space beside the output roughly equal to the input size, in addition to the output."
                );
            }
            let convert = if layered {
                eprintln!("{LAYERED_NOTICE} Conversion uses up to 12 GiB of managed memory.");
                dg_xch_plotter::packed::transcode_layered
            } else if rectangles {
                eprintln!("{RECTANGLES_NOTICE} Conversion uses up to 12 GiB of managed memory.");
                dg_xch_plotter::packed::transcode_rectangles
            } else if ranked {
                eprintln!("{RANKED_NOTICE}");
                dg_xch_plotter::packed::transcode_ranked
            } else if indexed {
                dg_xch_plotter::packed::transcode_indexed
            } else if dense {
                dg_xch_plotter::packed::transcode_dense
            } else {
                dg_xch_plotter::packed::transcode
            };
            let info = convert(&source, &destination, &cancelled)?;
            println!("{info:?}");
        }
        Command::Devices => {
            #[cfg(feature = "vulkan")]
            {
                for adapter in dg_xch_pos2::vulkan::adapters() {
                    println!(
                        "{}: {} vendor={:#06x} device={:#06x}",
                        adapter.ordinal, adapter.name, adapter.vendor, adapter.device
                    );
                }
            }
            #[cfg(not(feature = "vulkan"))]
            {
                return Err(Error::new(
                    ErrorKind::Unsupported,
                    "rebuild dg_xch_plotter with --features vulkan",
                ));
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
            if matches!(engine.backend, Backend::Vulkan) {
                let mut gpu =
                    dg_xch_pos2::vulkan::Hasher::for_params(plot.params(), engine.device)?;
                return prove_plot(&mut plot, challenge, limits, &cancelled, &mut gpu);
            }
            let mut hasher = engine.hasher(plot.params())?;
            prove_plot(&mut plot, challenge, limits, &cancelled, &mut hasher)?;
        }
        Command::Create {
            group_size,
            indexed,
            ranked,
            rectangles,
            layered,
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
            engine,
        } => {
            let layered = layered_output(&output, layered, indexed || ranked || rectangles);
            let packed_group = indexed || ranked || rectangles || layered;
            if packed_group && (!dg_xch_plotter::packed::destination(&output) || index != 0) {
                return Err(Error::other(
                    "indexed, ranked, rectangle or layered output requires a .dgplot path and member zero",
                ));
            }
            if group_size == 0
                || (!packed_group
                    && group_size != 1
                    && !output
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("gplot")))
            {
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
            let build_group = |request: &PlotRequest, profile| {
                let build = if layered {
                    eprintln!("{LAYERED_NOTICE}");
                    #[cfg(feature = "vulkan")]
                    if matches!(engine.backend, Backend::Vulkan) {
                        return dg_xch_plotter::vulkan::create_layered(
                            request,
                            profile,
                            &output,
                            group_size,
                            resources.limits()?,
                            &cancelled,
                            engine.device,
                        );
                    }
                    dg_xch_plotter::packed::create_layered_with_engine
                } else if rectangles {
                    eprintln!("{RECTANGLES_NOTICE}");
                    dg_xch_plotter::packed::create_rectangles_with_engine
                } else if ranked {
                    eprintln!("{RANKED_NOTICE}");
                    dg_xch_plotter::packed::create_ranked_with_engine
                } else if indexed {
                    dg_xch_plotter::packed::create_indexed_with_engine
                } else {
                    dg_xch_plotter::create_group_for_profile_with_engine
                };
                build(
                    request,
                    profile,
                    &output,
                    group_size,
                    resources.limits()?,
                    &cancelled,
                    |params: ProofParams, limits: PlotLimits, cancelled: &AtomicBool| {
                        engine.compact(params, limits, cancelled)
                    },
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
                    let pool = match contract {
                        Some(hash) => PoolBinding::Contract(bytes(&hash)?),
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
                            &cancelled,
                            |params, limits, cancelled| engine.compact(params, limits, cancelled),
                        )?
                    };
                    println!("{info:?}");
                    return Ok(());
                }
            }
            let pool = match (pool_key, contract) {
                (Some(key), None) => PoolBinding::PublicKey(bytes(&key)?),
                (None, Some(hash)) => PoolBinding::Contract(bytes(&hash)?),
                _ => {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        "provide exactly one pool binding",
                    ));
                }
            };
            eprintln!(
                "Compact in-memory pipeline; set explicit memory, entry and work budgets for large plots. Network mode is not stored in the plot."
            );
            let request = PlotRequest {
                farmer_public_key: bytes(
                    &farmer_key.ok_or_else(|| Error::other("missing farmer public key"))?,
                )?,
                pool,
                k,
                strength,
                index,
                meta_group,
                testnet,
            };
            let info = if group_size > 1 || packed_group {
                build_group(&request, dg_xch_plotter::SignatureProfile::Bls12381Aug)?
            } else {
                engine.create(&request, &output, resources.limits()?, &cancelled)?
            };
            println!("{info:?}");
        }
        Command::Inspect { path } => {
            let info = dg_xch_plotter::inspect(&path)?;
            if info.is_packed() {
                let layout = if info.is_layered() {
                    "layered-v1"
                } else if info.is_rectangular() {
                    "test-rectangles"
                } else if info.is_ranked() {
                    "test-ranked"
                } else if info.is_indexed() {
                    "test-indexed"
                } else if info.is_dense() {
                    "test-dense"
                } else {
                    "test-golomb"
                };
                println!("layout={layout} {info:?}");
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
                &cancelled,
            )?;
            let challenge = bytes::<32>(&challenge)?.into();
            let chains = plot.qualities(
                challenge,
                SearchLimits {
                    max_hashes: resources.max_work,
                    max_results: 1024,
                },
                &cancelled,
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
    fn dense_transcoding_is_opt_in() {
        for dense in [false, true] {
            let mut args = vec!["plotter", "transcode"];
            if dense {
                args.push("--dense");
            }
            args.extend(["input.gplot", "output.dgplot"]);
            assert!(matches!(
                Cli::try_parse_from(args).unwrap().command,
                Command::Transcode { dense: enabled, indexed: false, ranked: false, rectangles: false, .. } if enabled == dense
            ));
        }
    }

    #[test]
    fn indexed_transcoding_excludes_dense() {
        let args = [
            "plotter",
            "transcode",
            "--indexed",
            "in.gplot",
            "out.dgplot",
        ];
        assert!(matches!(
            Cli::try_parse_from(args).unwrap().command,
            Command::Transcode {
                indexed: true,
                dense: false,
                ranked: false,
                rectangles: false,
                ..
            }
        ));
        assert!(Cli::try_parse_from(args.into_iter().chain(["--dense"])).is_err());
    }

    #[test]
    fn ranked_transcoding_excludes_dense_and_indexed() {
        let args = ["plotter", "transcode", "--ranked", "in.gplot", "out.dgplot"];
        assert!(matches!(
            Cli::try_parse_from(args).unwrap().command,
            Command::Transcode {
                ranked: true,
                indexed: false,
                dense: false,
                rectangles: false,
                ..
            }
        ));
        for conflicting in ["--dense", "--indexed"] {
            assert!(Cli::try_parse_from(args.into_iter().chain([conflicting])).is_err());
        }
    }

    #[test]
    fn layered_defaults_only_to_dgplot_without_a_test_layout() {
        for output in ["group.dgplot", "group.DgPlOt"] {
            let path = std::path::Path::new(output);
            assert!(layered_output(path, false, false));
            assert!(layered_output(path, true, false));
            assert!(!layered_output(path, false, true));
        }
        for output in ["group.gplot", "group.plot"] {
            assert!(!layered_output(std::path::Path::new(output), false, false));
        }
    }

    #[test]
    fn layered_transcoding_alias_excludes_test_layouts() {
        let args = [
            "plotter",
            "transcode",
            "--layered",
            "in.gplot",
            "out.dgplot",
        ];
        assert!(matches!(
            Cli::try_parse_from(args).unwrap().command,
            Command::Transcode {
                layered: true,
                rectangles: false,
                ..
            }
        ));
        for flag in ["--dense", "--indexed", "--ranked", "--rectangles"] {
            assert!(Cli::try_parse_from(args.into_iter().chain([flag])).is_err());
        }
    }
    #[test]
    fn rectangles_transcoding_excludes_other_layouts() {
        let args = [
            "plotter",
            "transcode",
            "--rectangles",
            "in.gplot",
            "out.dgplot",
        ];
        assert!(matches!(
            Cli::try_parse_from(args).unwrap().command,
            Command::Transcode {
                rectangles: true,
                ranked: false,
                indexed: false,
                dense: false,
                ..
            }
        ));
        for conflicting in ["--dense", "--indexed", "--ranked", "--layered"] {
            assert!(Cli::try_parse_from(args.into_iter().chain([conflicting])).is_err());
        }
    }

    #[test]
    fn restore_memory_is_opt_in_and_excludes_encoding() {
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
        for flag in [
            "--dense",
            "--indexed",
            "--ranked",
            "--rectangles",
            "--layered",
        ] {
            assert!(Cli::try_parse_from(args.into_iter().chain([flag])).is_err());
        }
        let mut zero = args;
        zero[5] = "0";
        assert!(Cli::try_parse_from(zero).is_err());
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
    fn packed_creation_requires_matching_output_and_member_zero() {
        let args = [
            "create",
            "--output",
            "group.dgplot",
            "--indexed",
            "--group-size",
            "3",
            "--farmer-key",
            "ff",
            "--pool-key",
            "ff",
        ];
        let parse = |args: Vec<&str>| Cli::try_parse_from(std::iter::once("plotter").chain(args));
        assert!(matches!(
            parse(args.into_iter().filter(|&arg| arg != "--indexed").collect())
                .unwrap()
                .command,
            Command::Create {
                indexed: false,
                ranked: false,
                rectangles: false,
                ..
            }
        ));
        let run_with = |items: Vec<&str>| {
            run(&items
                .into_iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>())
        };
        assert!(
            run_with(
                args.into_iter()
                    .filter(|&arg| arg != "--indexed")
                    .chain(["--index", "1"])
                    .collect()
            )
            .unwrap_err()
            .to_string()
            .contains("member zero")
        );
        let layouts = ["--indexed", "--ranked", "--rectangles", "--layered"];
        for flag in layouts {
            let mut args = args;
            args[3] = flag;
            assert!(matches!(
                parse(args.to_vec()).unwrap().command,
                Command::Create { indexed, ranked, rectangles, layered,group_size: 3, .. }
                    if indexed == (flag == "--indexed") && ranked == (flag == "--ranked")
                        && rectangles == (flag == "--rectangles") && layered==(flag=="--layered")
            ));
            for other in layouts.into_iter().filter(|&other| other != flag) {
                assert!(parse(args.into_iter().chain([other]).collect()).is_err());
            }
            let mut wrong = args;
            wrong[2] = "group.gplot";
            assert!(
                run_with(wrong.to_vec())
                    .unwrap_err()
                    .to_string()
                    .contains(".dgplot")
            );
            assert!(
                run_with(args.into_iter().chain(["--index", "1"]).collect())
                    .unwrap_err()
                    .to_string()
                    .contains("member zero")
            );
        }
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
