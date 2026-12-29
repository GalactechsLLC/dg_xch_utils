//! What the desktop knows about a plotting run and the machine it runs on: progress and pace,
//! destination capacity, the review shown before anything is written, what to do about a fault,
//! and the hardware found. Nothing here draws; the views in `app` read these values.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Error;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const GIB: u64 = 1 << 30;

/// Free space a destination keeps after the plots that fit are written.
pub const DESTINATION_RESERVE: u64 = GIB;

/// The size of a standard single-member k28 strength-2 plot, as measured in `plotter/README.md`.
/// Sizes vary a little with the plot's identity.
pub const K28_STRENGTH2_BYTES: u64 = 1_002_832_556;

/// Managed memory one concurrent k28 CPU plot needs, matching the plotter's batch sizing.
pub const CPU_PLOT_BYTES: u64 = 12 * GIB;

/// Free VRAM a k28 strength-2 GPU plot used above idle on an 8 GiB card (`plotter/README.md`).
pub const GPU_PLOT_VRAM_BYTES: u64 = 5_350 << 20;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum PlotStage {
    #[default]
    Queued,
    Preparing,
    Plotting,
    Publishing,
    OnDisk,
    Stopped,
}

impl PlotStage {
    /// The stages a plot passes through, in order.
    pub const PIPELINE: [Self; 4] = [
        Self::Preparing,
        Self::Plotting,
        Self::Publishing,
        Self::OnDisk,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::Preparing => "Preparing",
            Self::Plotting => "Plotting",
            Self::Publishing => "Checking & moving",
            Self::OnDisk => "On disk",
            Self::Stopped => "Stopped",
        }
    }

    pub fn explanation(self) -> &'static str {
        match self {
            Self::Queued => "Waiting for its turn.",
            Self::Preparing => "Choosing the compute device and reserving a staging folder.",
            Self::Plotting => "Building the plot tables. This is the long step.",
            Self::Publishing => {
                "Reading the finished file back and moving it into the destination under its final name."
            }
            Self::OnDisk => "The plot is in the destination folder and can be farmed.",
            Self::Stopped => "The job ended without a plot.",
        }
    }
}

/// The measured pace of one kind of plot on this machine.
#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
pub struct Pace {
    /// Wall seconds from one plot reaching the disk to the next, averaged over the last run.
    pub seconds_per_plot: f64,
    /// The size of the last plot of this kind.
    pub bytes_per_plot: u64,
    /// How many plots the average covers.
    pub plots: u32,
}

/// Paces by plot kind, kept between sessions so a new run can show an estimate before its first
/// plot lands.
#[derive(Clone, Default, PartialEq, Debug, Serialize, Deserialize)]
pub struct PaceBook {
    pub kinds: BTreeMap<String, Pace>,
}

impl PaceBook {
    pub fn key(k: u8, strength: u8, gpu: bool) -> String {
        format!("k{k}-s{strength}-{}", if gpu { "gpu" } else { "cpu" })
    }

    pub fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> Result<(), Error> {
        write_replacing(
            path,
            &serde_json::to_vec_pretty(self).map_err(Error::other)?,
        )
    }
}

fn write_replacing(path: &Path, bytes: &[u8]) -> Result<(), Error> {
    let staged = path.with_extension("tmp");
    std::fs::write(&staged, bytes)?;
    std::fs::rename(&staged, path)
}

/// One run of the plot queue, from the first job starting until the queue is empty.
#[derive(Clone, Debug)]
pub struct PlotRun {
    pub key: String,
    pub started: Instant,
    /// When the run started or the last plot ended, whichever is later.
    pub last_event: Instant,
    /// When the last plot reached the disk.
    pub last_completion: Option<Instant>,
    pub completed: u32,
    pub failed: u32,
    pub stage: PlotStage,
    pub waiting: Option<String>,
    pub finished: Option<Instant>,
    pub cancelled: bool,
    pub last_error: Option<String>,
}

impl PlotRun {
    pub fn new(key: String, now: Instant) -> Self {
        Self {
            key,
            started: now,
            last_event: now,
            last_completion: None,
            completed: 0,
            failed: 0,
            stage: PlotStage::Preparing,
            waiting: None,
            finished: None,
            cancelled: false,
            last_error: None,
        }
    }

    /// Account for one finished job. `message` is the line the job history keeps.
    pub fn record(&mut self, message: &str, book: &mut PaceBook, now: Instant) {
        if let Some(bytes) = completion_bytes(message) {
            self.completed += 1;
            self.last_event = now;
            self.last_completion = Some(now);
            self.stage = PlotStage::OnDisk;
            let seconds =
                now.duration_since(self.started).as_secs_f64() / f64::from(self.completed);
            book.kinds.insert(
                self.key.clone(),
                Pace {
                    seconds_per_plot: seconds,
                    bytes_per_plot: bytes,
                    plots: self.completed,
                },
            );
        } else if message.contains("stopped") || message.contains("Batch produced") {
            self.failed += 1;
            self.last_event = now;
            self.stage = PlotStage::Stopped;
            self.last_error = Some(message.to_string());
        }
    }
}

