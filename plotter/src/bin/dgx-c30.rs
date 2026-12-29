use clap::{Parser, Subcommand};
use std::io::{Error, ErrorKind};
use std::path::PathBuf;

#[derive(Parser)]
#[command(about = "Native CUDA Gigahorse 3.0 C29–C33 k32 OG plotter")]
struct Cli {
    #[command(subcommand)]
    command: Operation,
}

#[derive(Subcommand)]
enum Operation {
    /// Re-encode completed scratch tables and verify the resulting plot.
    Finish {
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u8).range(29..=33))]
        level: u8,
        #[arg(long)]
        scratch: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long, default_value_t = 0)]
        device: usize,
    },
    CheckWitnesses {
        scratch: PathBuf,
        /// Export verified network-order proofs for an independent verifier.
        #[arg(long)]
        export: Option<PathBuf>,
    },
    Create {
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u8).range(29..=33))]
        level: u8,
        /// Destination plot; existing files are never overwritten.
        #[arg(long)]
        output: PathBuf,
        /// Dedicated disk-backed scratch; RAM runs require a fresh directory.
        #[arg(long)]
        scratch: PathBuf,
        /// Optional NVMe directory for compact table overflow.
        #[arg(long)]
        fast_scratch: Option<PathBuf>,
        /// Second NVMe directory; overflow partitions are split between both drives.
        #[arg(long, requires = "fast_scratch")]
        secondary_scratch: Option<PathBuf>,
        #[arg(long)]
        cuda_helper: Option<PathBuf>,
        /// RAM cache in MiB; defaults to available RAM minus 6 GiB, capped at 38 GiB.
        /// Only overflow spills to disk. Set 0 for the resumable disk pipeline.
        #[arg(long)]
        memory_mib: Option<u64>,
        #[arg(long, default_value_t = 0)]
        device: usize,
        #[arg(
            long,
            required_unless_present = "test_keys",
            conflicts_with = "test_keys"
        )]
        farmer_key: Option<String>,
        #[arg(
            long,
            required_unless_present = "test_keys",
            conflicts_with = "test_keys"
        )]
        pool_key: Option<String>,
        /// Use publicly known test identities. Never use this for reward farming.
        #[arg(long)]
        test_keys: bool,
    },
    Check {
        path: PathBuf,
        #[arg(long, default_value_t = 0)]
        device: usize,
        #[arg(long, default_value_t = 32)]
        challenges: u64,
    },
}

fn public_key(value: Option<String>, seed: u8) -> Result<[u8; 48], Error> {
    if let Some(value) = value {
        let mut bytes = [0; 48];
        hex::decode_to_slice(value, &mut bytes)
            .map_err(|error| Error::new(ErrorKind::InvalidInput, error))?;
        Ok(bytes)
    } else {
        Ok(blst::min_pk::SecretKey::key_gen(&[seed; 32], &[])
            .map_err(|_| Error::other("test key generation failed"))?
            .sk_to_pk()
            .to_bytes())
    }
}

fn main() -> Result<(), Error> {
    match Cli::parse().command {
        Operation::Finish {
            level,
            scratch,
            output,
            device,
        } => {
            dg_xch_plotter::gh3::finish_from_scratch(level, &scratch, &output, device)?;
        }
        Operation::CheckWitnesses { scratch, export } => {
            println!(
                "Verified {} complete CUDA forward-table proofs",
                dg_xch_plotter::c30::check_witnesses_export(&scratch, export.as_deref())?
            );
        }
        Operation::Create {
            level,
            output,
            scratch,
            fast_scratch,
            secondary_scratch,
            cuda_helper,
            memory_mib,
            device,
            farmer_key,
            pool_key,
            test_keys,
        } => {
            if test_keys {
                eprintln!("Using publicly known test keys; this plot is for validation only.");
            }
            dg_xch_plotter::gh3::create(
                level,
                &dg_xch_plotter::c30::Request {
                    farmer_public_key: public_key(farmer_key, 91)?,
                    pool_public_key: public_key(pool_key, 92)?,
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
        Operation::Check {
            path,
            device,
            challenges,
        } => {
            let count = dg_xch_plotter::gh3::check(&path, device, challenges)?;
            println!("Verified {count} GH3 k32 proofs and their quality lookups");
        }
    }
    Ok(())
}
