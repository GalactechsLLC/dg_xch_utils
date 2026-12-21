# dg_xch_plotter_cuda

Optional NVIDIA PoS2 backend. The default kernels and host orchestration are Rust, using pinned cuda-oxide revision `b9847e9515ed3a23096f22567d3eaf0a6e3e440c`.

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

### Optional CUB sorting on Linux

The default build uses the Rust sorter. To use the CUDA Toolkit's CUB radix sort on full or split k28 strength-2 tables, build with the `cub` feature. This adds a small CUDA C++ translation unit and requires `nvcc`, the CUB headers, a compatible C++17 host compiler and the static CUDA runtime under `CUDA_TOOLKIT_PATH`.

```sh
export CUDA_TOOLKIT_PATH=/path/to/cuda
cargo oxide build --arch sm_89 -- --release --locked --features cub
```

Full tables can borrow the idle match index for the T1 and T2 row sorts and the final T3 fragment sort when emitting packed fragments. Split tables use the two halves of one allocation for packed T0 and T3. For T1 and T2 the Rust sorter partitions rows by the high four bits, then CUB sorts the remaining digits in each partition using existing workspace. If a CUB workspace query exceeds the available space, the Rust sorter handles the remaining work. Host-staged tables use the Rust sorter throughout. A CUDA error ends the operation.

Split tables use CUB for T0 by default when available. Set `DGX_CUDA_CUB_T0=0` to use Rust for T0. Full tables keep T0 opt-in with `DGX_CUDA_CUB_T0=1`. This packs 64-bit rows, sorts them by the 28-bit key and expands them before matching. Full tables use the unused half of the input allocation for scratch, leaving the index available for the previous plot's download.

Set `DGX_POS2_PROFILE=1` to check for `pos2_cuda_resident cub_sort=1`, `2` and `3` in the log, plus `cub_sort=0` when the optional T0 sort runs. Use `DGX_CUDA_CUB=0` to disable all CUB sorts in the same build. The settings for table sizing, work limits and group encoding apply to both.

To test stability, key widths, workspace fallback and cancellation on one idle device, adjust the architecture and ordinal and run this from `plotter/cuda`.

```sh
DGX_CUDA_TEST_DEVICE=0 cargo oxide test --arch sm_89 -- --locked --release --features cub cub_ -- --ignored --test-threads=1
```

## Standard Chia plots

Use BLS keys for Chia. For one standard grouped PoS2 file, pass `--output group.gplot` and leave `--count` at one. For a single plot on a chain using earlier PoS2 rules, use `--output single.plot`.

**CUDA batches always write standard `.gplot` files.** Use `--count` above one with an existing output directory, BLS keys, k28, strength 2 and index zero. Each file gets a fresh identity. This example reads the farmer public key and pool contract hash as hex strings.

```sh
dg_xch_plotter_cuda --k 28 --strength 2 --count 11 --output "$PLOT_DIRECTORY" \
  --farmer-key "$FARMER_PUBLIC_KEY" --contract "$POOL_CONTRACT_HASH"
```

For fully resident strength-2 groups, the warp matcher carries unfinished work into the next group of inputs within the same warp. This keeps more lanes busy when the number of hits varies. Two independent batch options can also overlap host work with GPU execution.

- `DGX_CUDA_EARLY_SLOT=1` prepares the single pinned output buffer after the first table workspace has been allocated, while computation runs. If the allocation runs out of memory, the helper can still stream the output.
- `DGX_CUDA_EARLY_RELEASE=1` releases the table workspace while the last file is being published. The helper still waits for the writer and reports any error before it exits.

Both options are off by default. With `DGX_POS2_PROFILE=1`, the `pos2_cuda_batch_edge` lines report elapsed time from batch start. For end-to-end timing, unset `DGX_POS2_PROFILE` and include process startup and shutdown. To precompile for a known target, add `--materialize-cubin` before the `--` in the build command above and use the architecture of the target GPU.

CUDA group compression computes directory offsets on the GPU and downloads them for the file writer. Set `DGX_CUDA_GROUP_SCAN=0` to scan the sizes on the CPU and upload the offsets for compaction.

**Automatic sizing** applies to compact k28 strength-2 creation, including single files, batches and DGXP v1. The helper checks free VRAM on the selected GPU and the managed memory budget before allocating tables. It normally allows 269,484,032 entries, leaving 1,048,576 rows above 2²⁸. With less space it can reduce that margin to 524,288 rows to keep a faster layout. A batch sizes its reusable buffers once.

The default managed budget is 12 GiB across host and device buffers, and the work limit is 10 billion. Use `DGX_POS2_PROFILE=1` to see the entry limit and layout. An explicit `--max-entries` or `DGX_PLOTTER_MAX_ENTRIES` replaces automatic sizing. If a table exceeds the limit, increase it and start a new plot. You can also override `--memory-mib` and `--max-work` independently.

## Experimental DGXP v1 compression

