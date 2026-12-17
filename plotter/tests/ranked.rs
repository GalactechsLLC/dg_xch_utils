use blst::min_pk::SecretKey;
use dg_xch_plotter::{
    PlotRequest, PoolBinding, SignatureProfile, packed, read_metadata, reader::PlotReader,
};
use dg_xch_pos2::{Range, compact::CompactPlot, plotting::PlotLimits};
use rand::{RngExt, SeedableRng, rngs::StdRng};
use std::fs;
use std::io::{Cursor, ErrorKind};
use std::path::Path;
use std::sync::atomic::AtomicBool;

const K: u8 = 18;
const REGION: u64 = 1 << (K + 6);
const BLOCK: u64 = 2 * REGION;
const SPACE: u64 = 1 << (2 * K);
const MEMORY: u64 = 8 << 20;
static RUN: AtomicBool = AtomicBool::new(false);

fn request() -> PlotRequest {
    PlotRequest {
        farmer_public_key: SecretKey::key_gen_v3(&[17; 32], &[])
            .unwrap()
            .sk_to_pk()
            .to_bytes(),
        pool: PoolBinding::Contract([3; 32]),
        k: K,
        strength: 2,
        index: 0,
        meta_group: 11,
        testnet: false,
    }
}

// Every four regions contain 256 distinct values. Rotate the sparse and
// dense prefixes by member, with one run crossing the low six-bit boundary.
fn fragments(member: usize) -> Vec<u64> {
    let mut values = Vec::with_capacity(1 << K);
    for i in 0..SPACE / REGION {
        let base = i * REGION;
        let n = [68, 19, 119, 50][(i as usize + member) % 4];
        if n == 68 {
            values.extend(base..base + 66);
            values.extend([base + REGION / 2, base + REGION - 1]);
        } else {
            values.extend((0..n).map(|j| base + j * (REGION - 1) / (n - 1)));
        }
    }
    values
}

fn create(path: &Path, members: u16) -> Vec<Vec<u64>> {
    let expected: Vec<_> = (0..usize::from(members)).map(fragments).collect();
    let mut next = expected.iter();
    let info = packed::create_ranked_with_engine(
        &request(),
        SignatureProfile::Bls12381Aug,
        path,
        members,
        PlotLimits::default(),
        &RUN,
        |params, _, cancelled| {
            let values: Vec<_> = next.next().unwrap().iter().flat_map(|&v| [v, v]).collect();
            let counts = [1 << K, 0, 0, values.len()];
            CompactPlot::from_sorted_fragments(params, values, counts, cancelled)
        },
    )
    .unwrap();
    assert!(next.next().is_none());
    assert!(info.is_ranked() && info.is_packed() && !info.is_indexed() && !info.is_dense());
    assert_eq!(info.group_size, members);
    assert_eq!(info.chunks, SPACE / BLOCK);
    assert_eq!(info, read_metadata(path).unwrap().info);
    expected
}

