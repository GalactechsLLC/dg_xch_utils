//! CPU batches use a fixed set of local processes. Each owns its Rayon pool
//! and first-touches its tables on the CPUs assigned to it.
mod memory;
mod topology;
mod worker;

pub use memory::batch_limits;
pub use topology::pin;
pub use worker::{Placement, Worker};

use crate::{PlotInfo, PlotRequest, PreparedGroup, SignatureProfile, format};
use dg_xch_pos2::{compact::CompactPlot, compute::check_cancelled, plotting::PlotLimits};
use std::io::{self, Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

// Enough for the cached K28/S2 layout including private workspace.
const WORKER_BYTES: u64 = 12 << 30;
const MAX_THREADS: usize = 32;
// On EPYC 7542, eight cores per plot matched the throughput of four
// while using half as many independent table allocations.
const TARGET_THREADS: usize = 8;

fn available_threads() -> usize {
    let available = std::thread::available_parallelism().map_or(1, usize::from);
    std::env::var("RAYON_NUM_THREADS")
        .ok()
        .and_then(|s| s.parse::<std::num::NonZeroUsize>().ok())
        .map_or(available, |limit| available.min(limit.get()))
}

/// CPU allocation for a batch with independent CPU and GPU plot workers.
#[derive(Debug, Default)]
pub struct HybridPlan {
    /// Each entry needs 12 GiB of managed RAM.
    pub cpu: Vec<Placement>,
    /// Affinity per GPU process. An empty list means inherit affinity.
    pub gpu_cpus: Vec<Vec<usize>>,
    /// Suggested CPU matching threads per GPU, zero to disable assistance.
    pub match_threads: usize,
}

// Linux <linux/magic.h>. rustix 1.1 exposes statfs without these IDs.
#[cfg(target_os = "linux")]
pub(crate) const TMPFS_MAGIC: u32 = 0x0102_1994;

/// Reserve 1 GiB for each k28 strength-2 plot on a RAM filesystem.
/// A consumer moving completed plots off tmpfs can keep a much longer
/// batch running. Even then the mount bounds the resident file data.
/// If filesystem detection fails, assume the output consumes host RAM.
pub fn ram_output_reserve(directory: &Path, count: u32) -> u64 {
    let requested = u64::from(count) << 30;
    #[cfg(target_os = "linux")]
    {
        const RAMFS_MAGIC: u32 = 0x8584_58f6;
        if let Ok(stats) = rustix::fs::statfs(directory) {
            match stats.f_type as u32 {
                TMPFS_MAGIC => {
                    // Use total capacity. Other files can disappear during the batch.
                    let block = u64::try_from(stats.f_bsize).unwrap_or_default();
                    return tmpfs_reserve(requested, stats.f_blocks, block);
                }
                0 | RAMFS_MAGIC => {}
                _ => return 0,
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = directory;
    requested
}

#[cfg(any(target_os = "linux", test))]
fn tmpfs_reserve(requested: u64, blocks: u64, block_size: u64) -> u64 {
    match blocks.saturating_mul(block_size) {
        0 => requested, // unlimited tmpfs or unknown capacity
        capacity => requested.min(capacity),
    }
}

/// Leave two cores per GPU plus four more for submission, matching and
/// publication. Reserve `output_reserve` bytes for future RAM-backed
/// output and 2 GiB per GPU for host buffers before admitting CPU workers.
/// Unknown topology or RAM availability disables independent CPU workers.
pub fn hybrid_plan(gpus: usize, max_workers: usize, output_reserve: u64) -> HybridPlan {
    hybrid_layout(
        topology::detect(),
        available_threads(),
        memory::available_bytes().unwrap_or_default(),
        gpus,
        max_workers,
        output_reserve,
    )
}

fn hybrid_layout(
    topology: topology::Topology,
    available: usize,
    memory_bytes: u64,
    gpus: usize,
    max_workers: usize,
    output_reserve: u64,
) -> HybridPlan {
    if gpus == 0 {
        return HybridPlan::default();
    }
    let topology::Topology {
        mut nodes,
        siblings,
    } = topology;
    let cores: Vec<_> = nodes.iter().flatten().flatten().copied().collect();
    let physical = if cores.is_empty() {
        available.div_ceil(2)
    } else {
        cores.len().min(available)
    };
    let publishers = gpus.saturating_mul(2);
    let free = memory_bytes
        .saturating_sub(output_reserve)
        .saturating_sub((gpus as u64).saturating_mul(2 << 30));
    let slots = (physical.saturating_sub(publishers.saturating_add(4)) / TARGET_THREADS)
        .min(max_workers)
        .min((memory::budget(free, u32::MAX) / WORKER_BYTES) as usize);
    // Only assign full local groups. Smaller NUMA nodes remain available to
    // GPU workers, as do cores excluded by the memory and worker limits.
    nodes.retain(|node| node.iter().map(Vec::len).sum::<usize>() >= TARGET_THREADS);
    let masks = plan(nodes, slots * TARGET_THREADS, slots, Some(TARGET_THREADS));
    let assigned: std::collections::BTreeSet<_> = masks.iter().flatten().copied().collect();
    let gpu_cores = physical - assigned.len();
    let cpu = placements(masks, &siblings, available - gpu_cores, None);
    let cpu_threads: usize = cpu
        .iter()
        .map(|p| p.matching.as_ref().unwrap_or(&p.cpus).len())
        .sum();
    let gpu_threads = available - cpu_threads;
    let mut gpu_cpus = Vec::new();
    let mut match_threads = if gpus == 1 {
        gpu_cores.min(gpu_threads.saturating_sub(publishers))
    } else {
        0
    };
    // Short batches can still use CPU matching when each GPU has enough
    // dedicated cores. Without a topology, inherit the launcher's affinity.
    let separate_gpus = gpus > 1 && !cores.is_empty() && gpu_cores / gpus >= 4;
    if !cpu.is_empty() || (separate_gpus && free > 0) {
        // Keep neighboring cores together and each SMT sibling with its
        // primary. A packed GPU's matching pool must not compete for the
        // same cores as a faster GPU's publisher.
        let remaining: Vec<_> = cores
            .into_iter()
            .filter(|id| !assigned.contains(id))
            .take(gpu_cores)
            .collect();
        let mut threads_left = gpu_threads - gpu_cores;
        let mut start = 0;
        let mut per_device = gpu_cores / gpus;
        for devices_left in (1..=gpus).rev() {
            let end = start + (gpu_cores - start).div_ceil(devices_left);
            let primary = &remaining[start..end];
            let mut mask = primary.to_vec();
            mask.extend(
                primary
                    .iter()
                    .filter_map(|cpu| siblings.get(cpu).copied())
                    .take(threads_left / devices_left),
            );
            threads_left -= mask.len() - primary.len();
            per_device = per_device.min(mask.len().saturating_sub(2));
            gpu_cpus.push(mask);
            start = end;
        }
        // Keep two threads for submission and publication on every GPU.
        // Limit concurrent host transfers on machines with many spare cores.
        if separate_gpus {
            match_threads = per_device.min(4);
        }
    }
    HybridPlan {
        cpu,
        gpu_cpus,
        match_threads,
    }
}

fn plan(
    nodes: Vec<Vec<Vec<usize>>>,
    max_threads: usize,
    slots: usize,
    requested: Option<usize>,
) -> Vec<Vec<usize>> {
    let target = requested.unwrap_or(TARGET_THREADS).clamp(1, MAX_THREADS);
    // Give each node a worker before subdividing the larger nodes. Cache
    // siblings are adjacent even when Linux CPU numbers are interleaved.
    let boundaries: Vec<Vec<usize>> = nodes
        .iter()
        .map(|node| {
            node.iter()
                .scan(0, |end, cache| {
                    *end += cache.len();
                    Some(*end)
                })
                .collect()
        })
        .collect();
    let nodes: Vec<Vec<_>> = nodes
        .into_iter()
        .map(|node| node.into_iter().flatten().collect())
        .collect();
    let mut workers = vec![0; nodes.len()];
    let mut threads = vec![0; nodes.len()];
    // Respect cgroup quotas and a user-supplied Rayon thread limit *across*
    // the batch. Prefer full local workers over spreading a small quota.
    let mut remaining = max_threads;
    for slot in 0..slots {
        if remaining == 0 || (slot > 0 && remaining < target) {
            break;
        }
        let Some(i) = (0..nodes.len())
            .filter(|&i| !nodes[i].is_empty() && workers[i] < (nodes[i].len() / target).max(1))
            .max_by_key(|&i| {
                (
                    workers[i] == 0,
                    nodes[i].len() / (workers[i] + 1),
                    std::cmp::Reverse(i),
                )
            })
        else {
            break;
        };
        let n = target.min(remaining).min(nodes[i].len());
        threads[i] += n;
        workers[i] += 1;
        remaining -= n;
    }
    // A small batch or memory budget may limit concurrency. In automatic
    // mode put the remaining cores to work on the active plots.
    if requested.is_none() {
        for (i, node) in nodes.iter().enumerate() {
            let extra = remaining.min(node.len().min(MAX_THREADS * workers[i]) - threads[i]);
            threads[i] += extra;
            remaining -= extra;
        }
    }
    let mut masks = Vec::new();
    for (i, cpus) in nodes.iter().enumerate() {
        let mut start = 0;
        for n in (1..=workers[i]).rev() {
            let ideal = start + (threads[i] - start).div_ceil(n);
            // With uneven slot counts, preserve whole caches when that
            // leaves at least the target width for each remaining worker.
            let end = if n > 1 && requested.is_none() {
                boundaries[i]
                    .iter()
                    .copied()
                    .filter(|&end| {
                        end >= start + target
                            && end <= start + MAX_THREADS
                            && (end + target * (n - 1)..=end + MAX_THREADS * (n - 1))
                                .contains(&threads[i])
                    })
                    .min_by_key(|&end| end.abs_diff(ideal))
                    .unwrap_or(ideal)
            } else {
                ideal
            };
            masks.push(cpus[start..end].to_vec());
            start = end;
        }
    }
    masks
}

fn plot_one(
    request: &PlotRequest,
    directory: &Path,
    limits: PlotLimits,
    cancelled: &AtomicBool,
    matching: Option<&rayon::ThreadPool>,
) -> io::Result<(PathBuf, PlotInfo)> {
    check_cancelled(cancelled)?;
    let job = PreparedGroup::new(request, SignatureProfile::Bls12381Aug)?;
    let path = directory.join(format!(
        "{}.gplot",
        hex::encode(job.params().plot_id().const_bytes())
    ));
    let params = job.params().clone();
    let plot = if let Some(pool) = matching {
        CompactPlot::build_with_matching_pool(params, limits, cancelled, pool)?
    } else {
        CompactPlot::build(params, limits, cancelled)?
    };
    let info = job.publish(&path, cancelled, |_, file, memo| {
        format::write_compact(file, &plot, 0, request.meta_group, memo, cancelled)
    })?;
    Ok((path, info))
}

// Packed fragments kept for each finished member until the group is written.
pub(crate) fn retained_bytes(k: u8, group_size: u16) -> u64 {
    u64::from(group_size) * crate::GroupMember::expected_bytes(k)
}

/// Defaults for one K28/S2 group built on the CPU. The memory budget covers
/// every member's retained fragments and as many concurrent builds as fit
/// beside them and, on a RAM filesystem, beside the output file.
pub fn group_limits(group_size: u16, destination: &Path) -> PlotLimits {
    let retained = retained_bytes(28, group_size);
    let directory = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let reserved = retained + ram_output_reserve(directory, u32::from(group_size));
    let mut limits = batch_limits(u32::from(group_size));
    limits.memory_bytes = match memory::available_bytes() {
        Some(bytes) => {
            retained + memory::budget(bytes.saturating_sub(reserved), u32::from(group_size))
        }
        None => retained + WORKER_BYTES,
    };
    limits
}

/// Build the members of a K28/S2 group concurrently, each on its own cores.
/// Returns `None` when a single builder should run instead: other plot
/// sizes, unknown topology, or a budget with room for only one set of tables.
pub(crate) fn build_members(
    first: &dg_xch_pos2::params::ProofParams,
    meta_group: u8,
    group_size: u16,
    limits: PlotLimits,
    cancelled: &AtomicBool,
) -> io::Result<Option<Vec<crate::GroupMember>>> {
    use dg_xch_pos2::params::ProofParams;
    use std::sync::{Mutex, atomic::Ordering};
    check_cancelled(cancelled)?;
    let (k, strength) = (first.k(), first.strength());
    let Some(group) = first.group_id() else {
        return Ok(None);
    };
    if (k, strength) != (28, 2) || group_size < 2 {
        return Ok(None);
    }
    let required = CompactPlot::memory_required(k, limits.max_entries)?;
    let Some(budget) = limits
        .memory_bytes
        .checked_sub(retained_bytes(k, group_size))
        .filter(|budget| *budget >= required)
    else {
        return Ok(None);
    };
    let slots = (budget / WORKER_BYTES.max(required)).min(u64::from(group_size)) as usize;
    if slots < 2 {
        return Ok(None);
    }
    let available = available_threads();
    let topology = topology::detect();
    if plan(topology.nodes.clone(), available, slots, None).len() < 2 {
        return Ok(None);
    }
    // Workers stop on the caller's flag or on the first failure.
    let stop = AtomicBool::new(false);
    let finished = AtomicBool::new(false);
    let plots = Mutex::new(Vec::with_capacity(usize::from(group_size)));
    let failure = Mutex::new(None);
    let build = |index: u16, placement: &Placement, limits: PlotLimits| -> io::Result<()> {
        // Rayon threads inherit the creating thread's mask.
        let pool = |cpus: &[usize]| {
            topology::pin(cpus)?;
            rayon::ThreadPoolBuilder::new()
                .num_threads(cpus.len())
                .build()
                .map_err(Error::other)
        };
        let matching = placement.matching.as_deref().map(pool).transpose()?;
        let pool = pool(&placement.cpus)?;
        let params = ProofParams::for_group(group, index, meta_group, k, strength)?;
        let plot = pool.install(|| match &matching {
            Some(matching) => {
                CompactPlot::build_with_matching_pool(params.clone(), limits, &stop, matching)
            }
            None => CompactPlot::build(params.clone(), limits, &stop),
        })?;
        if plot.params() != &params {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "plot engine returned different group parameters",
            ));
        }
        // Pack on this worker's cores and release the 64-bit fragments.
        let member = pool.install(|| crate::GroupMember::from_plot(plot, &stop))?;
        plots
            .lock()
            .map_err(|_| Error::other("group worker panicked"))?
            .push((index, member));
        Ok(())
    };
    let fail = |error: Error| {
        stop.store(true, Ordering::Release);
        if let Ok(mut first) = failure.lock() {
            first.get_or_insert(error);
        }
    };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !finished.load(Ordering::Acquire) {
                if cancelled.load(Ordering::Relaxed) {
                    stop.store(true, Ordering::Release);
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        });
        // Plan each round for the members that remain, so a short final
        // round spreads over all the cores instead of leaving some idle.
        let mut next = 0;
        while next < group_size && !stop.load(Ordering::Acquire) {
            let wanted = slots.min(usize::from(group_size - next));
            let masks = plan(topology.nodes.clone(), available, wanted, None);
            if masks.is_empty() {
                fail(Error::other("CPU topology changed during group plotting"));
                break;
            }
            let limits = PlotLimits {
                memory_bytes: (budget / masks.len() as u64).min(WORKER_BYTES.max(required)),
                ..limits
            };
            let placements = placements(masks, &topology.siblings, available, None);
            if std::env::var_os("DGX_POS2_PROFILE").is_some() {
                eprintln!(
                    "CPU group members={next}..{} cores={:?} memory_mib_per_worker={}",
                    usize::from(next) + placements.len(),
                    placements.iter().map(|p| p.cpus.len()).collect::<Vec<_>>(),
                    limits.memory_bytes >> 20
                );
            }
            std::thread::scope(|round| {
                let workers: Vec<_> = placements
                    .iter()
                    .zip(next..)
                    .map(|(placement, index)| {
                        let (build, fail) = (&build, &fail);
                        round.spawn(move || {
                            if let Err(error) = build(index, placement, limits) {
                                fail(error);
                            }
                        })
                    })
                    .collect();
                for worker in workers {
                    if worker.join().is_err() {
                        fail(Error::other("group worker panicked"));
                    }
                }
            });
            next += placements.len() as u16;
        }
        finished.store(true, Ordering::Release);
    });
    check_cancelled(cancelled)?;
    if let Some(error) = failure
        .into_inner()
        .map_err(|_| Error::other("group worker panicked"))?
    {
        return Err(error);
    }
    let mut plots = plots
        .into_inner()
        .map_err(|_| Error::other("group worker panicked"))?;
    plots.sort_unstable_by_key(|(index, _)| *index);
    if plots.len() != usize::from(group_size) {
        return Err(Error::other("group members missing after CPU build"));
    }
    Ok(Some(plots.into_iter().map(|(_, plot)| plot).collect()))
}

