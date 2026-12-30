//! Hardware selection for `dgx plotter create`.
use super::{Engine, GPU_BACKEND, PlotLimits, PlotRequest, PoolBinding, Resources};
use std::io::{self, Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(super) enum Backend {
    Auto,
    Cpu,
    Cuda,
    #[value(name = GPU_BACKEND)]
    Gpu,
}

#[derive(clap::Args)]
#[command(next_help_heading = "Hardware")]
pub(super) struct Hardware {
    /// Auto shares standard k28 strength-2 batches across CUDA and CPU workers.
    /// Use --backend cuda for GPU-only plotting.
    #[arg(env = "DGX_PLOTTER_BACKEND", long, value_enum, default_value = "auto")]
    pub(super) backend: Backend,
    /// Use native CPU plotting without starting a GPU helper.
    #[arg(long, conflicts_with_all = ["gpu_only", "device", "cuda_helper", "gpu_helper"])]
    cpu_only: bool,
    /// Disable independent CPU plots and CPU matching assistance.
    #[arg(long, conflicts_with = "cpu_workers")]
    gpu_only: bool,
    /// Use only this GPU ordinal in the selected backend.
    #[arg(long, env = "DGX_PLOTTER_DEVICE", conflicts_with_all = ["cpu_workers", "gpu_helper"])]
    device: Option<usize>,
    /// Cap concurrent CPU plots in a batch. Zero requires CUDA and allows CPU matching.
    #[arg(long)]
    cpu_workers: Option<u32>,
    /// CUDA executable for standard plots. Defaults to DGX_PLOTTER_CUDA or the helper beside dgx.
    #[arg(long, value_name = "PATH")]
    cuda_helper: Option<PathBuf>,
    /// Override the CUDA executable for one visible ordinal. Repeat for mixed architectures.
    #[arg(long, value_name = "DEVICE=PATH")]
    gpu_helper: Vec<String>,
}

pub(super) enum Selection {
    Native(Engine),
    Cuda(PathBuf),
}

fn invalid(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidInput, message.into())
}

impl Hardware {
    pub(super) fn select(
        &self,
        count: u32,
        cpu_threads_requested: bool,
        standard: bool,
    ) -> io::Result<Selection> {
        let device = self.device.unwrap_or_default();
        let cuda_options = self.cuda_helper.is_some() || !self.gpu_helper.is_empty();
        let gpu_requested =
            self.gpu_only || cuda_options || matches!(self.backend, Backend::Gpu | Backend::Cuda);
        if cpu_threads_requested && (count == 1 || gpu_requested) {
            return Err(invalid(
                "--cpu-threads-per-worker requires CPU-only plotting and --count above one",
            ));
        }
        if count == 1 && (self.cpu_workers.is_some() || !self.gpu_helper.is_empty()) {
            return Err(invalid(
                "--cpu-workers and --gpu-helper require --count above one",
            ));
        }
        if self.cpu_only || self.backend == Backend::Cpu || cpu_threads_requested {
            if self.cpu_workers == Some(0) {
                return Err(invalid(
                    "CPU-only plotting requires at least one CPU worker",
                ));
            }
            if gpu_requested {
                return Err(invalid("CPU-only plotting conflicts with GPU options"));
            }
            if device != 0 || (self.device.is_some() && self.backend != Backend::Cpu) {
                return Err(invalid(format!(
                    "--device requires --backend {GPU_BACKEND}"
                )));
            }
            return Ok(Selection::Native(Engine {
                backend: super::Backend::Cpu,
                device,
            }));
        }
        if self.backend == Backend::Gpu {
            if cuda_options || self.cpu_workers.is_some() {
                return Err(invalid(format!(
                    "--backend {GPU_BACKEND} does not support CUDA helpers or --cpu-workers"
                )));
            }
            return Ok(Selection::Native(Engine {
                backend: super::Backend::Gpu,
                device,
            }));
        }
        if self.backend == Backend::Cuda && self.cpu_workers.is_some() {
            return Err(invalid(
                "--backend cuda is GPU-only. Use --backend auto with --cpu-workers",
            ));
        }
        let required = gpu_requested || self.device.is_some() || self.cpu_workers == Some(0);
        if standard {
            let configured = self
                .cuda_helper
                .clone()
                .or_else(|| std::env::var_os("DGX_PLOTTER_CUDA").map(PathBuf::from));
            let required = required || configured.is_some();
            let helper = match configured {
                Some(path) => path,
                None => std::env::current_exe()?.with_file_name(format!(
                    "dg_xch_plotter_cuda{}",
                    std::env::consts::EXE_SUFFIX
                )),
            };
            if helper.is_file() {
                return Ok(Selection::Cuda(helper.canonicalize()?));
            }
            // Nothing configured or installed: use the helper this build carries, if any.
            if self.cuda_helper.is_none()
                && std::env::var_os("DGX_PLOTTER_CUDA").is_none()
                && let Some(bundled) = dg_xch_plotter::cuda_helper::bundled()?
            {
                return Ok(Selection::Cuda(bundled));
            }
            if required {
                return Err(Error::new(
                    ErrorKind::NotFound,
                    format!(
                        "CUDA helper {} unavailable. Install dg_xch_plotter_cuda beside dgx or pass --cuda-helper PATH",
                        helper.display()
                    ),
                ));
            }
        } else if required {
            // CUDA cannot make this output, so a bare --device names a
            // device of the other GPU backend.
            if self.device.is_some()
                && !gpu_requested
                && self.cpu_workers.is_none()
                && cfg!(feature = "vulkan")
            {
                return Ok(Selection::Native(Engine {
                    backend: super::Backend::Gpu,
                    device,
                }));
            }
            return Err(invalid(format!(
                "CUDA creation requires a standard BLS k28 strength-2 .gplot or batch with index zero. For other plots use --backend {GPU_BACKEND} --device N"
            )));
        }
        Ok(Selection::Native(Engine {
            backend: super::Backend::Cpu,
            device: 0,
        }))
    }

