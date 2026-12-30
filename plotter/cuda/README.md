# dg_xch_plotter_cuda

Optional NVIDIA PoS2 backend. The helper uses NVIDIA CUB and Rust kernels built with cuda-oxide release `cuda-oxide/v0.5.0`, on Linux and on Windows x64 (MSVC).

## Install and connect

Install the application from the repository root.

```sh
cargo install --path cli --locked
dgx init
```

To build the CUDA helper, install the NVIDIA driver, CUDA toolkit and the pinned [cuda-oxide toolchain](https://github.com/NVlabs/cuda-oxide/tree/cuda-oxide/v0.5.0), including its LLVM/Clang prerequisites. On Windows follow cuda-oxide's Windows setup guide, then run `build-windows.ps1` in this directory: it builds this helper and the Gigahorse 3 helpers for the release build to embed.

Build the helper from `plotter/cuda`. Use your GPU's architecture, such as `sm_86` for an RTX 3070 Ti or `sm_120` for an RTX 5090. This directory pins Rust `1.99.1`, the toolchain cuda-oxide v0.5.0 builds on.

```sh
cargo oxide build --arch sm_86 --materialize-cubin -- --release --locked
install -m 755 target/release/dg_xch_plotter_cuda "$HOME/.cargo/bin/"
```

Install the helper beside `dgx` if you use another bin directory. You can also specify its path with `--cuda-helper PATH` or `DGX_PLOTTER_CUDA`. For GPUs with different architectures, see [mixed GPU builds](#mixed-gpu-builds).

In `dgx gui`, select the helper's absolute path in Settings. For the farmer, set `backend: cuda`, the CUDA device ordinal and the same absolute `cuda_helper` path. No private farming keys are passed to the helper.

### CUB sorting on Linux

**CUB is enabled by default.** It requires `nvcc`, the CUB headers, a compatible C++17 host compiler and the static CUDA runtime. The build checks `CUDA_TOOLKIT_PATH`, `CUDA_HOME`, `CUDA_PATH`, `nvcc` on your path and common toolkit locations. For a custom install, set `CUDA_TOOLKIT_PATH` to the toolkit root. To build with the Rust sorter alone, use the following command.

```sh
cargo oxide build --arch sm_86 --materialize-cubin -- --release --locked --no-default-features
```

Full and packed tables can order T0, T1 and T2 in buckets and build the next index in the same pass. Full tables can also borrow the idle match index for CUB row and fragment sorts. Split tables and the packed fallback sort T1 and T2 in chunks. CUB partitions each chunk by the high four bits, then a CUDA kernel finds the 16 bin boundaries. CUB sorts the remaining 24 bits within each partition. If a CUB workspace query exceeds the available space, the Rust sorter handles that pass. Host-staged tables use the Rust sorter throughout. A CUDA error ends the operation.

The packed fallback partitions a table in two halves. Processing bins from highest to lowest frees space after each bin in the first half. CUB can usually append the matching bin from the second half there. When the two bins do not fit, the helper gathers them in the idle index. Both fallback paths preserve the order of equal keys.

With the replicated generator and carry matcher, packed and eligible full tables use the high 18 bits of each T0 key to select a bucket during generation. The generator reuses the matcher's 32 shared-memory banks across eight grid strides and computes only the final column needed for the key. A block orders each bucket by the low ten bits and writes the T1 index. This requires at least 35 × 2²⁸ work units to cover a possible retry. Each bucket holds 1,280 pairs. On overflow the helper retains any prefetched rows and regenerates the rest using linear output. Set `DGX_CUDA_BUCKET_T0=0` to go straight to the ordinary CUB sort of 64-bit pairs by their 28-bit key. Set `DGX_CUDA_CUB_T0=0` to use the Rust sorter for T0. Split tables expand T0 before matching.

For validated T3 fragments on full and packed tables, CUB sorts the high 32 bits of the 56-bit value. Each thread ranks its fragment within the run of equal prefixes, preserving ties. If any run exceeds 16 fragments, the helper retries the full 56-bit sort from the intact prefix-sorted buffer. Set `DGX_CUDA_LOCAL_T3=0` to request the full sort directly.

Set `DGX_POS2_PROFILE=1` to see `cub_sort=N` for each CUB sort. The helper reports `t0_buckets=true`, `t1_buckets=true` or `t2_buckets=true` when a sort also builds the next index. Use `DGX_CUDA_CUB=0` to disable CUB and all bucket paths in the same build.

To test stability, key widths, workspace fallback and cancellation on one idle device, adjust the architecture and ordinal and run this from `plotter/cuda`.

```sh
DGX_CUDA_TEST_DEVICE=0 cargo oxide test --arch sm_89 -- --locked --release cub_ -- --ignored --test-threads=1
```

## Standard Chia plots

Use BLS keys for Chia. For one standard grouped PoS2 file, pass `--output group.gplot` and leave `--count` at one. For a single plot on a chain using earlier PoS2 rules, use `--output single.plot`.

For several members in one standard file, add `--group-size N`. One GPU builds each member with the batch matcher and sort, keeps its tables between members and downloads the sorted fragments into pinned memory. The host encodes and writes the group once the last member arrives, so allow about 1.1 GiB of RAM per member, 4.5 GiB for the pinned download buffers, and the file itself on a RAM filesystem. The default memory budget grows with the group. An explicit `--memory-mib` must cover the retained members and the tables. Use `--device N` to choose the GPU. Without a visible CUDA device the members are built on the CPU, several at a time.

On Linux, Ctrl-C or a request to terminate stops the helper at its next checkpoint and removes the unfinished file. A second Ctrl-C ends it at once. Started by `dgx`, the helper also stops when `dgx` exits.

**CUDA batches always write standard `.gplot` files.** Use `--count` above one with an existing output directory, BLS keys, k28, strength 2 and index zero. Each file gets a fresh identity. This example reads the farmer public key and pool contract hash as hex strings.

```sh
dgx plotter create --count 100 --output "$PLOT_DIRECTORY" \
  --farmer-key "$FARMER_PUBLIC_KEY" --contract "$POOL_CONTRACT_HASH"
```

### Hardware selection

`dgx plotter create` and `dg_xch_plotter_cuda` default to k28 strength 2. Standard batches share the requested count across visible GPUs and eligible CPU workers. A single standard file uses GPU 0 if available. Automatic mode uses CPU plotting if no CUDA device is visible. The CLI also uses CPU plotting when no helper is installed. A failed batch never restarts automatically.

| Option | Effect |
| --- | --- |
| No hardware options | Schedule one batch across the available GPUs and CPU cores. |
| `--gpu-only` | Use visible GPUs for plotting and matching. The CPU still submits work and writes files. |
| `--gpu-only --device 1` | Use only the second visible GPU. Ordinals start at zero. |
| `--cpu-only` | Skip CUDA entirely. |
| `--cpu-workers 2` | Allow at most two independent CPU plots at once in a batch. |
| `--cpu-workers 0` | Require CUDA and allow CPU matching assistance without independent CPU plots. |

To reserve GPUs for other applications, set `CUDA_VISIBLE_DEVICES` before launch. The scheduler assumes visible GPUs are available for the whole batch. An explicit `--device N` bypasses the scheduler. The helper still accepts `--full-utilization` for older scripts.

### Mixed GPU builds

Build all helpers from the same revision. The launcher named `dg_xch_plotter_cuda` checks for a sibling named `dg_xch_plotter_cuda-sm_XX` for each visible GPU's architecture. It uses its own build where no sibling exists. For example, after installing the `sm_86` build above, add an RTX 5090 build alongside it.

```sh
cargo oxide build --arch sm_120 --materialize-cubin -- --release --locked
install -m 755 target/release/dg_xch_plotter_cuda "$HOME/.cargo/bin/dg_xch_plotter_cuda-sm_120"
```

The same batch command now covers both cards in either device order. Use `--gpu-helper 1=/path/to/helper` to override the build for a batch's second visible GPU.

### Scheduling

Each GPU keeps its tables and pinned transfer buffers for the batch. Workers request more jobs as they go. Near the end the controller estimates how many new jobs the GPUs can finish in the time it takes a CPU worker to make one more plot. It accounts for pending publications on each GPU when deciding whether a faster card can finish the remaining jobs sooner.

Each completed file has a fresh identity. The controller checks the header and plot ID, then reports one progress line with the worker name, cumulative time, size and path. It waits for every worker to exit before reporting success.

On Linux, each independent CPU worker gets eight physical cores and can use their SMT siblings during matching. The planner respects affinity, CPU quotas and available memory. It leaves two cores per GPU plus four more cores for GPU support. It budgets 12 GiB per CPU worker, 2 GiB of host buffers per GPU and 1 GiB per requested plot on RAM filesystems. The managed limit `--memory-mib` applies per worker. Each CPU worker uses at most 12 GiB of that budget.

Check output space separately. On a size-limited Linux tmpfs mount, the planner caps its output memory estimate at the mount's total capacity. This allows a separate process to move completed files off the mount during a long batch. Wait for the controller's `plot=...` progress line before moving each file. The plotter does not move or delete completed plots. The batch will fail if the destination fills up.

Use `--cpu-workers N` to cap the number of independent CPU plots in flight. Batches with fewer than 24 plots per GPU skip independent CPU plots unless you specify a cap. A CPU worker needs enough time to finish its first plot before the GPUs finish the batch. The planner also checks that the CPU tables fit the per-worker budget.

Independent CPU plots and CPU assistance with matching have separate controls. On Linux, the planner assigns each GPU a separate set of cores when CPU workers are active or multiple GPUs have enough cores for matching. SMT siblings stay with their physical cores. This keeps matching on one card from competing with another card's file writer for the same cores.

With multiple GPUs, automatic matching assistance requires separate CPU sets with at least four physical cores per card. The planner leaves at least two hardware threads per GPU for submission and publication, and uses up to four matching threads per packed GPU. Full tables always use GPU matching. With a single GPU the packed layout can use more matching threads. A six-core, twelve-thread system can assist matching without starting an independent CPU plot. Override the matching thread count with `DGX_CUDA_MATCH_THREADS`. `--gpu-only` disables both kinds of CPU work even if the environment requests matching assistance.

### CUDA matching and layout

For fully resident strength-2 groups, the warp matcher carries unfinished work into the next group of inputs within the same warp. This keeps more lanes busy when the number of hits varies. Full, packed and split tables share the initial calculations for each row's four match targets.

Packed k28 strength-2 batches can use CPU matching automatically on x86-64 hosts with AES-NI and SSSE3. To override the scheduler, `DGX_CUDA_MATCH_THREADS=auto` starts one worker per two available logical CPUs, rounded up. A 6-core, 12-thread desktop gets six workers. To leave more CPU time for other applications, set a smaller number such as `DGX_CUDA_MATCH_THREADS=4`. Numeric settings are capped at the available CPU parallelism. Set the variable to zero for GPU-only matching. Explicit `--device N` runs default to zero.

The optional stage needs an extra 80 MiB of pinned host memory and 96 MiB of VRAM, independent of worker count. If the layout, CPU or memory budget cannot support it, the helper continues with GPU matching. Full tables always use GPU matching.

The GPU handles the first dispatch of each table. While it runs, the CPU prepares part of the next dispatch. The four targets per row need 24 bits each, so the CPU uploads 12 bytes per row. The GPU adds the section and slot bits, looks up partners, evaluates candidates and emits matches. Each warp visits 16 groups of 32 adjacent rows spread across the dispatch. This distributes the CPU-prepared rows and the more expensive GPU-only rows across the grid.

The CPU processes up to four slices in reverse order. Separate CUDA streams download the next slice and upload the preceding result while the CPU works. Two device slots alternate between dispatches. T3 gathers eight bytes of metadata per input into the next slot. Processing the highest rows first keeps outgoing results clear of metadata awaiting download. The work limit includes prepared targets discarded during a retry.

Both numeric and automatic settings adjust the CPU share independently for T1, T2 and T3. The helper backs off when preparation takes the whole dispatch and increases its share when time remains, up to 4,194,304 rows. It chooses the dispatch length at the start of each table. With a fast CPU, a full slot covers 80% of a 5,242,880-row dispatch. A longer 7,864,320-row dispatch gives a slower CPU more time to prepare the next slot. Use `DGX_POS2_PROFILE=1` to see the worker count and the three starting row limits for each plot in `match_threads` and `target_rows`.

When two full tables exceed the budget, the helper tries a packed layout before falling back to the smaller split layout. At the preferred capacity, the packed layout uses about 7.12 GiB of device workspace plus encoder metadata and driver headroom. With `DGX_POS2_PROFILE=1`, look for `packed_tables=true` to confirm selection.

With CUB enabled, packed k28 strength-2 matches go into buckets selected by the high bits of the next key. Each bucket reserves its own slots, so a warp can count its total output once per dispatch. A GPU block orders each bucket by the remaining bits and writes the next index. Equal keys can appear in any order within their run. T1 uses eight bytes per match and fits in the allocation that held T0 pairs. Before matching compact T1 rows, the GPU scans the index in order, checks that offsets never decrease and verifies every bucket boundary and both endpoints. This establishes the high bits of each key for all T2 lookups. The matcher still checks the low byte on each candidate.

In the packed layout T2 uses twelve bytes per match before expanding in place to full rows. Pairs of matches put the two 32-bit words between the two aligned 64-bit words. This keeps both stores for most matches in the same 32-byte sector. The half-size allocation then holds T3 fragments. In the full layout a dedicated match index lets the helper reuse the returned primary index for overflow. The first 512 matches per T2 bucket use aligned 16-byte stores. Up to 168 more fit in the primary index. Expansion writes sorted rows over the retired T1 input and builds the T3 index. Without a dedicated index, or with `DGX_CUDA_WIDE_T2=0`, full tables use consecutive T2 writes and a CUB sort.

The helper checks bucket capacity and verifies that each expansion group can write its rows without overwriting unread input. If either check fails, it retries the affected table with linear output and charges both attempts against `--max-work`. Budgets below 34 × 2²⁸ work units disable T1 and T2 buckets. Set `DGX_CUDA_MATCH_BUCKETS=0` to disable them explicitly.

On the packed fallback path the half-size allocation holds the T2 match index. The T2 matcher writes directly to rows that have already served as both left inputs and right partners. If a whole dispatch cannot fit there, it uses the idle primary index or the unused space after the T2 index. Set `DGX_CUDA_DIRECT_T2=0` to disable T1 and T2 buckets and stage each dispatch in the sort workspace instead.

The carry matchers keep 32 copies of each AES lookup word in shared memory, one per lane. A packed byte dot product (`DP4A`) selects the input byte and computes the lookup address. Byte permutations (`PRMT`) rotate the results. The initial matcher uses constants for the zero high words of T0 positions. The target calculation also reuses known zero-byte lookups. Both preserve every round.

For GPU-only matching, full tables use 16 warps per block for bucketed T1, 13 for wide T2 and 10 for T3. Packed and split tables use 16. CPU-assisted dispatches use eight warps per block.

When the index shows at most 16 rows per key, the full and packed GPU matchers can process four times as many inputs per launch while keeping their counters within 32 bits. The T1 index validation pass checks this bound for T2. A longer run selects the original launch size and 64-row limit. CPU-assisted dispatches retain their smaller caps.

Each warp initializes the 32 copies of a lookup word in adjacent shared-memory banks. The matcher reads and writes full rows in aligned 16-byte operations. It checks the final hash column that determines acceptance first, then computes the remaining columns needed by the output table for accepted pairs.

When the remaining work budget covers every possible candidate in a dispatch, each warp accumulates its pair count and updates the global counter once. Tighter budgets still require a reservation before each group of candidates. Both paths charge the actual number of pairs evaluated.

With enough free VRAM and managed memory, full and split tables can reserve an additional 1 GiB plus one word for a dedicated match index. Split tables then build one index per table. Full tables can start the next plot's first match while the previous payload downloads. The packed layout already includes space for a full index. The helper reserves space for encoding first. Set `DGX_CUDA_MATCH_INDEX=0` to disable both the additional allocation and the packed layout.

Batches overlap work by default.

- During packed group encoding, the helper generates the first quarter of the next plot's T0 rows on the idle transfer stream. The next plot reuses those rows only if its generation parameters match. The remaining three quarters overlap the previous download. Set `DGX_CUDA_PREFETCH_T0=0` to generate each T0 in a single launch. With profiling enabled, `prefetched=67108864` on a generation line confirms reuse.
- With full tables and a single GPU scan, the helper downloads the directory on the idle transfer stream while compacting the payload. It checks the directory and waits for both operations before publication.
- On Linux tmpfs, a full-table worker with dedicated CPU cores can allocate 950 MiB of its temporary file while the GPU builds the plot. It leaves at least 1 GiB free for a previous writer. If reservation is unavailable, the writer allocates space as it goes. The reservation leaves the file length unchanged.
- The helper starts allocating a 1 GiB pool of pinned output buffers once the first table workspace is ready. On Linux it prepares page-aligned buffers and registers them with CUDA. If registration is unavailable, the driver allocates the remaining buffers. If the allocation runs out of memory, the helper can still stream the output. Set `DGX_CUDA_EARLY_SLOT=0` to wait until the first plot is built.
- Each 32 MiB buffer holds up to four 8 MiB downloads. The writer returns each buffer as soon as its write finishes. Full tables with a dedicated matching index can begin the next transfer while the previous writer finishes. At most two files per GPU are in publication at once. A slow disk applies backpressure as the pool fills. Files stay temporary until their transfers and writes succeed, and publication order is preserved within each GPU worker.
- The helper releases the table workspace while the last file is being published. It unpins the final buffers as the writer returns them and waits for cleanup before reporting success. Set `DGX_CUDA_EARLY_RELEASE=0` to keep the workspace until the writer finishes.

With `DGX_POS2_PROFILE=1`, the `pos2_cuda_batch_edge` lines report elapsed time from batch start. For end-to-end timing, unset `DGX_POS2_PROFILE` and include process startup and shutdown. The build command above uses `--materialize-cubin` to precompile for the target GPU.

CUDA group compression interleaves temporary words from 32 neighboring regions so adjacent lanes can write together. Compaction restores the original region order and byte layout. The helper computes directory offsets on the GPU and downloads them for the file writer. Set `DGX_CUDA_GROUP_SCAN=0` to scan the sizes on the CPU and upload the offsets for compaction.

**Automatic sizing** applies to compact k28 strength-2 creation, including single files, batches and DGXP v1. The helper checks free VRAM on the selected GPU and the managed memory budget before allocating tables. It normally allows 269,484,032 entries, leaving 1,048,576 rows above 2²⁸. With less space it can reduce that margin to 524,288 rows to keep a faster layout. A batch sizes its reusable buffers once.

The default managed budget is 12 GiB across host and device buffers, and the work limit is 10 billion. Use `DGX_POS2_PROFILE=1` to see the entry limit and layout. An explicit `--max-entries` or `DGX_PLOTTER_MAX_ENTRIES` of at most 269,484,032 rows replaces automatic sizing. The device tables never use more rows than that, so a larger value, such as the 310,000,000 used for CPU tables, leaves automatic sizing on. CPU workers in a shared batch use the value as given. You can also override `--memory-mib` and `--max-work` independently.

## Experimental DGXP v1 compression

[DGXP v1](../README.md#dgxp-v1-compression) is opt-in. Use `--output group.dgplot` with `--count 1` and index zero. Leave `--full-gpu-tables` off. Add `--group-members N` to store multiple members in one file. The helper processes one member at a time. Use a compatible DGX farmer or export to standard `.gplot` for Chia tools.

On an 8 GiB card, k28 strength-2 tables can fit on the GPU even when the DGXP pattern detector cannot. In that case the CPU selects patterns, then the helper checks free VRAM again. If the remaining fragments fit, it uploads them in batches and resumes GPU encoding. This path needs more host RAM and time than standard `.gplot` creation.

## Falcon development chains

The PoS2 writers for `.gplot`, `.dgplot` and `.plot` support BLS and Falcon. **Chia does not yet support Falcon.** On a [Falcon development chain](../README.md#falcon-development-chains), use `--falcon` with `--count 1` and supply the public plot key ID as `--farmer-key`. Supply the public pool key ID as `--pool-key` or use `--contract`.

## Pipeline and limits

At k28 strength 2, the full-resident path performs generation, radix sorting, matching, filtering, and output packing on the GPU. For single-member `.gplot` files, CUDA also compresses the regions and compacts them in order. The CPU validates the offsets before writing the payload. For at least 2²⁰ regions, a separate CPU thread builds the Rice directory while the writer streams the payload. This also applies to GPU-only matching. If the thread cannot start, the writer builds the directory itself before streaming. If the encoding buffers exceed the memory budget or a region outgrows its slot, the streaming writer compresses the sorted fragments on the CPU.

For k28 DGXP at strengths 2–4, the CUDA path finds rectangle candidates, removes the selected fragments and counts the remaining labels. Strength 2 also looks for six-edge cycles within a fixed work and memory budget. The CPU selects disjoint patterns and builds the three-level guide. The GPU then computes the weighted suffix intervals in batches of up to 4,194,304 fragments. The CPU range-encodes the result and writes the directory. Allow a 12 GiB managed memory budget plus driver and process overhead. The budget covers host and device buffers, including 24 bytes of host data per residual fragment (about 6 GiB for 2²⁸ fragments).

For k28 strength 3 or 4, pass `--memory-mib 12288 --max-entries 310000000` and keep `--count 1`. Use `--max-work 20000000000` for strength 3 or `--max-work 40000000000` for strength 4. Later tables use additional matching passes. For standard groups at these strengths, the GPU builds the tables and the CPU encodes the sorted fragments. See [cold reads and spinning disks](../README.md#cold-reads-and-spinning-disks) for the farm replay.

For comparisons, `DGX_CUDA_WARP_MATCH=0` selects the previous matcher and `DGX_CUDA_GROUP_PACK=0` disables GPU encoding and the pinned batch buffer. If GPU encoding is disabled, lacks memory or cannot represent a member, DGXP can encode compact fragments on the CPU. A member with more than 2,048 residual fragments in a bundle uses individual regions. Set `DGX_POS2_PROFILE=1` to report CUDA phase timings. Batch elapsed times are cumulative and include file publication.

The helper prefers two full tables when VRAM permits. At k28 strength 2, it can also keep intermediate tables on the GPU by reusing sections after their last match and sorting in smaller partitions. Set `DGX_POS2_PROFILE=1` and look for `host_scratch=false split=true` to confirm this path. If neither layout fits, the helper can stage data in host memory. Errors after execution starts do not retry on CPU.

The device probe checks a GPU hash against the CPU result before selection. It is not a benchmark. Proof recovery uses bounded work and independently verifies results. Cancellation waits for the current dispatch; it is not GPU preemption.

The helper is separate so ordinary CPU/ARM builds do not need CUDA or nightly Rust. CUDA-oxide support on ARM has not been established here.

## Validation

### Comparing with xchplot2

Use `--dgx-match-threads auto` to test automatic CPU matching or pass a worker count such as `--dgx-match-threads 6`. The comparison script clears ambient tuning variables and checks the worker count reported by the helper on every plot.

On an idle Linux GPU host, run the RAM-backed comparison from this directory with Python 3 and `findmnt`. Supply the paths to the two CUDA executables. Each tool runs twice, with one warmup per run. The script retains the files until each run ends and removes its temporary directory afterward.

```sh
python3 bench_ram.py /path/to/dg_xch_plotter_cuda /path/to/xchplot2 --plots 60
```

The script checks each standard file's header and reports mean file size. For the [RTX 3070 Ti comparison](../README.md#standard-plot-throughput), use `--plots 4 --max-vram-mib 7000`. The cap applies to xchplot2. DGX uses automatic table sizing unless you set `--dgx-max-entries`. To measure DGXP space savings, [compare the same group in both formats](../README.md#dgxp-v1-compression).

Use `--dgx-device` and `--xch-device` to match the same physical GPU if the tools enumerate devices differently. The script clears ambient DGX and XCHPlot2 tuning variables. Pass `--dgx-group-scan on`, `--dgx-cub on`, `--dgx-cub-t0`, `--dgx-early-slot` or `--dgx-early-release` to require the corresponding path and check the helper's markers. CUB requires full, packed or split tables and a helper with the default `cub` feature. The `--dgx-cub on` check requires T1 through T3 on every plot. It accepts bucket sorting for T1 or both middle tables on full and packed layouts. The script reports bucket counts separately. Add `--dgx-cub-t0` to disable T0 buckets and require CUB on T0 too.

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
