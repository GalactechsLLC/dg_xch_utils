# dg_xch_plotter_cuda

Optional NVIDIA PoS2 backend. Kernels and host orchestration are Rust, using pinned cuda-oxide revision `b9847e9515ed3a23096f22567d3eaf0a6e3e440c`.

## Install and connect

Install the application from the repository root:

```sh
cargo install --path cli --locked
dgx init
```

The CUDA helper needs a separate compiler step to compile its GPU kernels. Install the NVIDIA driver, CUDA toolkit, and the pinned [cuda-oxide toolchain](https://github.com/NVlabs/cuda-oxide/tree/b9847e9515ed3a23096f22567d3eaf0a6e3e440c), including its LLVM/Clang prerequisites.

From `plotter/cuda`:

```sh
CUDA_TOOLKIT_PATH=/path/to/cuda cargo oxide build --arch sm_86 -- --release
```

This directory pins `nightly-2026-08-28`. Choose your card's architecture (`sm_86` for the RTX A4000 or `sm_120` for the RTX 5090). Place the resulting `dg_xch_plotter_cuda` executable in your Cargo bin directory, then launch `dgx gui` and select its absolute path in Settings. The desktop does not download helpers or search for them automatically.

For the farmer, set `backend: cuda`, the CUDA device ordinal, and the same absolute `cuda_helper` path. No private farming keys are passed to the helper.

## Standard Chia plots

Use BLS keys for Chia. For one standard grouped PoS2 file, pass `--output group.gplot` and leave `--count` at one. For a single plot on a chain using earlier PoS2 rules, use `--output single.plot`.

**CUDA batches always write standard `.gplot` files.** Use `--count` above one with an existing output directory, BLS keys, k28, strength 2 and index zero. Each file gets a fresh identity. This example reads the farmer public key and pool contract hash as hex strings.

```sh
dg_xch_plotter_cuda --k 28 --strength 2 --count 11 --output "$PLOT_DIRECTORY" \
  --farmer-key "$FARMER_PUBLIC_KEY" --contract "$POOL_CONTRACT_HASH" \
  --memory-mib 12288 --max-entries 310000000 --max-work 10000000000
```

## Experimental DGXP v1 compression

[DGXP v1](../README.md#dgxp-v1-compression) is opt-in. Use `--output group.dgplot` with `--count 1` and index zero. Leave `--full-gpu-tables` off. Add `--group-members N` to store multiple members in one file. The helper processes one member at a time. Use a compatible DGX farmer or export to standard `.gplot` for Chia tools.

## Falcon development chains

The PoS2 writers for `.gplot`, `.dgplot` and `.plot` support BLS and Falcon. **Chia does not yet support Falcon.** On a [Falcon development chain](../README.md#falcon-development-chains), use `--falcon` with `--count 1` and supply the public plot key ID as `--farmer-key`. Supply the public pool key ID as `--pool-key` or use `--contract`.

## Pipeline and limits

At k28 strength 2, the full-resident path performs generation, radix sorting, matching, filtering, and output packing on the GPU. For single-member `.gplot` files, CUDA also compresses the regions and compacts them in order. The CPU writes the Rice directory and publishes the file. If the encoding buffers exceed the memory budget or a region outgrows its slot, the streaming writer compresses the sorted fragments on the CPU. A reusable 1 GiB pinned host buffer lets the next plot in a batch start while the previous file is written and synced.

For k28 DGXP at strengths 2–4, the CUDA path finds rectangle candidates, removes the selected fragments and counts the remaining labels. Strength 2 also looks for six-edge cycles within a fixed work and memory budget. The CPU selects disjoint patterns and builds the three-level guide. The GPU then computes the weighted suffix intervals in batches of up to 4,194,304 fragments. The CPU range-encodes the result and writes the directory. Allow a 12 GiB managed memory budget plus driver and process overhead. The budget covers host and device buffers, including 24 bytes of host data per residual fragment (about 6 GiB for 2²⁸ fragments).

Use `--max-work 20000000000` for strength 3 or `--max-work 40000000000` for strength 4. Later tables use additional matching passes. Keep `--count 1` for these strengths. See [cold reads and spinning disks](../README.md#cold-reads-and-spinning-disks) for the farm replay.

For comparisons, `DGX_CUDA_WARP_MATCH=0` selects the previous matcher and `DGX_CUDA_GROUP_PACK=0` disables GPU encoding and the pinned batch buffer. If GPU encoding is disabled, lacks memory or cannot represent a member, DGXP can encode compact fragments on the CPU. A member with more than 2,048 residual fragments in a bundle uses individual regions. Set `DGX_POS2_PROFILE=1` to report CUDA phase timings. Batch elapsed times are cumulative and include file publication.

The standard path needs roughly 10.2 GiB of managed VRAM plus driver overhead; allow a 12 GiB managed budget. Smaller budgets or other parameters use resident matching or GPU hashing with host work. Errors after execution starts do not retry on CPU.

The device probe checks a GPU hash against the CPU result before selection. It is not a benchmark. Proof recovery uses bounded work and independently verifies results. Cancellation waits for the current dispatch; it is not GPU preemption.

The helper is separate so ordinary CPU/ARM builds do not need CUDA or nightly Rust. CUDA-oxide support on ARM has not been established here.

## Validation

On an idle Linux GPU host, run the RAM-backed comparison from this directory with Python 3 and `findmnt`. Supply the paths to the two CUDA executables. Each tool runs twice, with one warmup per run. The script retains the files until each run ends and removes its temporary directory afterward.

```sh
python3 bench_ram.py /path/to/dg_xch_plotter_cuda /path/to/xchplot2 --plots 60
```

The script checks each standard file's header and reports mean file size. To measure DGXP space savings, [compare the same group in both formats](../README.md#dgxp-v1-compression).

This uses GPU 0, disposable BLS identities, k28 strength 2 and `/dev/shm`. Allow 62 GiB of free tmpfs space for 60 measured plots and enough additional RAM for the plotters. The script reports elapsed time between completed plots and total process time separately. It rejects comparisons when either process incurs physical block I/O or the host swaps pages.

An earlier RTX A4000 k28 strength-2 creation benchmark had a 9.23-second median including durable writes. All three files matched the pinned Chia reference byte-for-byte. Those timings predate DGXP v1.

The ignored hardware tests cover hashing, table generation, radix sorting, packing, and proof recovery. Run them individually on an idle GPU and monitor temperatures. See the [parent package](../README.md#validation-and-benchmarks) for the shared validation scope.

To check DGXP v1 byte parity, start with a standard k28 strength-2 `.gplot`. Create a CPU reference with `dgx plotter transcode original.gplot cpu.dgplot`. The following test reconstructs the same group from its metadata and fails if any member falls back to CPU interval computation. Use a new output path and change the architecture and device ordinal for your card.

```sh
DGX_POS2_BENCHMARK_DEVICE=0 \
  DGX_POS2_BENCHMARK_INPUT="$PWD/original.gplot" \
  DGX_POS2_BENCHMARK_OUTPUT="$PWD/cuda.dgplot" \
  CUDA_TOOLKIT_PATH=/path/to/cuda cargo oxide test --arch sm_86 -- \
    --release --locked -- --ignored dgxp::tests::k28_dgxp_group_plotting
cmp cpu.dgplot cuda.dgplot
```

[Plotter](../README.md) · [Farmer](../../farmer/README.md)
