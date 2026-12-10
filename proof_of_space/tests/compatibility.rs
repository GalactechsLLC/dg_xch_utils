use dg_xch_pos::{pos_common, pos1, pos2};

#[test]
fn legacy_paths_reexport_the_same_types() {
    let legacy = dg_xch_pos::PathInfo {
        path: "plot.plot".into(),
        file_name: "plot.plot".into(),
    };
    let _: pos1::PathInfo = legacy;
    let params: dg_xch_pos2::ProofParams =
        pos2::ProofParams::new([0; 32].into(), 18, 2, false).unwrap();
    assert_eq!(params.k(), 18);
    let _: pos_common::finite_state_entropy::compress::CTable =
        dg_xch_pos::finite_state_entropy::compress::CTable::default();
    assert_eq!(
        dg_xch_pos::constants::FSE_MAX_SYMBOL_VALUE,
        pos_common::finite_state_entropy::FSE_MAX_SYMBOL_VALUE
    );
}

// Generated and validated by the chia_rs 0.56.1 wheel with create_v2_single_plot_group,
// Prover.get_qualities_for_challenge, solve_proof and validate_proof_v2.
#[test]
fn beta_signage_point_requires_fork_activation_group_challenge_and_filter() {
    use dg_xch_core::blockchain::{
        proof_of_space::ProofOfSpace,
        sized_bytes::{Bytes32, Bytes48},
    };
    use dg_xch_core::consensus::constants::{ConsensusConstants, MAINNET};
    use dg_xch_pos::{
        verify_and_get_quality_string_with_context, verify_and_get_quality_string_with_filter,
    };
    let pos = ProofOfSpace::v2(Bytes32::const_hex("2ed9750184c9491249809a1dd612541a0d22e4808418f815b4b1278dd5d9df9f"), None,Some([1;32].into()),
        Bytes48::try_from("a9c96f979d895b9ded08907ecd775abf889d51219bb7776dd73fdbac6b0dcc063c72c9e10d96776f486bbd1416b54533").unwrap(),
        0,3,2,include_bytes!("fixtures/chia-rs-0.56.1-k18.proof").to_vec().into());
    let slot = [5; 32].into();
    let sp = Bytes32::const_hex("0000000000000000000000000000000000000000000000000000000000000000");
    let filter =
        Bytes32::const_hex("0000000000000000000000000000000000000000000000000000000000000090");
    let quality = Some(Bytes32::const_hex(
        "df1a1799bdd911d24d2a4fad8c5fd6f170d2395caf1f58c38b02e42ca78c1888",
    ));
    let public = ConsensusConstants {
        plot_size_v2: 18,
        hard_fork2_height: 100,
        ..MAINNET
    };
    let private = ConsensusConstants {
        hard_fork2_height: 0,
        chia_hf2_activation_height: Some(100),
        ..public
    };
    for c in [public, private] {
        let verify = |prev_height, filter, sp_index| {
            verify_and_get_quality_string_with_filter(
                &pos,
                &c,
                slot,
                sp,
                105,
                prev_height,
                filter,
                sp_index,
            )
        };
        assert_eq!(verify(99, filter, 4), None);
        assert_eq!(verify(100, filter, 4), quality);
        assert_eq!(verify(101, filter, 20), quality);
        assert_eq!(verify(100, filter, 5), None);
        assert_eq!(verify(100, Bytes32::default(), 4), None);
        assert_eq!(
            verify_and_get_quality_string_with_context(&pos, &c, slot, sp, 105, 100),
            None
        );
    }
}
