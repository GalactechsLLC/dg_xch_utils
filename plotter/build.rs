use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=cuda/c30_plot.cu");
    println!("cargo:rerun-if-changed=cuda/c30_memory.hpp");
    println!("cargo:rerun-if-changed=../proof_of_space/pos1/src/gigahorse_gpu/kernel.inc");
    println!("cargo:rerun-if-env-changed=CUDACXX");
    if env::var_os("CARGO_FEATURE_CUDA").is_none() {
        return;
    }
    let compiler = env::var_os("CUDACXX")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            for path in ["/opt/cuda/bin/nvcc", "/usr/local/cuda/bin/nvcc"] {
                if std::path::Path::new(path).exists() {
                    return PathBuf::from(path);
                }
            }
            PathBuf::from("nvcc")
        });
    // A 5090 can execute native sm_120 code even when its driver cannot JIT
    // the PTX version produced by a newer toolkit. Keep the 8.6 fallback.
    let supports_sm120 = Command::new(&compiler)
        .arg("--list-gpu-code")
        .output()
        .is_ok_and(|output| {
            output.status.success()
                && String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .any(|arch| arch.trim() == "sm_120")
        });
    for level in 29..=33 {
        let output =
            PathBuf::from(env::var_os("OUT_DIR").unwrap()).join(format!("dgx-c{level}-cuda"));
        let mut command = Command::new(&compiler);
        command.args([
            "-O3",
            "-std=c++17",
            "-gencode=arch=compute_86,code=[sm_86,compute_86]",
        ]);
        if supports_sm120 {
            command.arg("-gencode=arch=compute_120,code=sm_120");
        }
        if let Some(root) = compiler.parent().and_then(|path| path.parent()) {
            for suffix in ["include/cccl", "targets/x86_64-linux/include/cccl"] {
                let include = root.join(suffix);
                if include.is_dir() {
                    command.arg("-I").arg(include);
                }
            }
        }
        command.arg(format!("-DDGX_GH_LEVEL={level}"));
        let result = command
            .arg("cuda/c30_plot.cu")
            .arg("-o")
            .arg(&output)
            .output()
            .expect("the C30 CUDA plotter requires nvcc; set CUDACXX to its absolute path");
        assert!(
            result.status.success(),
            "C30 CUDA compilation failed: {}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        println!(
            "cargo:rustc-env=DGX_C{level}_EMBEDDED_HELPER={}",
            output.display()
        );
    }
}
