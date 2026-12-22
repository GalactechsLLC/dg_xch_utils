//! Repeatable CPU/Metal comparison using public test keys. Never farm these plots.
use blst::min_pk::SecretKey;
use clap::{Parser, ValueEnum};
use dg_xch_core::blockchain::proof_of_space::{
    calculate_plot_group_id_v2, generate_plot_public_key_v2,
};
use dg_xch_keys::master_sk_to_local_sk;
use dg_xch_plotter::{format, reader::PlotReader};
use dg_xch_pos2::{
    chainer::SearchLimits, compact::CompactPlot, params::ProofParams, plotting::PlotLimits,
    validator::ProofValidator,
};
use std::io::Error;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

static CANCELLED: AtomicBool = AtomicBool::new(false);
const META_GROUP: u8 = 3;

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Backend {
    Cpu,
    #[cfg(all(feature = "vulkan", target_os = "macos"))]
    Metal,
}

#[derive(Parser)]
#[command(about = "Create and prove one deterministic test-only BLS group. Never farm this file.")]
struct Args {
    #[arg(long)]
    backend: Backend,
    #[arg(long, default_value_t = 0)]
    device: usize,
    #[arg(long)]
    k: u8,
    #[arg(long)]
    memory_mib: u64,
    /// New .gplot path on a RAM disk. Staging uses this same directory.
    #[arg(long)]
    output: PathBuf,
}

fn fixture(k: u8) -> Result<(ProofParams, Vec<u8>), Error> {
    let key = |seed| {
        SecretKey::key_gen_v3(&[seed; 32], &[])
            .map_err(|_| Error::other("test key generation failed"))
    };
    let master = key(11)?;
    let farmer = key(7)?.sk_to_pk();
    let local = master_sk_to_local_sk(&master)?.sk_to_pk();
    let public = generate_plot_public_key_v2(&local, &farmer)?;
    let contract = [8; 32];
    let group =
        calculate_plot_group_id_v2(2, public.to_bytes().into(), None, Some(contract.into()));
    let mut memo = contract.to_vec();
    memo.extend_from_slice(&farmer.to_bytes());
    memo.extend_from_slice(&master.to_bytes());
    Ok((ProofParams::for_group(group, 0, META_GROUP, k, 2)?, memo))
}

fn verify(input: &std::fs::File, expected: &ProofParams, limits: PlotLimits) -> Result<(), Error> {
    let limits = PlotLimits {
        memory_bytes: limits.memory_bytes.min(512 << 20),
        ..PlotLimits::default()
    };
    let mut reader = PlotReader::from_reader(input, false, limits.memory_bytes)?;
    if reader.params() != expected || reader.info.group_size != 1 || reader.info.is_packed() {
        return Err(Error::other("unexpected plot identity or format"));
    }
    let validator = ProofValidator::new(expected.clone())?;
    let search = SearchLimits {
        max_hashes: 10_000_000,
        max_results: 1024,
    };
    for attempt in 0..=255u8 {
        let mut challenge = [0; 32];
        challenge[0] = attempt;
        let challenge = challenge.into();
        let chains = reader.qualities(challenge, search, &CANCELLED)?;
        if let Some(chain) = chains.first() {
            let proof = reader.prove(chain, challenge, limits, &CANCELLED)?;
            if validator.validate_packed_proof(&proof, challenge) != Some(chain.fragments) {
                return Err(Error::other("recovered proof failed validation"));
            }
            println!("proof_verified=true challenge_index={attempt}");
            return Ok(());
        }
    }
    Err(Error::other("no quality found in 256 test challenges"))
}

fn main() -> Result<(), Error> {
    let args = Args::parse();
    let parent = args
        .output
        .parent()
        .filter(|path| path.is_dir())
        .ok_or_else(|| Error::other("supply an existing directory in --output"))?;
    if args.output.extension().is_none_or(|ext| ext != "gplot") || args.output.try_exists()? {
        return Err(Error::other("expected a new .gplot path"));
    }
    let (params, memo) = fixture(args.k)?;
    let limits = PlotLimits {
        memory_bytes: args
            .memory_mib
            .checked_mul(1 << 20)
            .ok_or_else(|| Error::other("memory budget overflow"))?,
        // Allow 1.3% headroom above 2^28 for this fixed strength-2 fixture.
        max_entries: 272_000_000,
        max_work: 10_000_000_000,
    };
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    let start = Instant::now();
    match args.backend {
        Backend::Cpu => {
            if args.device != 0 {
                return Err(Error::other("--device requires Metal"));
            }
            let plot = CompactPlot::build(params.clone(), limits, &CANCELLED)?;
            format::write_compact(&mut file, &plot, 0, META_GROUP, &memo, &CANCELLED)?;
        }
        #[cfg(all(feature = "vulkan", target_os = "macos"))]
        Backend::Metal => {
            use dg_xch_plotter::vulkan::Plot;
            let adapters = dg_xch_pos2::vulkan::adapters();
            let adapter = adapters
                .get(args.device)
                .ok_or_else(|| Error::other("requested Metal device unavailable"))?;
            println!("adapter={adapter:?}");
            let plot = Plot::build(params.clone(), args.device, limits, &CANCELLED)?;
            println!("device_resident={}", matches!(plot, Plot::Device(_)));
            plot.write(
                &mut file,
                0,
                META_GROUP,
                &memo,
                limits.memory_bytes,
                &CANCELLED,
            )?;
        }
    }
    println!(
        "backend={:?} k={} bytes={} plot_seconds={:.3}",
        args.backend,
        args.k,
        file.as_file().metadata()?.len(),
        start.elapsed().as_secs_f64()
    );
    let check = Instant::now();
    verify(file.as_file(), &params, limits)?;
    file.persist_noclobber(&args.output).map_err(|e| e.error)?;
    println!("verify_seconds={:.3}", check.elapsed().as_secs_f64());
    Ok(())
}
