# dg_xch_pos2

Native Rust PoS2 hashing, fragments, quality chains, verification, and RAM plotting. Chia's implementation is not a runtime dependency.

## Plot formats

Use standard `.gplot` for Chia-compatible groups. To opt into **experimental DGXP v1** compression, give the [plotter](../../plotter/README.md) a `.dgplot` destination. Converting between the two formats preserves the group identity and proof rules. Export to `.gplot` for Chia tools. Legacy single-member `.plot` files remain supported.

Use BLS on Chia. All three PoS2 formats also support Falcon on DGX development chains configured for the corresponding proof rules. Chia does not yet support Falcon.

## Use in Rust

From a top-level workspace package:

```toml
[dependencies]
dg_xch_pos2 = { path = "../proof_of_space/pos2" }
```

Enable `vulkan` for hardware compute. This feature selects native Metal on Apple platforms and Vulkan elsewhere. The `resident` feature enables backend-independent GPU orchestration.

```rust,no_run
use dg_xch_pos2::{compact::CompactPlot, params::ProofParams, plotting::PlotLimits};
use std::sync::atomic::AtomicBool;

fn main() -> Result<(), std::io::Error> {
    let params = ProofParams::for_group([42; 32].into(), 0, 0, 18, 2)?;
    let cancelled = AtomicBool::new(false);
    let plot = CompactPlot::build(params, PlotLimits::default(), &cancelled)?;
    println!("table entries: {:?}", plot.table_counts);
    Ok(())
}
```

This example builds the first member of a k18 test group in memory using a sample group ID. Use `ProofParams::for_group(group_id, index, meta_group, k, strength)` for either grouped format and `ProofParams::new(plot_id, k, strength, testnet)` for a legacy plot.

## Main interfaces

- `CompactPlot` keeps compact entries and final fragments instead of full witnesses.
- `build_with_engine` accepts a CPU or GPU hash engine; `NativePlot` retains full witnesses for reference work.
- `solver` recovers qualifying proofs from fragments without rebuilding full plotting tables.
- `compact::resident` shares backend orchestration and budget accounting.
- `vulkan_full::build_device` keeps k28 strength-2 tables on the GPU; its packed-chunk reader feeds the plotter's shared writer.

On Apple Silicon, the partitioned CPU matcher for k28 strength 2 builds a 32 MiB bitmap of occupied targets after releasing the input arena. It groups the remaining lookups into 512 bins per section and key. Each bin addresses 32,768 consecutive targets so workers can reuse the same small region of the index. The memory budget includes query storage and partially filled pages. Set `DGX_POS2_PROFILE=1` to see the selected layout and per-table timings.

The full-resident Metal matcher uses four lanes per left row on Apple Silicon. When the combined budget has another 128 MiB available, it uses the CPU's ARM AES instructions to prepare the next batch of lookup targets during the current Metal dispatch. Metal handles the index lookups, pair evaluations and output. The target buffer follows the lookup table in the same read-only binding. The CPU and GPU use the same plot ID, row metadata and four keys per row.

Set `DGX_METAL_CPU_TARGETS=0` to compute the targets on the GPU as well. With `DGX_POS2_PROFILE=1`, check `cpu_targets` on the `pos2_metal_resident selected` line and the three `matching_` timings. If the extra buffers do not fit, target generation stays on the GPU.

For k28 strength 2, Metal sorts the three match inputs by the upper 16 bits in two radix passes. Each workgroup then sorts one prefix by the lower 12 bits and writes its lookup ranges into the existing index buffer. Matches consume every row in a range, so the order within equal keys can vary. The final fragment sort remains stable. If a prefix exceeds 16,384 rows or the plot uses host-visible scratch, the plotter falls back to the full radix sort and separate index construction.

When a `sort_` profile line shows `indexed=true`, its time includes index construction. Add the four sort times and three index times when comparing with earlier builds.

Grouped plots support even k18–k28 and cap strength at the smaller of 17 and `k - 3`. Network rules further restrict size and strength. Legacy plots support even k18–k32 and strengths 2 through `k - section_bits - 1`, with separate mainnet and testnet hash domains. Metal and Vulkan share WGSL kernels. The CUDA helper uses Rust kernels.

Always supply cancellation and realistic work/memory limits. `CompactPlot::memory_required` reports managed CPU buffers, not total process memory. Unsupported resident configurations can use GPU hashing with host matching; execution errors do not silently fall back to CPU.

For installation, file creation, hardware requirements, and validation results, see the [plotter](../../plotter/README.md). Network eligibility also depends on activation, difficulty, and plot filters.
