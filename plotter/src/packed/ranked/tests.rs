use super::*;
use std::sync::atomic::AtomicBool;
static RUNNING: AtomicBool = AtomicBool::new(false);

#[test]
fn ranked_challenge_halves_must_be_complete_and_bounded() {
    let split = 1 << 24;
    for invalid in [
        vec![],
        vec![0],
        vec![split],
        vec![0, 1, 2],
        (0..4097).chain([split]).collect(),
        std::iter::once(0).chain(split..split + 4097).collect(),
    ] {
        assert!(codec::validate_halves(&invalid, 24).is_err());
    }
    let full = (0..4096).chain(split..split + 4096).collect::<Vec<_>>();
    codec::validate_halves(&full, 24).unwrap();
    codec::validate_halves(&[split - 1, split], 24).unwrap();
    assert_eq!(layered_reader_bytes(18, 1), 1 << 20);
    assert!(layered_reader_bytes(28, 32) <= 256 << 20);
    for (k, count) in [(16, 1), (19, 1), (32, 1), (28, 0)] {
        assert_eq!(layered_reader_bytes(k, count), u64::MAX);
    }
}

#[test]
fn individual_regions_preserve_oversized_bundles_and_literal_fragments() {
    use std::io::Cursor;

    // The first challenge set alone exceeds the 2048-value arithmetic
    // model. Its region stores literal values. All remaining regions use
    // the weighted suffix code with a terminal byte in the directory.
    let k = 18;
    let p = ProofParams::for_group([17; 32].into(), 0, 2, k, 2).unwrap();
    let mut out = Cursor::new(Vec::new());
    let count = 1usize << (k - RANKED_BITS);
    write_layered_group(&mut out, &p, 2, 1, &[0; 112], &RUNNING, |params| {
        let table = RectangleTable::from_candidates(&params, Vec::new(), &RUNNING)?;
        let values: Vec<_> = (0..2049)
            .chain((1..2 * count as u64).map(|i| i << (k + 6)))
            .collect();
        let counts = [1 << k, 0, 0, values.len()];
        let plot = CompactPlot::from_sorted_fragments(params, values, counts, &RUNNING)?;
        Ok(LayeredMember::Compact { table, plot })
    })
    .unwrap();
    let mut bytes = out.into_inner();
    let info = PlotInfo {
        signature_profile: SignatureProfile::Bls12381Aug,
        group_id: Some([17; 32]),
        group_size: 1,
        plot_id: p.plot_id().const_bytes(),
        k,
        strength: 2,
        index: 0,
        meta_group: 2,
        portable: true,
        chunks: (count / directory::MAX_RUN) as u64,
        file_bytes: bytes.len() as u64,
    };
    let member = group::HEADER_BYTES as usize + 112 + 8;
    assert_eq!(bytes[member + 3] >> 6, 0b10);
    let mut input = Cursor::new(&bytes);
    let mut dir = Directory::load(&mut input, &info, 1 << 20, true).unwrap();
    assert_eq!(
        dir.read(&mut input, &info, 0, &RUNNING).unwrap(),
        (0..2049).chain([1 << (k + 6)]).collect::<Vec<_>>()
    );
    assert_eq!(
        dir.read(&mut input, &info, count - 1, &RUNNING).unwrap(),
        vec![
            ((count - 1) as u64) << (k + 7),
            ((2 * count - 1) as u64) << (k + 6)
        ]
    );
    assert!(dir.read(&mut input, &info, count, &RUNNING).is_err());
    assert!(Directory::load(&mut input, &info, 8192, false).is_err());
    for offset in [member, member + 4, member + 6 * info.chunks as usize] {
        bytes[offset] ^= 1;
        let mut input = Cursor::new(&bytes);
        let mut dir = Directory::load(&mut input, &info, 1 << 20, true).unwrap();
        assert!(dir.read(&mut input, &info, 0, &RUNNING).is_err());
        bytes[offset] ^= 1;
    }
}
