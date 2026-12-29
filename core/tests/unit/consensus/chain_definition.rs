use super::*;
use crate::consensus::block_rewards::{calculate_base_farmer_reward, calculate_pool_reward};
use crate::consensus::constants::MAINNET;

#[cfg(feature = "bls")]
#[test]
fn chain_bound_signatures_cannot_replay_between_chia_and_fork() {
    use crate::blockchain::coin::Coin;
    use crate::blockchain::condition_with_args::{ConditionWithArgs, Message};
    use crate::blockchain::sized_bytes::Bytes48;
    use crate::blockchain::utils::pkm_pairs_for_conditions;
    use crate::clvm::bls_bindings::{sign, verify_signature};
    let secret = blst::min_pk::SecretKey::key_gen_v3(&[42; 32], &[]).unwrap();
    let public = secret.sk_to_pk();
    let public_bytes = Bytes48::const_new(public.to_bytes());
    let message = Message::new(b"fork signature test".to_vec()).unwrap();
    let coin = Coin {
        parent_coin_info: Bytes32::const_new([1; 32]),
        puzzle_hash: Bytes32::const_new([2; 32]),
        amount: 100,
    };
    let fork = ChainDefinition::default().constants().unwrap();
    for condition in [
        ConditionWithArgs::AggSigMe(public_bytes, message),
        ConditionWithArgs::AggSigParent(public_bytes, message),
        ConditionWithArgs::AggSigPuzzle(public_bytes, message),
        ConditionWithArgs::AggSigAmount(public_bytes, message),
        ConditionWithArgs::AggSigPuzzleAmount(public_bytes, message),
        ConditionWithArgs::AggSigParentAmount(public_bytes, message),
        ConditionWithArgs::AggSigParentPuzzle(public_bytes, message),
    ] {
        let fork_pairs = pkm_pairs_for_conditions(
            std::slice::from_ref(&condition),
            coin,
            fork.agg_sig_me_additional_data.as_ref(),
        )
        .unwrap();
        let chia_pairs = pkm_pairs_for_conditions(
            std::slice::from_ref(&condition),
            coin,
            MAINNET.agg_sig_me_additional_data.as_ref(),
        )
        .unwrap();
        let signature = sign(&secret, fork_pairs[0].2.data());
        assert!(verify_signature(
            &public,
            fork_pairs[0].2.data(),
            &signature
        ));
        assert!(!verify_signature(
            &public,
            chia_pairs[0].2.data(),
            &signature
        ));
        let signature = sign(&secret, chia_pairs[0].2.data());
        assert!(!verify_signature(
            &public,
            fork_pairs[0].2.data(),
            &signature
        ));
    }
}

