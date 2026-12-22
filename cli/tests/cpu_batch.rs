#![cfg(target_os = "linux")]

use std::process::{Command, Stdio};

fn plotter(dir: &std::path::Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_dgx"));
    cmd.env_clear()
        .env("DGX_CONFIG_DIR", dir)
        .env("TOKIO_WORKER_THREADS", "1")
        .arg("plotter");
    cmd
}

fn farmer_key() -> String {
    let key = blst::min_pk::SecretKey::key_gen_v3(&[7; 32], &[]).unwrap();
    hex::encode(key.sk_to_pk().to_bytes())
}

fn batch_error(device: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    // Admit two workers where possible. The work limit fails before table allocation.
    let output = plotter(dir.path())
        .args(["create", "--backend", "cpu", "--count", "3"])
        .args(["--device", device])
        .args(["--cpu-threads-per-worker", "1", "--memory-mib", "24576"])
        .args(["--max-entries", "310000000", "--max-work", "1"])
        .arg("--farmer-key")
        .arg(farmer_key())
        .arg("--contract")
        .arg("08".repeat(32))
        .arg("--output")
        .arg(dir.path())
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{error}");
    assert!(output.stdout.is_empty());
    assert!(dir.path().read_dir().unwrap().next().is_none());
    error.into_owned()
}

#[test]
fn cpu_batch_rejects_gpu_device_before_starting_workers() {
    let error = batch_error("1");
    assert!(
        error.contains("--device requires --backend vulkan"),
        "{error}"
    );
    assert!(!error.contains("CPU batch workers="), "{error}");
}

#[test]
fn cpu_batch_propagates_worker_failure_without_publishing() {
    let error = batch_error("0");
    assert!(error.contains("work budget"), "{error}");
    // Hosts without readable topology use the serial fallback.
    if error.contains("CPU batch workers=") {
        assert!(error.contains("CPU worker "), "{error}");
    }
}

#[test]
fn cpu_worker_exits_without_plotting_when_parent_closes_input() {
    let dir = tempfile::tempdir().unwrap();
    // CPU zero may be outside this process's cpuset.
    let status = std::fs::read_to_string("/proc/thread-self/status").unwrap();
    let cpus = status
        .lines()
        .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))
        .unwrap();
    let cpu = cpus.trim().split(['-', ',']).next().unwrap();
    let output = plotter(dir.path())
        .args(["cpu-worker", "--cpus", cpu])
        .arg(farmer_key())
        .arg("08".repeat(32))
        .args(["0", "12884901888", "310000000", "1"])
        .arg(dir.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
    assert!(dir.path().read_dir().unwrap().next().is_none());
}