/// Create independent standard K28/S2 groups from the DGX CLI or desktop.
/// Memory is a batch budget. Entry and work limits apply to each plot.
/// The callback may move the file immediately after publication.
pub fn create_batch(
    request: &PlotRequest,
    directory: &Path,
    count: u32,
    mut limits: PlotLimits,
    cancelled: &AtomicBool,
    threads_per_worker: Option<usize>,
    mut on_published: impl FnMut(u32, &Path, &PlotInfo) -> io::Result<()>,
) -> io::Result<()> {
    check_cancelled(cancelled)?;
    if count == 0
        || threads_per_worker == Some(0)
        || !directory.is_dir()
        || (request.k, request.strength, request.index) != (28, 2, 0)
    {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "CPU batches require an existing directory, positive count and thread width, k28, strength 2 and index zero",
        ));
    }
    if CompactPlot::memory_required(request.k, limits.max_entries)? > limits.memory_bytes {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "insufficient CPU batch memory for one plot",
        ));
    }
    let slots = u64::from(count).min((limits.memory_bytes / WORKER_BYTES).max(1)) as usize;
    let available = available_threads();
    let topology = topology::detect();
    let masks = plan(topology.nodes, available, slots, threads_per_worker);
    if masks.is_empty() {
        // No reliable affinity information. Keep the ordinary portable path.
        let width = available
            .min(threads_per_worker.unwrap_or(MAX_THREADS))
            .clamp(1, MAX_THREADS);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(width)
            .build()
            .map_err(Error::other)?;
        for number in 1..=count {
            let (path, info) =
                pool.install(|| plot_one(request, directory, limits, cancelled, None))?;
            on_published(number, &path, &info)?;
        }
        return Ok(());
    }
    limits.memory_bytes = (limits.memory_bytes / masks.len() as u64).min(WORKER_BYTES);
    let placements = placements(masks, &topology.siblings, available, threads_per_worker);
    eprintln!(
        "CPU batch workers={} cores={:?} matching_threads={:?} memory_mib_per_worker={}",
        placements.len(),
        placements.iter().map(|p| &p.cpus).collect::<Vec<_>>(),
        placements
            .iter()
            .map(|p| p.matching.as_ref().unwrap_or(&p.cpus).len())
            .collect::<Vec<_>>(),
        limits.memory_bytes >> 20
    );
    worker::run_batch(
        request,
        directory,
        count,
        limits,
        cancelled,
        placements,
        on_published,
    )
}

