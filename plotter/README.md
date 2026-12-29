# dg_xch_plotter

Create, inspect, convert and prove plots without a synchronized node. **For Chia PoS2, choose standard `.gplot` output and BLS keys.** The desktop uses this format for grouped plots, and Metal, Vulkan and CUDA batches write standard groups. For a single output file, the extension selects the format.

**DGXP v1 is experimental and opt-in.** Select `.dgplot` explicitly to try compression. Installing or upgrading DGX leaves existing plots in their original formats.

[Apple Silicon benchmarks](#apple-silicon-k28-results) · [Compare k28 file sizes, plotting times and memory use](#k28-plot-comparison) · [Standard plot throughput](#standard-plot-throughput)

## Choose a format

| Format | Output or command | Key profiles | When to use it |
| --- | --- | --- | --- |
| Standard grouped PoS2 | `--output group.gplot` | BLS or Falcon | Use BLS for Chia-compatible grouped storage (`chia-pos2 1.0.1`). |
| [Experimental DGXP v1](#dgxp-v1-compression) | `--output group.dgplot` | BLS or Falcon | Try lossless compression with a compatible DGX farmer. Export to `.gplot` for Chia tools. |
| Legacy DGX PoS2 | `--output legacy.plot` | BLS or Falcon | Store one member on a chain using legacy PoS2 rules. |
| [Gigahorse 3.0 PoS1](#gigahorse-30-pos1) | `dgx plotter create-gh3 --level 30` | BLS | Create k32 OG plots at levels C29–C33 with CUDA. |

**Chia does not yet support Falcon.** All three PoS2 formats support [Falcon on development chains](#falcon-development-chains) configured for the corresponding proof rules. Converting a group preserves its signature profile. Existing PoS1 formats also use the `.plot` extension and have their own readers.

The [network parameters in this checkout](../core/src/consensus/constants.rs) specify k28 for Chia, a testnet11 PoS2 activation height of 5,086,000 and a mainnet placeholder of `0xFFFFFFFA`. The maximum eligible strength is 17 minus the current base filter width. At activation the configured ranges are 2–8 for mainnet and 2–9 for testnet11. Check activation and eligibility on your network before replacing existing plots.

## Install and create a plot

Run from the repository root. Use `dgx init` for first-time local setup.

```sh
cargo install --path cli --locked
dgx init
dgx plotter -- --help
```

Set `FARMER_PUBLIC_KEY` to your 48-byte BLS farmer public key and `POOL_CONTRACT_HASH` to your 32-byte pool-contract puzzle hash, both as hex without `0x`. For a pool-public-key memo, replace `--contract "$POOL_CONTRACT_HASH"` with `--pool-key "$POOL_PUBLIC_KEY"` using a 48-byte public key. Supply exactly one binding. Pool farming also needs an on-chain PlotNFT and [pool setup](../farmer/README.md#pool-settings).

This example makes a standard Chia PoS2 group with one member at k28 strength 2. Use an existing, private output directory. The writer refuses to overwrite an existing file.

```sh
dgx plotter create --output k28.gplot \
  --farmer-key "$FARMER_PUBLIC_KEY" --contract "$POOL_CONTRACT_HASH"
dgx plotter inspect k28.gplot
```

For a batch, pass an existing directory and a total plot count. With the [CUDA helper](cuda/README.md#install-and-connect) installed beside `dgx`, automatic mode shares standard batches across visible NVIDIA GPUs and CPU workers as cores, memory and batch size allow. Without the helper or a visible CUDA device, automatic mode uses the CPU.

```sh
dgx plotter create --count 100 --output ./plots \
  --farmer-key "$FARMER_PUBLIC_KEY" --contract "$POOL_CONTRACT_HASH"
```

Add `--gpu-only` for CUDA plotting and matching, `--gpu-only --device 0` for the first visible GPU, or `--cpu-only` to skip CUDA. Set `--cpu-workers N` to cap concurrent CPU plots in a batch. Specifying `--cpu-threads-per-worker N` selects CPU-only plotting with a fixed target width. See [hardware selection](cuda/README.md#hardware-selection) for mixed GPU builds and matching controls.

For other k28 strength-2 formats, start with the single-file command and add `--memory-mib 12288 --max-entries 310000000 --max-work 10000000000`.

- For **standard groups**, increase the memory budget for larger groups. The writer retains fragments from previous members.
- To opt into **experimental DGXP v1**, change the output to `k28.dgplot`. The writer encodes one member at a time. Run `dgx plotter inspect k28.dgplot` and look for `layout=dgxp-v1`.
- For a **legacy DGX plot**, change the output to `k28.plot` and keep the group size at one. Use `--testnet` for the legacy testnet hash domain on creation, proving and verification. The file does not record that choice.

For either grouped format, add `--group-size 3` to write three members in one file. Members start at index zero. Grouped plots use the same hashing rules across networks.

A standard `.gplot` with several k28 strength-2 members uses the same hardware selection as a single file. With the CUDA helper installed, one GPU builds the members in a table workspace it keeps for the whole group. Without it, the CPU builds several members at once on separate sets of cores. `--backend vulkan` or `--backend metal` keeps one device workspace in the same way. In each case the host holds about 1.1 GiB of packed fragments per member until the last one is built, because every region of the file mixes all members, then encodes and writes every region in parallel. The automatic memory budget includes those fragments. An explicit `--memory-mib` must cover them and the plot tables. On a Linux RAM filesystem the writer reserves the file's pages while the members are built.

An unfinished plot is written beside `--output` as `.pos2-*.partial`. On Linux and macOS, Ctrl-C or a request to terminate stops plotting at the next checkpoint and removes it, and a second Ctrl-C ends the process at once. A plotter that is killed outright leaves its partial behind. On a local Linux filesystem the next plotter to write to that directory removes it once no process holds it and it has been untouched for a minute. On network shares and other systems, delete abandoned partials by hand.

For sizes other than k28, add `--experimental-size`. Grouped plots support even k18–k28 and legacy plots support even k18–k32. CPU table budgets are roughly 9.04 GiB for k28, 36.04 GiB for k30 and 144.04 GiB for k32, plus process overhead. The CLI sizes standard k28 strength-2 groups automatically. Other sizes default to 512 MiB for small tests. Higher strengths increase work sharply.

PoS2 creation sorts in RAM. Checkpoint/resume, disk sorting and format-2 Benes plots are unsupported. Full k32 PoS2 creation remains unvalidated.

## DGXP v1 compression

**Experimental.** Use a separate test directory and keep your original group until you have checked restoration and proof recovery. The DGX farmer reads `.dgplot` files directly. Chia tools need a standard `.gplot` export.

DGXP v1 preserves the group identity, memo and exact fragments. Each member encodes repeated pairs of fields as rectangles and uses a three-level guide to compress the remaining fragments. At k28 strength 2, it can also store six-edge cycles using the same endpoint and mask format. The guide lives in the plot. No sidecar is needed.

Use a DGXP v1 build of the farmer, plotter and CUDA helper. The member index follows the farming memo. Each member starts with its run table, rectangle endpoints and guide. Each run keeps its directory beside its data so a cold reader can fetch both in one operation.

The encoder normally groups eight adjacent regions and uses nine weighted suffix bits. If any bundle would contain more than 2,048 residual fragments, the whole member uses individual regions with seven weighted bits.

To compare space savings, **convert the same group**. Two independent BLS creations generate different plot identities. Run the following commands outside watched directories using the standard group created above.

```sh
dgx plotter transcode k28.gplot k28.dgplot
dgx plotter inspect k28.dgplot
dgx plotter transcode k28.dgplot restored.gplot
cmp k28.gplot restored.gplot
```

The converter preserves the source and requires a new destination. Budget up to 12 GiB of managed RAM for DGXP encoding. For multiple members, allow temporary space beside the output roughly equal to the input size, in addition to the output.

Restoration can also use scratch space. To avoid staging on k28, allow 256 MiB per member in the restore cache, for example `--restore-memory-mib 2048` for eight members. The default is 1072 MiB. The output encoder needs additional memory. Export requires enough fragments in each standard chunk for Chia's FSE encoder.

From the repository root, compare whole-file sizes, random ranges and challenge results with the bundled example. It alternates read order and reports reused and reopened reader timings. Reopening leaves the operating system's file cache intact.

```sh
cargo run --release -p dg_xch_plotter --example packed -- \
  compare k28.gplot k28.dgplot --lookups 64 --passes 2
```

For one member, add `--exhaustive` to compare every fragment. For multiple members, use the byte comparison above.

## GPUs and proof checks

**Metal and Vulkan** share the PoS2 WGSL kernels. The default CLI includes the `vulkan` Cargo feature, which selects native Metal on Apple platforms and Vulkan elsewhere. Run `dgx plotter devices`, then use `--backend metal --device 0` on macOS or `--backend vulkan --device 0` on other platforms. Replace `0` with the listed device ordinal. These backends require explicit selection. For an output CUDA cannot make, such as a legacy `.plot` or another size, `--device N` alone selects this backend. Its ordinals are separate from the CUDA ones. Software adapters are excluded.

**Apple Silicon k28 strength 2** uses the CPU to prepare the next batch of lookup targets while Metal matches the current batch. This requires 128 MiB of headroom within `--memory-mib`. With less headroom or `DGX_METAL_CPU_TARGETS=0`, Metal also computes the targets. Set `DGX_POS2_PROFILE=1` to check `cpu_targets` and the three matching times. Both paths keep the main tables on the GPU when full-resident plotting is available.

For a smaller macOS CLI build use `cargo build --release --locked -p dg_xch_cli --no-default-features --features vulkan`. No Vulkan SDK or CUDA helper is needed for Metal. See [RAM-backed CPU and Metal tests](#ram-backed-cpu-and-metal-tests) before building if you want to isolate build storage.

To make a batch of independent standard plots, pass an existing directory to `--output` and set `--count` above one. Metal and Vulkan reuse GPU buffers and can write the previous file while building the next plot when the memory budget permits. On macOS, replace `--backend vulkan` with `--backend metal` in this example.

```sh
dgx plotter create --backend vulkan --device 0 --count 3 --output ./plots \
  --farmer-key "$FARMER_PUBLIC_KEY" --contract "$POOL_CONTRACT_HASH" \
  --k 28 --strength 2 \
  --memory-mib 12288 --max-entries 310000000 --max-work 10000000000
```

This writes three separate `.gplot` files named by plot ID. Metal and Vulkan batches require BLS, k28, strength 2, index zero and a group size of one. For multiple members in one file, use `--group-size` and keep the default `--count 1`.

**CUDA** uses the separate [NVIDIA helper](cuda/README.md). Install it beside `dgx` or pass `--cuda-helper PATH` to `dgx plotter create`. This example probes device zero and creates a standard Chia group.

```sh
dg_xch_plotter_cuda --probe-device --device 0
dg_xch_plotter_cuda --output gpu.gplot \
  --device 0 --k 28 --strength 2 \
  --farmer-key "$FARMER_PUBLIC_KEY" --contract "$POOL_CONTRACT_HASH"
```

For compact k28 strength-2 creation, the helper sizes tables using free VRAM and a default 12 GiB budget for managed host and device memory. The desktop app uses the same automatic sizing. Set `--max-entries` to at most 269,484,032 to override it. A larger value, such as the CPU setting of 310,000,000, leaves the device sizing automatic.

For a batch of independent standard BLS groups, set `--count` above one and pass an existing directory to `--output`. To try experimental DGXP v1 instead, use `--output group.dgplot` with the default `--count 1`. Add `--group-members 3` to store three members in that file.

For cards with different architectures, install [matching CUDA builds](cuda/README.md#mixed-gpu-builds) side by side. The scheduler picks the right build for each visible GPU.

For a slower disk, try a single member with `--strength 3 --max-work 20000000000` or `--strength 4 --max-work 40000000000` on the CUDA helper. Include `--memory-mib 12288 --max-entries 310000000` for either strength at k28. These are **plotting** work limits. In our k28 trials strength 2 produced the smallest files. Strengths 3 and 4 needed more plotting work but had smaller cold reads and fewer passing groups. Check the network's filter schedule and test proof recovery on the intended farmer.

Metal, Vulkan and CUDA can generate, sort and match k28 strength-2 tables on the GPU. For single-member standard `.gplot` files, Metal and Vulkan can encode regions on the GPU and assemble them on the CPU. They use the streaming CPU encoder if encoding would exceed the buffer limits. Set `DGX_VULKAN_GROUP_PACK=0` to select that encoder explicitly.

For a Vulkan card with limited VRAM, try `DGX_VULKAN_HOST_SCRATCH=1` with `--memory-mib 12288`. This requests one host-visible scratch table and sorts partitions on the GPU. The driver determines where the table resides. The 12 GiB budget covers managed host and device buffers together. Allow extra memory for the driver and application. Set `DGX_POS2_PROFILE=1` to check which path ran.

For DGXP v1, Metal and Vulkan pass sorted fragments to the CPU encoder. CUDA can also find rectangles, count residual labels and compute suffix intervals on the GPU. The CPU selects rectangles, constructs the guide and writes the range codes. Explicit GPU errors stop the job. CUDA and Vulkan ordinals are independent.

To recover proofs, set `CHALLENGE_HEX` to a 32-byte challenge in hex. Use `--index` for a group member, defaulting to the first. An arbitrary challenge can return no proofs.

```sh
dgx plotter prove-plot k28.gplot --index 0 --challenge "$CHALLENGE_HEX" \
  --memory-mib 1024 --max-entries 4194304 --max-work 2000000000
```

To test the compressed copy, repeat the command with `k28.dgplot` and the same challenge. Inspection checks file structure. Proving verifies each recovered proof. To check one separately, encode the 32 bytes of `group_id` from `inspect` in order as hex and use the proof hex from `prove-plot`. Match the member index, meta group, size and strength.

```sh
dgx plotter verify --group-id "$GROUP_ID_HEX" --index 0 --meta-group 0 \
  --k 28 --strength 2 --challenge "$CHALLENGE_HEX" --proof "$PROOF_HEX"
```

For legacy PoS2 replace the group ID, index and meta group with `--plot-id "$PLOT_ID_HEX"`. A valid proof alone does not establish block or pool eligibility.

## Farming DGXP v1

Configure the [DGX PoS2 harvester](../farmer/README.md#pos2-and-gpus) with the plot directory and intended backend. Keep only one copy of each plot identity in watched directories. The farmer skips duplicates and prefers the larger of overlapping groups.

- Allow **256 MiB per active k28 reader** plus proof recovery and driver overhead. A cold scan can read up to 92 MiB of metadata per member. A single-member file spreads work across more independent filter decisions and reduces bursts on one spinning disk.
- On Unix, set `harvester_configs.pos2.disk_parallelism` to the number of independent disks to scan at once (default 1, maximum 16). Leave it at 1 on one disk or on multiple partitions of one disk. The farmer groups consecutive passing DGXP files on distinct filesystem devices within `memory_mib`. Two k28 readers need at least 512 MiB. Proof recovery stays serial within each point.
- A passing group requires a quality search across all its members. The farmer's `deadline_ms` covers the entire signage point, including queue time, searches and eligible proof recoveries. Concurrent work increases memory demand.
- Test the intended group sizes and concurrent load on the actual farm storage. Check `filter_passes`, `eligible_qualities`, `recovered_proofs`, `recovery_errors` and `deadlines_exceeded` in the PoS2 farmer log. Include bursts of passing groups and cold reads before scaling up.

The `farm` example measures quality searches and estimates queue delays for a single worker. This run simulates 1,024 group IDs over 64 signage points, repeatedly reading one file with the OS cache intact. Omit `--groups` and list distinct files to use their actual identities. Add `--testnet11` for that filter schedule.

```sh
cargo run --release -p dg_xch_plotter --example farm -- \
  k28.dgplot --groups 1024 --points 64 --vectors 1
```

To time a single CUDA proof, use a printed candidate's index, challenge and quality with the same file.

```sh
time dg_xch_plotter_cuda --prove-plot k28.dgplot --device 0 \
  --index "$INDEX" --challenge "$CHALLENGE_HEX" --quality "$QUALITY_HEX" \
  --memory-mib 1024 --max-entries 4194304 --max-work 2000000000
```

For a stress test with actual proof recovery, give the replay an absolute path to your CUDA helper. This example verifies up to two chains per point across all passing groups, on device zero.

```sh
cargo run --release -p dg_xch_plotter --example farm -- \
  group.dgplot --groups 4096 --points 64 \
  --cuda-helper "$CUDA_HELPER" --proofs-per-point 2
```

Check the number of verified proofs, the slowest service times, queue delay and deadline misses. With one worker, repeated points slower than the signage interval build a backlog even when each point finishes within its own deadline. The replay takes the first available chains up to the requested count. It does not simulate block or pool difficulty, submission or timeout cancellation. For the BLS setup CLI's proof limits, add `--memory-mib 512 --max-work 10000000000`.

### Cold reads and spinning disks

This example replays about 16 TB of single-member k28 strength-4 groups on **one** modeled disk. Substitute your own sustained transfer rate and average positioning delay, including rotation.

```sh
cargo run --release -p dg_xch_plotter --example farm -- \
  strength4.dgplot --groups 16384 --points 64 --cold \
  --hdd-mib-per-sec 120 --seek-ms 15 \
  --cuda-helper "$CUDA_HELPER" --proofs-per-point 2 \
  --memory-mib 512 --max-work 10000000000
```

`--cold` requests Linux file-cache eviction before each passing group. Use a disposable copy outside the live farm. The kernel can keep pages in cache. The replay excludes time spent requesting eviction. With `--groups` it cycles through the supplied files under simulated group IDs. Without `--groups` it filters the actual files.

Read `measured_service` for the test device and `estimated_latency` for the disk model including backlog. The model replaces timed quality reads and seeks with logical bytes at the specified rate plus one positioning delay and 768 KiB of read-ahead per noncontiguous span, including the start of each file. It keeps CPU and proof recovery time and assumes immediate proof rereads stay cached. File fragmentation, unrelated I/O, controller caches and actual drive latency can change the result. Check multiple seeds and the slowest part of the drive. An SSD replay alone cannot establish HDD capacity.

For a four-drive estimate, supply single-member DGXP files and change the example to `--groups 40960 --hdd-drives 4 --memory-mib 1024`. This assigns the simulated groups to four disks in rotation. The replay measures actual scans serially. The estimate overlaps disk time only for consecutive passing groups on different disks that fit the reader budget. It charges the longest disk time in each batch and keeps all CPU and recovery time. Real scheduling depends on how files are distributed across devices.

Alternatively, add `--read-ms-per-member N` to charge a measured cold-read penalty on a cached replay. Without a helper, `--proof-ms N` reserves a total of N milliseconds per point with any chains. These options affect only the queue estimate.

## Falcon development chains

**Chia does not yet support Falcon.** The `falcon` feature enables plotting with an existing owner-only Falcon keyring on an explicitly configured development chain. The example matches the legacy k18 Falcon development preset.

```sh
cargo install --path cli --locked --features falcon
dgx plotter create --output falcon-dev.plot \
  --falcon-key-file "$FALCON_KEY_FILE" --plot-key-index 0 \
  --k 18 --experimental-size --strength 2 --testnet
```

Use the keyring from `dgx farmer init` for that chain. The plot contains public key identifiers. Omit `--farmer-key` and `--pool-key`. The keyring supplies the paired pool key unless you give `--contract`. Reusing the same pair and parameters repeats the identity. Select another `--plot-key-index` for a new plot. Use grouped output only on a development chain configured for grouped proof rules. Transcoding preserves the signature profile.

## Gigahorse 3.0 PoS1

For k32 OG creation, install the CLI with the `cuda` feature and the NVIDIA CUDA toolkit. This builds the level-specific helpers with `nvcc`. Set `CUDACXX` to its absolute path if needed. Supply a fresh, private scratch directory per plot and public BLS keys.

```sh
cargo install --path cli --locked --features cuda
dgx plotter create-gh3 --level 30 --output k32-c30.plot \
  --scratch "$SCRATCH_DIR" --device 0 \
  --farmer-key "$FARMER_PUBLIC_KEY" --pool-key "$POOL_PUBLIC_KEY"
dgx plotter check-gh3 k32-c30.plot --device 0 --challenges 32
```

Choose `--level` from 29 through 33. The default cache uses up to 38 GiB of RAM and spills overflow to disk. For resumable disk plotting, set `--memory-mib 0` and retry with the same scratch path, keys and level. The `create-c30` and `check-c30` aliases remain available.

## Library use

Use `create` or `create_group` with a `.gplot` destination for standard grouped PoS2. Choose `.dgplot` to opt into experimental DGXP v1. Use `packed::transcode` to convert or restore a group. The `vulkan` feature enables `vulkan::create` for one member, `vulkan::create_group` for a standard group and `vulkan::create_layered` for a DGXP v1 group. A custom builder can pass its members to `write_group_members` after `GroupOutput::begin`. The shared writer consumes compact fragments from [dg_xch_pos2](../proof_of_space/pos2/README.md).

`create_in_memory` and `create_in_memory_with_engine` return bounded legacy plot bytes. `reader::PlotReader::from_reader` accepts a cursor or other seekable reader. Set explicit memory, entry, work and cancellation limits. Managed budgets exclude driver allocations and total process RSS.

## Validation and benchmarks

### RAM-backed CPU and Metal tests

The macOS comparison uses a fixed public BLS test identity and writes one standard single-member strength-2 `.gplot` at a time. **Never farm these test plots.** Each run checks the group metadata, recovers a proof and validates it on the CPU. The runner hashes the file, deletes it and compares the CPU and Metal digests. At k28 look for `device_resident=true`. Smaller plots use Metal hashing with CPU sorting and matching.

Use two fresh RAM disks, for example a 3 GiB build volume named `DGXPlotRAM` and a 1.25 GiB test volume named `DGXPlots`. Both must be mounted `ram://` images. The following example runs from the repository root with the standard Apple Silicon Rust toolchain and a populated Cargo cache. The offline build stops if a dependency is missing.

```sh
(
  set -eu
  build=/Volumes/DGXPlotRAM
  plots=/Volumes/DGXPlots
  python3 -B -c 'from pathlib import Path
from plotter.mac_ram import require_ram_disk
import sys
for path in sys.argv[1:]:
    require_ram_disk(Path(path))' "$build" "$plots"
  export RUSTUP_HOME="$HOME/.rustup"
  toolchain="$RUSTUP_HOME/toolchains/stable-aarch64-apple-darwin"
  export PATH="$toolchain/bin:$PATH"
  export DYLD_FALLBACK_LIBRARY_PATH="$toolchain/lib:/usr/local/lib:/usr/lib"
  export CARGO_HOME="$build/cargo" CARGO_TARGET_DIR="$build/target"
  export CARGO_BUILD_BUILD_DIR="$build/target" CARGO_INCREMENTAL=0
  export TMPDIR="$build/tmp/" TEMP="$build/tmp" TMP="$build/tmp"
  export CLANG_MODULE_CACHE_PATH="$build/clang" XDG_CACHE_HOME="$build/cache"
  mkdir -p "$TMPDIR" "$build/home" "$build/cache" "$CARGO_HOME/registry"
  cp -R "$HOME/.cargo/registry/index" "$HOME/.cargo/registry/cache" "$CARGO_HOME/registry/"
  cp -R "$HOME/.cargo/git" "$CARGO_HOME/"
  export HOME="$build/home"
  cargo build --release --frozen -j 6 -p dg_xch_plotter --features vulkan --example mac_gplot
  cp "$CARGO_TARGET_DIR/release/examples/mac_gplot" "$plots/mac_gplot"
)
```

Eject the build RAM disk to reclaim its memory before running k28. Start with k18 and check memory pressure before scaling up.

```sh
plots=/Volumes/DGXPlots
python3 -B plotter/mac_ram.py "$plots" --binary "$plots/mac_gplot" --k 18
DGX_POS2_PROFILE=1 python3 -B plotter/mac_ram.py "$plots" --binary "$plots/mac_gplot" --k 28
```

Use `--backend cpu` or `--backend metal` to run just one backend. For this fixture the k28 entry limit is 272 million and the managed budgets are 9,216 MiB for CPU and 10,240 MiB for Metal. These limits exclude the RAM disk, process overhead and driver allocations. The runner checks macOS memory pressure and system swap-outs every 250 ms during plotting. It stops on elevated pressure or new swap-outs. The OS can still page memory between checks. The regular CLI stages partial files beside `--output`, so keep the output on the RAM disk too.

#### Apple Silicon k28 results

Five paired runs on an M4 Pro with 24 GiB of unified memory and 20 GPU cores used the k28 strength-2 fixture above and a 1.375 GiB RAM disk. CPU ran first in three pairs and Metal ran first in two. Times include plotting and writing the group and exclude proof recovery and file hashing.

| Backend | Median plot time | Range |
|---|---:|---:|
| CPU, 14 workers | 6.591 s | 6.582–6.701 s |
| Metal, CPU targets | 6.545 s | 6.537–6.676 s |

Metal finished 25–58 ms earlier in each pair. Sorting and index construction took a combined median of 0.999 s on Metal. With `DGX_POS2_PROFILE=1`, `indexed=true` means the sort timing includes index construction. All ten files were 1,002,673,128 bytes, had the same SHA-256 digest and passed proof verification. The system recorded no additional swap-outs.

### k28 plot comparison

Converting **the same single-member k28 strength-2 group** from standard `.gplot` to experimental DGXP v1 saved **44.02 MiB (4.60%)**. The file shrank from 1,002,832,556 to 956,674,199 bytes. CPU transcoding and CUDA plotting produced identical DGXP bytes. Export restored the original standard file byte for byte.

Each row below shows one independent k28 strength-2 BLS plot created with [CUDA automatic sizing](cuda/README.md#standard-chia-plots). Wall time covers the full process, including startup and writing to a RAM disk. File sizes vary with plot identity.

| GPU | Format | File size | Wall time | Peak VRAM above idle | Peak host RAM (RSS) |
| --- | --- | ---: | ---: | ---: | ---: |
| RTX 3070 Ti (8 GiB) | Standard `.gplot` | 956.3 MiB | 4.26 s | 5,350 MiB | 141 MiB |
| RTX 3070 Ti (8 GiB) | DGXP v1 `.dgplot` | 912.2 MiB | 98.18 s | 5,350 MiB | 8,374 MiB |
| RTX 5090 (32 GiB) | Standard `.gplot` | 956.2 MiB | 1.72 s | 9,890 MiB | 150 MiB |
| RTX 5090 (32 GiB) | DGXP v1 `.dgplot` | 912.2 MiB | 15.11 s | 9,890 MiB | 6,280 MiB |

On the 3070 Ti, the CPU found the repeated patterns for DGXP and sent the remaining fragments back to the GPU for encoding. The 5090 had enough VRAM to find the patterns on the GPU. An earlier DGX CUDA build reproduced both DGXP files byte for byte.

### Standard plot throughput

These batches used single-member k28 strength-2 BLS `.gplot` files on the same Linux host with RAM-backed output. DGX used automatic sizing. The historical xchplot2 v0.17.0 native CUDA runs used `--max-vram 7000M` on the 3070 Ti and no explicit VRAM cap on the 5090.

| GPU | Plotter | Measured plots | Mean time/plot | Plots/hour | Peak VRAM above idle | Peak host RAM (RSS) |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| RTX 3070 Ti | DGX CUDA | 12 | 3.228 s | 1,115 | 5,352 MiB | 1,199 MiB |
| RTX 3070 Ti | xchplot2 | 8 | 3.311 s | 1,087 | 5,446 MiB | 3,320 MiB |
| RTX 5090 | DGX CUDA | 24 | 0.771 s | 4,667 | 9,892 MiB | 1,214 MiB |
| RTX 5090 | xchplot2 | 32 | 1.057 s | 3,405 | 9,924 MiB | 5,632 MiB |

DGX throughput was **2.6% higher on the 3070 Ti** and **37.1% higher on the 5090** in these runs. Each completed batch contained five plots on the 3070 Ti or nine on the 5090. Timing excludes the first plot in each batch. Hourly rates extrapolate from the unrounded means. Memory columns show the highest recorded peaks across those batches. Writing to a physical disk can limit throughput.

### DGXP v1 at k28

Thirteen strength-2 members in groups of 1, 3 and 9 on an RTX 5090 averaged **956,455,785 bytes per member** including all file overhead. That is 3.19% below the [988,009,621-byte sizing reference](../core/src/consensus/pot_iterations.rs) for a 256-member standard group. Sizes vary with plot identity and strength.

The [farm replay](#cold-reads-and-spinning-disks) used cold SATA SSD reads, an RTX A4000 and up to two verified proofs per signage point. At the configured activation filter, single-member strength-2 files required about 67 MiB of logical reads per pass. Strength 4 required about 31 MiB and had one quarter the pass probability.

Each row covers 64 consecutive simulated signage points. The last two columns estimate queue-inclusive latency at 120 MiB/s per disk and 15 ms per positioning operation. The SSD column measures serial service, including recovery. The model uses a 9.375-second interval and a 20-second deadline.

| Strength | Simulated groups | Disks | Seed | Verified proofs | SSD mean | HDD p95 | HDD max |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 2 | 4,096 | 1 | 42 | 124 | 4.28 s | 15.87 s | 16.93 s |
| 4 | 16,384 | 1 | 1912 | 119 | 3.95 s | 8.10 s | 9.18 s |
| 4 | 40,960 | 4 | 42 | 128 | 5.49 s | 9.41 s | 9.97 s |

These are SSD replays over one real file per modeled disk with synthetic group IDs. The first run exceeded the signage interval on 42 points, leaving little room for slower media or additional proofs. Test the actual drive, group sizes, filter width and pool difficulty before sizing a farm. The example's proof cap is a stress-test setting.

**Group size matters on a single spindle.** With the same disk assumptions and seed 42, 1,365 three-member strength-2 groups pushed 11 of 32 points past 20 seconds in the queue model. Peak latency reached 35.02 seconds even though the SSD completed every point within 6.44 seconds. The model retains the full backlog, including work that a live farmer might cancel. Start with single-member files on a spinning disk.

### Legacy files

The historical benchmarks below cover legacy single plots. CPU, CUDA and Vulkan k28 strength-2 output matched the legacy reference byte for byte. AMD k30 creation and reference-reader checks also passed. The k32 checks covered individual kernels only.

Use the `chia-pos2 0.6.0` reference writer for legacy `.plot` tests. For a grouped `.gplot`, use a group-aware verifier such as `chia_rs 0.56.1` and supply the member index and meta group.

Recorded sequential k28 medians, including durable writes, were **6.38 s** on an RX 6800 XT (RADV) and **9.23 s** on an RTX A4000, using a Ryzen 9 5950X. The devices differed, so these timings cannot rank the backends.

For reproducible comparisons, use identical plot identities, thread counts and output durability. Build before timing, run one workload at a time and record driver versions and temperatures. `DGX_POS2_PROFILE=1` reports phase timings. The ignored benchmark and reference adapter live in `src/benchmark.rs` and `tests/reference_writer.cpp`.

[Farmer](../farmer/README.md) · [CUDA helper](cuda/README.md) · [Desktop](../gui/README.md)
