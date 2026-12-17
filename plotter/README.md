# dg_xch_plotter

Native Rust PoS2 plotting, file inspection, and proof recovery. Plotting uses RAM rather than temporary disk tables and does not need a synchronized node.

## Install and create a plot

From the repository root:

```sh
cargo install --path cli --locked
dgx init
dgx plotter --help
```

Supply your farmer public key and portable plot's pool-contract puzzle hash as hex. Neither value is a private key.

```sh
dgx plotter create \
  --output /home/user/.dgx/data/plots/k28.gplot \
  --farmer-key "$FARMER_PUBLIC_KEY" --contract "$POOL_CONTRACT_HASH" \
  --k 28 --strength 2 \
  --memory-mib 12288 --max-entries 310000000 --max-work 10000000000

dgx plotter inspect /home/user/.dgx/data/plots/k28.gplot
```

The output directory must exist; existing files are never overwritten. Use `--pool-key "$POOL_PUBLIC_KEY"` instead of `--contract` for a pool-public-key memo. A portable plot still needs an on-chain PlotNFT and pool setup.

The example creates a single-member group. Chia testnet11 activates PoS2 at height 5,086,000. Chia mainnet still reserves `0xFFFFFFFA` as a placeholder. Keep existing farms until mainnet activation and proof eligibility are confirmed.

## Formats and resources

The output extension selects the PoS2 format.

- `.gplot` uses the grouped format in `chia-pos2 1.0.1`. Members start at index zero. Set `--group-size` to write multiple members. The writer retains fragments from earlier members, so larger groups require more RAM.
- `.dgplot` selects experimental DGX storage for a single-member group at index zero. It keeps the group identity, memo and exact fragments. Use matching DGX reader, farmer and CUDA helper versions. Chia tools require a standard `.gplot`.
- Chia mainnet and testnet11 specify k28. Their maximum eligible strength is 17 minus the current base filter width. At activation, that permits strengths 2–8 on mainnet and 2–9 on testnet11 under the current schedule.
- `.plot` uses the legacy DGX PoS2 format. Its even k18–k32 range and separate `--testnet` hash domain apply to legacy plots. Grouped plots use the same hashing rules across networks.
- Pass `--experimental-size` for sizes other than k28. Grouped plots support even k18–k28.

CPU table budgets are roughly 9.04 GiB for k28, 36.04 GiB for k30, and 144.04 GiB for k32, **plus** process overhead. Higher strengths increase work sharply. The default 512 MiB limit is intentionally too small for large plots.

Checkpoint/resume, disk-backed sorting, and format-2 Benes plots are not implemented. Full k32 plotting has not been validated on available hardware.

## Experimental packed plots

Choose a `.dgplot` output for direct creation or convert a single-member group in either direction. The converter leaves the source intact and refuses to overwrite a destination. Keep the backup outside watched plot directories. Both copies have the same plot identity and only one can farm. Keep the original until you verify the conversion. Export requires enough fragments per standard chunk for Chia's FSE encoder.

DGXP v1 uses Golomb codes with about 256 fragments per region for fast random reads. The optional `--dense` mode writes DGXP v2 using a single finite-state entropy coder with about 2,048 fragments per region. It saves more space and decodes a larger region for each random lookup. Both versions use the same extension. The reader selects the decoder from the file header.

```sh
dgx plotter transcode original.gplot packed.dgplot
dgx plotter transcode --dense packed.dgplot dense.dgplot
dgx plotter transcode dense.dgplot restored.gplot
cargo run --release -p dg_xch_plotter --example packed -- compare original.gplot dense.dgplot --exhaustive
```

You can also convert directly from `.gplot` with `--dense`. The comparison alternates read order for the same ranges and challenges. The optional exhaustive pass compares every fragment. Use a RAM disk for both files to measure the codecs separately from storage latency.

## GPUs and proof checks

```sh
dgx plotter devices
```

For AMD or another hardware Vulkan adapter, add `--backend vulkan --device 0` to the creation command, using the ordinal from the device list. NVIDIA can use the [CUDA helper](cuda/README.md), selected in the GUI by absolute path.

Both full-resident k28 strength-2 pipelines keep intermediate tables, sorting, matching, and output packing on the GPU. A 12 GiB managed budget covers the standard pipeline. Available VRAM and device limits still matter. Other settings use lower-memory or GPU-hashing/CPU-matching paths. CUDA can also compress single-member `.gplot` regions on the GPU. The CPU writes the directory and publishes each file.

GPU errors do not silently select CPU. Vulkan software adapters are rejected. CUDA and Vulkan ordinals are independent; macOS UI rendering is separate from compute support.

To recover proofs for a challenge:

```sh
dgx plotter prove-plot /home/user/.dgx/data/plots/k28.gplot \
  --challenge "$CHALLENGE_HEX"
```

Use `--index` to select a group member. An arbitrary challenge may have no proofs. Inspection checks file structure. Proving reads the relevant chunks and verifies each recovered proof. To verify a grouped proof separately, supply `dgx plotter verify` with `--group-id`, `--index`, `--meta-group`, `--challenge`, `--proof`, and the matching size and strength.

## Library use

`create_in_memory` and `create_in_memory_with_engine` return bounded file bytes. `PlotReader::from_reader` accepts an in-memory cursor or another seekable reader. The shared writer consumes compact fragments from [dg_xch_pos2](../proof_of_space/pos2/README.md).

Set explicit memory, entry, work, and cancellation limits. Managed budgets exclude driver allocations and total process RSS.

## Validation and benchmarks

The historical benchmarks below cover legacy single plots. CPU, CUDA, and Vulkan k28 strength-2 output matched the legacy reference byte-for-byte. AMD k30 creation and reference-reader checks also passed. The k32 checks covered individual kernels only.

Use the `chia-pos2 0.6.0` reference writer for legacy `.plot` tests. For a grouped `.gplot`, use a group-aware verifier such as `chia_rs 0.56.1` and supply the member index and meta group.

Recorded sequential k28 medians, including durable writes, were **6.38 s** on an RX 6800 XT (RADV) and **9.23 s** on an RTX A4000, using a Ryzen 9 5950X. These are different GPUs, not a controlled backend ranking or a comparison with Chia's GPU plotter.

For reproducible comparisons, use identical plot identities, thread counts, and output durability. Build before timing, run one workload at a time, and record driver versions and temperatures. `DGX_POS2_PROFILE=1` reports phase timings. The ignored benchmark and reference adapter live in `src/benchmark.rs` and `tests/reference_writer.cpp`.

[Farmer](../farmer/README.md) · [CUDA helper](cuda/README.md) · [Desktop](../gui/README.md)
