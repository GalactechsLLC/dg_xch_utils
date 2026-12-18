# dg_xch_plotter_cuda

Optional NVIDIA PoS2 backend. Kernels and host orchestration are Rust, using pinned cuda-oxide revision `b9847e9515ed3a23096f22567d3eaf0a6e3e440c`.

## Install and connect

Install the application from the repository root:

```sh
cargo install --path cli --locked
dgx init
```

The CUDA helper needs a separate compiler step; ordinary Cargo installation alone does not compile its GPU kernels. Install the NVIDIA driver, CUDA toolkit, and the pinned [cuda-oxide toolchain](https://github.com/NVlabs/cuda-oxide/tree/b9847e9515ed3a23096f22567d3eaf0a6e3e440c), including its LLVM/Clang prerequisites.

From `plotter/cuda`:

```sh
CUDA_TOOLKIT_PATH=/path/to/cuda cargo oxide build --arch sm_86 -- --release
```

This directory pins `nightly-2026-08-28`. Choose your card's architecture; `sm_86` is for the RTX A4000. Place the resulting `dg_xch_plotter_cuda` executable in your Cargo bin directory, then launch `dgx gui` and select its absolute path in Settings. The desktop does not download helpers or search for them automatically.

For the farmer, set `backend: cuda`, the CUDA device ordinal, and the same absolute `cuda_helper` path. No private farming keys are passed to the helper.

## Pipeline and limits

At k28 strength 2, the full-resident path performs generation, radix sorting, matching, filtering, and output packing on the GPU. For single-member `.gplot` files, CUDA also compresses the regions and compacts them in order. The CPU writes the Rice directory and publishes the file. If the encoding buffers exceed the memory budget or a region outgrows its slot, the streaming writer compresses the sorted fragments on the CPU.

Use `--count` above one with the CUDA helper to create independent BLS plots in an existing directory. Each file gets a fresh identity and member index zero. A reusable 1 GiB pinned host buffer lets the next plot start while the previous file is written and synced. The example assumes the farmer public key and pool contract hash are available as hex strings.

```sh
dg_xch_plotter_cuda --k 28 --strength 2 --count 11 --output "$PLOT_DIRECTORY" \
  --farmer-key "$FARMER_PUBLIC_KEY" --contract "$POOL_CONTRACT_HASH" \
  --memory-mib 12288 --max-entries 310000000 --max-work 10000000000
```

The default batch format remains `.gplot`. A `.dgplot` output path selects DGXP v1. The GPU constructs the fragments and the CPU writes each member using exact rectangles and a three-level guide. For one multi-member file, use a `.dgplot` path with `--layered --group-members N`.

The standalone helper also supports test layouts with `DGXT` headers. Select them explicitly with `--packed` (Golomb), `--dense`, `--indexed`, `--ranked` or `--rectangles`.

For comparisons, `DGX_CUDA_WARP_MATCH=0` selects the previous matcher and `DGX_CUDA_GROUP_PACK=0` disables GPU encoding and the pinned batch buffer. Host encoding of `.dgplot` downloads the compact fragments, about 2 GiB at k28. Batch elapsed times are cumulative and include file publication.

The standard path needs roughly 10.2 GiB of managed VRAM plus driver overhead; allow a 12 GiB managed budget. Smaller budgets or other parameters use resident matching or GPU hashing with host work. Errors after execution starts do not retry on CPU.

The device probe checks a GPU hash against the CPU result before selection. It is not a benchmark. Proof recovery uses bounded work and independently verifies results. Cancellation waits for the current dispatch; it is not GPU preemption.

The helper is separate so ordinary CPU/ARM builds do not need CUDA or nightly Rust. CUDA-oxide support on ARM has not been established here.

## Validation

On an idle Linux GPU host, run the RAM-backed comparison from this directory with Python 3 and `findmnt`. Supply the paths to the two CUDA executables. Each tool runs twice, with one warmup per run. The script retains the files until each run ends and removes its temporary directory afterward.

```sh
python3 bench_ram.py /path/to/dg_xch_plotter_cuda /path/to/xchplot2 --plots 60
```

Add `--packed --dense` to include the Golomb and dense test layouts. The script checks each file's header and reports mean file size. For exact space savings, use the [same-identity comparison](../README.md#experimental-packed-plots).

This uses GPU 0, disposable BLS identities, k28 strength 2 and `/dev/shm`. Allow 62 GiB of free tmpfs space for 60 measured plots and enough additional RAM for the plotters. The script reports elapsed time between completed plots and total process time separately. It rejects comparisons when either process incurs physical block I/O or the host swaps pages.

Sequential RTX A4000 k28 strength-2 runs had a 9.23-second median including durable writes. All three files matched the pinned Chia reference byte-for-byte. This does not compare with Chia's GPU plotter or establish every strength/device combination.

The ignored hardware tests cover hashing, table generation, radix sorting, packing, and proof recovery. Run them individually on an idle GPU and monitor temperatures. See the [parent package](../README.md#validation-and-benchmarks) for the shared validation scope.

[Plotter](../README.md) · [Farmer](../../farmer/README.md)
