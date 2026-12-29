# dg_xch_farmer

An integrated Chia farmer and harvester, based on FastFarmer. Each instance connects directly to its full node; no central fleet farmer is required.

## Install and run

From the repository root:

```sh
cargo install --path cli --locked
dgx init
dgx farmer --config /home/user/.dgx/config/farmer.yaml
```

Use an existing compatible FastFarmer configuration, or start an account-backed farmer from `dgx gui`. A minimal mainnet YAML looks like:

```yaml
selected_network: mainnet
ssl_root_path: /home/user/.dgx/config/ssl
fullnode_ws_host: localhost
fullnode_ws_port: 8444
fullnode_rpc_host: localhost
fullnode_rpc_port: 8444
payout_address: REPLACE_WITH_YOUR_XCH_ADDRESS
farmer_info:
  - farmer_secret_key: REPLACE_WITH_DERIVED_FARMER_KEY_HEX
    pool_secret_key: REPLACE_WITH_DERIVED_POOL_KEY_HEX
pool_info: []
harvester_configs:
  druid_garden:
    plot_directories: [/home/user/.dgx/data/plots]
metrics: null
```

Replace the keys, address, and paths before use. This YAML contains plaintext farming keys; restrict access and never store a mnemonic in it. GUI account mode derives keys in memory instead. Chia reference nodes commonly use RPC port 8555; use their matching TLS credentials.

## PoS2 and GPUs

The farmer discovers PoS1 and PoS2 plots and checks proof eligibility against the selected network’s activation schedule. This checkout uses the reserved Chia mainnet hard fork 2 height `0xFFFFFFFA` and a testnet11 activation height of 5,086,000.

For Chia PoS2, use standard grouped `.gplot` files and BLS keys. The farmer also recognizes [experimental DGXP v1](../plotter/README.md#dgxp-v1-compression) files created by explicitly choosing `.dgplot`. It reads them directly and leaves existing files unchanged. Keep only one copy of a plot identity in watched directories. The farmer skips duplicates, including a standard group and its compressed copy.

Existing PoS1 and single-member DGX PoS2 `.plot` files remain supported under their respective chain rules. All three PoS2 formats support BLS or Falcon. The farmer checks the plot's signature profile against the configured chain. **Chia does not yet support Falcon.** See [Falcon development chains](../plotter/README.md#falcon-development-chains).

For PoS2, add this alongside `druid_garden` under `harvester_configs`:

```yaml
  pos2:
    plot_directories: [/home/user/.dgx/data/plots]
    backend: auto
    device: 0
    memory_mib: 1024
    max_entries: 4194304
    max_work: 2000000000
    search_hashes: 100000000
    max_qualities: 32
    deadline_ms: 20000
    parallelism: 1
    disk_parallelism: 1
```

Choose `vulkan` for supported AMD/NVIDIA compute, or `cuda` with an absolute `cuda_helper` path to the [installed CUDA helper](../plotter/cuda/README.md). `auto` is the default: it prefers a working CUDA helper, then hardware Vulkan, then CPU if neither GPU backend is available. A helper installed beside `dgx` is discovered automatically. Explicit GPU selections fail rather than silently switching to CPU. Automatic fallback happens during backend selection; proof failures do not retry on CPU.

Limits apply per recovery; parallel jobs multiply memory use. Device ordinals differ between backends. Proofs are independently verified before submission, but proof counters alone do not establish accepted blocks.

For DGXP on separate Unix filesystem devices, `disk_parallelism` allows up to 16 simultaneous quality scans per signage point within `memory_mib`. Budget 256 MiB per k28 reader. Keep the default of one on a single spindle, including multiple partitions. See the [cold-read replay](../plotter/README.md#cold-reads-and-spinning-disks) before sizing a farm.

## Pool settings

Pool farming needs portable plots, an on-chain PlotNFT, and registered owner/authentication keys. An empty `pool_info` is self-farming, not pool setup.

`FarmerService::pool_settings()` reads the pool's current values; `update_pool_settings()` applies explicit edits. The GUI exposes both under **Farm → Pool settings**. Background polling never registers accounts or overwrites payout instructions or difficulty.

Private pools can set `pool_ca_certificates`. Experimental v2 accounts use `pooling_version: v2` and a URL ending in `/v2`; their synthetic PlotNFT key must match both owner and authentication configuration. V1 keys cannot be reused as a v2 identity. See the [pool package](../pool/README.md) for protocol details.

[Desktop](../gui/README.md) · [Plotter](../plotter/README.md)

## Native Gigahorse farming

Supported GH3 plots in the common plot directories are discovered automatically. The native harvester has no developer fee and does not override the configured farmer payout address. Pool fees still depend on your pool.

The default `gigahorse.backend: auto` initializes CUDA first, then Vulkan, and only then CPU. Explicit `cuda`, `vulkan`, or `cpu` settings remain available. The default CLI build includes native farmer CUDA and Vulkan support; builds without those features can only select their compiled backends. Hardware capacity and proof deadlines still determine whether a farm is viable.

The desktop Farmer pane and the CLI show native Gigahorse results. With `dgx farmer --status-file <path>`, the JSON object at `state.inventory.gigahorse` also lists plots by compression level and cumulative results since startup. Signage duration includes queue time. Block declarations count sends to the full node. Pool acceptance counts successful pool replies.