/// The size in bytes a completion line reports, or `None` if the line is not a completion.
pub fn completion_bytes(message: &str) -> Option<u64> {
    let (_, rest) = message.split_once("complete: ")?;
    let (_, size) = rest.rsplit_once('(')?;
    size.split_once(" bytes)")?.0.parse().ok()
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Progress {
    pub done: u32,
    pub total: u32,
    /// Finished plots plus the estimated share of the one in flight, 0 to 1.
    pub fraction: f32,
    pub seconds_per_plot: Option<f64>,
    /// Whether the pace was measured in this run, as opposed to carried from an earlier one.
    pub measured_here: bool,
    pub remaining: Option<Duration>,
}

/// `outstanding` is the jobs not yet finished: the one running plus those queued.
pub fn progress(run: &PlotRun, outstanding: u32, book: &PaceBook, now: Instant) -> Progress {
    let done = run.completed + run.failed;
    let total = done + outstanding;
    // The pace runs from the start to the last plot that landed, not to now: time spent on the
    // plot in flight is not a slower pace.
    let measured = run
        .last_completion
        .filter(|_| run.completed > 0)
        .map(|end| end.duration_since(run.started).as_secs_f64() / f64::from(run.completed));
    let seconds_per_plot = measured
        .or_else(|| book.kinds.get(&run.key).map(|pace| pace.seconds_per_plot))
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0);
    // The share of the plot in flight is an estimate, and is never shown as finished.
    let in_flight = match seconds_per_plot {
        Some(seconds) if outstanding > 0 && run.finished.is_none() => {
            (now.duration_since(run.last_event).as_secs_f64() / seconds).min(0.95)
        }
        _ => 0.0,
    };
    let fraction = if total == 0 {
        0.0
    } else {
        ((f64::from(done) + in_flight) / f64::from(total)).clamp(0.0, 1.0) as f32
    };
    let remaining = seconds_per_plot.map(|seconds| {
        Duration::from_secs_f64((seconds * (f64::from(outstanding) - in_flight)).max(0.0))
    });
    Progress {
        done,
        total,
        fraction,
        seconds_per_plot,
        measured_here: measured.is_some(),
        remaining: remaining.filter(|_| outstanding > 0),
    }
}

pub fn format_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    match seconds {
        0..=59 => format!("{seconds} s"),
        60..=3599 => format!("{} min {} s", seconds / 60, seconds % 60),
        3600..=86_399 => format!("{} h {} min", seconds / 3600, seconds % 3600 / 60),
        _ => format!("{} d {} h", seconds / 86_400, seconds % 86_400 / 3600),
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// A mounted filesystem a plot could be written to.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Volume {
    pub mount: PathBuf,
    pub source: String,
    pub filesystem: String,
    pub total: u64,
    pub free: u64,
}

/// Free and total bytes of the filesystem holding `path`, for the current user.
#[cfg(unix)]
pub fn space(path: &Path) -> Option<(u64, u64)> {
    let stat = rustix::fs::statvfs(path).ok()?;
    let unit = if stat.f_frsize == 0 {
        stat.f_bsize
    } else {
        stat.f_frsize
    };
    Some((
        stat.f_bavail.saturating_mul(unit),
        stat.f_blocks.saturating_mul(unit),
    ))
}

#[cfg(not(unix))]
pub fn space(_path: &Path) -> Option<(u64, u64)> {
    None
}

// Filesystems that hold no plots: kernel interfaces, images and container layers.
const PSEUDO: [&str; 24] = [
    "proc",
    "sysfs",
    "devtmpfs",
    "devpts",
    "cgroup",
    "cgroup2",
    "overlay",
    "squashfs",
    "efivarfs",
    "securityfs",
    "debugfs",
    "tracefs",
    "configfs",
    "fusectl",
    "pstore",
    "bpf",
    "mqueue",
    "hugetlbfs",
    "autofs",
    "binfmt_misc",
    "nsfs",
    "rpc_pipefs",
    "fuse.portal",
    "fuse.gvfsd-fuse",
];

