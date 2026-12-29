# dg_xch_core

Shared Chia types, consensus constants, CLVM execution, protocol messages, and TLS helpers.

## Use in Rust

From a neighboring workspace package:

```toml
[dependencies]
dg_xch_core = { path = "../core", default-features = false, features = ["bls"] }
```

This configuration provides CLVM, BLS and chain types without pulling in an async runtime or TLS. Use `blockchain` for chain types and `consensus::chain_definition::ChainSelection` for network selection. `ChainSelection::default()` selects Chia mainnet.

The default features also enable PostgreSQL types and `network`. The latter provides wire protocols, async file and signal helpers, plot I/O, compute pools and TLS. Defaults use the AWS-LC provider. To use an existing TLS identity with ring, select `["bls", "network", "ring"]` with defaults disabled. Generating fresh RSA certificates requires `aws-lc`. If Cargo unifies both provider features, core's explicit provider selection uses AWS-LC.

The optional `sqlx`, `postgres`, `mysql` and `sqlite` features retain SQLx's AWS-LC TLS backend, including when core defaults are disabled. Adding a SQL profile to `network,ring` brings both providers into the dependency graph. Applications using rustls's implicit config builders in that combination should install their chosen process-wide provider at startup.

`ChiaNetwork::genesis_header_hash()` provides pinned wallet trust anchors for mainnet and testnet11. These are block header hashes, **not** the genesis challenge. The GUI uses them without trusting a hash supplied by its node.

TLS helpers separate public peer certificates from private RPC identities. On Unix, private-key files must be regular, non-symlinked, singly linked, and owner-only (usually `0600`). Windows ACL enforcement is not provided by these helpers.

This is a library. See [dgx installation](../cli/README.md) to run a node.

[Full node](../full-node/README.md) · [Serialization](../serialize/README.md)
