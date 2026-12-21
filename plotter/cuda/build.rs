use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if env::var_os("CARGO_FEATURE_CUB").is_none() {
        return;
    }
    println!("cargo:rerun-if-changed=src/cub_sort.cu");
    println!("cargo:rerun-if-env-changed=CUDA_TOOLKIT_PATH");
    println!("cargo:rerun-if-env-changed=CUDA_OXIDE_TARGET");
    let toolkit = PathBuf::from(
        env::var_os("CUDA_TOOLKIT_PATH").expect("set CUDA_TOOLKIT_PATH for the cub feature"),
    );
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let mut nvcc = Command::new(toolkit.join("bin/nvcc"));
    if let Ok(arch) = env::var("CUDA_OXIDE_TARGET") {
        nvcc.arg(format!("-arch={arch}"));
    }
    let compiled = nvcc
        .args(["--lib", "-std=c++17", "-O3", "-Xcompiler=-fPIC"])
        .arg("src/cub_sort.cu")
        .arg("-o")
        .arg(out.join("libdgx_cub.a"))
        .status()
        .expect("could not start nvcc");
    assert!(
        compiled.success(),
        "nvcc failed to build the CUB radix sorter"
    );
    println!("cargo:rustc-link-search=native={}", out.display());
    for dir in ["lib64", "lib"] {
        println!(
            "cargo:rustc-link-search=native={}",
            toolkit.join(dir).display()
        );
    }
    println!("cargo:rustc-link-lib=static=dgx_cub");
    println!("cargo:rustc-link-lib=static=cudart_static");
    println!("cargo:rustc-link-lib=stdc++");
}
