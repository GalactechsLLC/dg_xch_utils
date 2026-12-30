//! A single quota shared by persistent CUDA batches and independent CPU workers.
//! Each device runs in a child so mixed architectures can use different cubins.
use crate::{Arguments, gpu_error};
use clap::Parser;
use cuda_core::Device;
use dg_xch_plotter::{PlotRequest, PoolBinding, cpu};
use dg_xch_pos2::{compact::CompactPlot, plotting::PlotLimits};
use std::collections::HashSet;
use std::io::{self, BufRead, BufReader, Error, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Instant;

#[derive(clap::Args)]
pub(super) struct Options {
    /// Use CUDA for plotting and matching. The CPU still manages I/O.
    #[arg(long, conflicts_with_all = ["cpu_only", "cpu_workers", "batch_worker", "probe_device", "prove_plot"])]
    gpu_only: bool,
    /// Create BLS plots on the CPU without probing CUDA.
    #[arg(long, conflicts_with_all = ["device", "helpers", "batch_worker", "probe_device", "prove_plot", "falcon", "full_gpu_tables"])]
    cpu_only: bool,
    /// Cap independent CPU plots in a batch. Zero still permits matching assistance.
    #[arg(long, value_name = "N", conflicts_with_all = ["device", "batch_worker", "probe_device", "prove_plot"])]
    cpu_workers: Option<usize>,
    /// Override the CUDA executable for a visible ordinal. Repeat for mixed architectures.
    #[arg(
        long = "gpu-helper",
        value_name = "DEVICE=PATH",
        conflicts_with_all = ["device", "batch_worker", "probe_device", "prove_plot"]
    )]
    helpers: Vec<String>,
    // Compatibility flag for scripts that explicitly select the default scheduler.
    #[arg(long, hide = true, conflicts_with_all = ["device", "batch_worker", "cpu_only", "gpu_only", "probe_device", "prove_plot"])]
    full_utilization: bool,
    #[arg(long, hide = true)]
    pub batch_worker: bool,
    #[arg(long, hide = true, value_delimiter = ',', requires = "batch_worker")]
    pub worker_cpus: Vec<usize>,
}

