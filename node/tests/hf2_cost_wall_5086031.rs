use dg_xch_core::blockchain::full_block::FullBlock;
use dg_xch_core::consensus::constants::TESTNET_11;
use dg_xch_core::protocols::full_node::RespondBlocks;
use dg_xch_node::NativePrimitives;
use dg_xch_node::engine::run_body_expensive;
use dg_xch_serialize::{ChiaProtocolVersion, ChiaSerialize};
use std::io::Cursor;

// The Testnet11 wall at 5,086,031, 31 blocks after hard fork 2 activated at 5,086,000: the node
// rejected the block with `InvalidBlockCost` and its peak froze at 5,086,030. The window is the
// wire capture of 5,086,031..5,086,062 (`RespondBlocks`), byte-identical from two peers. Every
// transaction block must execute to exactly its declared `transactions_info.cost` and its
// aggregate signature must verify.
#[test]
fn testnet11_5086031_5086062_costs_are_exact() {
    let blocks = RespondBlocks::from_bytes(
        &mut Cursor::new(&include_bytes!("fixtures/blocks_5086031_5086062.bin")[..]),
        ChiaProtocolVersion::default(),
    )
    .expect("RespondBlocks deserializes")
    .blocks;
    assert_eq!(blocks.first().map(FullBlock::height), Some(5_086_031));
    assert_eq!(blocks.last().map(FullBlock::height), Some(5_086_062));

    let primitives = NativePrimitives;
    let mut generator_blocks = 0u32;
    let mut interned_blocks = 0u32;
    let mut failures = Vec::new();
    for block in &blocks {
        // `generator_program`, not `transactions_generator`: a version 1 block carries its
        // generator in `transactions_generator_buffer`.
        if block.generator_program().is_none() {
            continue;
        }
        generator_blocks += 1;
        interned_blocks += u32::from(block.version == 1);
        assert!(
            block.transactions_generator_ref_list.is_empty(),
            "unexpected generator refs at {}",
            block.height()
        );
        let declared = block
            .transactions_info
            .as_ref()
            .expect("generator block has transactions_info")
            .cost;
        match run_body_expensive(&primitives, &TESTNET_11, block, &[], true) {
            Ok((conds, verified)) => {
                assert!(verified, "aggregate signature not verified");
                if conds.cost != declared {
                    failures.push(format!(
                        "height {} version {}: computed cost {} != declared {} (delta {})",
                        block.height(),
                        block.version,
                        conds.cost,
                        declared,
                        i128::from(conds.cost) - i128::from(declared)
                    ));
                }
            }
            Err(e) => failures.push(format!(
                "height {} version {}: body run failed: {e:?}",
                block.height(),
                block.version
            )),
        }
    }
    println!("generator blocks={generator_blocks} interned={interned_blocks}");
    assert!(generator_blocks > 0 && interned_blocks > 0);
    assert!(failures.is_empty(), "cost walls:\n{}", failures.join("\n"));
}
