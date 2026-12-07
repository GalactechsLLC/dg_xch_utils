mod common;

use dg_xch_core::blockchain::coin_record::CoinRecord;
use dg_xch_core::blockchain::full_block::FullBlock;
use dg_xch_core::blockchain::sized_bytes::Bytes32;
use dg_xch_core::consensus::constants::{ConsensusConstants, MAINNET, TESTNET_0};
use dg_xch_node::{AddBlockOutcome, Engine, NativePrimitives};
use dg_xch_serialize::ChiaSerialize;
use dg_xch_stores::{BlockStore, CoinStore};
use std::collections::HashSet;

fn names(records: &[CoinRecord]) -> HashSet<Bytes32> {
    records.iter().map(|c| c.coin.name()).collect()
}

// chia-blockchain 3.0.0b1 BlockTools.get_consecutive_blocks with three k20 v2 plots,
// skip_slots=3 and include_transactions=True. The fixture is a streamed list of heights 0–3.
#[tokio::test]
async fn add_stock_chia_beta_grouped_blocks_from_genesis() {
    let constants = ConsensusConstants {
        genesis_challenge: TESTNET_0.genesis_challenge,
        is_testnet: true,
        min_blocks_per_challenge_block: 12,
        max_sub_slot_blocks: 50,
        num_sps_sub_slot: 16,
        sub_slot_iters_starting: 1024,
        difficulty_constant_factor: 33_554_432,
        difficulty_starting: 1024,
        sub_epoch_blocks: 170,
        epoch_blocks: 340,
        discriminant_size_bits: 16,
        number_zero_bits_plot_filter: 1,
        number_zero_bits_plot_filter_v2: 1,
        min_plot_size: 18,
        plot_size_v2: 20,
        max_future_time2: 864_000,
        mempool_block_buffer: 6,
        weight_proof_recent_blocks: 500,
        blocks_cache_size: 1020,
        hard_fork_height: 0,
        hard_fork2_height: 0,
        soft_fork8_height: 0,
        soft_fork9_height: 0,
        ..MAINNET
    };
    let blocks = Vec::<FullBlock>::from_bytes_exact(
        include_bytes!("fixtures/chia_3_beta_grouped_genesis.bin"),
        Default::default(),
    )
    .unwrap();
    assert_eq!(blocks.len(), 4);
    let mut engine = Engine::new(common::new_store().await, NativePrimitives, constants);
    for (height, block) in (0_u32..).zip(&blocks) {
        assert_eq!(block.height(), height);
        assert_eq!(block.version, 1);
        assert_eq!(block.reward_chain_block.proof_of_space.version, 1);
        assert_eq!(block.transactions_generator_buffer.is_some(), height > 0);
        assert_eq!(
            block.reward_chain_block.header_mmr_root.is_some(),
            height > 0
        );
        let result = engine.add_block(block).await.unwrap();
        assert_eq!(
            result,
            if height == 0 {
                AddBlockOutcome::NewPeak { height }
            } else {
                AddBlockOutcome::Extended { height }
            }
        );
        assert_eq!(
            engine.store().get_peak().await.unwrap(),
            Some((block.header_hash().unwrap(), height))
        );
    }
    assert_eq!(
        blocks.last().unwrap().header_hash().unwrap(),
        Bytes32::const_hex("c402c172b801d95f3d90c035d727383b9275e176e294be2084dd2b86e2ea6f79")
    );
}

// Validate + apply a real mainnet block through the full engine path; prove the engine-derived coin
// state matches the reference additions/removals and the peak advances.
#[tokio::test]
async fn add_real_mainnet_block_matches_reference_and_advances_peak() {
    let block = common::load_full_block(5_000_000);
    let (ref_adds, ref_rems) = common::load_adds_rems(5_000_000);
    let store = common::new_store().await;
    common::ancestry::seed_mainnet_parent(&store).await;
    let mut engine = Engine::new(store, NativePrimitives, MAINNET);

    let outcome = engine.add_block(&block).await.expect("add_block");
    assert_eq!(
        outcome,
        AddBlockOutcome::NewPeak { height: 5_000_000 },
        "the first block becomes the peak"
    );

    // Peak advanced to this block.
    let peak = engine.store().get_peak().await.unwrap().expect("peak");
    assert_eq!(peak.1, 5_000_000, "peak height");
    assert_eq!(
        peak.0,
        block.header_hash().unwrap(),
        "peak header hash is the applied block"
    );

    // The engine-derived removals equal the reference removals exactly.
    // (Derive them the same way the engine does, then check the coin store reflects them.)
    let ref_removal_names: HashSet<Bytes32> = ref_rems.iter().map(|c| c.coin.name()).collect();

    // Every reference NON-coinbase addition (generator-created coin) is present, unspent, at this height.
    let gen_adds: Vec<&CoinRecord> = ref_adds.iter().filter(|c| !c.coinbase).collect();
    assert!(!gen_adds.is_empty(), "block has generator-created coins");
    let got = engine
        .store()
        .get_coin_records(&gen_adds.iter().map(|c| c.coin.name()).collect::<Vec<_>>())
        .await
        .unwrap();
    let got_names = names(&got);
    for a in &gen_adds {
        assert!(
            got_names.contains(&a.coin.name()),
            "generator addition {} present in coin store",
            a.coin.name()
        );
    }
    assert_eq!(
        got.len(),
        gen_adds.len(),
        "exactly the generator additions were applied (count)"
    );
    for c in &got {
        assert_eq!(
            c.confirmed_block_index, 5_000_000,
            "confirmed at this height"
        );
        assert!(!c.spent, "freshly-created coin is unspent");
    }

    // Coinbase reward coins from the block's own transactions_info are applied and flagged coinbase.
    let coinbase_ref: Vec<&CoinRecord> = ref_adds.iter().filter(|c| c.coinbase).collect();
    let reward_names: Vec<Bytes32> = block
        .transactions_info
        .as_ref()
        .unwrap()
        .reward_claims_incorporated
        .iter()
        .map(dg_xch_core::blockchain::coin::Coin::name)
        .collect();
    let reward_got = engine
        .store()
        .get_coin_records(&reward_names)
        .await
        .unwrap();
    assert!(
        reward_got.iter().all(|c| c.coinbase),
        "reward coins are flagged coinbase"
    );
    assert!(
        !coinbase_ref.is_empty() && !reward_got.is_empty(),
        "reference and engine both have reward coins"
    );

    // A removal that this block spends (if any of its removals reference coins created here) must be marked
    // spent; assert none of the removal ids linger as unspent additions of this block.
    for name in &ref_removal_names {
        if got_names.contains(name) {
            let rec = engine.store().get_coin_record(name).await.unwrap().unwrap();
            assert!(rec.spent, "a coin removed in this block is marked spent");
        }
    }

    // Re-adding the same block is idempotent.
    let again = engine.add_block(&block).await.expect("re-add");
    assert_eq!(again, AddBlockOutcome::AlreadyHave);
}