impl Options {
    pub fn validate(&self, count: u32) -> io::Result<()> {
        if count == 1
            && (self.batch_worker
                || self.full_utilization
                || self.cpu_workers.is_some()
                || !self.helpers.is_empty())
        {
            return Err(Error::other(
                "--cpu-workers and --gpu-helper require a batch with --count 2 or greater",
            ));
        }
        if self.cpu_only && self.cpu_workers == Some(0) {
            return Err(Error::other("--cpu-only requires at least one CPU worker"));
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Cpu,
    Direct,
    Shared(usize),
}

impl Arguments {
    pub(super) fn execution_mode(&self) -> io::Result<Mode> {
        self.select_mode(|| {
            Device::device_count()
                .map_err(gpu_error)
                .map(|n| n as usize)
        })
    }

    fn select_mode(&self, visible: impl FnOnce() -> io::Result<usize>) -> io::Result<Mode> {
        let opts = &self.parallel;
        // A standard group with several members is one job for one device.
        let group = self.group_members > 1
            && !self
                .output
                .as_deref()
                .is_some_and(dg_xch_plotter::packed::destination);
        if opts.cpu_only {
            if self.group_members != 1 && (!group || self.falcon) {
                return Err(Error::other(
                    "--cpu-only requires a standard group or a single member per file",
                ));
            }
            return Ok(Mode::Cpu);
        }
        let can_fallback = !opts.gpu_only && opts.cpu_workers != Some(0) && opts.helpers.is_empty();
        if group && self.device.is_none() && !opts.batch_worker && !self.falcon && can_fallback {
            return match visible() {
                Ok(0) | Err(_) => {
                    eprintln!("No CUDA device available. Using CPU plotting.");
                    Ok(Mode::Cpu)
                }
                Ok(_) => Ok(Mode::Direct),
            };
        }
        // Device-pinned clients expect the original batch publisher and diagnostics.
        // Children must never recursively start another controller.
        if self.device.is_some()
            || opts.batch_worker
            || !self.compact_k28()
            || self.falcon
            || self.group_members > 1
            || self.index != 0
        {
            return Ok(Mode::Direct);
        }
        match visible() {
            Ok(0) if !can_fallback => Err(Error::other("no visible CUDA devices")),
            Err(err) if !can_fallback => Err(err),
            Ok(0) | Err(_) => {
                eprintln!("No CUDA device available. Using CPU plotting.");
                Ok(Mode::Cpu)
            }
            Ok(_) if self.count == 1 => Ok(Mode::Direct),
            Ok(n) => Ok(Mode::Shared(n)),
        }
    }

    pub(super) fn match_threads(&self) -> String {
        if self.parallel.gpu_only {
            return "0".into();
        }
        std::env::var("DGX_CUDA_MATCH_THREADS")
            .unwrap_or_else(|_| if self.device.is_some() { "0" } else { "auto" }.into())
    }
}

pub(super) fn cpu_plots(
    args: &Arguments,
    request: &PlotRequest,
    output: &Path,
    mut limits: PlotLimits,
    cancelled: &std::sync::atomic::AtomicBool,
) -> io::Result<()> {
    if args.group_members > 1 {
        let defaults = cpu::group_limits(args.group_members, output);
        if args.memory_mib.is_none() {
            limits.memory_bytes = defaults.memory_bytes;
        }
        limits.max_entries = args.max_entries.unwrap_or(defaults.max_entries);
        let info =
            dg_xch_plotter::create_group(request, output, args.group_members, limits, cancelled)?;
        println!("{info:?}");
        return Ok(());
    }
    if args.count == 1 {
        let info = dg_xch_plotter::create(request, output, limits, cancelled)?;
        println!("{info:?}");
        return Ok(());
    }
    let workers = args
        .parallel
        .cpu_workers
        .unwrap_or(args.count as usize)
        .min(args.count as usize);
    let defaults = cpu::batch_limits(workers as u32);
    limits.max_entries = args.max_entries.unwrap_or(defaults.max_entries);
    limits.memory_bytes = if args.memory_mib.is_none() {
        defaults.memory_bytes
    } else {
        limits
            .memory_bytes
            .min((workers as u64).saturating_mul(12 << 30))
    };
    let start = Instant::now();
    cpu::create_batch(
        request,
        output,
        args.count,
        limits,
        cancelled,
        None,
        |n, path, info| {
            writeln!(
                io::stdout(),
                "plot={n} elapsed={:.6} bytes={} path={}",
                start.elapsed().as_secs_f64(),
                info.file_bytes,
                path.display()
            )
        },
    )
}

// Worker::launch uses the same private subcommand in the DGX CLI.
pub(super) fn run_cpu_worker() -> io::Result<()> {
    #[derive(Parser)]
    struct Cpu {
        #[command(flatten)]
        worker: cpu::Worker,
    }
    Cpu::parse_from(std::env::args_os().skip(2)).worker.run()
}

// CUDA workers ask before starting another plot, independently of the
// publisher. The parent never waits for a publication to answer a request.
pub(super) fn another() -> io::Result<bool> {
    writeln!(io::stdout(), "next")?;
    let mut grant = [0];
    io::stdin().read_exact(&mut grant)?;
    match grant[0] {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(Error::other("invalid CUDA worker grant")),
    }
}

fn executables(count: usize, overrides: &[String]) -> io::Result<Vec<PathBuf>> {
    if count == 0 {
        return Err(Error::other("no visible CUDA devices"));
    }
    let mut paths = vec![std::env::current_exe()?; count];
    let mut seen = HashSet::new();
    for setting in overrides {
        let (device, path) = setting
            .split_once('=')
            .ok_or_else(|| Error::other("expected --gpu-helper DEVICE=PATH"))?;
        let device = device.parse::<usize>().map_err(Error::other)?;
        if device >= count || !seen.insert(device) || !Path::new(path).is_file() {
            return Err(Error::other(format!(
                "invalid or duplicate GPU helper {setting}"
            )));
        }
        paths[device] = std::fs::canonicalize(path)?;
    }
    for (device, path) in paths.iter_mut().enumerate() {
        if !seen.contains(&device)
            && let Some(helper) = companion(path, device)?
        {
            *path = helper;
        }
    }
    Ok(paths)
}

// Only the installed launcher looks up adjacent architecture-specific builds.
// Explicitly named helpers and the private worker protocol bypass discovery.
pub(super) fn companion(exe: &Path, ordinal: usize) -> io::Result<Option<PathBuf>> {
    if exe.file_stem().and_then(|name| name.to_str()) != Some("dg_xch_plotter_cuda") {
        return Ok(None);
    }
    let device = Device::new(ordinal)
        .map(|device| device.cu_device())
        .map_err(gpu_error)?;
    // SAFETY: raw_device returned a valid driver handle for this visible ordinal.
    let sm = unsafe { cuda_core::get_device_sm_name(device) }.map_err(gpu_error)?;
    let path = exe.with_file_name(format!(
        "dg_xch_plotter_cuda-{sm}{}",
        std::env::consts::EXE_SUFFIX
    ));
    if path.is_file() && path.canonicalize()? != exe {
        Ok(Some(path))
    } else {
        Ok(None)
    }
}

fn launch_gpu(
    args: &Arguments,
    request: &PlotRequest,
    directory: &Path,
    plan: &cpu::HybridPlan,
    device: usize,
    exe: &Path,
) -> io::Result<Child> {
    let mut command = Command::new(exe);
    command
        .arg("--batch-worker")
        .arg("--device")
        .arg(device.to_string())
        .arg("--count")
        .arg(args.count.to_string())
        .arg("--output")
        .arg(directory)
        .args(["--k", "28", "--strength", "2", "--index", "0"])
        .arg("--meta-group")
        .arg(request.meta_group.to_string())
        .arg("--farmer-key")
        .arg(hex::encode(request.farmer_public_key))
        .env_remove("DGX_POS2_BENCHMARK_BATCH");
    match &request.pool {
        PoolBinding::Contract(hash) => command.arg("--contract").arg(hex::encode(hash)),
        PoolBinding::PublicKey(key) => command.arg("--pool-key").arg(hex::encode(key)),
    };
    if request.testnet {
        command.arg("--testnet");
    }
    if let Some(n) = args.max_entries {
        command.arg("--max-entries").arg(n.to_string());
    }
    if let Some(n) = args.max_work {
        command.arg("--max-work").arg(n.to_string());
    }
    if let Some(n) = args.memory_mib {
        command.arg("--memory-mib").arg(n.to_string());
    }
    if let Some(cpus) = plan.gpu_cpus.get(device) {
        command.arg("--worker-cpus").arg(
            cpus.iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(","),
        );
    }
    if args.parallel.gpu_only {
        command.env("DGX_CUDA_MATCH_THREADS", "0");
    } else if std::env::var_os("DGX_CUDA_MATCH_THREADS").is_none() {
        command.env("DGX_CUDA_MATCH_THREADS", plan.match_threads.to_string());
    }
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn()
}

#[derive(Default)]
struct Progress {
    issued: u32,
    done: u32,
    first: f64,
    last: f64,
    retired: bool,
}

impl Progress {
    // Ignore GPU initialization when estimating the length of another plot.
    fn period(&self) -> Option<f64> {
        (self.done >= 2).then(|| (self.last - self.first) / f64::from(self.done - 1))
    }

    fn pending(&self) -> u32 {
        self.issued.saturating_sub(self.done)
    }

    fn finish(&self, now: f64, interval: f64, extra: u32) -> f64 {
        let ready = self.last + f64::from(self.pending()) * interval;
        ready.max(now) + f64::from(extra) * interval
    }
}

// Retire slow GPUs when the fastest active one can finish the remaining
// quota sooner. A CPU worker can take several GPU batches to finish one job.
fn grant(stats: &[Progress], gpus: usize, i: usize, left: u32, elapsed: f64) -> bool {
    if left == 0 {
        return false;
    }
    if i >= gpus {
        let period = stats[i].period().unwrap_or(elapsed);
        // The quota already excludes work in flight. Count how many
        // *new* jobs the GPUs could finish while this CPU makes one plot.
        // The first measurement includes startup and allocation, so it
        // needs a smaller margin than later intervals.
        let margin = if stats[i].done == 1 { 1.02 } else { 1.05 };
        let deadline = elapsed + period * margin;
        let mut available = left;
        for gpu in stats[..gpus].iter().filter(|p| !p.retired) {
            let Some(interval) = gpu.period().filter(|t| *t > 0.0) else {
                // No steady GPU rate yet. Keep the startup estimate.
                let completed: u32 = stats.iter().map(|p| p.done).sum();
                return f64::from(left) * elapsed > period * f64::from(completed) * margin;
            };
            let due = ((deadline - gpu.last) / interval) as u32;
            available = available.saturating_sub(due.saturating_sub(gpu.pending()));
        }
        return available != 0;
    }
    let Some(period) = stats[i].period() else {
        return true;
    };
    // Requests arrive before publication. Compare the next completion
    // against a faster GPU handling all unassigned plots, accounting for
    // each publisher's queue. The fastest active GPU can always proceed.
    let next = stats[i].finish(elapsed, period, 1);
    !stats[..gpus].iter().any(|gpu| {
        !gpu.retired
            && gpu
                .period()
                .is_some_and(|faster| faster < period && gpu.finish(elapsed, faster, left) < next)
    })
}

struct Worker(Child);

impl Worker {
    fn send(&mut self, run: bool) -> io::Result<()> {
        self.0
            .stdin
            .as_mut()
            .ok_or_else(|| Error::other("closed worker pipe"))?
            .write_all(&[u8::from(run)])
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // EOF cancels CPU jobs and stops a GPU at the next request. Close
        // every pipe before joining the reader threads, even on startup error.
        self.0.stdin.take();
        let _ = self.0.wait();
    }
}

fn cpu_slots(
    count: usize,
    gpus: usize,
    requested: Option<usize>,
    limits: PlotLimits,
) -> io::Result<usize> {
    // The first CPU job cannot be retired mid-plot. Keep short batches
    // on the GPUs unless the caller explicitly requests CPU workers.
    const MIN_PLOTS_PER_GPU: usize = 24;
    if requested.is_none() && count / gpus < MIN_PLOTS_PER_GPU {
        return Ok(0);
    }
    let cap = requested.unwrap_or(usize::MAX).min(count - gpus);
    if cap != 0 && CompactPlot::memory_required(28, limits.max_entries)? > limits.memory_bytes {
        return Ok(0);
    }
    Ok(cap)
}

pub(super) fn create(
    args: &Arguments,
    request: &PlotRequest,
    directory: &Path,
    limits: PlotLimits,
    devices: usize,
) -> io::Result<()> {
    let start = Instant::now();
    let mut paths = executables(devices, &args.parallel.helpers)?;
    paths.truncate(args.count as usize);
    let gpus = paths.len();
    let count = args.count;
    let cpu_limits = PlotLimits {
        memory_bytes: limits.memory_bytes.min(12 << 30),
        max_entries: args.max_entries.unwrap_or(310_000_000),
        max_work: limits.max_work,
    };
    let plan = if args.parallel.gpu_only {
        cpu::HybridPlan::default()
    } else {
        let cap = cpu_slots(count as usize, gpus, args.parallel.cpu_workers, cpu_limits)?;
        cpu::hybrid_plan(gpus, cap, cpu::ram_output_reserve(directory, count))
    };
    let n = gpus + plan.cpu.len();
    eprintln!(
        "full_utilization gpus={gpus} cpu_workers={} gpu_cpus={:?} match_threads_per_gpu={}",
        plan.cpu.len(),
        plan.gpu_cpus,
        if args.parallel.gpu_only {
            "0".into()
        } else {
            std::env::var("DGX_CUDA_MATCH_THREADS")
                .unwrap_or_else(|_| plan.match_threads.to_string())
        }
    );
    std::thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        let mut workers = Vec::with_capacity(n);
        let mut stats = Vec::with_capacity(n);
        let mut names = Vec::with_capacity(n);
        for i in 0..n {
            let (child, name) = if i < gpus {
                (
                    launch_gpu(args, request, directory, &plan, i, &paths[i])?,
                    format!("gpu{i}"),
                )
            } else {
                let j = i - gpus;
                (
                    cpu::Worker::launch(request, directory, cpu_limits, &plan.cpu[j])?,
                    format!("cpu{j}"),
                )
            };
            let mut worker = Worker(child);
            let out = worker
                .0
                .stdout
                .take()
                .ok_or_else(|| Error::other("missing worker output"))?;
            let tx = tx.clone();
            std::thread::Builder::new().spawn_scoped(scope, move || {
                for line in BufReader::new(out).lines() {
                    if tx.send((i, Some(line))).is_err() {
                        return;
                    }
                }
                let _ = tx.send((i, None));
            })?;
            if i >= gpus {
                worker.send(true)?;
            }
            names.push(name);
            workers.push(worker);
            stats.push(Progress {
                issued: 1,
                ..Progress::default()
            });
        }
        drop(tx);
        let mut left = count - n as u32;
        let mut completed = 0;
        let mut total = 0u64;
        let mut ids = HashSet::new();
        let cancelled = dg_xch_plotter::interrupt::flag();
        loop {
            // Dropping the workers on a request to stop closes their pipes.
            // CPU jobs cancel and each GPU stops after its current plot.
            let (i, event) = match rx.recv_timeout(std::time::Duration::from_millis(100)) {
                Ok(message) => message,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    dg_xch_pos2::compute::check_cancelled(cancelled)?;
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            let name = &names[i];
            let Some(line) = event else {
                let status = workers[i].0.wait()?;
                if !status.success()
                    || stats[i].done != stats[i].issued
                    || (!stats[i].retired && left > 0)
                {
                    return Err(Error::other(format!(
                        "{name} exited early or failed ({status})"
                    )));
                }
                eprintln!(
                    "worker={name} plots={} last={:.6}",
                    stats[i].done, stats[i].last
                );
                continue;
            };
            let line = line?;
            let elapsed = start.elapsed().as_secs_f64();
            if i < gpus && line == "next" {
                // A resident worker may start a transfer while the
                // preceding file is still finishing its last writes.
                if stats[i].retired || stats[i].issued - stats[i].done > 2 {
                    return Err(Error::other("unexpected CUDA job request"));
                }
            } else {
                let id = crate::decode::<32>(&line)?;
                if stats[i].done >= stats[i].issued || !ids.insert(id) {
                    return Err(Error::other("unexpected or duplicate plot completion"));
                }
                let path = directory.join(format!("{}.gplot", hex::encode(id)));
                let info = dg_xch_plotter::inspect(&path)?;
                if info.plot_id != id || (info.k, info.strength, info.group_size) != (28, 2, 1) {
                    return Err(Error::other("unexpected plot metadata"));
                }
                let p = &mut stats[i];
                p.done += 1;
                if p.done == 1 {
                    p.first = elapsed;
                }
                p.last = elapsed;
                completed += 1;
                total += info.file_bytes;
                writeln!(
                    io::stdout(),
                    "plot={completed} elapsed={elapsed:.6} bytes={} path={} worker={name}",
                    info.file_bytes,
                    path.display()
                )?;
                if i < gpus {
                    continue;
                }
            }
            let run = grant(&stats, gpus, i, left, elapsed);
            if run {
                left -= 1;
                stats[i].issued += 1;
            } else {
                stats[i].retired = true;
            }
            if i < gpus || run {
                workers[i].send(run)?;
            } else {
                workers[i].0.stdin.take();
            }
        }
        if completed != count {
            return Err(Error::other(format!(
                "only {completed}/{count} plots published"
            )));
        }
        let wall = start.elapsed().as_secs_f64();
        eprintln!(
            "full_utilization published={completed} bytes={total} seconds={wall:.6} seconds_per_plot={:.6} projected_tb_per_day={:.2}",
            wall / f64::from(completed),
            total as f64 * 86400.0 / (wall * 1e12),
        );
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_selection_distinguishes_pinned_clients_and_workers() {
        let dir = tempfile::tempdir().unwrap();
        let parse = |extra: &[&str]| {
            Arguments::try_parse_from(
                [
                    "plotter",
                    "--output",
                    dir.path().to_str().unwrap(),
                    "--farmer-key",
                    "public",
                    "--contract",
                    "contract",
                ]
                .into_iter()
                .chain(extra.iter().copied()),
            )
        };
        let full = ["--full-utilization", "--count", "100"];
        assert!(parse(&full).unwrap().validate_batch().is_ok());
        assert!(
            parse(&["--full-utilization"])
                .unwrap()
                .validate_batch()
                .is_err()
        );
        let batch = parse(&["--count", "100"]).unwrap();
        batch.validate_batch().unwrap();
        assert_eq!(batch.select_mode(|| Ok(2)).unwrap(), Mode::Shared(2));
        assert_eq!(batch.select_mode(|| Ok(0)).unwrap(), Mode::Cpu);
        assert_eq!(
            batch
                .select_mode(|| Err(Error::other("no driver")))
                .unwrap(),
            Mode::Cpu
        );
        for flags in [
            &["--count", "2", "--device", "0"][..],
            &["--count", "2", "--device", "1", "--batch-worker"],
        ] {
            assert_eq!(
                parse(flags)
                    .unwrap()
                    .select_mode(|| unreachable!())
                    .unwrap(),
                Mode::Direct
            );
        }
        let cpu = parse(&["--count", "100", "--cpu-only"]).unwrap();
        assert_eq!(cpu.select_mode(|| unreachable!()).unwrap(), Mode::Cpu);
        // A standard group is one job for one device, or for the CPU without one.
        let mut group = parse(&["--group-members", "10"]).unwrap();
        group.output = Some(dir.path().join("group.gplot"));
        group.validate_batch().unwrap();
        assert_eq!(group.select_mode(|| Ok(2)).unwrap(), Mode::Direct);
        assert_eq!(group.select_mode(|| Ok(0)).unwrap(), Mode::Cpu);
        group.parallel.cpu_only = true;
        assert_eq!(group.select_mode(|| unreachable!()).unwrap(), Mode::Cpu);
        group.output = Some(dir.path().join("group.dgplot"));
        assert!(group.select_mode(|| unreachable!()).is_err());
        group.parallel.cpu_only = false;
        assert_eq!(group.select_mode(|| unreachable!()).unwrap(), Mode::Direct);
        let gpu = parse(&["--count", "100", "--gpu-only"]).unwrap();
        assert_eq!(gpu.select_mode(|| Ok(2)).unwrap(), Mode::Shared(2));
        assert!(gpu.select_mode(|| Ok(0)).is_err());
        assert_eq!(gpu.match_threads(), "0");
        assert!(
            parse(&["--cpu-workers", "0"])
                .unwrap()
                .validate_batch()
                .is_err()
        );
        assert!(
            parse(&["--cpu-workers", "2", "--count", "100"])
                .unwrap()
                .validate_batch()
                .is_ok()
        );
        assert!(parse(&["--cpu-only", "--gpu-only"]).is_err());
        assert!(parse(&["--cpu-only", "--device", "0"]).is_err());
        assert!(parse(&["--gpu-only", "--cpu-workers", "1"]).is_err());
        assert!(parse(&["--full-utilization", "--device", "0"]).is_err());
        assert!(
            parse(&["--gpu-helper", "1=bin"])
                .unwrap()
                .validate_batch()
                .is_err()
        );
        assert!(parse(&["--worker-cpus", "0"]).is_err());
        assert!(parse(&["--batch-worker", "--full-utilization"]).is_err());
        assert!(parse(&["--batch-worker", "--count", "2", "--worker-cpus", "0,1"]).is_ok());
    }

    #[test]
    fn short_batches_and_small_per_worker_budgets_stay_on_gpu() {
        let mut limits = PlotLimits {
            memory_bytes: 12 << 30,
            max_entries: 310_000_000,
            max_work: 10_000_000_000,
        };
        assert_eq!(cpu_slots(3, 2, None, limits).unwrap(), 0);
        assert_eq!(cpu_slots(32, 2, None, limits).unwrap(), 0);
        assert_eq!(cpu_slots(47, 2, None, limits).unwrap(), 0);
        assert!(cpu_slots(48, 2, None, limits).unwrap() > 0);
        assert_eq!(cpu_slots(32, 2, Some(3), limits).unwrap(), 3);
        assert_eq!(cpu_slots(3, 2, Some(2), limits).unwrap(), 1);
        assert_eq!(cpu_slots(100, 2, Some(0), limits).unwrap(), 0);
        assert_eq!(cpu_slots(100, 2, Some(3), limits).unwrap(), 3);
        limits.memory_bytes = 9 << 30;
        assert_eq!(cpu_slots(100, 2, None, limits).unwrap(), 0);
    }

    #[test]
    fn mixed_helpers_must_match_a_unique_visible_device() {
        let path = std::env::current_exe().unwrap();
        let valid = format!("1={}", path.display());
        assert_eq!(
            executables(2, std::slice::from_ref(&valid)).unwrap().len(),
            2
        );
        assert!(executables(0, &[]).is_err());
        assert!(executables(1, std::slice::from_ref(&valid)).is_err());
        assert!(executables(2, &[valid.clone(), valid]).is_err());
        assert!(executables(2, &["1=".into()]).is_err());
        assert!(executables(2, &["bad".into()]).is_err());
    }

    #[test]
    fn cpu_tail_counts_gpu_jobs_already_assigned() {
        let mut stats = [
            Progress {
                first: 3.5,
                last: 19.25,
                done: 8,
                issued: 9,
                ..Progress::default()
            },
            Progress {
                first: 1.75,
                last: 20.79,
                done: 35,
                issued: 37,
                ..Progress::default()
            },
            Progress {
                first: 21.0,
                last: 21.0,
                done: 1,
                issued: 1,
                ..Progress::default()
            },
        ];
        assert!(grant(&stats, 2, 2, 47, 21.0));
        assert!(!grant(&stats, 2, 2, 44, 21.0));
        stats[1].issued = stats[1].done;
        assert!(!grant(&stats, 2, 2, 47, 21.0));
    }

    #[test]
    fn tail_compares_pending_publications_before_retiring_a_gpu() {
        let mut stats = [
            Progress {
                first: 2.0,
                last: 10.0,
                done: 5,
                issued: 6,
                ..Progress::default()
            },
            Progress {
                first: 2.0,
                last: 10.0,
                done: 17,
                issued: 18,
                ..Progress::default()
            },
        ];
        assert!(!grant(&stats, 2, 0, 4, 10.25));
        stats[0].issued = 5;
        assert!(grant(&stats, 2, 0, 4, 10.25));
        assert!(grant(&stats, 2, 1, 1, 10.25));
    }

    #[test]
    fn faster_device_finishes_short_tail_and_cpu_jobs_retire_early() {
        let mut stats = [
            Progress {
                done: 5,
                first: 2.0,
                last: 10.0,
                ..Progress::default()
            },
            Progress {
                done: 17,
                first: 2.0,
                last: 10.0,
                ..Progress::default()
            },
            Progress {
                done: 1,
                first: 10.0,
                last: 10.0,
                ..Progress::default()
            },
        ];
        for i in 0..3 {
            assert!(!grant(&stats, 2, i, 0, 10.0));
            assert!(grant(&stats, 2, i, 40, 10.0));
        }
        assert!(!grant(&stats, 2, 2, 16, 10.0));
        assert!(!grant(&stats, 2, 0, 3, 10.0));
        assert!(grant(&stats, 2, 0, 4, 10.0));
        assert!(grant(&stats, 2, 1, 1, 10.0));
        stats[1].retired = true;
        assert!(grant(&stats, 2, 0, 1, 10.0));
    }
}
