use dg_xch_core::blockchain::full_block::FullBlock;
use dg_xch_core::consensus::constants::MAINNET;
use dg_xch_core::protocols::full_node::RespondBlocks;
use dg_xch_node::NativePrimitives;
use dg_xch_node::engine::run_body_expensive;
use dg_xch_serialize::{ChiaProtocolVersion, ChiaSerialize};
use std::io::Cursor;

// The mainnet wall at 9,599,629: release 3.0.4 rejected the block with `InvalidBlockSolution`
// (its generator raised) and every mainnet node froze at 9,599,628. The window is blocks
// 9,599,629..9,599,660 as served by a reference Chia node, re-encoded as `RespondBlocks`. Every
// transaction block must execute to exactly its declared `transactions_info.cost` and its
// aggregate signature must verify.
#[test]
fn mainnet_9599629_9599660_costs_are_exact() {
    let blocks = RespondBlocks::from_bytes(
        &mut Cursor::new(&include_bytes!("fixtures/blocks_9599629_9599660.bin")[..]),
        ChiaProtocolVersion::default(),
    )
    .expect("RespondBlocks deserializes")
    .blocks;
    assert_eq!(blocks.first().map(FullBlock::height), Some(9_599_629));
    assert_eq!(blocks.last().map(FullBlock::height), Some(9_599_660));

    let primitives = NativePrimitives;
    let mut generator_blocks = 0u32;
    let mut failures = Vec::new();
    for block in &blocks {
        if block.generator_program().is_none() {
            continue;
        }
        generator_blocks += 1;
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
        match run_body_expensive(&primitives, &MAINNET, block, &[], true) {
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
    assert_eq!(generator_blocks, 6);
    assert!(failures.is_empty(), "cost walls:\n{}", failures.join("\n"));
}
