# dg_xch_pos

Compatibility facade and consensus dispatch for PoS1 and PoS2.

Proof versions follow Chia's activation and phase-out rules. Shared entropy code lives in `pos_common`; version-specific algorithms stay in their own packages.

## Usage

Existing PoS1 imports remain available through this facade. New version-specific consumers can depend on `dg_xch_pos1` or `dg_xch_pos2` directly. Use `verify_at_signage_point` or `verify_and_get_quality_string_with_filter` for grouped PoS2. Both provide the filter challenge, signage point index and previous transaction height required for validation. The simpler `verify_and_get_quality_string` supports PoS1 and legacy PoS2.

From another top-level workspace crate, add a local dependency:

```toml
[dependencies]
dg_xch_pos = { path = "../proof_of_space" }
```

Adjust the dependency path for your project. This is a library; install [dgx](../cli/README.md) to run services.

Plot I/O uses the core `network` feature, which requires a TLS provider. The default is `aws-lc`. If you previously built this package with `--no-default-features`, add `--features aws-lc` to retain the same provider, or select `--features ring` to use ring.

## Related packages

- [Repository overview](../readme.md)
- [plotter](../plotter/README.md)
