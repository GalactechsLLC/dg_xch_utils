//! Managed batch memory, independent of the per-plot entry and work budgets.
use super::WORKER_BYTES;
use dg_xch_pos2::plotting::PlotLimits;

/// Leave headroom for the OS, other applications and unmanaged allocations.
fn budget(available: u64, count: u32) -> u64 {
    let usable = available.saturating_sub((available / 5).max(2 << 30));
    let full_workers = (usable / WORKER_BYTES).min(u64::from(count));
    if full_workers > 0 {
        full_workers * WORKER_BYTES
    } else {
        usable.min(WORKER_BYTES)
    }
}

#[cfg(target_os = "linux")]
fn available_bytes() -> Option<u64> {
    use std::{fs, path::Path};
    let info = fs::read_to_string("/proc/meminfo").ok()?;
    let mut available = info
        .lines()
        .find_map(|l| l.strip_prefix("MemAvailable:"))?
        .split_whitespace()
        .next()?
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)?;
    // The kernel's MemAvailable describes the host even when a service
    // runs under a much lower memory.max. Honor ancestor limits as well.
    let cgroups = fs::read_to_string("/proc/self/cgroup").ok()?;
    if let Some(group) = cgroups.lines().find_map(|l| l.strip_prefix("0::/")) {
        let root = Path::new("/sys/fs/cgroup");
        let mut dir = root.join(group);
        if !dir.is_dir() {
            dir = root.to_owned();
        }
        while dir.starts_with(root) {
            let read = |name: &str| {
                fs::read_to_string(dir.join(name))
                    .ok()?
                    .trim()
                    .parse::<u64>()
                    .ok()
            };
            if let (Some(limit), Some(used)) = (read("memory.max"), read("memory.current")) {
                available = available.min(limit.saturating_sub(used));
            }
            if !dir.pop() {
                break;
            }
        }
    }
    Some(available)
}

/// Defaults for K28/S2 batch creation. The caller may provide smaller limits.
pub fn batch_limits(count: u32) -> PlotLimits {
    #[cfg(target_os = "linux")]
    let available = available_bytes();
    #[cfg(not(target_os = "linux"))]
    let available: Option<u64> = None;
    PlotLimits {
        memory_bytes: available.map_or(WORKER_BYTES, |bytes| budget(bytes, count)),
        max_entries: 310_000_000,
        max_work: 10_000_000_000,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_unmanaged_memory_and_limit_by_count() {
        assert_eq!(budget(120 << 30, 12), 8 * WORKER_BYTES);
        assert_eq!(budget(128 << 30, 2), 2 * WORKER_BYTES);
        assert_eq!(budget(16 << 30, 8), WORKER_BYTES);
        assert!(budget(8 << 30, 8) < 8 << 30);
        assert_eq!(budget(1 << 30, 1), 0);
    }
}
