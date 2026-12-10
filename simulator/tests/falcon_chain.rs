#![cfg(feature = "falcon")]
use dg_xch_core::{
    blockchain::sized_bytes::Bytes32, consensus::chain_definition::ChainDefinition,
    signatures::falcon_block::FalconBlock,
};
use dg_xch_node::{Engine, NativePrimitives, falcon::FalconPrimitives};
use dg_xch_simulator_lib::{
    chain::ChainBuilder, error::SimError, falcon::FalconFarming, pos2::PlotSet,
};
use dg_xch_stores::{SqliteStore, traits::BlockStore};
use std::sync::Arc;

#[tokio::test]
#[ignore = "creates native CPU plots and verifies native VDFs"]
async fn falcon_chain_uses_native_consensus_and_rejects_bad_witnesses() {
    let directory = tempfile::tempdir().unwrap();
    let mut definition = ChainDefinition::falcon_development("dg_xch/falcon/integration/v1".into());
    definition.chia_hf2_activation_height = std::env::var("DGX_FALCON_TEST_HF2_HEIGHT")
        .ok()
        .map(|height| height.parse().expect("invalid DGX_FALCON_TEST_HF2_HEIGHT"));
    let constants = definition.constants().unwrap();
    let farming = FalconFarming::default();
    let keys = (0..12)
        .map(|_| farming.create_keys(constants.genesis_challenge).unwrap())
        .collect();
    let plots =
        PlotSet::setup_keys_for_constants(&directory.path().join("plots"), keys, 2, &constants)
            .unwrap();
    let store = Arc::new(
        SqliteStore::open(&directory.path().join("producer.sqlite"))
            .await
            .unwrap(),
    );
    let replica_path = directory.path().join("replica.sqlite");
    let mut chain = ChainBuilder::new_with_primitives(
        store.clone(),
        FalconPrimitives::default(),
        constants,
        plots,
        Bytes32::const_new([0x37; 32]),
    );
    chain.set_authorization_factory(Arc::new(move |block| farming.primitives(block, &constants)));
    let target = std::env::var("DGX_FALCON_TEST_BLOCKS")
        .ok()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(3);
    let mut records = std::collections::HashMap::new();
    for height in 0..target {
        // The replica reopens its archive and starts with an empty MMR cache each block.
        let replica = Arc::new(SqliteStore::open(&replica_path).await.unwrap());
        let outcome = if height == 0 {
            chain.farm_genesis().await
        } else {
            match chain.farm_next_tx().await {
                Err(SimError::SubSlotExhausted) => chain.farm_next_slot().await,
                other => other,
            }
        };
        outcome.unwrap_or_else(|e| panic!("height {height}: {e}"));
        let context = chain.engine().primitives().block().unwrap().clone();
        assert_eq!(context.block.height(), height);
        let last_tx = dg_xch_core::consensus::get_block_challenge::pre_sp_tx_block_height(
            &constants,
            &records,
            context.block.prev_header_hash(),
            context.block.reward_chain_block.signage_point_index,
            context.block.finished_sub_slots.len(),
        )
        .unwrap();
        assert_eq!(
            context.block.version,
            u8::from(constants.chia_hf2_active(last_tx))
        );
        if height == 0 && constants.chia_hf2_active(0) {
            assert!(context.block.finished_sub_slots.len() >= 2);
        }
        let header_hash = context.block.header_hash().unwrap();
        records.insert(
            header_hash,
            store.get_block_record(&header_hash).await.unwrap().unwrap(),
        );

        let encoded = context.to_bytes().unwrap();
        let decoded = FalconBlock::from_bytes(&encoded, constants.genesis_challenge).unwrap();
        assert_eq!(decoded, context);
        let mut bad = context.clone();
        bad.header[0].signature[41] ^= 1;
        assert!(FalconPrimitives::new(bad, &constants).is_err());
        let mut missing = context.clone();
        missing.header.pop();
        assert!(FalconPrimitives::new(missing, &constants).is_err());
        assert!(FalconBlock::from_bytes(&encoded, Bytes32::default()).is_err());
        let mut old = Engine::new(replica.clone(), NativePrimitives, constants);
        assert!(old.add_block(&context.block).await.is_err());
        if context.block.version == 1 {
            let mut altered = context.clone();
            let reward = &mut altered.block.reward_chain_block;
            let mut root = reward.header_mmr_root.unwrap_or_default().const_bytes();
            root[0] ^= 1;
            reward.header_mmr_root = Some(root.into());
            altered.block.foliage.reward_block_hash = reward
                .hash_for_constants(&constants.proof_rules_at_height(last_tx))
                .unwrap();
            let primitives = FalconPrimitives::new(altered.clone(), &constants).unwrap();
            let mut invalid = Engine::new(replica.clone(), primitives, constants);
            let rejection = invalid.add_block(&altered.block).await.unwrap_err();
            assert!(
                matches!(
                    rejection,
                    dg_xch_node::NodeError::Consensus(
                        dg_xch_core::errors::ChiaError::InvalidHeaderMmrRoot
                    )
                ),
                "unexpected MMR rejection at {height}: {rejection}"
            );
        }
        let primitives = FalconPrimitives::new(decoded, &constants).unwrap();
        let mut validator = Engine::new(replica.clone(), primitives, constants);
        validator.add_block(&context.block).await.unwrap();
        if constants.chia_hf2_active(0) && height == 0 {
            assert!(
                replica
                    .get_mmr_checkpoint(&header_hash)
                    .await
                    .unwrap()
                    .is_some()
            );
        }
        assert_eq!(
            store.get_peak().await.unwrap(),
            replica.get_peak().await.unwrap()
        );
        eprintln!(
            "Falcon native chain height={height} header={} header_signatures={} bytes={}",
            context.block.header_hash().unwrap(),
            context.header.len(),
            encoded.len()
        );
    }
}
