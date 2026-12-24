# dg_xch_cli

`dgx` is the launcher for the desktop, full node, farmer, plotter, pool, introducer, and CPU timelord. It also provides RPC and key utilities.

## Install and start

From the repository root:

```sh
cargo install --path cli --locked
dgx init
dgx full-node
```

In another terminal, run `dgx gui`. Chia mainnet is the default. Setup asks where to store configuration, data, and plots; press Enter to accept the defaults.

Linux defaults to `~/.dgx/config` and `~/.dgx/data`. macOS and Windows use their per-user application directories. Select another profile with `dgx --config-dir /path/to/config init`, and use that same option on later commands. Reinitializing preserves existing settings and keys.

## Build options

| Installation | Command |
| --- | --- |
| Linux/macOS, all standard services | `cargo install --path cli --locked` |
| Headless Linux/macOS | `cargo install --path cli --locked --no-default-features --features hint,timelord,vulkan` |
| Windows desktop and remote-node client | `cargo install --path cli --locked --no-default-features --features desktop,vulkan` |

The default `hint` feature includes wallet coin indexes. Optional `postgres` and `mmap` features add node storage backends. CUDA needs a [separate helper](../plotter/cuda/README.md). See the [root installation guide](../readme.md#install) for system prerequisites.

## Plotting hardware

`dgx plotter create` defaults to k28 strength 2. For standard BLS batches, install the [CUDA helper](../plotter/cuda/README.md#install-and-connect) beside `dgx` to share work across visible GPUs and available CPU cores. CUB is enabled by default. Automatic mode falls back to CPU plotting when the helper or CUDA devices are unavailable.

```sh
dgx plotter create --count 100 --output ./plots \
  --farmer-key "$FARMER_PUBLIC_KEY" --contract "$POOL_CONTRACT_HASH"
```

Use an existing directory. Add `--gpu-only` for all visible CUDA GPUs, `--gpu-only --device 0` for one GPU, or `--cpu-only` to skip CUDA. Set `--cpu-workers N` to cap concurrent CPU plots. With `--cpu-workers 0`, CUDA handles every plot and the CPU can still assist with matching. See [hardware selection](../plotter/cuda/README.md#hardware-selection) for details.

## Plot formats

For standard Chia PoS2, use BLS keys and pass `--output k28.gplot` to `dgx plotter create`. The CLI uses the output extension to choose the format. Add `--group-size N` for multiple members. Existing single-member DGX PoS2 plots use `.plot`.

**DGXP v1 is experimental.** Opt in with a `.dgplot` output. To compare a standard group with its compressed copy and restore it for Chia tools, use new destination paths outside the farmer's watched directories.

```sh
dgx plotter transcode k28.gplot k28.dgplot
dgx plotter inspect k28.dgplot
dgx plotter transcode k28.dgplot restored.gplot
cmp k28.gplot restored.gplot
```

All three PoS2 formats support BLS and Falcon. Falcon requires a build with `--features falcon` and a compatible development chain. Chia does not yet support Falcon. Gigahorse PoS1 creation uses BLS. See the [plotter guide](../plotter/README.md) for key options, hardware requirements and complete creation commands.

## Commands and integration

```sh
dgx --help
dgx full-node --help
dgx farmer --help
dgx plotter -- --help
dgx pool --help
```

Service configuration examples live in their package READMEs. RPC calls need the node's trusted CA and client identity; public peer certificates are not private RPC credentials. Keep seed phrases and private keys out of command arguments and shell history.

For embedding, `dg_xch_cli_lib::run_cli` dispatches commands. Service adapters live in `src/services`; their reusable implementations stay in the respective libraries. The GUI runs on the OS main thread.

[Full node](../full-node/README.md) · [Desktop](../gui/README.md) · [Developer tools](../tools/README.md)
