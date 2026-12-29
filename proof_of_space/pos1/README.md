# dg_xch_pos1

Native PoS1 verification, plot reading, decompression, and plotting primitives.

The later phases of the original PoS1 plotting pipeline remain incomplete. Plot parsers and compressed-plot paths need continued malformed-input testing.

The farmer supports classic, BladeBit and [Gigahorse](../../plotter/README.md#gigahorse-30-pos1) PoS1 `.plot` files with BLS keys. Experimental DGXP v1 compression and Falcon development keys apply only to PoS2.

## Usage

Use `verifier` for proof checks and `plots::disk_plot` / `plots::plot_reader` for supported files. The parent `dg_xch_pos` facade preserves older imports. The integrated farmer uses these readers.

From another top-level workspace crate, add a local dependency:

```toml
[dependencies]
dg_xch_pos1 = { path = "../proof_of_space/pos1" }
```

Adjust the dependency path for your project. This is a library; install [dgx](../../cli/README.md) to run services.

Plot I/O uses the core `network` feature, which requires a TLS provider. The default is `aws-lc`. If you previously built this package with `--no-default-features`, add `--features aws-lc` to retain the same provider, or select `--features ring` to use ring.

## Related packages

- [Repository overview](../../readme.md)
- [farmer](../../farmer/README.md)
