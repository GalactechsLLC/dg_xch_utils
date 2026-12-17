use dg_xch_core::blockchain::full_block::FullBlock;
use dg_xch_core::consensus::constants::{ConsensusConstants, MAINNET, TESTNET_0};
use dg_xch_serialize::ChiaSerialize;

// Heights 0 through 3 from chia-blockchain 3.0.0b1 BlockTools.get_consecutive_blocks
// with three k20 PoS2 plots, skip_slots=3 and include_transactions=True.
pub fn chain() -> (ConsensusConstants, Vec<FullBlock>) {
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
        include_bytes!("../../node/tests/fixtures/chia_3_beta_grouped_genesis.bin"),
        Default::default(),
    )
    .unwrap();
    (constants, blocks)
}
