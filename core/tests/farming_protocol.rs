use dg_xch_core::blockchain::sized_bytes::Bytes48;
use dg_xch_core::protocols::harvester::{
    NewSignagePointHarvester, Plot2, PlotSyncIdentifier, PlotSyncPlotList2, RespondPlots2,
};
use dg_xch_core::protocols::{ProtocolMessageTypes, farmer::NewSignagePoint};
use dg_xch_serialize::{ChiaProtocolVersion, ChiaSerialize};
use std::io::Cursor;

const LEGACY: ChiaProtocolVersion = ChiaProtocolVersion::Chia0_0_37;
const GROUPS: ChiaProtocolVersion = ChiaProtocolVersion::Chia0_0_39;

fn inventory() -> [Plot2; 2] {
    let key = Bytes48::const_hex(
        "97f1d3a73197d7942695638c4fa9ac0fc3688c4f9774b905a14e3a3f171bac586c55e83ff97a1aeffb3af00adb22c6bb",
    );
    [
        Plot2 {
            filename: "a.plot".into(),
            pool_public_key: Some(key),
            pool_contract_puzzle_hash: None,
            plot_public_key: key,
            file_size: 1,
            time_modified: 2,
            size: Some(32),
            plot_id: Some([3; 32].into()),
            compression_level: Some(0),
            group_plot_id: None,
            strength: None,
            meta_group: None,
            group_size: None,
        },
        Plot2 {
            filename: "b.gplot".into(),
            pool_public_key: None,
            pool_contract_puzzle_hash: Some([4; 32].into()),
            plot_public_key: key,
            file_size: 5,
            time_modified: 6,
            size: None,
            plot_id: None,
            compression_level: None,
            group_plot_id: Some([7; 32].into()),
            strength: Some(2),
            meta_group: Some(8),
            group_size: Some(258),
        },
    ]
}

#[test]
fn inventory_messages_match_chia_0_0_39() {
    use dg_xch_core::utils::hash_256;
    // SHA-256 of bytes(message) from chia.protocols.harvester_protocol in Chia 3.0.0-b2.
    let sync = PlotSyncPlotList2 {
        identifier: PlotSyncIdentifier {
            timestamp: 9,
            sync_id: 10,
            message_id: 11,
        },
        data: inventory().into(),
        r#final: true,
    };
    let bytes = sync.to_bytes(GROUPS).unwrap();
    assert_eq!(
        hex::encode(hash_256(&bytes)),
        "6581151ba099082f9d19678e7264b44fd2f1ec2db4181c55b00a290b87fd38fc"
    );
    assert_eq!(
        PlotSyncPlotList2::from_bytes_exact(&bytes, GROUPS).unwrap(),
        sync
    );

    let response = RespondPlots2 {
        plots: inventory().into(),
        failed_to_open_filenames: vec!["fail".into()],
        no_key_filenames: vec!["missing".into()],
    };
    let bytes = response.to_bytes(GROUPS).unwrap();
    assert_eq!(
        hex::encode(hash_256(&bytes)),
        "3d8675046e0a6bb21651a2ce1ef6d3e281dd014b7c09b1b60ac8feff5740c5a1"
    );
    assert_eq!(
        RespondPlots2::from_bytes_exact(&bytes, GROUPS).unwrap(),
        response
    );
}

#[test]
fn inventory_rejects_mixed_incomplete_and_empty_groups() {
    let [v1, v2] = inventory();
    let mut invalid = v1.clone();
    invalid.compression_level = None;
    assert!(invalid.to_bytes(GROUPS).is_err());
    let mut invalid = v2.clone();
    invalid.meta_group = None;
    assert!(invalid.to_bytes(GROUPS).is_err());
    let mut invalid = v2.clone();
    invalid.size = v1.size;
    assert!(invalid.to_bytes(GROUPS).is_err());
    let mut invalid = v2.to_bytes(GROUPS).unwrap();
    // The last field is Some(group_size) in big-endian u16.
    invalid.truncate(invalid.len() - 2);
    invalid.extend([0, 0]);
    assert!(Plot2::from_bytes_exact(&invalid, GROUPS).is_err());
    invalid.truncate(invalid.len() - 3);
    invalid.push(0);
    assert!(Plot2::from_bytes_exact(&invalid, GROUPS).is_err());
    let mut mixed = v1.to_bytes(GROUPS).unwrap();
    // Replace the final absent group_size with Some(1).
    mixed.pop();
    mixed.extend([1, 0, 1]);
    assert!(Plot2::from_bytes_exact(&mixed, GROUPS).is_err());
}