/// The `(source, mount point, filesystem)` of each real filesystem in a `/proc/mounts` listing.
pub fn parse_mounts(listing: &str) -> Vec<(String, PathBuf, String)> {
    let mut seen = Vec::new();
    let mut mounts = Vec::new();
    for line in listing.lines() {
        let mut fields = line.split_whitespace();
        let (Some(source), Some(mount), Some(filesystem)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let mount = unescape_mount(mount);
        if PSEUDO.contains(&filesystem)
            || [
                "/boot",
                "/snap",
                "/run",
                "/sys",
                "/proc",
                "/var/lib/docker",
                "/var/lib/containers",
                "/nix/store",
            ]
            .iter()
            .any(|system| Path::new(&mount).starts_with(system))
            // Of the device nodes' own filesystem only the shared-memory mount holds files.
            || (Path::new(&mount).starts_with("/dev") && mount != "/dev/shm")
            // One device mounted twice (bind mounts, btrfs subvolumes) is one place to write.
            || (source.starts_with('/') && seen.contains(&source))
        {
            continue;
        }
        seen.push(source);
        mounts.push((
            source.to_string(),
            PathBuf::from(mount),
            filesystem.to_string(),
        ));
    }
    mounts
}

// `/proc/mounts` writes a space, tab, newline and backslash as a three-digit octal escape.
fn unescape_mount(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'\\'
            && let Some(code) = text.get(at + 1..at + 4)
            && let Ok(value) = u8::from_str_radix(code, 8)
        {
            out.push(value);
            at += 4;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The mounted filesystems plots could go to, largest first. Empty where the platform gives no
/// list; a typed path still works there.
pub fn volumes() -> Vec<Volume> {
    let Ok(listing) = std::fs::read_to_string("/proc/self/mounts") else {
        return Vec::new();
    };
    let mut volumes: Vec<Volume> = parse_mounts(&listing)
        .into_iter()
        .filter_map(|(source, mount, filesystem)| {
            let (free, total) = space(&mount)?;
            (total > 0).then_some(Volume {
                mount,
                source,
                filesystem,
                total,
                free,
            })
        })
        .collect();
    volumes.sort_by(|a, b| b.total.cmp(&a.total).then_with(|| a.mount.cmp(&b.mount)));
    volumes
}

/// The volume holding `path`: the one with the longest mount point that is a prefix of it.
pub fn volume_for<'a>(path: &Path, volumes: &'a [Volume]) -> Option<&'a Volume> {
    volumes
        .iter()
        .filter(|volume| path.starts_with(&volume.mount))
        .max_by_key(|volume| volume.mount.as_os_str().len())
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SizeSource {
    /// The size of the last plot of this kind made on this machine.
    Measured,
    /// The size published for this kind of plot.
    Published,
}

/// The expected size of one plot, or `None` when it has not been measured and is not published.
pub fn expected_plot_bytes(
    k: u8,
    strength: u8,
    gpu: bool,
    book: &PaceBook,
) -> Option<(u64, SizeSource)> {
    // A plot's size does not depend on what computed it.
    [gpu, !gpu]
        .iter()
        .find_map(|device| book.kinds.get(&PaceBook::key(k, strength, *device)))
        .filter(|pace| pace.bytes_per_plot > 0)
        .map(|pace| (pace.bytes_per_plot, SizeSource::Measured))
        .or_else(|| {
            ((k, strength) == (28, 2)).then_some((K28_STRENGTH2_BYTES, SizeSource::Published))
        })
}

/// How many plots of `per_plot` bytes fit in `free` bytes while keeping the reserve.
pub fn plots_that_fit(free: u64, per_plot: u64) -> u64 {
    if per_plot == 0 {
        return 0;
    }
    free.saturating_sub(DESTINATION_RESERVE) / per_plot
}

/// A condition the user should know about, and the next thing that is safe to do about it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Advice {
    pub condition: String,
    pub action: String,
    /// Whether the work cannot go ahead until this is dealt with.
    pub blocking: bool,
}

impl Advice {
    fn new(condition: &str, action: &str) -> Self {
        Self {
            condition: condition.into(),
            action: action.into(),
            blocking: false,
        }
    }
}

/// Turn a job's error text into what is wrong and what to do next. Unrecognised text gets the
/// general answer and the caller keeps the exact message available.
pub fn advise(detail: &str) -> Advice {
    advise_known(detail).unwrap_or_else(|| {
        Advice::new(
            "The job stopped before the plot was finished.",
            "Open Job details for the exact message. Finished plots are untouched; queue the plot again once the cause is fixed.",
        )
    })
}

/// [`advise`] for the faults it recognises, and `None` for anything else.
pub fn advise_known(detail: &str) -> Option<Advice> {
    let text = detail.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| text.contains(needle));
    Some(
        if has(&["no space left", "os error 28", "storage full", "disk full"]) {
            Advice::new(
                "The destination drive is full.",
                "Free space or choose another destination, then queue the plot again. The unfinished file was removed and finished plots are untouched.",
            )
        } else if has(&[
            "insufficient batch memory",
            "insufficient free vram",
            "out of memory",
            "cannot allocate",
            "memory budget",
            "memory limit",
        ]) {
            Advice::new(
                "There was not enough memory for this plot.",
                "Queue fewer plots at once, close other applications, or raise the memory budget if RAM is free. Hardware shows what this machine can run.",
            )
        } else if has(&[
            "cuda unavailable",
            "gpu backend/device unavailable",
            "gpu process",
            "vulkan",
        ]) {
            Advice::new(
                "The GPU could not be used.",
                "Switch the compute device to CPU, or check the GPU backend and device number in Settings. Hardware lists the devices that were found.",
            )
        } else if has(&["interrupted", "cancel"]) {
            Advice::new(
                "The job was cancelled.",
                "Nothing needs fixing. Queue it again when you are ready.",
            )
        } else if has(&[
            "permission denied",
            "os error 13",
            "read-only file system",
            "os error 30",
        ]) {
            Advice::new(
                "The destination folder cannot be written to.",
                "Choose a folder this user can write to, or change its permissions, then queue the plot again.",
            )
        } else if has(&[
            "existing output directory",
            "no such file",
            "os error 2",
            "not a directory",
        ]) {
            Advice::new(
                "The destination folder is missing.",
                "Reconnect the drive or choose another destination.",
            )
        } else if has(&["work limit", "max_work", "work budget", "work exceeded"]) {
            Advice::new(
                "The plot reached its compute work limit.",
                "Raise \"Compute work limit\" under Advanced plot parameters and queue the plot again.",
            )
        } else if has(&["queue is full", "100-plot queue"]) {
            Advice::new(
                "The plot queue is full.",
                "Wait for some plots to finish, then queue the rest.",
            )
        } else if has(&["already running"]) {
            Advice::new(
                "Another plot job is running.",
                "Wait for it to finish or cancel the queue first.",
            )
        } else if has(&["hexadecimal"]) {
            Advice::new(
                "A plotting key is not valid.",
                "Load the public plotting keys from your wallet, or paste the full key.",
            )
        } else {
            return None;
        },
    )
}

