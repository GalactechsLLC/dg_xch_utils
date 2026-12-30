use std::env;
use std::path::PathBuf;
use std::process::Command;

const CUB_HELP: &str = "CUB needs a CUDA toolkit with nvcc, CUB headers, a C++17 host compiler and the static CUDA runtime. Set CUDA_TOOLKIT_PATH to the toolkit root or pass --no-default-features after the cargo oxide separator (--) for the Rust sorter.";

fn nvcc_name() -> &'static str {
    if cfg!(windows) { "nvcc.exe" } else { "nvcc" }
}

fn toolkit_root() -> PathBuf {
    for key in ["CUDA_TOOLKIT_PATH", "CUDA_HOME", "CUDA_PATH"] {
        println!("cargo:rerun-if-env-changed={key}");
        if let Some(root) = env::var_os(key).filter(|s| !s.is_empty()) {
            return PathBuf::from(root);
        }
    }
    println!("cargo:rerun-if-env-changed=PATH");
    let path = env::var_os("PATH").unwrap_or_default();
    env::split_paths(&path)
        .filter_map(|dir| dir.join(nvcc_name()).canonicalize().ok())
        .filter_map(|nvcc| nvcc.parent()?.parent().map(PathBuf::from))
        .chain([PathBuf::from("/usr/local/cuda"), PathBuf::from("/opt/cuda")])
        .find(|root| root.join("bin").join(nvcc_name()).is_file())
        .expect(CUB_HELP)
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if env::var_os("CARGO_FEATURE_CUB").is_none() {
        return;
    }
    println!("cargo:rerun-if-changed=src/cub_sort.cu");
    println!("cargo:rerun-if-env-changed=CUDA_OXIDE_TARGET");
    let toolkit = toolkit_root();
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let compiler = toolkit.join("bin").join(nvcc_name());
    let mut nvcc = Command::new(&compiler);
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    let windows = env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "windows");
    let target = toolkit.join(format!("targets/{arch}-linux"));
    for root in [&toolkit, &target] {
        let cccl = root.join("include/cccl");
        if cccl.is_dir() {
            nvcc.arg("-I").arg(cccl);
        }
    }
    if let Ok(arch) = env::var("CUDA_OXIDE_TARGET") {
        nvcc.arg(format!("-arch={arch}"));
    }
    // MSVC names a static library dgx_cub.lib and links its C++ runtime by a compiler flag;
    // /MT matches the static runtime Rust links on this target.
    let (library, host_flags) = if windows {
        ("dgx_cub.lib", "-Xcompiler=/EHsc,/MT")
    } else {
        ("libdgx_cub.a", "-Xcompiler=-fPIC")
    };
    let compiled = nvcc
        .args(["--lib", "-std=c++17", "-O3", host_flags])
        .arg("src/cub_sort.cu")
        .arg("-o")
        .arg(out.join(library))
        .status()
        .unwrap_or_else(|e| panic!("Could not run {} ({e}). {CUB_HELP}", compiler.display()));
    assert!(compiled.success(), "CUB compilation failed. {CUB_HELP}");
    println!("cargo:rustc-link-search=native={}", out.display());
    for dir in [
        toolkit.join("lib64"),
        toolkit.join("lib"),
        toolkit.join("lib/x64"),
        target.join("lib"),
    ] {
        println!("cargo:rustc-link-search=native={}", dir.display());
    }
    println!("cargo:rustc-link-lib=static=dgx_cub");
    println!("cargo:rustc-link-lib=static=cudart_static");
    if !windows {
        println!("cargo:rustc-link-lib=stdc++");
    }
}