#[test]
fn inventory_ids_and_time_limits_match_chia_0_0_39() {
    use ProtocolMessageTypes as P;
    use dg_xch_core::protocols::rate_limits::{Limit, composed_limit};
    use dg_xch_core::protocols::rate_limits_v3::v3_setting;
    for id in [112, 113] {
        assert_eq!(P::from(id), P::Unknown);
    }
    for (id, kind, frequency) in [(114, P::PlotSyncLoaded2, 1000), (115, P::RespondPlots2, 10)] {
        assert_eq!(P::from(id), kind);
        assert_eq!(kind.to_bytes(GROUPS).unwrap(), [id]);
        assert!(v3_setting(kind).is_none());
        for both_v2 in [false, true] {
            let Limit::Rl(settings) = composed_limit(kind, both_v2) else {
                panic!("inventory messages must be rate-limited");
            };
            assert!(settings.aggregate_limit);
            assert_eq!(settings.frequency, frequency);
            assert_eq!(settings.max_size, 100 * 1024 * 1024);
            assert_eq!(settings.max_total_size, None);
        }
    }
}

#[test]
fn farmer_decodes_both_announcements_from_full_nodes() {
    let point = NewSignagePoint {
        challenge_hash: [1; 32].into(),
        challenge_chain_sp: [2; 32].into(),
        reward_chain_sp: [3; 32].into(),
        difficulty: 4,
        sub_slot_iters: 5,
        signage_point_index: 17,
        peak_height: 100,
        last_tx_height: 90,
        sp_source_data: None,
        filter_challenge: Some([6; 32].into()),
    };
    let legacy = point.to_bytes(LEGACY).unwrap();
    assert_eq!(&legacy[113..], &[0, 0, 0, 100, 0, 0, 0, 90, 0]);
    let mut expected = legacy.clone();
    expected.push(1);
    expected.extend([6; 32]);
    assert_eq!(point.to_bytes(GROUPS).unwrap(), expected);
    assert_eq!(
        NewSignagePoint::from_peer_bytes(&expected, GROUPS).unwrap(),
        point
    );
    assert_eq!(
        NewSignagePoint::from_peer_bytes(&legacy, GROUPS)
            .unwrap()
            .filter_challenge,
        None
    );
    assert!(NewSignagePoint::from_peer_bytes(&expected[..expected.len() - 1], GROUPS).is_err());
    assert!(NewSignagePoint::from_peer_bytes(&expected, LEGACY).is_err());
}

#[test]
fn harvester_selects_beta_layout_by_peer_version() {
    let point = NewSignagePointHarvester {
        challenge_hash: [1; 32].into(),
        sp_hash: [2; 32].into(),
        difficulty: 3,
        sub_slot_iters: 4,
        signage_point_index: 17,
        pool_difficulties: Vec::new(),
        filter_prefix_bits: 7,
        peak_height: 0x01020304,
        last_tx_height: 0x01020202,
        filter_challenge: Some([5; 32].into()),
    };
    let legacy = point.to_bytes(LEGACY).unwrap();
    assert_eq!(&legacy[85..], &[7, 1, 2, 2, 2]);
    let beta = point.to_bytes(GROUPS).unwrap();
    assert_eq!(&beta[..85], &legacy[..85]);
    assert_eq!(&beta[85..94], &[1, 2, 3, 4, 1, 2, 2, 2, 1]);
    assert_eq!(&beta[94..], &[5; 32]);
    let decoded =
        NewSignagePointHarvester::from_bytes(&mut Cursor::new(beta.as_slice()), GROUPS).unwrap();
    assert_eq!(decoded.peak_height, point.peak_height);
    assert_eq!(decoded.filter_challenge, point.filter_challenge);
    assert_eq!(decoded.last_tx_height, point.last_tx_height);
    assert_eq!(decoded.filter_prefix_bits, 0);
    assert!(NewSignagePointHarvester::from_bytes(&mut Cursor::new(&beta[..93]), GROUPS).is_err());
}

#[test]
fn timelord_root_distinguishes_chia_empty_option_and_legacy_authorization() {
    use dg_xch_core::protocols::timelord::TimelordMmrRoot;
    assert_eq!(
        TimelordMmrRoot::Legacy.to_bytes(LEGACY).unwrap(),
        Vec::<u8>::new()
    );
    assert_eq!(TimelordMmrRoot::Chia(None).to_bytes(LEGACY).unwrap(), [0]);
    let expected = TimelordMmrRoot::Chia(Some([7; 32].into()));
    let bytes = expected.to_bytes(LEGACY).unwrap();
    assert_eq!(bytes, [&[1][..], &[7; 32]].concat());
    assert_eq!(
        TimelordMmrRoot::from_bytes(&mut Cursor::new(&bytes), LEGACY).unwrap(),
        expected
    );
    let mut cursor = Cursor::new(b"DGXAUT21".as_slice());
    assert_eq!(
        TimelordMmrRoot::from_bytes(&mut cursor, LEGACY).unwrap(),
        TimelordMmrRoot::Legacy
    );
    assert_eq!(cursor.position(), 0);
    assert!(TimelordMmrRoot::from_bytes(&mut Cursor::new(&[1, 2]), LEGACY).is_err());
}
