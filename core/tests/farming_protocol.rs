use dg_xch_core::protocols::{farmer::NewSignagePoint, harvester::NewSignagePointHarvester};
use dg_xch_serialize::{ChiaProtocolVersion, ChiaSerialize};
use std::io::Cursor;

const LEGACY: ChiaProtocolVersion = ChiaProtocolVersion::Chia0_0_37;
const GROUPS: ChiaProtocolVersion = ChiaProtocolVersion::Chia0_0_39;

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