#[test]
fn ranked_group_preserves_inclusive_ranges_and_both_canonical_files() {
    let dir = tempfile::tempdir().unwrap();
    let ranked = dir.path().join("direct.dgplot");
    let standard = dir.path().join("standard.gplot");
    let repacked = dir.path().join("repacked.dgplot");
    let restored = dir.path().join("restored.gplot");
    let expected = create(&ranked, 3);
    let original = read_metadata(&ranked).unwrap();
    let group = packed::transcode(&ranked, &standard, &RUN).unwrap();
    assert!(!group.is_packed());
    assert!(read_metadata(&standard).unwrap().memo.as_slice() == original.memo.as_slice());
    let info = packed::transcode_ranked(&standard, &repacked, &RUN).unwrap();
    assert_eq!(info, original.info);
    assert_eq!(
        packed::transcode(&repacked, &restored, &RUN).unwrap(),
        group
    );
    assert!(fs::read(&ranked).unwrap() == fs::read(&repacked).unwrap());
    assert!(fs::read(&standard).unwrap() == fs::read(&restored).unwrap());

    let mut reader = PlotReader::open_for_challenge(&repacked, false, MEMORY).unwrap();
    let mut reference = PlotReader::open(&standard, false, MEMORY).unwrap();
    assert!(reader.is_packed() && reader.select_group_member(3).is_err());
    let mut rng = StdRng::seed_from_u64(0x0407);
    for member in [2, 0, 1, 0] {
        reader.select_group_member(member).unwrap();
        reference.select_group_member(member).unwrap();
        assert_eq!(reader.params(), reference.params());
        assert_eq!(reader.info.plot_id, reference.info.plot_id);
        let values = &expected[usize::from(member)];
        let mut check = |start, end| {
            let lo = values.partition_point(|v| *v < start);
            let hi = values.partition_point(|v| *v <= end);
            let actual = reader
                .fragments_in_range(Range { start, end }, &RUN)
                .unwrap();
            assert_eq!(
                actual,
                &values[lo..hi],
                "member {member} range {start}..={end}"
            );
        };
        check(0, 65);
        check(63, 64);
        check(REGION - 1, REGION);
        check(BLOCK - 1, BLOCK);
        check(SPACE - 1, SPACE - 1);
        for _ in 0..32 {
            let boundary = rng.random_range(1..SPACE / BLOCK) * BLOCK;
            check(boundary, boundary + BLOCK - 1);
            check(
                boundary - rng.random_range(1..BLOCK),
                boundary + rng.random_range(0..BLOCK),
            );
        }
    }
}

#[test]
fn ranked_rejects_invalid_metadata_and_member_ends() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("group.dgplot");
    create(&path, 2);
    let mut bytes = fs::read(path).unwrap();
    assert_eq!(&bytes[..5], b"DGXP\x04");
    let table = bytes.len() - 16;
    assert_eq!(&bytes[42..50], &(table as u64).to_le_bytes());
    assert_eq!(&bytes[table + 8..], &(table as u64).to_le_bytes());
    let reject = |data: &[u8]| {
        assert!(PlotReader::from_reader(Cursor::new(data), false, MEMORY).is_err());
    };
    reject(&bytes[..bytes.len() - 1]);
    for (i, bad) in [(4, 255), (37, 30), (39, 0), (50, 0)] {
        let saved = bytes[i];
        bytes[i] = bad;
        reject(&bytes);
        bytes[i] = saved;
    }
    for (i, bad) in [
        (table + 8, table as u64 - 1),
        (table, 0),
        (table, table as u64),
    ] {
        let saved = bytes[i..i + 8].to_vec();
        bytes[i..i + 8].copy_from_slice(&bad.to_le_bytes());
        reject(&bytes);
        bytes[i..i + 8].copy_from_slice(&saved);
    }
}

#[test]
fn ranked_conversion_never_overwrites_or_leaves_partial_files() {
    let dir = tempfile::tempdir().unwrap();
    let ranked = dir.path().join("one.dgplot");
    let standard = dir.path().join("one.gplot");
    create(&ranked, 1);
    packed::transcode(&ranked, &standard, &RUN).unwrap();
    let cancelled = AtomicBool::new(true);
    for (from, to) in [(&ranked, &standard), (&standard, &ranked)] {
        let convert = if from == &ranked {
            packed::transcode
        } else {
            packed::transcode_ranked
        };
        let before = fs::read(to).unwrap();
        assert_eq!(
            convert(from, to, &RUN).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        assert!(fs::read(to).unwrap() == before);
        let new = dir
            .path()
            .join("new")
            .with_extension(to.extension().unwrap());
        assert_eq!(
            convert(from, &new, &cancelled).unwrap_err().kind(),
            ErrorKind::Interrupted
        );
        assert!(convert(from, &dir.path().join("bad.bin"), &RUN).is_err());
    }
    assert!(packed::transcode_ranked(&ranked, &dir.path().join("again.dgplot"), &RUN).is_err());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}