[DGXP v1](../README.md#dgxp-v1-compression) is opt-in. Use `--output group.dgplot` with `--count 1` and index zero. Leave `--full-gpu-tables` off. Add `--group-members N` to store multiple members in one file. The helper processes one member at a time. Use a compatible DGX farmer or export to standard `.gplot` for Chia tools.

On an 8 GiB card, k28 strength-2 tables can fit on the GPU even when the DGXP pattern detector cannot. In that case the CPU selects patterns, then the helper checks free VRAM again. If the remaining fragments fit, it uploads them in batches and resumes GPU encoding. This path needs more host RAM and time than standard `.gplot` creation.

## Falcon development chains

The PoS2 writers for `.gplot`, `.dgplot` and `.plot` support BLS and Falcon. **Chia does not yet support Falcon.** On a [Falcon development chain](../README.md#falcon-development-chains), use `--falcon` with `--count 1` and supply the public plot key ID as `--farmer-key`. Supply the public pool key ID as `--pool-key` or use `--contract`.

## Pipeline and limits

At k28 strength 2, the full-resident path performs generation, radix sorting, matching, filtering, and output packing on the GPU. For single-member `.gplot` files, CUDA also compresses the regions and compacts them in order. The CPU writes the Rice directory and publishes the file. If the encoding buffers exceed the memory budget or a region outgrows its slot, the streaming writer compresses the sorted fragments on the CPU. A reusable 1 GiB pinned host buffer lets the next plot in a batch start while the previous file is written and synced.

For k28 DGXP at strengths 2–4, the CUDA path finds rectangle candidates, removes the selected fragments and counts the remaining labels. Strength 2 also looks for six-edge cycles within a fixed work and memory budget. The CPU selects disjoint patterns and builds the three-level guide. The GPU then computes the weighted suffix intervals in batches of up to 4,194,304 fragments. The CPU range-encodes the result and writes the directory. Allow a 12 GiB managed memory budget plus driver and process overhead. The budget covers host and device buffers, including 24 bytes of host data per residual fragment (about 6 GiB for 2²⁸ fragments).

For k28 strength 3 or 4, pass `--memory-mib 12288 --max-entries 310000000` and keep `--count 1`. Use `--max-work 20000000000` for strength 3 or `--max-work 40000000000` for strength 4. Later tables use additional matching passes. For standard groups at these strengths, the GPU builds the tables and the CPU encodes the sorted fragments. See [cold reads and spinning disks](../README.md#cold-reads-and-spinning-disks) for the farm replay.

For comparisons, `DGX_CUDA_WARP_MATCH=0` selects the previous matcher and `DGX_CUDA_GROUP_PACK=0` disables GPU encoding and the pinned batch buffer. If GPU encoding is disabled, lacks memory or cannot represent a member, DGXP can encode compact fragments on the CPU. A member with more than 2,048 residual fragments in a bundle uses individual regions. Set `DGX_POS2_PROFILE=1` to report CUDA phase timings. Batch elapsed times are cumulative and include file publication.

The helper prefers two full tables when VRAM permits. At k28 strength 2, it can also keep intermediate tables on the GPU by reusing sections after their last match and sorting in smaller partitions. Set `DGX_POS2_PROFILE=1` and look for `host_scratch=false split=true` to confirm this path. If neither layout fits, the helper can stage data in host memory. Errors after execution starts do not retry on CPU.

The device probe checks a GPU hash against the CPU result before selection. It is not a benchmark. Proof recovery uses bounded work and independently verifies results. Cancellation waits for the current dispatch; it is not GPU preemption.

The helper is separate so ordinary CPU/ARM builds do not need CUDA or nightly Rust. CUDA-oxide support on ARM has not been established here.

## Validation

On an idle Linux GPU host, run the RAM-backed comparison from this directory with Python 3 and `findmnt`. Supply the paths to the two CUDA executables. Each tool runs twice, with one warmup per run. The script retains the files until each run ends and removes its temporary directory afterward.

```sh
python3 bench_ram.py /path/to/dg_xch_plotter_cuda /path/to/xchplot2 --plots 60
```

The script checks each standard file's header and reports mean file size. For the [RTX 3070 Ti comparison](../README.md#standard-plot-throughput), use `--plots 4 --max-vram-mib 7000`. The cap applies to xchplot2. DGX uses automatic table sizing unless you set `--dgx-max-entries`. To measure DGXP space savings, [compare the same group in both formats](../README.md#dgxp-v1-compression).

Use `--dgx-device` and `--xch-device` to match the same physical GPU if the tools enumerate devices differently. The script clears ambient DGX and XCHPlot2 tuning variables. Pass `--dgx-group-scan on`, `--dgx-cub on`, `--dgx-cub-t0`, `--dgx-early-slot` or `--dgx-early-release` to require the corresponding path and check the helper's markers. CUB requires full or split tables and a helper built with `--features cub`. The `--dgx-cub on` check requires T1 through T3 on every plot. Add `--dgx-cub-t0` to require all four.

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
