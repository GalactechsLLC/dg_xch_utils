# Running a dg_xch Full Node

## Build

Install stable Rust, `cmake`, a C compiler, and the system zstd development package. Then build the node:

```bash
cargo build --release -p dg_xch_cli --bin dgx --no-default-features --features sqlite,coin-index,hint
```

The binary is written to `target/release/dgx`.

## Start

```bash
mkdir -p "$HOME/dg-xch-data"
./target/release/dgx full-node \
  --listen 0.0.0.0:8444 \
  --db "rocksdb://$HOME/dg-xch-data/rocks" \
  --ssl-dir "$HOME/dg-xch-data/ssl" \
  --network mainnet
```

Mainnet uses the default introducer when no peers or introducer are specified. Each distinct
`--peer host:port` reserves an outbound slot and reconnects automatically. Specify an
`--introducer host:port` alongside manual peers to use both. Use `--advertise ip:port` only
when the listener is reachable from the public network.

## Unified Portfu TLS

Portfu owns the single `--listen` socket and serves the Chia peer WebSocket, RPC, health,
metrics, and operational WebSockets on it. Peer clients connect to `/ws` with a certificate rooted
at the Chia network CA. RPC and operational routes require a certificate rooted at the private CA
under `<ssl-dir>/ca`; it is generated on first start when missing. `/health` and `/metrics` remain
public. The deprecated `--rpc` flag does not create a second listener and, when supplied, must equal
`--listen`.

The configured `--listen` address is always honored; Portfu never rewrites it to loopback. The
default `--rpc-tls private-ca` mode is appropriate for a public listener. Development mode
`--rpc-tls local` accepts Chia-CA client certificates for protected routes and therefore does not
provide private administrative isolation.

## Peer Settings

Use `dgx full-node` to configure peer settings.

- `--target-outbound` and `--target-peer-count`
- `--host-pool-capacity`, `--address-lower`, and `--address-upper`
- `--connect-timeout-secs`, `--handshake-timeout-secs`, and `--retry-timeout-secs`
- `--heartbeat-secs`, `--pong-deadline-secs`, and `--recent-peer-threshold-secs`
- `--jitter-floor`

Invalid combinations are rejected during startup. In particular, outbound peers cannot exceed total peers, address bounds must fit within the host pool, durations must be nonzero, and jitter must be between `0.0` and `1.0`.

The follow-sync fetch width now uses both standard V3 request slots for each
`--target-outbound` connection; raising the outbound target therefore raises useful network
concurrency instead of leaving extra connections idle. For a high-core-count machine, start with
`--target-outbound 32 --target-peer-count 80` (up to 64 concurrent range fetches). Increase
`--prefetch-memory-mb` if `/metrics` shows the queue repeatedly reaching its byte ceiling, and use
`--prefetch-max-inflight` only when an explicit cap is needed. Catch-up validation automatically
combines the 32-block peer responses into a CPU-sized window (up to 256 blocks), while near-tip
confirmation stays at 32 blocks for low latency. The ordered store commit remains serial; use the
window phase metrics to distinguish that limit from validation capacity.

## Storage

Supported database URLs are:

- `rocksdb://<directory>` for the embedded default
- `sqlite://<path>` for the legacy embedded store
- `postgres://<connection-string>` with the `postgres` feature
- `mmap://<directory>` with the `mmap` feature

The RocksDB and mmap directories must be writable by the node process.

RocksDB keeps every secondary index up to date as blocks are written, so there is no index
build when the node reaches the tip. `--rocksdb-cache-mb` sets the block cache; the default
is 2 GiB. A RocksDB directory written by a build before schema 2 does not open; sync a new
one.

