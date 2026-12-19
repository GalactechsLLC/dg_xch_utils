# dg_xch_plotter

Create, inspect, convert and prove plots without a synchronized node. For PoS2, the output extension selects the format.

**Falcon is not yet supported on Chia.** Use BLS keys for Chia. [Falcon](#falcon-development-chains) is a signature option for DGX development chains.

## Choose a format

| Format | How to create it | When to use it |
| --- | --- | --- |
| Standard grouped PoS2 | `dgx plotter create --output group.gplot` | Chia-compatible grouped storage (`chia-pos2 1.0.1`). Use this for interchange with Chia tools. |
| DGXP v1 grouped PoS2 | `dgx plotter create --output group.dgplot` | Lossless compression for a compatible DGX farmer. Export to `.gplot` for Chia tools. |
| Legacy DGX PoS2 | `dgx plotter create --output legacy.plot` | One member on a chain using legacy PoS2 rules. The `.plot` extension is also used by unrelated PoS1 formats. |
| [DGXT comparison layouts](#dgxt-comparison-layouts) | `.dgplot` plus an explicit test flag | Compare experimental encodings against DGXP v1. |
| [Gigahorse 3.0 PoS1](#gigahorse-30-pos1) | `dgx plotter create-gh3 --level 30` | CUDA creation of k32 OG plots at levels C29–C33. |

The [network parameters in this checkout](../core/src/consensus/constants.rs) specify k28 for Chia, a testnet11 PoS2 activation height of 5,086,000 and a mainnet placeholder of `0xFFFFFFFA`. The maximum eligible strength is 17 minus the current base filter width. At activation the configured ranges are 2–8 for mainnet and 2–9 for testnet11. Check activation and eligibility on your network before replacing existing plots.

## Install and create a plot

Run from the repository root. Use `dgx init` for first-time local setup.

```sh
cargo install --path cli --locked
dgx init
dgx plotter --help
```

Set `FARMER_PUBLIC_KEY` to your 48-byte BLS farmer public key and `POOL_CONTRACT_HASH` to your 32-byte pool-contract puzzle hash, both as hex without `0x`. For a pool-public-key memo, replace `--contract "$POOL_CONTRACT_HASH"` with `--pool-key "$POOL_PUBLIC_KEY"` using a 48-byte public key. Supply exactly one binding. Pool farming also needs an on-chain PlotNFT and [pool setup](../farmer/README.md#pool-settings).

This example makes one DGXP v1 member on the CPU. Use an existing, private output directory. The writer refuses to overwrite an existing file.

```sh
dgx plotter create --output k28.dgplot \
  --farmer-key "$FARMER_PUBLIC_KEY" --contract "$POOL_CONTRACT_HASH" \
  --k 28 --strength 2 \
  --memory-mib 12288 --max-entries 310000000 --max-work 10000000000

dgx plotter inspect k28.dgplot
```

- For **DGXP v1**, look for `layout=layered-v1` in the inspection output. The optional `--layered` flag selects the same layout. The writer encodes one member at a time.
- For a **standard group**, change the output to `k28.gplot`. The standard writer retains fragments from previous members, so increase the memory budget for larger groups.
- For a **legacy DGX plot**, change the output to `k28.plot` and keep the group size at one. Use `--testnet` for the legacy testnet hash domain on creation, proving and verification. The file does not record that choice.

For either grouped format, add `--group-size 3` to write three members in one file. Members start at index zero. Grouped plots use the same hashing rules across networks.

For sizes other than k28, add `--experimental-size`. Grouped plots support even k18–k28 and legacy plots support even k18–k32. CPU table budgets are roughly 9.04 GiB for k28, 36.04 GiB for k30 and 144.04 GiB for k32, plus process overhead. The default 512 MiB budget is for small tests. Higher strengths increase work sharply.

PoS2 creation sorts in RAM. Checkpoint/resume, disk sorting and format-2 Benes plots are unsupported. Full k32 PoS2 creation remains unvalidated.

## Experimental packed plots

DGXP v1 preserves the group identity, memo and exact fragments. Each member encodes repeated pairs of fields as rectangles and uses a three-level guide to compress the remaining fragments. At k28 strength 2, it can also store six-edge cycles using the same endpoint and mask format. The guide lives in the plot. No sidecar is needed.

**Upgrade the farmer, plotter and CUDA helper together before plotting.** Earlier builds reject the new layout. This reader also accepts earlier v1 files with a trailing index, separate directory streams or individual regions.

At k28, the member index follows the farming memo. The writer packs sorted rectangle endpoints and normally codes eight adjacent regions together with nine weighted suffix bits. Each bundled member starts with its run table, rectangles and guide. Each run keeps its directory beside its data so a cold reader can fetch both in one operation. Strengths 2–4 use four-byte table rows. A member with more than 2,048 residual fragments in any bundle uses individual regions and seven weighted bits throughout.

To compare space savings, **convert the same group**. Two independent BLS creations generate different plot identities. Work outside watched directories and keep the source until the restored file and proof checks pass.

```sh
dgx plotter transcode original.gplot packed.dgplot
dgx plotter inspect packed.dgplot
dgx plotter transcode packed.dgplot restored.gplot
cmp original.gplot restored.gplot
```

The converter preserves the source and requires a new destination. Budget up to 12 GiB of managed RAM for DGXP encoding. For multiple members, allow temporary space beside the output roughly equal to the input size, in addition to the output.

Restoration can also use scratch space. To avoid staging on k28, allow 256 MiB per member in the restore cache, for example `--restore-memory-mib 2048` for eight members. The default is 1072 MiB. The output encoder needs additional memory. Export requires enough fragments in each standard chunk for Chia's FSE encoder.

From the repository root, compare whole-file sizes, random ranges and challenge results with the bundled example. It alternates read order and reports reused and reopened reader timings. Reopening leaves the operating system's file cache intact.

```sh
cargo run --release -p dg_xch_plotter --example packed -- \
  compare original.gplot packed.dgplot --lookups 64 --passes 2
```

For one member, add `--exhaustive` to compare every fragment. For multiple members, use the byte comparison above. To move between packed layouts, restore to `.gplot` first. Renaming a file does not convert it.

### DGXT comparison layouts

These test files use the `.dgplot` extension with a distinct DGXT header. Select one flag from the table. For example, `dgx plotter transcode --ranked original.gplot ranked.dgplot` writes the ranked test layout. Use `dgx plotter inspect` to identify the layout and `dgx plotter transcode ranked.dgplot restored.gplot` to export it.

| Test layout | DGX CLI | Standalone CUDA helper | Members |
| --- | --- | --- | --- |
| Golomb (`DGXTG`) | Use the helper or Rust `packed::transcode_golomb` | `--packed` | One |
| Dense (`DGXTD`) | `transcode --dense` | `--dense` | One |
| Indexed (`DGXTI`) | `create` or `transcode` with `--indexed` | `--indexed` | One or more |
| Ranked (`DGXTR`) | `create` or `transcode` with `--ranked` | `--ranked` | One or more |
| Rectangles (`DGXTX`) | `create` or `transcode` with `--rectangles` | `--rectangles` | One or more |

## GPUs and proof checks

**Vulkan** is included in the default CLI build. Run `dgx plotter devices` and add `--backend vulkan --device 0` to the PoS2 creation or proving command, replacing `0` with the listed device ordinal. Software adapters are excluded.

**CUDA** uses the separate [NVIDIA helper](cuda/README.md). After building it for your GPU, put the executable on your path or invoke it by absolute path. This example probes device zero and creates a three-member DGXP group.

```sh
dg_xch_plotter_cuda --probe-device --device 0
dg_xch_plotter_cuda --output group.dgplot --layered --group-members 3 \
  --device 0 --k 28 --strength 2 \
  --farmer-key "$FARMER_PUBLIC_KEY" --contract "$POOL_CONTRACT_HASH" \
  --memory-mib 12288 --max-entries 310000000 --max-work 10000000000
```

For one member, omit `--layered --group-members 3`. Keep `--count` at its default of one for DGXP v1. Larger counts create independent files in an existing directory and default to standard `.gplot` storage.

For a slower disk, try a single member with `--strength 3 --max-work 20000000000` or `--strength 4 --max-work 40000000000` on the CUDA helper. These are **plotting** work limits. In our k28 trials strength 2 produced the smallest files. Strengths 3 and 4 needed more plotting work but had smaller cold reads and fewer passing groups. Check the network's filter schedule and test proof recovery on the intended farmer.

Both backends can keep k28 strength-2 table generation, sorting and matching on the GPU. Vulkan passes compact fragments to the CPU encoder. CUDA can also find rectangles, count residual labels and compute suffix intervals on the GPU. The CPU selects rectangles, constructs the guide and writes the range codes. Allow a 12 GiB managed budget plus driver overhead. Device limits, available VRAM and plot parameters determine whether the resident path is available. Explicit GPU errors stop the job. CUDA and Vulkan ordinals are independent.

To recover proofs, set `CHALLENGE_HEX` to a 32-byte challenge in hex. Use `--index` for a group member, defaulting to the first. An arbitrary challenge can return no proofs.

```sh
dgx plotter prove-plot k28.dgplot --index 0 --challenge "$CHALLENGE_HEX" \
  --memory-mib 1024 --max-entries 4194304 --max-work 2000000000
```

Inspection checks file structure. Proving verifies each recovered proof. To check one separately, encode the 32 bytes of `group_id` from `inspect` in order as hex and use the proof hex from `prove-plot`. Match the member index, meta group, size and strength.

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

Use `create` or `create_group` with a `.dgplot` destination for DGXP v1, and `packed::transcode` to convert or restore a group. The `vulkan` feature enables `vulkan::create` for one member and `vulkan::create_layered` for a DGXP v1 group. The shared writer consumes compact fragments from [dg_xch_pos2](../proof_of_space/pos2/README.md).

`create_in_memory` and `create_in_memory_with_engine` return bounded legacy plot bytes. `reader::PlotReader::from_reader` accepts a cursor or other seekable reader. Set explicit memory, entry, work and cancellation limits. Managed budgets exclude driver allocations and total process RSS.

## Validation and benchmarks

### DGXP v1 at k28

Thirteen strength-2 members in groups of 1, 3 and 9 on an RTX 5090 averaged **956,455,785 bytes per member** including all file overhead. That is 3.19% below the [988,009,621-byte sizing reference](../core/src/consensus/pot_iterations.rs) for a 256-member standard group. Sizes vary with plot identity and strength.

For a like-for-like comparison, one standard 1,002,832,556-byte group became a 956,674,199-byte DGXP file, a **4.60% reduction**. CPU transcoding and CUDA plotting produced identical DGXP bytes. Export restored the original standard file byte for byte.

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