// Directory probes benefit from a second hardware thread per core. Keep
// bandwidth-heavy indexing on the primary threads. An explicit thread width
// controls all stages, and even automatic matching respects the total quota.
fn placements(
    masks: Vec<Vec<usize>>,
    siblings: &std::collections::BTreeMap<usize, usize>,
    available: usize,
    requested: Option<usize>,
) -> Vec<worker::Placement> {
    let allow_smt =
        requested.is_none() && available >= 2 * masks.iter().map(Vec::len).sum::<usize>();
    masks
        .into_iter()
        .map(|cpus| {
            let matching = if allow_smt && cpus.len() <= MAX_THREADS / 2 {
                cpus.iter()
                    .map(Some)
                    .chain(cpus.iter().map(|cpu| siblings.get(cpu)))
                    .map(|id| id.copied())
                    .collect::<Option<Vec<_>>>()
            } else {
                None
            };
            worker::Placement { cpus, matching }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn epyc() -> Vec<Vec<Vec<usize>>> {
        vec![(0..8).map(|i| (i * 4..i * 4 + 4).collect()).collect()]
    }

    fn hybrid_epyc() -> topology::Topology {
        topology::Topology {
            nodes: epyc(),
            siblings: (0..32).map(|i| (i, i + 32)).collect(),
        }
    }

    #[test]
    fn unknown_output_filesystem_reserves_one_gib_per_plot() {
        assert_eq!(ram_output_reserve(Path::new(""), 100), 100 << 30);
    }

    #[test]
    fn a_bounded_tmpfs_can_feed_a_long_batch() {
        let blocks = 110 << 18;
        let reserve = tmpfs_reserve(400 << 30, blocks, 4096);
        assert_eq!(reserve, 110 << 30);
        assert_eq!(
            hybrid_layout(hybrid_epyc(), 64, 208 << 30, 2, 8, reserve)
                .cpu
                .len(),
            3
        );
        assert_eq!(tmpfs_reserve(5 << 30, blocks, 4096), 5 << 30);
        for (n, size) in [(0, 4096), (blocks, 0), (u64::MAX, 4096)] {
            assert_eq!(tmpfs_reserve(400 << 30, n, size), 400 << 30);
        }
    }

    #[test]
    fn hybrid_workers_share_no_cores_or_siblings_with_gpu_processes() {
        let layout = hybrid_layout(hybrid_epyc(), 64, 224 << 30, 2, 8, 100 << 30);
        assert_eq!(layout.cpu.len(), 3);
        assert_eq!(layout.match_threads, 4);
        let mut used = HashSet::new();
        for worker in layout.cpu {
            assert_eq!(worker.cpus.len(), 8);
            let matching = worker.matching.unwrap();
            assert_eq!(matching.len(), 16);
            assert!(matching.into_iter().all(|id| used.insert(id)));
        }
        assert_eq!(
            layout.gpu_cpus,
            vec![
                vec![24, 25, 26, 27, 56, 57, 58, 59],
                vec![28, 29, 30, 31, 60, 61, 62, 63]
            ]
        );
        assert!(
            layout
                .gpu_cpus
                .into_iter()
                .flatten()
                .all(|id| used.insert(id))
        );
        assert_eq!(used, (0..64).collect());
    }

    #[test]
    fn hybrid_does_not_compete_with_gpu_submission_on_small_hosts() {
        let desktop = hybrid_layout(hybrid_epyc(), 6, 32 << 30, 1, 3, 0);
        assert!(desktop.cpu.is_empty());
        assert!(desktop.gpu_cpus.is_empty());
        assert_eq!(desktop.match_threads, 4);
        let mixed = hybrid_layout(hybrid_epyc(), 19, 128 << 30, 3, 3, 0);
        assert_eq!(mixed.cpu.len(), 1);
        assert_eq!(
            mixed.gpu_cpus.iter().map(Vec::len).collect::<Vec<_>>(),
            [4, 4, 3]
        );
        assert_eq!(mixed.match_threads, 0);
    }

    #[test]
    fn hybrid_reserves_output_and_gpu_ram_before_admitting_workers() {
        let layout = |mem, cap| hybrid_layout(hybrid_epyc(), 64, mem, 2, cap, 100 << 30);
        assert_eq!(layout(134 << 30, 8).cpu.len(), 2);
        assert_eq!(layout(134 << 30, 1).cpu.len(), 1);
        assert!(layout(118 << 30, 8).cpu.is_empty());
        assert!(layout(0, 8).cpu.is_empty());
        assert_eq!(
            hybrid_layout(hybrid_epyc(), 64, 224 << 30, 1, 0, 0).match_threads,
            32
        );
    }

    #[test]
    fn short_batches_keep_disjoint_gpu_matching_pools() {
        let short = hybrid_layout(hybrid_epyc(), 64, 224 << 30, 2, 0, 32 << 30);
        assert!(short.cpu.is_empty());
        assert_eq!(short.gpu_cpus.len(), 2);
        assert_eq!(short.match_threads, 4);
        let assigned: HashSet<_> = short.gpu_cpus.iter().flatten().copied().collect();
        assert_eq!(assigned.len(), 64);
        for (topology, threads) in [(hybrid_epyc(), 6), (topology::Topology::default(), 64)] {
            let limited = hybrid_layout(topology, threads, 128 << 30, 2, 0, 0);
            assert!(limited.gpu_cpus.is_empty());
            assert_eq!(limited.match_threads, 0);
        }
    }

    #[test]
    fn hybrid_honors_thread_quota_and_missing_topology() {
        let layout = hybrid_layout(hybrid_epyc(), 16, 128 << 30, 2, 8, 0);
        assert_eq!(layout.cpu.len(), 1);
        assert!(layout.cpu[0].matching.is_none());
        assert_eq!(
            layout.gpu_cpus,
            vec![vec![8, 9, 10, 11], vec![12, 13, 14, 15]]
        );
        assert_eq!(layout.match_threads, 2);
        let fallback = hybrid_layout(topology::Topology::default(), 12, 64 << 30, 1, 4, 0);
        assert!(fallback.cpu.is_empty());
        assert!(fallback.gpu_cpus.is_empty());
        assert_eq!(fallback.match_threads, 6);
        let small = hybrid_layout(hybrid_epyc(), 2, 128 << 30, 1, 8, 0);
        assert!(small.cpu.is_empty());
        assert_eq!(small.match_threads, 0);
    }

    #[test]
    fn smt_needs_available_siblings_and_never_overrides_thread_budgets() {
        let siblings = (0..32).map(|i| (i, i + 32)).collect();
        let layout = |available, width| {
            placements(
                plan(epyc(), available, 4, width),
                &siblings,
                available,
                width,
            )
        };
        let groups = layout(64, None);
        assert_eq!(groups[0].cpus, (0..8).collect::<Vec<_>>());
        let ids: HashSet<_> = groups
            .iter()
            .flat_map(|p| p.matching.as_ref().unwrap())
            .copied()
            .collect();
        assert_eq!(ids, (0..64).collect());
        assert!(layout(32, None).iter().all(|p| p.matching.is_none()));
        assert!(layout(64, Some(8)).iter().all(|p| p.matching.is_none()));
        let mut missing = siblings;
        missing.remove(&0);
        let groups = placements(plan(epyc(), 64, 4, None), &missing, 64, None);
        assert!(groups[0].matching.is_none());
        assert!(groups[1].matching.is_some());
        assert!(
            placements(plan(epyc(), 64, 1, None), &missing, 64, None)[0]
                .matching
                .is_none()
        );
    }

    #[test]
    fn automatic_worker_masks_keep_cache_siblings_together() {
        let full = plan(epyc(), 64, 8, None);
        assert_eq!(full, plan(epyc(), 64, 8, Some(8)));
        assert_eq!(plan(epyc(), 64, 8, Some(4)), epyc()[0]);
        let partial = plan(epyc(), 64, 3, None);
        assert_eq!(partial.len(), 3);
        assert!(partial.iter().all(|mask| mask.len() % 4 == 0));
        assert_eq!(partial.concat(), (0..32).collect::<Vec<_>>());
        assert_eq!(plan(epyc(), 5, 8, None), vec![vec![0, 1, 2, 3, 4]]);

        let large = vec![vec![vec![0, 1, 2, 3, 4, 5, 6, 7]]];
        assert_eq!(
            plan(large, 8, 2, Some(4)),
            vec![vec![0, 1, 2, 3], vec![4, 5, 6, 7]]
        );
    }

    #[test]
    fn explicit_width_uses_one_or_more_caches_without_smt() {
        for width in [4, 8, 16, 32] {
            let masks = plan(epyc(), 64, 8, Some(width));
            assert_eq!(masks.len(), 32 / width);
            for (i, cpus) in masks.into_iter().enumerate() {
                assert_eq!(cpus, (i * width..(i + 1) * width).collect::<Vec<_>>());
            }
        }
    }

    #[test]
    fn split_eight_core_groups_without_crossing_numa_nodes() {
        let nodes = vec![
            vec![vec![0, 2, 4, 6, 8, 10, 12, 14]],
            vec![vec![1, 3, 5, 7, 9, 11, 13, 15]],
        ];
        assert_eq!(
            plan(nodes.clone(), 16, 4, Some(4)),
            vec![
                vec![0, 2, 4, 6],
                vec![8, 10, 12, 14],
                vec![1, 3, 5, 7],
                vec![9, 11, 13, 15]
            ]
        );
        assert_eq!(
            plan(nodes, 16, 2, None),
            vec![
                vec![0, 2, 4, 6, 8, 10, 12, 14],
                vec![1, 3, 5, 7, 9, 11, 13, 15]
            ]
        );
    }

    #[test]
    fn automatic_width_expands_when_memory_or_count_limits_parallelism() {
        assert_eq!(plan(epyc(), 64, 1, None), vec![(0..32).collect::<Vec<_>>()]);
        assert_eq!(
            plan(epyc(), 64, 2, None),
            vec![(0..16).collect::<Vec<_>>(), (16..32).collect()]
        );
        assert!(plan(Vec::new(), 32, 2, None).is_empty());
    }

    #[test]
    fn uneven_cpu_masks_respect_both_limits() {
        let nodes = vec![
            vec![vec![0, 2, 4, 6, 8], vec![12, 14, 16, 18]],
            vec![vec![27, 31, 43]],
        ];
        for slots in 1..=5 {
            for quota in 1..=15 {
                let masks = plan(nodes.clone(), quota, slots, None);
                assert!(!masks.is_empty() && masks.len() <= slots);
                let mut used = HashSet::new();
                for cpus in masks {
                    assert!(!cpus.is_empty());
                    let node = cpus[0] % 2;
                    assert!(cpus.into_iter().all(|id| id % 2 == node && used.insert(id)));
                }
                assert!(used.len() <= quota);
            }
        }
    }
}