    /// Budgets for one K28 strength-2 group: its retained members plus as
    /// many concurrent table builds as the host has memory for.
    pub(super) fn group_limits(
        &self,
        resources: &Resources,
        group_size: u16,
        output: &Path,
    ) -> io::Result<PlotLimits> {
        resources.with_defaults(dg_xch_plotter::cpu::group_limits(group_size, output))
    }

    pub(super) fn cpu_limits(&self, resources: &Resources, count: u32) -> io::Result<PlotLimits> {
        let mut limits = resources.with_defaults(dg_xch_plotter::cpu::batch_limits(count))?;
        if let Some(workers) = self.cpu_workers {
            // The CPU planner admits one worker per 12 GiB of managed memory.
            limits.memory_bytes = limits
                .memory_bytes
                .min(u64::from(workers.min(count)) * (12 << 30));
        }
        Ok(limits)
    }

    fn command(
        &self,
        helper: &Path,
        request: &PlotRequest,
        output: &Path,
        count: u32,
        group_size: u16,
        resources: &Resources,
    ) -> Command {
        let mut cmd = Command::new(helper);
        // The helper also reads DGX_PLOTTER_* and could pick up conflicting flags.
        for (key, _) in std::env::vars_os() {
            if key.as_encoded_bytes().starts_with(b"DGX_PLOTTER_") {
                cmd.env_remove(key);
            }
        }
        cmd.arg("--output")
            .arg(output)
            .arg("--count")
            .arg(count.to_string())
            .arg("--k")
            .arg(request.k.to_string())
            .arg("--strength")
            .arg(request.strength.to_string())
            .arg("--index")
            .arg(request.index.to_string())
            .arg("--meta-group")
            .arg(request.meta_group.to_string())
            .arg("--farmer-key")
            .arg(hex::encode(request.farmer_public_key));
        match &request.pool {
            PoolBinding::PublicKey(key) => cmd.arg("--pool-key").arg(hex::encode(key)),
            PoolBinding::Contract(hash) => cmd.arg("--contract").arg(hex::encode(hash)),
        };
        if request.testnet {
            cmd.arg("--testnet");
        }
        if group_size != 1 {
            cmd.arg("--group-members").arg(group_size.to_string());
        }
        if self.gpu_only || self.backend == Backend::Cuda {
            cmd.arg("--gpu-only");
        }
        for (flag, value) in [
            ("--device", self.device.map(|n| n.to_string())),
            ("--cpu-workers", self.cpu_workers.map(|n| n.to_string())),
            ("--memory-mib", resources.memory_mib.map(|n| n.to_string())),
            (
                "--max-entries",
                resources.max_entries.map(|n| n.to_string()),
            ),
            ("--max-work", resources.max_work.map(|n| n.to_string())),
        ] {
            if let Some(value) = value {
                cmd.arg(flag).arg(value);
            }
        }
        for setting in &self.gpu_helper {
            cmd.arg("--gpu-helper").arg(setting);
        }
        cmd
    }

