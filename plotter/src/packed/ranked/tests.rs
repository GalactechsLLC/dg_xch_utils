use super::{
    codec::{self, Alphabet, MAX_COUNT, MapBuilder, Region},
    *,
};
use rand::{Rng, SeedableRng, rngs::StdRng};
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
    assert_eq!(ranked_reader_bytes(18, 1), 1 << 20);
    assert_eq!(ranked_reader_bytes(28, 32).div_ceil(1 << 20), 33);
    for (k, count) in [(16, 1), (19, 1), (32, 1), (28, 0)] {
        assert_eq!(ranked_reader_bytes(k, count), u64::MAX);
    }
}

#[test]
fn short_termination_and_duplicate_high_bits_roundtrip() {
    let mut rng = StdRng::seed_from_u64(22611);
    for k in (18..=28).step_by(2) {
        let p = ProofParams::for_group([91; 32].into(), 1, 2, k, 2).unwrap();
        let reference = dg_xch_pos2::ProofCore::new(p.clone())
            .unwrap()
            .fragment_codec;
        let codec = codec::Fields::new(p).unwrap();
        let block = (1u64 << (k + 7)) - 1;
        let index = (1u64 << (k - 7)) - 1;
        let base = index << (k + 7);
        let mut sets = vec![
            vec![0],
            vec![block],
            vec![0, 1, 2, 3, 5, 31, 32, 62, 63, 64, block],
            (block - 63..=block).collect(),
        ];
        for n in [2, 3, 127, 128, 129, 2047, 2048, 2049, MAX_COUNT] {
            let mut values = (0..n).map(|_| rng.next_u64() & block).collect::<Vec<_>>();
            values.sort_unstable();
            values.dedup();
            sets.push(values);
        }
        let mut map = vec![0u8; codec::bitmap_len(k)];
        // Include unrelated entries so that many ranks are nonzero.
        rng.fill_bytes(&mut map);
        let mut encoder = Region::default();
        for mut items in sets {
            for x in &mut items {
                *x += base;
                let y = reference.decode(*x);
                for f in [(y >> k) as usize, (y & ((1 << k) - 1)) as usize] {
                    map[f >> 3] |= 1 << (f & 7);
                }
            }
            let dict = Alphabet {
                codec: &codec,
                map: &map,
            };
            for &v in items.iter().take(32) {
                let mut expected = 0u64;
                for j in 0..64 {
                    let y = reference.decode((v & !63) | j);
                    let marked = |f: u64| map[f as usize >> 3] >> (f & 7);
                    let allowed = marked(y >> k) & marked(y & ((1 << k) - 1)) & 1;
                    expected |= u64::from(allowed) << j;
                }
                assert_eq!(dict.symbols(v & !63), expected);
            }
            encoder
                .encode(k, index, &items, Some(dict), &RUNNING)
                .unwrap();
            let actual = codec::decode(dict, index, items.len(), &encoder.bytes, &RUNNING).unwrap();
            assert_eq!(actual, items);
            let encoded = encoder.bytes.clone();
            let words = items
                .iter()
                .map(|&v| dict.rank(v).unwrap())
                .collect::<Vec<_>>();
            encoder.encode(k, index, &words, None, &RUNNING).unwrap();
            assert_eq!(encoded, encoder.bytes);
            // Removing the first byte can produce a shorter, valid code
            // for a different set. The enclosing directory binds its length.
            // Every accepted code must reproduce the precise bytes supplied.
            if let Ok(other) = codec::decode(dict, index, items.len(), &encoded[1..], &RUNNING) {
                assert_ne!(items, other);
                encoder
                    .encode(k, index, &other, Some(dict), &RUNNING)
                    .unwrap();
                assert_eq!(encoder.bytes, &encoded[1..]);
            }
            let mut long = encoded;
            long.push(0);
            assert!(codec::decode(dict, index, items.len(), &long, &RUNNING).is_err());
        }
    }
}

#[test]
fn invalid_device_words_and_empty_alphabets_are_rejected() {
    let p = ProofParams::for_group([12; 32].into(), 0, 0, 18, 2).unwrap();
    let codec = codec::Fields::new(p).unwrap();
    let map = MapBuilder::new(18).unwrap().finish(&RUNNING).unwrap();
    let dict = Alphabet {
        codec: &codec,
        map: &map,
    };
    assert!(dict.rank(1).is_err());
    let mut region = Region::default();
    for bad in [&[][..], &[1], &[65, 64], &[64, 128], &[1 << 31]] {
        assert!(region.encode(18, 0, bad, None, &RUNNING).is_err());
    }
    region.encode(18, 0, &[0], None, &RUNNING).unwrap();
    assert!(codec::decode(dict, 0, 1, &region.bytes, &RUNNING).is_err());
    assert!(
        region
            .encode(18, 0, &[0], None, &AtomicBool::new(true))
            .is_err()
    );
    assert!(codec::decode(dict, 0, 1, &region.bytes, &AtomicBool::new(true)).is_err());
}

#[test]
fn bitmap_and_run_table_corruption_are_rejected_on_first_use() {
    use std::io::Cursor;
    let k = 18;
    let p = ProofParams::for_group([17; 32].into(), 0, 2, k, 2).unwrap();
    let mut out = Cursor::new(Vec::new());
    let count = 1usize << (k - RANKED_BITS);
    write_ranked_group(&mut out, &p, 2, 1, &[0; 112], &RUNNING, |params| {
        let bitmap = vec![255; codec::bitmap_len(k)];
        let words = (0..count as u64)
            .flat_map(|i| [i * 2, i * 2 + 1])
            .map(|i| (i << (k + 12)) | (63 << 6))
            .collect();
        Ok(RankedMember::Encoded {
            params,
            bitmap,
            words,
        })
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
        chunks: count as u64,
        file_bytes: bytes.len() as u64,
    };
    let mut input = Cursor::new(&mut bytes);
    let mut dir = Directory::load(&mut input, &info, 1 << 20, true).unwrap();
    assert_eq!(
        dir.read(&mut input, &info, 0, &RUNNING).unwrap(),
        vec![0, 1 << (k + 6)]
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
    for offset in [
        group::HEADER_BYTES as usize + 112,
        bytes.len() - 13,
        bytes.len() - 15,
    ] {
        bytes[offset] ^= 1;
        let mut input = Cursor::new(&bytes);
        let mut dir = Directory::load(&mut input, &info, 1 << 20, true).unwrap();
        assert!(dir.read(&mut input, &info, 0, &RUNNING).is_err());
        bytes[offset] ^= 1;
    }
}