#[test]
fn legacy_fork_preserves_its_launch_rules_identity_and_prefarm() {
    let definition: ChainDefinition =
        serde_json::from_str(r#"{"network_id":"dgx","genesis_seed":"dg_xch/dgx/no-prefarm/v1","rewards":{"genesis_pool":0,"genesis_farmer":0,"initial_pool":1750000000000,"initial_farmer":250000000000,"halving_interval":5045760,"max_halvings":4}}"#).unwrap();
    assert_eq!(definition, ChainDefinition::default());
    let mut fork = definition.constants().unwrap();
    assert_eq!(
        fork.genesis_challenge,
        Bytes32::const_hex("4036187ee67b80180fcf458bcf0c2445c1da246c5e8c0369e0d6bb11bda8947a")
    );
    assert_eq!(
        fork.agg_sig_me_additional_data,
        Bytes32::const_hex("fc78c039220cac8226a4ad3be669debee55da8b7db7d883a3c541ea8ff5fa30d")
    );
    assert_ne!(fork.genesis_challenge, MAINNET.genesis_challenge);
    assert_ne!(
        fork.agg_sig_me_additional_data,
        MAINNET.agg_sig_me_additional_data
    );
    assert_ne!(fork.agg_sig_me_additional_data, fork.genesis_challenge);
    assert_eq!(fork.rewards.pool_reward(0), 0);
    assert_eq!(fork.rewards.farmer_reward(0), 0);
    for height in [
        1,
        5_045_759,
        5_045_760,
        10_091_520,
        15_137_280,
        20_183_040,
        u32::MAX,
    ] {
        assert_eq!(
            fork.rewards.pool_reward(height),
            calculate_pool_reward(height)
        );
        assert_eq!(
            fork.rewards.farmer_reward(height),
            calculate_base_farmer_reward(height)
        );
    }
    fork.rewards = MAINNET.rewards;
    fork.genesis_challenge = MAINNET.genesis_challenge;
    fork.agg_sig_me_additional_data = MAINNET.agg_sig_me_additional_data;
    fork.genesis_pre_farm_pool_puzzle_hash = MAINNET.genesis_pre_farm_pool_puzzle_hash;
    fork.genesis_pre_farm_farmer_puzzle_hash = MAINNET.genesis_pre_farm_farmer_puzzle_hash;
    fork.bech32_prefix = MAINNET.bech32_prefix;
    assert_eq!(fork, crate::consensus::constants::LEGACY_MAINNET);
}

#[test]
fn reward_configuration_changes_consensus_and_network_identity() {
    let definition = ChainDefinition::default();
    let mut changed = definition.clone();
    changed.rewards.initial_farmer = 123;
    changed.rewards.halving_interval = 10;
    let constants = changed.constants().unwrap();
    assert_eq!(constants.rewards.farmer_reward(1), 123);
    assert_eq!(constants.rewards.farmer_reward(10), 61);
    assert_ne!(
        definition.constants().unwrap().genesis_challenge,
        constants.genesis_challenge
    );
    assert_ne!(
        definition.constants().unwrap().agg_sig_me_additional_data,
        constants.agg_sig_me_additional_data
    );
    assert_ne!(
        definition.handshake_network_id().unwrap(),
        changed.handshake_network_id().unwrap()
    );
    assert_eq!(
        constants,
        serde_json::from_str::<ChainDefinition>(&serde_json::to_string_pretty(&changed).unwrap())
            .unwrap()
            .constants()
            .unwrap()
    );
}

#[test]
fn invalid_definitions_fail_closed() {
    let mut definition = ChainDefinition::default();
    definition.rewards.halving_interval = 0;
    assert!(definition.constants().is_err());
    definition.rewards = RewardSchedule::NO_PREFARM;
    definition.rewards.max_halvings = 64;
    assert!(definition.constants().is_err());
    definition.rewards = RewardSchedule::CHIA;
    assert!(definition.constants().is_err());
    definition.rewards = RewardSchedule::NO_PREFARM;
    definition.network_id = "mainnet".into();
    assert!(definition.constants().is_err());
    definition.network_id = "dgx".into();
    definition.genesis_seed.clear();
    assert!(definition.constants().is_err());
    assert!(
        serde_json::from_str::<ChainDefinition>(
            r#"{"network_id":"dgx","genesis_seed":"seed","unknown":1}"#
        )
        .is_err()
    );
}

#[test]
fn chia_schedule_preserves_prefarm_and_all_halving_boundaries() {
    for height in [
        0,
        1,
        5_045_759,
        5_045_760,
        10_091_519,
        10_091_520,
        15_137_279,
        15_137_280,
        20_183_039,
        20_183_040,
        u32::MAX,
    ] {
        assert_eq!(
            RewardSchedule::CHIA.pool_reward(height),
            calculate_pool_reward(height)
        );
        assert_eq!(
            RewardSchedule::CHIA.farmer_reward(height),
            calculate_base_farmer_reward(height)
        );
    }
}

#[test]
fn chain_selection_defaults_to_unchanged_chia_mainnet() {
    let chain = ChainSelection::default().resolve().unwrap();
    assert_eq!(chain.constants, MAINNET);
    assert_eq!(chain.network_id, "mainnet");
    assert_eq!(chain.handshake_network_id, "mainnet");
    assert!(!chain.allows_bootstrap);
    assert!(ChainSelection::from_config("unknown", None).is_err());
}

#[test]
fn published_dgx_definition_matches_the_versioned_preset() {
    let definition: ChainDefinition =
        serde_json::from_str(include_str!("../../../../config/chains/dgx.json")).unwrap();
    assert_eq!(definition, ChainDefinition::dgx());
    assert_eq!(
        definition.constants().unwrap(),
        ChainSelection::Dgx.constants().unwrap()
    );
}

#[test]
fn network_preset_updates_preserve_existing_v3_genesis_hashes() {
    for (base_network, expected) in [
        (
            ChiaNetwork::Testnet0,
            "1b9f4672b175049a5e8337b3a1676f5438fe2f3dccf329db898c562573df2358",
        ),
        (
            ChiaNetwork::Testnet7,
            "14f801486e3d1d6c63d2d23a75537fda4fb70c5f96bb6e8ea0c104cc7287bace",
        ),
    ] {
        let definition = ChainDefinition {
            base_network: Some(base_network),
            ..Default::default()
        };
        let constants = definition.constants().unwrap();
        assert_eq!(constants.genesis_challenge, Bytes32::const_hex(expected));
        assert_eq!(constants.plot_size_v2, 28);
        assert_eq!(constants.mempool_block_buffer, 10);
        assert!(!constants.uses_chia_hf2());
    }
}

#[test]
fn scheduled_hf2_rejects_unreachable_upgrades() {
    let mut definition = ChainDefinition::development("strength test".into());
    definition.consensus.as_mut().unwrap().min_plot_strength = 18;
    // Legacy proofs permit this strength, but grouped plots are capped at 17.
    assert!(definition.constants().is_ok());
    definition.chia_hf2_activation_height = Some(1_000);
    assert!(definition.constants().is_err());
    definition.consensus.as_mut().unwrap().min_plot_strength = 17;
    let rules = definition.constants().unwrap().proof_rules_at_height(1_000);
    assert_eq!((rules.min_plot_strength, rules.max_plot_strength), (17, 17));
    definition.consensus.as_mut().unwrap().plot_filter_v2_bits = 5;
    definition.consensus.as_mut().unwrap().min_plot_strength = 13;
    assert!(definition.constants().is_err());
    definition.consensus.as_mut().unwrap().min_plot_strength = 12;
    assert!(definition.constants().is_ok());
    definition.consensus.as_mut().unwrap().max_plot_strength = 16;
    assert!(definition.constants().is_err());

    let simulated = ChainDefinition {
        base_network: Some(ChiaNetwork::Simulator),
        pos2_activation_height: Some(0),
        chia_hf2_activation_height: Some(1_000),
        ..Default::default()
    };
    assert!(simulated.constants().is_err());
}

#[test]
fn chain_selections_round_trip_and_preserve_legacy_definitions() {
    for selection in [
        ChainSelection::default(),
        ChainSelection::Chia(ChiaNetwork::Testnet11),
        ChainSelection::Dgx,
        ChainSelection::Custom(ChainDefinition::default()),
        ChainSelection::Custom(ChainDefinition::development("test seed".into())),
    ] {
        let encoded = serde_json::to_string(&selection).unwrap();
        let decoded: ChainSelection = serde_json::from_str(&encoded).unwrap();
        assert_eq!(selection, decoded);
        assert_eq!(selection.constants().unwrap(), decoded.constants().unwrap());
    }
    assert!(serde_json::from_str::<ChainSelection>("\"typo\"").is_err());
}

#[test]
fn versioned_development_rules_are_isolated_and_use_real_proofs() {
    let definition = ChainDefinition::development("test seed".into());
    let constants = definition.constants().unwrap();
    assert_eq!(constants.hard_fork2_height, 0);
    assert_eq!(constants.discriminant_size_bits, 1024);
    assert_eq!(constants.plot_size_v2, 28);
    assert!(!constants.simulated);
    assert!(constants.is_testnet);
    assert_eq!(constants.rewards.pool_reward(0), 0);
    assert_eq!(constants.rewards.farmer_reward(0), 0);
    assert_ne!(
        constants.genesis_challenge,
        ChainSelection::Dgx.constants().unwrap().genesis_challenge
    );
    let mut altered = definition.clone();
    altered.consensus.as_mut().unwrap().difficulty_starting = 2;
    assert_ne!(
        constants.genesis_challenge,
        altered.constants().unwrap().genesis_challenge
    );
    assert!(ChainSelection::from_config("mainnet", Some(&definition)).is_err());
}

#[test]
fn launch_parameters_reject_invalid_resource_and_arithmetic_bounds() {
    let definition = ChainDefinition::development("test seed".into());
    for (iterations, bits, version) in [(0, 38, 2), (129, 38, 2), (16_384, 128, 2), (16_384, 38, 3)]
    {
        let mut changed = definition.clone();
        let parameters = changed.consensus.as_mut().unwrap();
        parameters.sub_slot_iters_starting = iterations;
        parameters.difficulty_constant_factor_bits = bits;
        parameters.version = version;
        assert!(changed.constants().is_err());
    }
}

#[test]
fn launch_parameters_require_at_least_one_valid_plot_strength() {
    for plot_size in (18..=32u8).step_by(2) {
        let mut definition = ChainDefinition::development("strength bounds".into());
        let ceiling = plot_size.min(28) - 3;
        let parameters = definition.consensus.as_mut().unwrap();
        parameters.plot_size_v2 = plot_size;
        parameters.min_plot_strength = ceiling;
        assert!(definition.constants().is_ok());
        definition.consensus.as_mut().unwrap().min_plot_strength = ceiling + 1;
        assert!(definition.constants().is_err());
    }
}

#[test]
fn pos2_test_preserves_legacy_testnet11_rules_except_chain_identity_and_activation() {
    let definition = ChainDefinition::dg_pos2_test();
    let mut constants = definition.constants().unwrap();
    let baseline = crate::consensus::constants::LEGACY_TESTNET_11;
    assert_eq!(constants.hard_fork2_height, 0);
    assert_eq!(constants.bech32_prefix, "txch");
    assert!(constants.is_testnet);
    assert_ne!(constants.genesis_challenge, baseline.genesis_challenge);
    assert_ne!(
        constants.agg_sig_me_additional_data,
        baseline.agg_sig_me_additional_data
    );
    constants.hard_fork2_height = baseline.hard_fork2_height;
    constants.genesis_challenge = baseline.genesis_challenge;
    constants.agg_sig_me_additional_data = baseline.agg_sig_me_additional_data;
    assert_eq!(constants, baseline);
    let selected = ChainSelection::from_config("dg_pos2_test", None).unwrap();
    assert_eq!(selected, ChainSelection::Custom(definition.clone()));
    assert!(selected.resolve().unwrap().allows_bootstrap);
    assert_eq!(
        serde_json::from_slice::<ChainDefinition>(&serde_json::to_vec(&definition).unwrap())
            .unwrap(),
        definition
    );
}

#[test]
fn inherited_chain_rejects_ambiguous_launch_rules() {
    let mut definition = ChainDefinition::dg_pos2_test();
    definition.consensus = Some(LaunchConsensus::default());
    assert!(definition.constants().is_err());
    let definition = ChainDefinition {
        pos2_activation_height: Some(0),
        ..Default::default()
    };
    assert!(definition.constants().is_err());
}

#[test]
fn published_pos2_test_definition_matches_preset() {
    let definition: ChainDefinition =
        serde_json::from_str(include_str!("../../../../config/chains/dg_pos2_test.json")).unwrap();
    assert_eq!(definition, ChainDefinition::dg_pos2_test());
}

#[test]
fn fn_dsa_v2_profiles_reject_legacy_falcon_chain_definitions() {
    use crate::signatures::{SignatureProfile, labrador::LabradorProfile};
    let mut definition = ChainDefinition::falcon_development("migration fixture".into());
    assert_eq!(definition.signature_profile, SignatureProfile::FnDsa512V2);
    assert_eq!(definition.network_id, "dgx-falcon-dev-v2");
    let current = serde_json::to_value(&definition).unwrap();
    assert_eq!(current["signature_profile"], "fn_dsa512_v2");
    let mut legacy = current.clone();
    legacy["signature_profile"] = serde_json::json!("falcon512_sp1");
    assert!(serde_json::from_value::<ChainDefinition>(legacy).is_err());
    for (profile, old_name, new_name) in [
        (
            LabradorProfile::Packed11V2,
            "labrador-packed11-v1",
            "labrador-packed11-v2",
        ),
        (
            LabradorProfile::Packed11ZkV2,
            "labrador-packed11-zk-v1",
            "labrador-packed11-zk-v2",
        ),
    ] {
        definition.falcon_aggregation = Some(profile);
        let mut value = serde_json::to_value(&definition).unwrap();
        assert_eq!(value["falcon_aggregation"], new_name);
        assert_eq!(
            serde_json::from_value::<ChainDefinition>(value.clone()).unwrap(),
            definition
        );
        value["falcon_aggregation"] = serde_json::json!(old_name);
        assert!(serde_json::from_value::<ChainDefinition>(value).is_err());
    }
}

#[test]
fn scheduled_falcon_upgrade_preserves_the_existing_chain_and_historical_rules() {
    let mut definition = ChainDefinition::falcon_development("historical-replay".into());
    let old = definition.constants().unwrap();
    definition.chia_hf2_activation_height = Some(150_000);
    let new = definition.constants().unwrap();
    assert_eq!(old.genesis_challenge, new.genesis_challenge);
    assert_eq!(
        old.agg_sig_me_additional_data,
        new.agg_sig_me_additional_data
    );
    assert_eq!(old.signature_profile, new.signature_profile);
    assert!(!new.proof_rules_at_height(149_999).uses_chia_hf2());
    assert!(new.chia_hf2_active(150_000));
    assert_eq!(
        new.proof_rules_at_height(150_000).hard_fork2_height,
        150_000
    );
    assert_eq!(
        old.number_zero_bits_plot_filter_v2,
        new.number_zero_bits_plot_filter_v2
    );
}
