//! NUMA nodes (split by package), last-level caches, and one allowed CPU per core.
use std::{collections::BTreeMap, io};

#[cfg(target_os = "linux")]
use rustix::thread::{CpuSet, sched_getaffinity, sched_setaffinity};
#[cfg(target_os = "linux")]
use std::{fs, path::Path};

#[derive(Default, Debug, PartialEq, Eq)]
pub(super) struct Topology {
    pub nodes: Vec<Vec<Vec<usize>>>,
    pub siblings: BTreeMap<usize, usize>,
}

/// Fall back to a single unpinned worker if the topology is unavailable.
pub(super) fn detect() -> Topology {
    #[cfg(target_os = "linux")]
    if let Ok(allowed) = sched_getaffinity(None) {
        return discover(Path::new("/sys/devices/system/cpu"), &allowed).unwrap_or_default();
    }
    Topology::default()
}

// Linux writes sorted lists, e.g. "0-3,32-35". The first CPU identifies
// the whole set even if the caller may only use a later sibling.
#[cfg(target_os = "linux")]
fn first_cpu(path: &Path, cpu: usize) -> Option<usize> {
    let list = fs::read_to_string(path).ok()?;
    let mut first = None;
    for range in list.trim().split(',') {
        let (lo, hi) = range.split_once('-').unwrap_or((range, range));
        let span = lo.parse::<usize>().ok()?..=hi.parse::<usize>().ok()?;
        first.get_or_insert(*span.start());
        if span.contains(&cpu) {
            return first;
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn last_cache(dir: &Path, cpu: usize) -> Option<usize> {
    let mut highest = 0;
    let mut cache = None;
    for entry in fs::read_dir(dir.join("cache")).ok()? {
        let entry = entry.ok()?;
        if !entry.file_name().to_str()?.starts_with("index") {
            continue;
        }
        let index = entry.path();
        let level = fs::read_to_string(index.join("level"))
            .ok()?
            .trim()
            .parse::<u32>()
            .ok()?;
        if level > highest
            && matches!(
                fs::read_to_string(index.join("type")).ok()?.trim(),
                "Data" | "Unified"
            )
        {
            highest = level;
            cache = first_cpu(&index.join("shared_cpu_list"), cpu);
        }
    }
    cache
}

#[cfg(target_os = "linux")]
fn discover(root: &Path, allowed: &CpuSet) -> Option<Topology> {
    let mut nodes = BTreeMap::<_, BTreeMap<usize, Vec<usize>>>::new();
    let mut cores = BTreeMap::new();
    let mut siblings = BTreeMap::new();
    for cpu in (0..CpuSet::MAX_CPU).filter(|&id| allowed.is_set(id)) {
        let dir = root.join(format!("cpu{cpu}"));
        let topology = dir.join("topology");
        let core = first_cpu(&topology.join("thread_siblings_list"), cpu)?;
        if let Some(&primary) = cores.get(&core) {
            // Only record siblings that are actually in our permitted mask.
            siblings.entry(primary).or_insert(cpu);
            continue;
        }
        cores.insert(core, cpu);
        let package = fs::read_to_string(topology.join("physical_package_id"))
            .ok()?
            .trim()
            .parse::<i32>()
            .ok()?;
        // Kernels without NUMA support still expose package boundaries.
        let mut node = None;
        for entry in fs::read_dir(&dir).ok()? {
            if let Some(id) = entry.ok()?.file_name().to_str()?.strip_prefix("node") {
                node = Some(id.parse::<usize>().ok()?);
                break;
            }
        }
        nodes
            .entry((node, package))
            .or_default()
            .entry(last_cache(&dir, cpu)?)
            .or_default()
            .push(cpu);
    }
    Some(Topology {
        nodes: nodes
            .into_values()
            .map(|caches| caches.into_values().collect())
            .collect(),
        siblings,
    })
}

/// Apply before starting Rayon so that every worker thread inherits the mask.
#[cfg(target_os = "linux")]
pub(super) fn pin(cpus: &[usize]) -> io::Result<()> {
    let allowed = sched_getaffinity(None)?;
    let mut mask = CpuSet::new();
    for &cpu in cpus {
        if cpu >= CpuSet::MAX_CPU || !allowed.is_set(cpu) || mask.is_set(cpu) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid worker CPU",
            ));
        }
        mask.set(cpu);
    }
    if cpus.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "empty worker CPU set",
        ));
    }
    sched_setaffinity(None, &mask)?;
    // Linux can silently narrow the request if the cpuset changed.
    if sched_getaffinity(None)? != mask {
        return Err(io::Error::other(
            "worker CPU affinity changed during startup",
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub(super) fn pin(_cpus: &[usize]) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn groups_permitted_cores_by_node_package_and_last_cache() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let mut allowed = CpuSet::new();
        for (cpu, siblings, package, node, cache) in [
            (1, "1,9", 0, 0, "0-1,8-9"),
            (2, "2,10", 0, 0, "2-3,10-11"),
            (3, "3,11", 0, 1, "2-3,10-11"),
            (4, "4,12", 1, 1, "4-5,12-13"),
            (8, "0,8", 0, 0, "0-1,8-9"),
            (9, "1,9", 0, 0, "0-1,8-9"),
        ] {
            allowed.set(cpu);
            let dir = root.path().join(format!("cpu{cpu}"));
            let topology = dir.join("topology");
            fs::create_dir_all(&topology)?;
            fs::create_dir(dir.join(format!("node{node}")))?;
            fs::write(topology.join("thread_siblings_list"), siblings)?;
            fs::write(topology.join("physical_package_id"), package.to_string())?;
            for (index, level, list) in [(0, "3", cache), (1, "2", siblings)] {
                let path = dir.join(format!("cache/index{index}"));
                fs::create_dir_all(&path)?;
                fs::write(path.join("level"), level)?;
                fs::write(path.join("type"), "Unified")?;
                fs::write(path.join("shared_cpu_list"), list)?;
            }
        }
        assert_eq!(
            discover(root.path(), &allowed),
            Some(Topology {
                nodes: vec![vec![vec![1, 8], vec![2]], vec![vec![3]], vec![vec![4]]],
                siblings: BTreeMap::from([(1, 9)])
            })
        );
        allowed.set(5);
        assert_eq!(discover(root.path(), &allowed), None);
        Ok(())
    }

    #[test]
    fn pin_rejects_bad_masks_without_changing_affinity() -> io::Result<()> {
        let allowed = sched_getaffinity(None)?;
        let cpu = (0..CpuSet::MAX_CPU).find(|&id| allowed.is_set(id)).unwrap();
        for cpus in [&[][..], &[cpu, cpu], &[CpuSet::MAX_CPU]] {
            assert_eq!(pin(cpus).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        }
        assert_eq!(sched_getaffinity(None)?, allowed);
        Ok(())
    }
}