/// What a batch of plots will need, worked out before anything is written.
#[derive(Clone, PartialEq, Debug)]
pub struct Review {
    pub destination: PathBuf,
    pub count: u32,
    pub free: Option<u64>,
    pub total: Option<u64>,
    pub per_plot: Option<(u64, SizeSource)>,
    /// How many plots fit, when both the free space and the plot size are known.
    pub fits: Option<u64>,
    pub memory_budget: u64,
    pub memory_available: Option<u64>,
    pub seconds_per_plot: Option<f64>,
    pub problems: Vec<Advice>,
}

pub struct ReviewRequest<'a> {
    pub destination: &'a Path,
    pub count: u32,
    pub k: u8,
    pub strength: u8,
    pub gpu: bool,
    pub memory_budget: u64,
    pub memory_available: Option<u64>,
}

impl Review {
    pub fn of(request: &ReviewRequest, book: &PaceBook) -> Self {
        let exists = request.destination.is_dir();
        Self::from_parts(
            request,
            exists,
            exists.then(|| space(request.destination)).flatten(),
            book,
        )
    }

    /// The review for a destination whose existence and `(free, total)` space are already known.
    pub fn from_parts(
        request: &ReviewRequest,
        exists: bool,
        space: Option<(u64, u64)>,
        book: &PaceBook,
    ) -> Self {
        let per_plot = expected_plot_bytes(request.k, request.strength, request.gpu, book);
        let fits = space
            .zip(per_plot)
            .map(|((free, _), (bytes, _))| plots_that_fit(free, bytes));
        let mut problems = Vec::new();
        if !exists {
            problems.push(Advice {
                blocking: true,
                ..advise("existing output directory")
            });
        }
        if let Some(fits) = fits
            && fits < u64::from(request.count)
        {
            problems.push(Advice {
                condition: format!(
                    "Only {fits} of {} plots fit on the destination.",
                    request.count
                ),
                action: if fits == 0 {
                    "Free space or choose another destination.".into()
                } else {
                    format!("Queue {fits} plots here and send the rest to another destination.")
                },
                blocking: true,
            });
        }
        if exists && space.is_none() {
            problems.push(Advice::new(
                "Free space on the destination could not be read.",
                "Check there is room before you continue; the plot stops if the drive fills.",
            ));
        }
        if per_plot.is_none() {
            problems.push(Advice::new(
                "The size of this kind of plot has not been measured on this machine.",
                "Make one plot first to measure it, or check there is room yourself.",
            ));
        }
        if let Some(available) = request.memory_available
            && request.memory_budget > available
        {
            problems.push(Advice::new(
                "The memory budget is larger than the RAM free right now.",
                "Lower the budget or close other applications, or the plot may stop when memory runs out.",
            ));
        }
        Self {
            destination: request.destination.to_path_buf(),
            count: request.count,
            free: space.map(|(free, _)| free),
            total: space.map(|(_, total)| total),
            per_plot,
            fits,
            memory_budget: request.memory_budget,
            memory_available: request.memory_available,
            seconds_per_plot: book
                .kinds
                .get(&PaceBook::key(request.k, request.strength, request.gpu))
                .map(|pace| pace.seconds_per_plot),
            problems,
        }
    }

    pub fn blocked(&self) -> bool {
        self.problems.iter().any(|problem| problem.blocking)
    }

    pub fn duration(&self) -> Option<Duration> {
        self.seconds_per_plot
            .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
            .map(|seconds| Duration::from_secs_f64(seconds * f64::from(self.count)))
    }

