# dg_xch_gui

Native egui/wgpu desktop for Chia wallets, node status, farming, and plotting. No browser or JavaScript runtime.

## Install and launch

From the repository root on Linux or macOS:

```sh
cargo install --path cli --locked
dgx init
dgx gui
```

On Windows with the MSVC toolchain, install with `cargo install --path cli --locked --no-default-features --features desktop,vulkan` instead; that build connects to a separate node. The published `dgx.exe` is built with the GNU toolchain and includes the node.

See the [root guide](../readme.md) for build prerequisites and the visual walkthrough. Start a local node with `dgx full-node` in another terminal.

## Connect and use

**Settings** defaults to Chia mainnet and the local node on port 8444. For another node, supply its RPC endpoint, trusted private CA, and client certificate/key. Chia reference nodes commonly use port 8555. Mainnet's trusted genesis header is built in.

- **Wallets:** create or import accounts and unlock several at once. Balances update in the background.
- **Node:** height, cumulative weight, sync status, mempool capacity, and local diagnostics.
- **Farm:** start an account-backed farmer or load existing YAML. Pool settings are read from the pool before you edit them.
- In **Plots**, choose an output directory and a CPU or GPU backend. The GUI generates filenames automatically and can plot during node sync.
- **Tools:** address conversion, CAT2/NFT1 creation, and XCH/CAT2/NFT1 offers with royalty review.

The GUI owns its embedded farmer, not the separately launched node. Closing it stops farming and wallet polling. Lock accounts and stop farming before changing endpoints.

![Connection settings](screenshots/preferences-garden-selection.png)

## Plot formats

The GUI creates **standard Chia-compatible `.gplot` files** by default on networks using grouped PoS2. Networks using the earlier single-plot rules still produce `.plot` files. The selected network also determines the signature scheme. Chia uses BLS. [Falcon](../plotter/README.md#falcon-development-chains) requires a Falcon-enabled build and a compatible development chain.

**DGXP v1 is experimental and opt-in.** The GUI can discover `.dgplot` files in configured plot directories, but it has no DGXP creation switch. To try compression, choose a `.dgplot` output in the [command-line plotter](../plotter/README.md#dgxp-v1-compression) or the [CUDA helper](../plotter/cuda/README.md). Use a compatible DGX farmer for these files.

## Developer integration

`runner::run` runs on the main thread through `dgx`. `AppPaths::discover` loads the initialized profile; `DGX_CONFIG_DIR` overrides discovery. Linux defaults are `~/.dgx/config` and `~/.dgx/data`; other platforms use their native application directories.

The `theme` module holds shared colors and typography. Garden light is the default; Forest dark is optional. Sora fonts are bundled locally. Preserve visible action feedback and use stable widget IDs for account-specific inputs.

For a display-backed smoke check:

```sh
dgx gui --smoke-test
```

On headless Linux, use `xvfb-run -a dgx gui --smoke-test`. This renders temporary UI state without sending funds or starting farming.

CUDA requires a separately built helper configured by absolute path. Vulkan supplies AMD compute; Metal UI rendering on macOS does not imply PoS2 GPU compute support. See [plotter limits](../plotter/README.md) and [wallet support and backups](../wallet/README.md) before using real funds.