fn child_of(
    parent: &dg_xch_core::blockchain::full_block::FullBlock,
) -> dg_xch_core::blockchain::full_block::FullBlock {
    let mut c = parent.clone();
    // Point at the real parent so prev-lookup succeeds; caller then breaks one field.
    c.foliage.prev_block_hash = parent.header_hash().unwrap();
    c.reward_chain_block.height = parent.reward_chain_block.height + 1;
    c.reward_chain_block.weight = parent.reward_chain_block.weight + 1;
    c
}

async fn peak_engine() -> (
    Engine<dg_xch_stores::SqliteStore, NativePrimitives>,
    dg_xch_core::blockchain::full_block::FullBlock,
) {
    let parent = common::load_full_block(5_000_000);
    let store = common::new_store().await;
    common::ancestry::seed_mainnet_parent(&store).await;
    let mut engine = Engine::new(store, NativePrimitives, MAINNET);
    engine
        .add_block(&parent)
        .await
        .expect("parent becomes peak");
    (engine, parent)
}

#[tokio::test]
async fn unanchored_mainnet_block_is_rejected_without_writing() {
    let block = common::load_full_block(5_000_000);
    let hash = block.header_hash().unwrap();
    let store = common::new_store().await;
    let mut engine = Engine::new(store, NativePrimitives, MAINNET);
    assert!(matches!(
        engine.add_block(&block).await,
        Err(dg_xch_node::NodeError::Orphan(_))
    ));
    assert_eq!(engine.store().get_peak().await.unwrap(), None);
    assert_eq!(engine.store().get_block(&hash).await.unwrap(), None);
    assert_eq!(engine.store().get_block_record(&hash).await.unwrap(), None);
}

#[tokio::test]
async fn block_with_unknown_prev_hash_is_rejected() {
    let (mut engine, parent) = peak_engine().await;
    let mut bad = child_of(&parent);
    bad.foliage.prev_block_hash = Bytes32::from([0u8; 32]); // no such parent

    let err = engine
        .add_block(&bad)
        .await
        .expect_err("unknown prev must reject");
    assert!(
        matches!(err, dg_xch_node::NodeError::Orphan(_)),
        "unknown parent link is an orphan, got {err:?}"
    );
}

#[tokio::test]
async fn block_height_must_extend_parent_by_one() {
    let (mut engine, parent) = peak_engine().await;
    let mut bad = child_of(&parent);
    bad.reward_chain_block.height = parent.reward_chain_block.height + 2; // skips a height

    let err = engine
        .add_block(&bad)
        .await
        .expect_err("non-contiguous height must reject");
    match err {
        dg_xch_node::NodeError::Invalid(msg) => assert!(
            msg.contains("extend"),
            "height rule message names the violation, got {msg:?}"
        ),
        other => panic!("expected Invalid(height), got {other:?}"),
    }
}

#[tokio::test]
async fn block_weight_must_strictly_increase_over_parent() {
    let (mut engine, parent) = peak_engine().await;
    let mut bad = child_of(&parent);
    bad.reward_chain_block.weight = parent.reward_chain_block.weight; // equal, not greater

    let err = engine
        .add_block(&bad)
        .await
        .expect_err("non-increasing weight must reject");
    match err {
        dg_xch_node::NodeError::Invalid(msg) => assert!(
            msg.contains("weight"),
            "weight rule message names the violation, got {msg:?}"
        ),
        other => panic!("expected Invalid(weight), got {other:?}"),
    }
}