Without `--db`, the node opens `rocks` inside its data directory (`--data-dir`, or the
profile's data directory). A bare `--db` path selects RocksDB unless it ends in `.db`,
`.sqlite` or `.sqlite3`.

### Nodes that already have a SQLite database

SQLite was the default store before RocksDB and is kept so existing nodes keep running.
Nothing is converted automatically:

- A data directory that holds `chain.db` and no RocksDB store keeps using `chain.db` when
  `--db` is not given. The node logs a warning at startup.
- `--db sqlite://<path>` still works and logs the same warning.
- To move to RocksDB, start the node with `--db rocksdb://<directory>` and let it sync. A
  `chain.db` left beside the new store is reported at startup and is never read; delete it
  when it is no longer wanted.

The rest of this section applies to the legacy SQLite store only.

### SQLite's transition to tip

Budget for the database, secondary indexes, write-ahead log (WAL) and temporary sort files.
The [December 2026 mainnet report](https://github.com/GalactechsLLC/dg_xch_utils/issues/80)
measured a roughly 190 GiB base and a 68.2 GiB puzzle-hash index after a genesis sync.
The operator estimated about **500 GiB extra** for all nine indexes with `coin-index` and
`hint`, before WAL and sort space. Actual sizes depend on the chain and database.

Choose which missing indexes to build with `--sqlite-indexes`. Only indexes supported by
the compiled features are available. Reducing the selection preserves existing indexes.

| Mode | Automatic work at tip |
| --- | --- |
| `full` (default) | Build all available indexes, including the three paging indexes. |
| `basic` | Skip `history_page`, `summary_cursor` and `parent_page`. Wallet and explorer paging can be slower. |
| `reorg` | Build only the indexes on confirmation and spend heights. |
| `off` | Skip automatic builds. A reorg can still request the two rollback indexes. |

The node starts one missing index at a time, then waits at least five seconds and checks
that it has caught up before starting the next. One `CREATE INDEX` can still hold SQLite's
only writer for hours, pausing confirmations. A restart keeps completed indexes and repeats
the interrupted statement. Keep the existing database when upgrading.

Before each build the node logs estimated growth, WAL and sort space, the selected paths,
available bytes and any shortfall. The check uses database page counts and the number of
existing indexes. It can overestimate sparse indexes, and it cannot reserve space. A disk-full error
delays the next automatic build attempt by 30 minutes. If a preflight check blocks an
on-demand rollback index, the rollback can proceed with slower scans.

Keep the database and temporary sort files on disk. Set `SQLITE_TMPDIR` before startup to a
private directory the service can write and traverse. With systemd `ProtectSystem=strict`,
include both directories in `ReadWritePaths=`. Check the logged `temp_dir` because SQLite
can fall back to `/var/tmp` when the configured directory is inaccessible.

SQLite retains indexes during catch-up by default. With `--sqlite-shed-indexes`, an
unsynced node more than 50,000 blocks behind can drop deferred indexes to speed up writes.
Returning to tip rebuilds the selected set and incurs the same time and space costs.
This option cannot be combined with `--sqlite-indexes off`.

At 1 GiB of allocated WAL, the checkpointer queues for the writer between transactions
in both bulk and near-tip sync. It retries at most once every five seconds under pressure.
A long statement, a reader holding a snapshot or slow storage can delay truncation, so
the WAL can grow beyond 1 GiB. Monitor available space throughout a build.

## Sync Modes

- The default mode validates a weight proof and then fully validates forward from its checkpoint.
- `--genesis-sync` validates the chain from height zero.
- `--sync-from <height>` selects an explicit validated starting height.

## Block Branding

Every block this node produces for its farmers carries a brand. It is `Druid Garden/v1:` unless
`--block-brand <label>` (or `DGX_FULL_NODE_BLOCK_BRAND`, or `block_brand` in the configuration
file) names another, and `--block-brand none` produces unbranded blocks. Blocks received from
other nodes are never changed.

The brand goes in the 32-byte `extension_data` of the block's foliage block data, which the
producer of a block chooses freely and no node interprets:

- bytes 0 to 15: the label, 1 to 16 printable ASCII characters, padded on the right with spaces;
- bytes 16 to 31: the first 16 bytes of `sha256(bytes 0 to 15 || unfinished_reward_block_hash)`.

The node applies the brand before it asks the farmer to sign, so farmers and harvesters need no
configuration. Rewards, pool targets and transaction selection are unaffected.

`dg_xch_core::consensus::block_brand::BlockBrand::detect` reads the brand of any block, and
`BlockBrand::is_on` checks for a particular one. Anyone can compute a brand for any label, so it
shows what a block's producer chose to write and is not proof of who farmed the block.

Recovery of historical generator references checks their hash commitments and binds them to
local chain records. References below the stored history require matching responses from two
distinct peers; recovery waits if only one peer is available. Corroboration does not protect
against colluding peers. Failed sync windows discard cached recovery references before retrying.

## Monitoring

Check both the HTTP status and the body of `/health`. After five minutes without a
confirmation during a long index build, a progressing build returns HTTP 200 with
`degraded`. If index progress also stops for over five minutes the probe returns HTTP 503.
After a long statement ends, the node allows up to a minute for confirmations to resume.
On public networks a shorter or missing peer claim alone cannot establish that the node
is caught up. With outbound peers, stale or unknown chain time and no confirmation progress
can trigger HTTP 503. Monitor confirmed height alongside maintenance activity in `/metrics`.

Prometheus metrics are served at `https://<listen-address>/metrics`. See [monitoring.md](monitoring.md) for the metric names and scrape configuration.
