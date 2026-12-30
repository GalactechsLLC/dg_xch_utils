use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=cuda/c30_plot.cu");
    println!("cargo:rerun-if-changed=cuda/c30_memory.hpp");
    println!("cargo:rerun-if-changed=../proof_of_space/pos1/src/gigahorse_gpu/kernel.inc");
    println!("cargo:rerun-if-env-changed=CUDACXX");
    bundle_plotter_cuda();
    if env::var_os("CARGO_FEATURE_CUDA").is_none() {
        return;
    }
    println!("cargo:rerun-if-env-changed=DGX_PREBUILT_GH3_CUDA");
    // A cross-compiled build cannot run nvcc for its target. It takes the five helpers,
    // built on that target, from the directory this names.
    if let Some(directory) = env::var_os("DGX_PREBUILT_GH3_CUDA").filter(|value| !value.is_empty())
    {
        let directory = PathBuf::from(directory)
            .canonicalize()
            .expect("DGX_PREBUILT_GH3_CUDA must name an existing directory");
        println!("cargo:rerun-if-changed={}", directory.display());
        let suffix = if env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "windows") {
            ".exe"
        } else {
            ""
        };
        for level in 29..=33 {
            let helper = directory.join(format!("dgx-c{level}-cuda{suffix}"));
            assert!(
                helper.is_file(),
                "DGX_PREBUILT_GH3_CUDA is missing {}",
                helper.display()
            );
            println!(
                "cargo:rustc-env=DGX_C{level}_EMBEDDED_HELPER={}",
                helper.display()
            );
        }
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

/// Records the prebuilt PoS2 CUDA helpers named by `DGX_BUNDLED_PLOTTER_CUDA` so that
/// `cuda_helper` can carry them. Without the variable the generated list is empty.
fn bundle_plotter_cuda() {
    println!("cargo:rerun-if-env-changed=DGX_BUNDLED_PLOTTER_CUDA");
    let mut entries = Vec::new();
    // FNV-1a over names and contents names the unpack directory, so a new build never
    // reuses another build's files.
    let mut id = 0xcbf2_9ce4_8422_2325_u64;
    let mut mix = |bytes: &[u8]| {
        for byte in bytes {
            id = (id ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    if let Some(directory) =
        env::var_os("DGX_BUNDLED_PLOTTER_CUDA").filter(|value| !value.is_empty())
    {
        let directory = PathBuf::from(directory)
            .canonicalize()
            .expect("DGX_BUNDLED_PLOTTER_CUDA must name an existing directory");
        println!("cargo:rerun-if-changed={}", directory.display());
        let mut paths: Vec<PathBuf> = std::fs::read_dir(&directory)
            .expect("cannot list DGX_BUNDLED_PLOTTER_CUDA")
            .map(|entry| entry.expect("cannot list DGX_BUNDLED_PLOTTER_CUDA").path())
            .filter(|path| {
                path.is_file()
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with("dg_xch_plotter_cuda"))
            })
            .collect();
        paths.sort();
        let launcher = if env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "windows") {
            "dg_xch_plotter_cuda.exe"
        } else {
            "dg_xch_plotter_cuda"
        };
        assert!(
            paths
                .iter()
                .any(|path| path.file_name().is_some_and(|name| name == launcher)),
            "DGX_BUNDLED_PLOTTER_CUDA must contain {launcher}"
        );
        for path in paths {
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            mix(name.as_bytes());
            mix(&std::fs::read(&path).expect("cannot read a bundled CUDA helper"));
            entries.push(format!(
                "({name:?}, include_bytes!({:?}) as &[u8])",
                path.display().to_string()
            ));
        }
    }
    let generated = format!(
        "const BUNDLE_ID: u64 = {id};\nstatic FILES: &[(&str, &[u8])] = &[{}];\n",
        entries.join(", ")
    );
    std::fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("bundled_cuda.rs"),
        generated,
    )
    .expect("cannot write bundled_cuda.rs");
}