    pub(super) fn run_cuda(
        &self,
        helper: &Path,
        request: &PlotRequest,
        output: &Path,
        count: u32,
        group_size: u16,
        resources: &Resources,
    ) -> io::Result<()> {
        if count > 1 && !output.is_dir() {
            return Err(invalid(
                "--count above one requires an existing output directory",
            ));
        }
        // A failed helper may already have published plots. Never restart the batch.
        let mut child = self
            .command(helper, request, output, count, group_size, resources)
            // The helper stops if this process exits, however it exits.
            .env(
                dg_xch_plotter::interrupt::PARENT_PID,
                std::process::id().to_string(),
            )
            .spawn()
            .map_err(|e| {
                Error::new(
                    e.kind(),
                    format!("cannot run CUDA helper {} ({e})", helper.display()),
                )
            })?;
        // Pass a request to stop on to the helper, then wait for it to
        // remove its partial files.
        let cancelled = dg_xch_plotter::interrupt::flag();
        let mut asked = false;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if !asked && cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                dg_xch_plotter::interrupt::stop_child(&mut child);
                asked = true;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        if !status.success() {
            return Err(Error::other(format!("CUDA plotter exited with {status}")));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Flags {
        #[command(flatten)]
        hardware: Hardware,
    }

    fn parse(args: &[&str]) -> Result<Hardware, clap::Error> {
        Flags::try_parse_from(std::iter::once("create").chain(args.iter().copied()))
            .map(|f| f.hardware)
    }

    #[test]
    fn creation_modes_preserve_native_backends_and_validate_exclusive_flags() {
        assert!(matches!(parse(&[]).unwrap().backend, Backend::Auto));
        for flags in [
            &["--cpu-only", "--gpu-only"][..],
            &["--gpu-only", "--cpu-workers", "2"],
            &["--device", "0", "--cpu-only"],
            &["--device", "1", "--gpu-helper", "1=bin"],
        ] {
            assert!(parse(flags).is_err());
        }
        for flags in [
            &["--cpu-only", "--cpu-workers", "0"][..],
            &["--backend", "cuda", "--cpu-only"],
            &["--backend", "cpu", "--gpu-only"],
        ] {
            assert!(parse(flags).unwrap().select(2, false, true).is_err());
        }
        let cpu = parse(&["--cpu-only", "--cpu-workers", "1"]).unwrap();
        assert!(matches!(
            cpu.select(4, false, true).unwrap(),
            Selection::Native(Engine {
                backend: super::super::Backend::Cpu,
                ..
            })
        ));
        assert!(cpu.select(1, false, true).is_err());
        assert!(
            parse(&["--gpu-only"])
                .unwrap()
                .select(1, false, false)
                .is_err()
        );
        // CUDA cannot make a non-standard plot. A bare device ordinal then
        // selects the other GPU backend where the build has one.
        let device = parse(&["--device", "1"]).unwrap().select(1, false, false);
        if cfg!(feature = "vulkan") {
            assert!(matches!(
                device,
                Ok(Selection::Native(Engine {
                    backend: super::super::Backend::Gpu,
                    device: 1
                }))
            ));
        } else {
            assert!(device.is_err_and(|error| error.to_string().contains("--backend")));
        }
        for flags in [
            &["--device", "1", "--gpu-only"][..],
            &["--device", "1", "--backend", "cuda"],
            &["--cpu-workers", "0"],
        ] {
            assert!(parse(flags).unwrap().select(1, false, false).is_err());
        }
    }

    #[test]
    fn explicit_cpu_threads_bypass_cuda_discovery() {
        let auto = parse(&[]).unwrap();
        assert!(matches!(
            auto.select(2, true, true).unwrap(),
            Selection::Native(Engine {
                backend: super::super::Backend::Cpu,
                ..
            })
        ));
        let with_helper = parse(&["--cuda-helper", "unused"]).unwrap();
        assert!(matches!(
            with_helper.select(2, true, true),
            Err(e) if e.kind() == ErrorKind::InvalidInput
        ));
    }

    #[test]
    fn explicit_helper_is_required_and_only_receives_resolved_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("custom-helper");
        let hardware = parse(&[
            "--cuda-helper",
            path.to_str().unwrap(),
            "--gpu-helper",
            "1=sm120",
            "--cpu-workers",
            "3",
        ])
        .unwrap();
        assert!(
            matches!(hardware.select(10, false, true), Err(e) if e.kind() == ErrorKind::NotFound)
        );
        std::fs::write(&path, []).unwrap();
        assert!(matches!(
            hardware.select(10, false, true).unwrap(),
            Selection::Cuda(_)
        ));
        let request = PlotRequest {
            farmer_public_key: [3; 48],
            pool: PoolBinding::Contract([4; 32]),
            meta_group: 8,
            index: 0,
            k: 28,
            strength: 2,
            testnet: true,
        };
        let limits = Resources {
            memory_mib: None,
            max_work: Some(123),
            max_entries: None,
        };
        let args = |mode: &Hardware| {
            mode.command(&path, &request, Path::new("plot folder"), 10, 1, &limits)
                .get_args()
                .map(|s| s.to_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        let hybrid = args(&hardware);
        for pair in [
            ["--output", "plot folder"],
            ["--count", "10"],
            ["--meta-group", "8"],
            ["--cpu-workers", "3"],
            ["--gpu-helper", "1=sm120"],
            ["--max-work", "123"],
        ] {
            assert!(hybrid.windows(2).any(|args| args == pair));
        }
        assert!(hybrid.iter().any(|s| s == "--testnet"));
        assert!(
            !hybrid
                .iter()
                .any(|s| matches!(s.as_str(), "--memory-mib" | "--gpu-only" | "--device"))
        );
        let gpu = args(&parse(&["--backend", "cuda", "--device", "0"]).unwrap());
        assert!(gpu.iter().any(|s| s == "--gpu-only"));
        assert!(gpu.windows(2).any(|s| s == ["--device", "0"]));
        assert!(!gpu.iter().any(|s| s == "--group-members"));
        let group =
            parse(&[])
                .unwrap()
                .command(&path, &request, Path::new("group.gplot"), 1, 10, &limits);
        assert!(
            group
                .get_args()
                .collect::<Vec<_>>()
                .windows(2)
                .any(|s| s == ["--group-members", "10"])
        );
    }
}
