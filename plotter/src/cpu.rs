//! CPU batches use a fixed set of local processes. Each owns its Rayon pool
//! and first-touches its tables on the CPUs assigned to it.
mod memory;
mod topology;
mod worker;

pub use memory::batch_limits;
pub use worker::Worker;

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
    let mut available = std::thread::available_parallelism().map_or(1, usize::from);
    if let Some(limit) = std::env::var("RAYON_NUM_THREADS")
        .ok()
        .and_then(|s| s.parse::<std::num::NonZeroUsize>().ok())
    {
        available = available.min(limit.get());
    }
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
