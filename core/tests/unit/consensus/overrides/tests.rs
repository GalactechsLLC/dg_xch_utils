use super::*;
use crate::consensus::constants::MAINNET;

#[test]
fn overrides_apply_and_leave_the_rest_untouched() {
    let o = ConsensusOverrides {
        discriminant_size_bits: Some(BigInt::from(16)),
        difficulty_starting: Some(30),
        epoch_blocks: Some(768),
        min_plot_size: Some(18),
        ..Default::default()
    };
    let c = apply_overrides(MAINNET, &o);
    assert_eq!(c.discriminant_size_bits, 16);
    assert_eq!(c.difficulty_starting, 30);
    assert_eq!(c.epoch_blocks, 768);
    assert_eq!(c.min_plot_size, 18);
    // An unset field keeps the base value.
    assert_eq!(c.sub_slot_iters_starting, MAINNET.sub_slot_iters_starting);
    assert_eq!(c.genesis_challenge, MAINNET.genesis_challenge);
}

#[test]
fn no_overrides_is_the_identity() {
    let c = apply_overrides(MAINNET, &ConsensusOverrides::default());
    assert_eq!(c.discriminant_size_bits, MAINNET.discriminant_size_bits);
    assert_eq!(c.epoch_blocks, MAINNET.epoch_blocks);
}

#[test]
fn network_config_and_direct_selection_agree_on_all_constants() {
    use crate::config::NetworkOverrides;
    use crate::consensus::constants::{
        CONSENSUS_CONSTANTS, ChiaNetwork, FARMER_REWARD_PREFIXES, get_farmer_reward_prefix,
        get_pool_reward_prefix,
    };

    let config = serde_json::to_value(NetworkOverrides::default()).unwrap();
    let names = [
        "mainnet",
        "simulator",
        "testnet0",
        "testnet2",
        "testnet3",
        "testnet4",
        "testnet5",
        "testnet7",
        "testnet10",
        "testnet11",
    ];
    assert_eq!(names.len(), CONSENSUS_CONSTANTS.len());
    for (index, name) in names.into_iter().enumerate() {
        let network = name.parse::<ChiaNetwork>().unwrap();
        assert_eq!(network as usize, index);
        let expected = ConsensusConstants::from(network);
        assert_eq!(CONSENSUS_CONSTANTS[index], expected, "{name}");
        assert_eq!(
            FARMER_REWARD_PREFIXES[index],
            (
                get_pool_reward_prefix(&CONSENSUS_CONSTANTS[index]),
                get_farmer_reward_prefix(&CONSENSUS_CONSTANTS[index])
            ),
            "{name}"
        );
        if network == ChiaNetwork::Simulator {
            // The local simulator supplies its own overrides at startup.
            assert!(expected.simulated);
            assert!(!expected.uses_chia_hf2());
            continue;
        }
        let overrides =
            serde_json::from_value::<ConsensusOverrides>(config["constants"][name].clone())
                .unwrap();
        // The address prefix is selected independently from the consensus fields.
        assert_eq!(
            config["config"][name]["address_prefix"],
            expected.bech32_prefix
        );
        let base = ConsensusConstants {
            bech32_prefix: expected.bech32_prefix,
            ..MAINNET
        };
        assert_eq!(apply_overrides(base, &overrides), expected, "{name}");
    }
}

#[test]
fn chia_networks_match_the_3_0_0_beta_2_fork_schedule() {
    use crate::blockchain::proof_of_space::v1_cut_off_height;
    use crate::consensus::constants::{TESTNET_0, TESTNET_11};

    for c in [MAINNET, TESTNET_0, TESTNET_11] {
        assert!(c.uses_chia_hf2());
        assert_eq!((c.min_plot_strength, c.max_plot_strength), (2, 17));
        assert_eq!(
            (c.filter_window_size, c.max_effective_plot_filter_bits),
            (16, 13)
        );
    }
    assert_eq!(MAINNET.plot_size_v2, 28);
    assert_eq!(TESTNET_0.plot_size_v2, 20);
    for c in [MAINNET, TESTNET_0] {
        assert_eq!(c.hard_fork2_height, 0xFFFF_FFFA);
        assert_eq!(
            (c.soft_fork8_height, c.soft_fork9_height),
            (8_655_000, 8_655_000)
        );
        assert_eq!(c.number_zero_bits_plot_filter_v2, 9);
        assert_eq!(c.plot_v1_phase_out_epoch_bits, 8);
        assert_eq!(
            c.plot_filter_v2_relative_height,
            [
                50_494_000, 45_444_000, 40_394_000, 35_343_000, 30_298_000, 25_247_000, 20_197_000,
                15_146_000, 10_101_000
            ]
        );
    }
    let c = TESTNET_11;
    assert_eq!(c.plot_size_v2, 28);
    assert_eq!(c.sub_slot_iters_starting, 67_108_864);
    assert_eq!(
        (c.soft_fork8_height, c.soft_fork9_height),
        (3_755_000, 3_924_000)
    );
    assert!(!c.chia_hf2_active(5_085_999));
    assert!(c.chia_hf2_active(5_086_000));
    assert_eq!(c.number_zero_bits_plot_filter_v2, 8);
    assert_eq!(
        c.plot_filter_v2_relative_height,
        [
            5_000_000, 4_000_000, 3_000_000, 2_000_000, 1_000_000, 18_432, 13_824, 9_216, 4_608
        ]
    );
    assert_eq!(v1_cut_off_height(&c), 5_110_576);
}

#[test]
fn testnets_keep_their_own_genesis_and_prefarm() {
    use crate::consensus::constants::{TESTNET_7, TESTNET_10, TESTNET_11};

    assert_eq!(TESTNET_7.mempool_block_buffer, 50);
    assert_eq!(
        TESTNET_10.genesis_challenge,
        Bytes32::const_hex("ae83525ba8d1dd3f09b277de18ca3e43fc0af20d20c4b3e92ef2a48bd291ccb2")
    );
    assert_eq!(
        TESTNET_11.genesis_challenge,
        Bytes32::const_hex("37a90eb5185a9c4439a91ddc98bbadce7b4feba060d50116a067de66bf236615")
    );
    assert_eq!(
        TESTNET_11.genesis_pre_farm_pool_puzzle_hash,
        Bytes32::const_hex("3ef7c233fc0785f3c0cae5992c1d35e7c955ca37a423571c1607ba392a9d12f7")
    );
    assert_eq!(
        TESTNET_11.genesis_pre_farm_farmer_puzzle_hash,
        Bytes32::const_hex("08296fc227decd043aee855741444538e4cc9a31772c4d1a9e6242d1e777e42a")
    );
    for c in [TESTNET_10, TESTNET_11] {
        assert_eq!(c.agg_sig_me_additional_data, c.genesis_challenge);
    }
}