    /// Whether what was reviewed still holds: the destination a moment later can take the same
    /// plots. Called when the user confirms, so nothing is written on the strength of a stale view.
    pub fn still_holds(&self, now: &Review) -> bool {
        !now.blocked()
            && now.destination == self.destination
            && now.count == self.count
            && match (self.fits, now.fits) {
                (_, Some(fits)) => fits >= u64::from(self.count),
                (Some(_), None) => false,
                (None, None) => true,
            }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Gpu {
    pub backend: &'static str,
    pub ordinal: usize,
    pub name: String,
    pub vendor: u32,
}

/// The compute hardware found on this machine.
#[derive(Clone, Default, PartialEq, Eq, Debug)]
pub struct Hardware {
    pub cpu_threads: usize,
    pub ram_total: Option<u64>,
    pub ram_available: Option<u64>,
    pub gpus: Vec<Gpu>,
    /// Why a device or backend could not be used, in the detector's words.
    pub notes: Vec<String>,
}

/// `(total, available)` bytes from a `/proc/meminfo` listing.
pub fn parse_meminfo(listing: &str) -> (Option<u64>, Option<u64>) {
    let read = |name: &str| {
        listing
            .lines()
            .find_map(|line| line.strip_prefix(name))?
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()?
            .checked_mul(1024)
    };
    (read("MemTotal:"), read("MemAvailable:"))
}

/// `(total, available)` RAM in bytes, where the platform reports it.
pub fn memory() -> (Option<u64>, Option<u64>) {
    std::fs::read_to_string("/proc/meminfo")
        .map(|listing| parse_meminfo(&listing))
        .unwrap_or_default()
}

/// How many k28 CPU plots can run at once in `available` bytes of RAM, leaving a fifth of it (at
/// least 2 GiB) for everything else, as the plotter's own batch sizing does.
pub fn concurrent_cpu_plots(available: u64) -> u64 {
    available.saturating_sub((available / 5).max(2 * GIB)) / CPU_PLOT_BYTES
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Recommendation {
    pub title: String,
    pub detail: String,
}

/// Settings that suit the hardware found, for k28 strength-2 plots.
pub fn recommend(hardware: &Hardware) -> Vec<Recommendation> {
    let mut list = Vec::new();
    if let Some(gpu) = hardware.gpus.first() {
        list.push(Recommendation {
            title: format!("Plot on the GPU: {}", gpu.name),
            detail: format!(
                "Choose GPU as the compute device. A k28 strength-2 plot used about {} of free VRAM in our measurements; with less, use the CPU.",
                format_bytes(GPU_PLOT_VRAM_BYTES)
            ),
        });
    } else {
        list.push(Recommendation {
            title: "Plot on the CPU".into(),
            detail: "No usable GPU was found, so leave the compute device on CPU.".into(),
        });
    }
    match hardware.ram_available {
        Some(available) => {
            let plots = concurrent_cpu_plots(available);
            list.push(if plots == 0 {
                Recommendation {
                    title: "Not enough free RAM for a k28 CPU plot".into(),
                    detail: format!(
                        "A k28 CPU plot needs about {} with headroom for the system; {} is free now. Close other applications, or plot on a GPU.",
                        format_bytes(CPU_PLOT_BYTES),
                        format_bytes(available)
                    ),
                }
            } else {
                Recommendation {
                    title: format!(
                        "Up to {plots} k28 CPU plot{} at once",
                        if plots == 1 { "" } else { "s" }
                    ),
                    detail: format!(
                        "{} of RAM is free now and each concurrent CPU plot takes about {}. \"Use available RAM\" sizes a batch this way when it is queued.",
                        format_bytes(available),
                        format_bytes(CPU_PLOT_BYTES)
                    ),
                }
            });
        }
        None => list.push(Recommendation {
            title: "Set the memory budget by hand".into(),
            detail: format!(
                "Free RAM cannot be read on this system. Allow about {} for each concurrent k28 CPU plot.",
                format_bytes(CPU_PLOT_BYTES)
            ),
        }),
    }
    list
}

/// A queued plot as it is kept on disk, so a queue interrupted by closing the app can be resumed.
/// It holds public keys only.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct SavedJob {
    pub farmer_public_key: String,
    pub pool_contract: Option<String>,
    pub pool_public_key: Option<String>,
    pub k: u8,
    pub strength: u8,
    pub index: u16,
    pub meta_group: u8,
    pub testnet: bool,
    pub output: PathBuf,
    pub memory_bytes: u64,
    pub max_entries: u64,
    pub max_work: u64,
    pub gpu: bool,
}

pub fn load_saved_jobs(path: &Path) -> Vec<SavedJob> {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Keep `jobs` for the next session, or remove the file when there are none.
pub fn save_saved_jobs(path: &Path, jobs: &[SavedJob]) -> Result<(), Error> {
    if jobs.is_empty() {
        return match std::fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        };
    }
    write_replacing(path, &serde_json::to_vec(jobs).map_err(Error::other)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn done(path: &str, bytes: u64) -> String {
        format!("native Rust CPU: complete: {path} ({bytes} bytes)")
    }

    #[test]
    fn a_completion_line_gives_its_size_and_other_lines_do_not() {
        assert_eq!(
            completion_bytes(&done("/plots/a.gplot", 1_002_832_556)),
            Some(1_002_832_556)
        );
        // a path with brackets in it
        assert_eq!(completion_bytes(&done("/plots (old)/a.gplot", 7)), Some(7));
        for line in [
            "native Rust CPU: stopped: out of memory",
            "Running native Rust CPU",
            "3 independently validated candidate proofs from stored fragments",
            "complete: /plots/a.gplot",
        ] {
            assert_eq!(completion_bytes(line), None, "{line}");
        }
    }

    #[test]
    fn progress_counts_finished_plots_and_estimates_the_one_in_flight() {
        let start = Instant::now();
        let mut book = PaceBook::default();
        let mut run = PlotRun::new(PaceBook::key(28, 2, false), start);

        // Nothing measured yet: no pace, no time remaining, nothing claimed as done.
        let before = progress(&run, 4, &book, start + Duration::from_secs(30));
        assert_eq!((before.done, before.total), (0, 4));
        assert_eq!(before.fraction, 0.0);
        assert_eq!(before.seconds_per_plot, None);
        assert_eq!(before.remaining, None);

        // First plot lands after 100 s: the pace is measured here, three remain.
        run.record(
            &done("/p/1.gplot", 1000),
            &mut book,
            start + Duration::from_secs(100),
        );
        let after = progress(&run, 3, &book, start + Duration::from_secs(150));
        assert_eq!((after.done, after.total), (1, 4));
        assert_eq!(after.seconds_per_plot, Some(100.0));
        assert!(after.measured_here);
        // one done plus half of the next, of four
        assert!((after.fraction - 0.375).abs() < 1e-6, "{}", after.fraction);
        assert_eq!(after.remaining, Some(Duration::from_secs(250)));
        assert_eq!(book.kinds[&run.key].bytes_per_plot, 1000);

        // A plot that overruns its estimate is never shown as finished.
        let late = progress(&run, 3, &book, start + Duration::from_secs(900));
        assert!(late.fraction < 0.5, "{}", late.fraction);

        // A failure counts as done but does not change the measured pace of the plots made.
        run.record(
            "native Rust CPU: stopped: No space left on device (os error 28)",
            &mut book,
            start + Duration::from_secs(160),
        );
        assert_eq!((run.completed, run.failed), (1, 1));
        assert_eq!(run.stage, PlotStage::Stopped);

        // Finished: everything accounted for and no time remaining.
        run.record(
            &done("/p/2.gplot", 1000),
            &mut book,
            start + Duration::from_secs(200),
        );
        run.finished = Some(start + Duration::from_secs(200));
        let end = progress(&run, 0, &book, start + Duration::from_secs(5000));
        assert_eq!((end.done, end.total, end.fraction), (3, 3, 1.0));
        assert_eq!(end.remaining, None);
        assert_eq!(end.seconds_per_plot, Some(100.0));
    }

    #[test]
    fn a_new_run_borrows_the_pace_of_the_last_one_and_says_so() {
        let start = Instant::now();
        let mut book = PaceBook::default();
        book.kinds.insert(
            PaceBook::key(28, 2, true),
            Pace {
                seconds_per_plot: 4.0,
                bytes_per_plot: 1000,
                plots: 12,
            },
        );
        let run = PlotRun::new(PaceBook::key(28, 2, true), start);
        let first = progress(&run, 10, &book, start + Duration::from_secs(2));
        assert_eq!(first.seconds_per_plot, Some(4.0));
        assert!(!first.measured_here);
        assert_eq!(first.remaining, Some(Duration::from_secs(38)));
        // another kind of plot has no pace to borrow
        let other = PlotRun::new(PaceBook::key(28, 2, false), start);
        assert_eq!(progress(&other, 10, &book, start).seconds_per_plot, None);
    }

    #[test]
    fn the_pace_book_survives_a_restart_and_a_damaged_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("pace.json");
        assert_eq!(PaceBook::load(&path), PaceBook::default());
        let mut book = PaceBook::default();
        book.kinds.insert(
            "k28-s2-cpu".into(),
            Pace {
                seconds_per_plot: 612.5,
                bytes_per_plot: 1_002_832_556,
                plots: 3,
            },
        );
        book.save(&path).unwrap();
        assert_eq!(PaceBook::load(&path), book);
        std::fs::write(&path, b"{ not json").unwrap();
        assert_eq!(PaceBook::load(&path), PaceBook::default());
    }

    #[test]
    fn durations_and_sizes_read_naturally() {
        for (seconds, text) in [
            (0, "0 s"),
            (59, "59 s"),
            (61, "1 min 1 s"),
            (3600, "1 h 0 min"),
            (90_061, "1 d 1 h"),
        ] {
            assert_eq!(format_duration(Duration::from_secs(seconds)), text);
        }
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1_002_832_556), "956.4 MiB");
        assert_eq!(format_bytes(4 << 40), "4.0 TiB");
    }

