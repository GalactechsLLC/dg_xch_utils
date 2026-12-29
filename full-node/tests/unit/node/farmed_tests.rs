use super::super::*;
use super::tests::genesis_unfinished_block;
use crate::node::hardening::node;
use dg_xch_core::blockchain::block_record::BlockRecord;

fn key_of(block: &UnfinishedBlock) -> FarmedKey {
    let data = &block.foliage.foliage_block_data;
    FarmedKey {
        unfinished_reward_hash: data.unfinished_reward_block_hash,
        foliage_block_data_hash: data.hash().unwrap(),
    }
}

fn announcement(block: &UnfinishedBlock) -> NewUnfinishedBlockTimelord {
    NewUnfinishedBlockTimelord {
        reward_chain_block: block.reward_chain_block.clone(),
        difficulty: 1,
        sub_slot_iters: 1,
        foliage: block.foliage,
        sub_epoch_summary: None,
        rc_prev: Bytes32::default(),
        header_mmr_root: Default::default(),
        authorization: Default::default(),
    }
}

// The finished block as the follow path reports it: a header hash that is NOT the hash of the
// foliage the farmer signed, carrying what the farmer did sign.
fn confirmed(key: &FarmedKey, header: u8, fork_height: Option<u32>) -> ConfirmedDelta {
    let records: Vec<BlockRecord> =
        serde_json::from_str(include_str!("../../fixtures/block_records.json")).unwrap();
    ConfirmedDelta {
        delta: dg_xch_node::BlockDelta {
            header_hash: Bytes32::from([header; 32]),
            prev_hash: Bytes32::from([0xB0; 32]),
            height: 101,
            weight: 1_350,
            timestamp: 0,
            record: records[0].clone(),
            additions: Vec::new(),
            removals: Vec::new(),
            hints: Vec::new(),
            unfinished_reward_hash: key.unfinished_reward_hash,
            foliage_block_data_hash: key.foliage_block_data_hash,
        },
        reorg: fork_height.map(|fork_height| ReorgWalletDelta {
            fork_height,
            rolled_back: Vec::new(),
        }),
    }
}

// A block our farmer signed, on a node with no timelord connected to it. The network's timelords
// infuse it and the finished block comes back through the follow path under a header hash the node
// never saw. That is a farmed block, and at no point a dropped candidate.
#[tokio::test]
async fn a_block_infused_by_the_network_is_counted_without_a_timelord_peer() {
    let (_directory, node) = node().await;
    let ours = genesis_unfinished_block();
    let mut theirs = ours.clone();
    theirs.foliage.foliage_block_data.farmer_reward_puzzle_hash = Bytes32::from([0xEE; 32]);
    let (ours_key, theirs_key) = (key_of(&ours), key_of(&theirs));
    assert_ne!(ours_key, theirs_key);
    assert!(node.farmed.lock().await.signed(ours_key));

    // Both are ready for a timelord and none is connected.
    node.ub_timelord_announce
        .lock()
        .await
        .extend([announcement(&ours), announcement(&theirs)]);
    broadcast_ub_timelord_announcements(&node, &node.inbound_peers).await;
    assert_eq!(node.producer.dropped_count("no_timelord_peer"), 0);
    assert_eq!(
        node.producer
            .timelord_delivery_count("local", "no_timelord_peer"),
        1
    );
    assert_eq!(
        node.producer
            .timelord_delivery_count("relayed", "no_timelord_peer"),
        1
    );
    assert_eq!(node.producer.timelord_delivery_count("local", "sent"), 0);

    let count = || node.producer.full_block_added.load(Ordering::Relaxed);
    let orphaned = || node.producer.full_block_orphaned.load(Ordering::Relaxed);
    // Another farmer's block confirms: not ours.
    let _ = node
        .finish_follow_step(None, &[confirmed(&theirs_key, 0xA1, None)])
        .await;
    assert_eq!(count(), 0);
    // Ours confirms, under the header infusion gave it.
    let _ = node
        .finish_follow_step(None, &[confirmed(&ours_key, 0xB1, None)])
        .await;
    assert_eq!(count(), 1);
    // The same block reported again is not a second block.
    let _ = node
        .finish_follow_step(None, &[confirmed(&ours_key, 0xB1, None)])
        .await;
    assert_eq!((count(), orphaned()), (1, 0));
    // A reorg below it puts another farmer's block at that height: ours is taken back.
    let _ = node
        .finish_follow_step(None, &[confirmed(&theirs_key, 0xA2, Some(100))])
        .await;
    assert_eq!((count(), orphaned()), (1, 1));
    // A reorg back to our block counts it again.
    let _ = node
        .finish_follow_step(None, &[confirmed(&ours_key, 0xB1, Some(100))])
        .await;
    assert_eq!((count(), orphaned()), (2, 1));
}