    #[test]
    fn mounts_list_real_filesystems_once() {
        let listing = "\
proc /proc proc rw 0 0
/dev/nvme0n1p2 / ext4 rw 0 0
/dev/nvme0n1p1 /boot/efi vfat rw 0 0
tmpfs /run tmpfs rw 0 0
tmpfs /dev/shm tmpfs rw 0 0
tmpfs /mnt/ram tmpfs rw 0 0
udev /dev devtmpfs rw 0 0
/dev/sda1 /mnt/plots\\0401 xfs rw 0 0
/dev/sda1 /mnt/alias xfs rw 0 0
/dev/sdb1 /media/user/Plots\\134B ext4 rw 0 0
overlay /var/lib/docker/overlay2/x/merged overlay rw 0 0
server:/export /mnt/nas nfs4 rw 0 0
garbage
";
        let mounts = parse_mounts(listing);
        let points: Vec<_> = mounts
            .iter()
            .map(|(_, mount, _)| mount.to_str().unwrap())
            .collect();
        assert_eq!(
            points,
            [
                "/",
                "/dev/shm",
                "/mnt/ram",
                "/mnt/plots 1",
                "/media/user/Plots\\B",
                "/mnt/nas"
            ]
        );
        assert_eq!(mounts[5].2, "nfs4");
    }

    #[test]
    fn capacity_keeps_a_reserve_and_prefers_a_measured_size() {
        assert_eq!(plots_that_fit(0, 1000), 0);
        assert_eq!(plots_that_fit(GIB, GIB), 0);
        assert_eq!(plots_that_fit(3 * GIB + 5, GIB), 2);
        assert_eq!(plots_that_fit(100, 0), 0);

        let volume = |mount: &str| Volume {
            mount: PathBuf::from(mount),
            source: String::new(),
            filesystem: "ext4".into(),
            total: 10,
            free: 5,
        };
        let volumes = [volume("/"), volume("/mnt/plots"), volume("/mnt/plots/deep")];
        let holds = |path: &str| volume_for(Path::new(path), &volumes).map(|v| v.mount.clone());
        assert_eq!(holds("/mnt/plots/a"), Some(PathBuf::from("/mnt/plots")));
        assert_eq!(
            holds("/mnt/plots/deep/x"),
            Some(PathBuf::from("/mnt/plots/deep"))
        );
        // a sibling with the same leading characters is on the root volume
        assert_eq!(holds("/mnt/plots2"), Some(PathBuf::from("/")));
        assert_eq!(volume_for(Path::new("relative"), &volumes), None);

        let mut book = PaceBook::default();
        assert_eq!(
            expected_plot_bytes(28, 2, false, &book),
            Some((K28_STRENGTH2_BYTES, SizeSource::Published))
        );
        // an unpublished kind is not guessed
        assert_eq!(expected_plot_bytes(30, 2, false, &book), None);
        assert_eq!(expected_plot_bytes(28, 3, false, &book), None);
        // measured on the GPU, and used for a CPU plot of the same kind
        book.kinds.insert(
            PaceBook::key(28, 2, true),
            Pace {
                seconds_per_plot: 4.0,
                bytes_per_plot: 1_002_000_000,
                plots: 1,
            },
        );
        assert_eq!(
            expected_plot_bytes(28, 2, false, &book),
            Some((1_002_000_000, SizeSource::Measured))
        );
    }

    fn request(destination: &Path, count: u32, memory_available: Option<u64>) -> ReviewRequest<'_> {
        ReviewRequest {
            destination,
            count,
            k: 28,
            strength: 2,
            gpu: false,
            memory_budget: 12 * GIB,
            memory_available,
        }
    }

    #[test]
    fn a_review_names_what_stops_the_work_and_what_is_only_a_warning() {
        let book = PaceBook::default();
        let path = Path::new("/plots");
        let room = Some((50 * GIB, 100 * GIB));

        let fine = Review::from_parts(&request(path, 10, Some(32 * GIB)), true, room, &book);
        assert!(!fine.blocked(), "{:?}", fine.problems);
        assert!(fine.problems.is_empty());
        assert_eq!(fine.fits, Some(52));
        // no pace measured yet, so no duration is invented
        assert_eq!(fine.duration(), None);

        let missing = Review::from_parts(&request(path, 1, None), false, None, &book);
        assert!(missing.blocked());
        assert!(missing.problems[0].condition.contains("missing"));

        let tight = Review::from_parts(&request(path, 60, None), true, room, &book);
        assert!(tight.blocked());
        assert_eq!(
            tight.problems[0].condition,
            "Only 52 of 60 plots fit on the destination."
        );
        assert!(tight.problems[0].action.starts_with("Queue 52 plots here"));

        let full = Review::from_parts(&request(path, 1, None), true, Some((GIB, 100 * GIB)), &book);
        assert!(full.blocked());
        assert!(full.problems[0].action.starts_with("Free space"));

        // Unknown free space and a budget over the free RAM warn without stopping the work.
        let unknown = Review::from_parts(&request(path, 1, Some(4 * GIB)), true, None, &book);
        assert!(!unknown.blocked());
        assert_eq!(unknown.problems.len(), 2);
        assert_eq!(unknown.fits, None);
    }

    #[test]
    fn a_confirmed_review_must_still_hold() {
        let mut book = PaceBook::default();
        book.kinds.insert(
            PaceBook::key(28, 2, false),
            Pace {
                seconds_per_plot: 600.0,
                bytes_per_plot: GIB,
                plots: 2,
            },
        );
        let path = Path::new("/plots");
        let reviewed = Review::from_parts(
            &request(path, 10, None),
            true,
            Some((20 * GIB, 100 * GIB)),
            &book,
        );
        assert_eq!(reviewed.duration(), Some(Duration::from_secs(6000)));
        let at = |free: Option<(u64, u64)>, exists| {
            Review::from_parts(&request(path, 10, None), exists, free, &book)
        };
        // a little less room, still enough
        assert!(reviewed.still_holds(&at(Some((12 * GIB, 100 * GIB)), true)));
        // another job filled the drive, the drive went away, or its space can no longer be read
        assert!(!reviewed.still_holds(&at(Some((5 * GIB, 100 * GIB)), true)));
        assert!(!reviewed.still_holds(&at(None, false)));
        assert!(!reviewed.still_holds(&at(None, true)));
        // a different batch is a different review
        let other = Review::from_parts(
            &request(path, 11, None),
            true,
            Some((20 * GIB, 100 * GIB)),
            &book,
        );
        assert!(!reviewed.still_holds(&other));
        let elsewhere = Review::from_parts(
            &request(Path::new("/other"), 10, None),
            true,
            Some((20 * GIB, 100 * GIB)),
            &book,
        );
        assert!(!reviewed.still_holds(&elsewhere));
    }

    #[test]
    fn faults_are_explained_with_a_next_step() {
        for (detail, condition) in [
            (
                "native Rust CPU: stopped: No space left on device (os error 28)",
                "drive is full",
            ),
            (
                "GPU process 1: insufficient batch memory budget",
                "not enough memory",
            ),
            (
                "GPU job stopped: insufficient free VRAM or managed memory for CUDA batch tables",
                "not enough memory",
            ),
            (
                "requested GPU backend/device unavailable; choose CPU explicitly",
                "GPU could not be used",
            ),
            ("stopped: operation interrupted", "cancelled"),
            (
                "stopped: Permission denied (os error 13)",
                "cannot be written",
            ),
            ("choose an existing output directory", "folder is missing"),
            ("Plot queue is full (100 pending plots)", "queue is full"),
            ("a plot job is already running", "Another plot job"),
            (
                "Farmer public key must contain 48 bytes of hexadecimal data.",
                "key is not valid",
            ),
            (
                "something nobody anticipated",
                "stopped before the plot was finished",
            ),
        ] {
            let advice = advise(detail);
            assert!(
                advice.condition.contains(condition),
                "{detail}: {}",
                advice.condition
            );
            assert!(!advice.action.is_empty());
            assert!(!advice.blocking);
        }
        assert_eq!(advise_known("something nobody anticipated"), None);
        assert!(advise_known("No space left on device").is_some());
    }

    #[test]
    fn hardware_recommendations_follow_what_was_found() {
        let (total, available) = parse_meminfo(
            "MemTotal:       65536000 kB\nMemFree:         1000000 kB\nMemAvailable:   48000000 kB\n",
        );
        assert_eq!(total, Some(65_536_000 * 1024));
        assert_eq!(available, Some(48_000_000 * 1024));
        assert_eq!(parse_meminfo("nonsense"), (None, None));

        // a fifth (at least 2 GiB) is left for the system
        assert_eq!(concurrent_cpu_plots(8 * GIB), 0);
        assert_eq!(concurrent_cpu_plots(14 * GIB), 0);
        assert_eq!(concurrent_cpu_plots(15 * GIB), 1);
        assert_eq!(concurrent_cpu_plots(64 * GIB), 4);

        let mut hardware = Hardware {
            cpu_threads: 16,
            ram_total: total,
            ram_available: Some(64 * GIB),
            ..Hardware::default()
        };
        let cpu_only = recommend(&hardware);
        assert_eq!(cpu_only[0].title, "Plot on the CPU");
        assert_eq!(cpu_only[1].title, "Up to 4 k28 CPU plots at once");

        hardware.gpus.push(Gpu {
            backend: "CUDA",
            ordinal: 0,
            name: "Example GPU".into(),
            vendor: 0x10de,
        });
        hardware.ram_available = Some(6 * GIB);
        let with_gpu = recommend(&hardware);
        assert_eq!(with_gpu[0].title, "Plot on the GPU: Example GPU");
        assert_eq!(with_gpu[1].title, "Not enough free RAM for a k28 CPU plot");

        hardware.ram_available = None;
        assert_eq!(
            recommend(&hardware)[1].title,
            "Set the memory budget by hand"
        );
    }

    #[test]
    fn saved_jobs_round_trip_and_an_empty_queue_leaves_no_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("queue.json");
        assert!(load_saved_jobs(&path).is_empty());
        let job = SavedJob {
            farmer_public_key: "ab".repeat(48),
            pool_contract: Some("cd".repeat(32)),
            pool_public_key: None,
            k: 28,
            strength: 2,
            index: 0,
            meta_group: 0,
            testnet: false,
            output: PathBuf::from("/plots"),
            memory_bytes: 12 * GIB,
            max_entries: 310_000_000,
            max_work: 10_000_000_000,
            gpu: true,
        };
        save_saved_jobs(&path, &[job.clone(), job.clone()]).unwrap();
        assert_eq!(load_saved_jobs(&path), vec![job.clone(), job]);
        save_saved_jobs(&path, &[]).unwrap();
        assert!(!path.exists());
        // removing a file that is not there is not an error
        save_saved_jobs(&path, &[]).unwrap();
    }
}
