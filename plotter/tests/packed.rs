use blst::min_pk::SecretKey;
use dg_xch_plotter::{
    PlotRequest, PoolBinding, SignatureProfile, packed, read_metadata, reader::PlotReader,
};
use dg_xch_pos2::{
    ProofCore, ProofParams, Range, chainer::SearchLimits, compact::CompactPlot,
    plotting::PlotLimits,
};
use rand::{RngExt, SeedableRng, rngs::StdRng};
use std::fs;
use std::io::{Cursor, ErrorKind};
use std::path::Path;
use std::sync::atomic::AtomicBool;

const K: u8 = 18;
const LARGER_K: u8 = 20;
const REGION: u64 = 1 << (K + 6);
const SPACE: u64 = 1 << (2 * K);
static RUN: AtomicBool = AtomicBool::new(false);

fn request() -> PlotRequest {
    PlotRequest {
        farmer_public_key: SecretKey::key_gen_v3(&[21; 32], &[])
            .unwrap()
            .sk_to_pk()
            .to_bytes(),
        pool: PoolBinding::Contract([7; 32]),
        k: K,
        strength: 2,
        index: 0,
        meta_group: 11,
        testnet: false,
    }
}

struct Expected {
    values: Vec<u64>,
    rectangle: Vec<u64>,
}

fn fixture(params: &ProofParams, member: u64) -> Expected {
    let codec = ProofCore::new(params.clone()).unwrap().fragment_codec;
    let k = params.k();
    let space = 1u64 << (2 * k);
    // Eight values per standard region at k18, and two per region at k20.
    let mut values: Vec<_> = (0..1u64 << 15)
        .map(|i| i * (space >> 15) + member)
        .collect();
    values.push(space - 1);
    // Reserve five endpoints unused in either column. The three-by-two
    // rectangle cannot overlap any other candidate or empty a region.
    let mut used = vec![false; 1 << k];
    for &value in &values {
        let bits = codec.decode(value);
        used[(bits >> k) as usize] = true;
        used[(bits & ((1 << k) - 1)) as usize] = true;
    }
    let mut unused = (0..1u64 << k).filter(|&i| !used[i as usize]);
    let [a, b, c, x, y] = std::array::from_fn(|_| unused.next().unwrap());
    let mut rectangle = Vec::new();
    for left in [a, b, c] {
        for right in [x, y] {
            rectangle.push(codec.encode_bits((left << k) | right));
        }
    }
    values.extend_from_slice(&rectangle);
    values.sort_unstable();
    Expected { values, rectangle }
}

fn create_group(path: &Path, k: u8, members: u16) -> Vec<Expected> {
    let mut expected = Vec::new();
    let info = dg_xch_plotter::create_group_with_engine(
        &PlotRequest { k, ..request() },
        path,
        members,
        PlotLimits::default(),
        &RUN,
        |params, _, cancelled| {
            let data = fixture(&params, expected.len() as u64);
            // A compact plot can contain duplicate values. Only distinct values
            // belong to the final sorted set, including inside the rectangle.
            let values: Vec<_> = data.values.iter().flat_map(|&v| [v, v]).collect();
            expected.push(data);
            let counts = [1 << k, 0, 0, values.len()];
            CompactPlot::from_sorted_fragments(params, values, counts, cancelled)
        },
    )
    .unwrap();
    assert_eq!(expected.len(), usize::from(members));
    assert_eq!(info.group_size, members);
    assert_eq!(info.chunks, 1 << (k - packed::LAYERED_BITS));
    assert!(info.is_packed());
    assert_eq!(info, read_metadata(path).unwrap().info);
    expected
}

fn u64_at(data: &[u8], offset: usize) -> usize {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap()) as usize
}

fn u32_at(data: &[u8], offset: usize) -> usize {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap()) as usize
}

fn member_index(data: &[u8]) -> usize {
    assert_eq!(&data[..5], b"DGXP\x01");
    let offset = 51 + usize::from(data[50]);
    assert_eq!(u64_at(data, 42), offset);
    let count = usize::from(u16::from_le_bytes([data[39], data[40]]));
    assert_eq!(u64_at(data, offset + (count - 1) * 8), data.len());
    offset
}

#[test]
fn dgxp_matches_standard_challenge_ranges() {
    let dir = tempfile::tempdir().unwrap();
    let direct = dir.path().join("direct.dgplot");
    let standard = dir.path().join("reference.gplot");
    let expected = create_group(&direct, K, 2);
    packed::transcode(&direct, &standard, &RUN).unwrap();
    let minimum = packed::layered_reader_bytes(K, 2);
    let mut reader = PlotReader::open_for_challenge(&direct, false, minimum).unwrap();
    let mut plain = PlotReader::open(&standard, false, 8 << 20).unwrap();
    assert!(reader.select_group_member(2).is_err());
    let mut rng = StdRng::seed_from_u64(0x0507);
    for member in [1, 0] {
        let data = &expected[usize::from(member)];
        reader.select_group_member(member).unwrap();
        plain.select_group_member(member).unwrap();
        assert_eq!(reader.params(), plain.params());
        for &value in &data.rectangle {
            let range = Range {
                start: value,
                end: value,
            };
            assert_eq!(reader.fragments_in_range(range, &RUN).unwrap(), [value]);
        }
        let mut check = |start, end| {
            let lo = data.values.partition_point(|&v| v < start);
            let hi = data.values.partition_point(|&v| v <= end);
            let range = Range { start, end };
            let actual = reader.fragments_in_range(range, &RUN).unwrap();
            assert_eq!(actual, &data.values[lo..hi], "member {member} {range:?}");
            assert_eq!(actual, plain.fragments_in_range(range, &RUN).unwrap());
        };
        // Release checks every standard range. An odd stride samples every
        // position within a bundle while keeping debug builds practical.
        let stride = if cfg!(debug_assertions) { 31 } else { 1 };
        for start in (0..SPACE).step_by(REGION as usize * stride) {
            check(start, start + REGION - 1);
        }
        check(0, 0);
        check(SPACE - 1, SPACE - 1);
        for boundary in [REGION, REGION * 2, REGION * 512, SPACE - REGION] {
            check(boundary - 1, boundary + 1);
        }
        for _ in 0..64 {
            let start = rng.random_range(0..SPACE);
            check(
                start,
                (start + rng.random_range(0..4 * REGION)).min(SPACE - 1),
            );
        }
    }
}

#[test]
fn rectangle_removal_cannot_hide_an_oversized_challenge_set() {
    let dir = tempfile::tempdir().unwrap();
    for count in [4096, 4097] {
        let path = dir.path().join(format!("count-{count}.dgplot"));
        let mut start = 0;
        let result = packed::create_layered_with_engine(
            &request(),
            SignatureProfile::Bls12381Aug,
            &path,
            1,
            PlotLimits::default(),
            &RUN,
            |params, _, cancelled| {
                let Expected {
                    mut values,
                    rectangle,
                } = fixture(&params, 0);
                start = rectangle[0] & !(REGION - 1);
                let existing = values
                    .iter()
                    .filter(|&&v| v >= start && v < start + REGION)
                    .count();
                // Leave all planted rectangle endpoints untouched. The residual
                // alone fits the bound in both cases, including at count 4097.
                let codec = ProofCore::new(params.clone()).unwrap().fragment_codec;
                let labels: Vec<_> = rectangle.iter().map(|&v| codec.decode(v)).collect();
                let extra: Vec<_> = (start..start + REGION)
                    .filter(|v| values.binary_search(v).is_err())
                    .filter(|&v| {
                        let pair = codec.decode(v);
                        labels.iter().all(|&other| {
                            pair >> K != other >> K && (pair ^ other) & ((1 << K) - 1) != 0
                        })
                    })
                    .take(count - existing)
                    .collect();
                assert_eq!(existing + extra.len(), count);
                values.extend(extra);
                values.sort_unstable();
                // Adjacent duplicates must not consume a second slot.
                let doubled: Vec<_> = values.into_iter().flat_map(|v| [v, v]).collect();
                let counts = [1 << K, 0, 0, doubled.len()];
                CompactPlot::from_sorted_fragments(params, doubled, counts, cancelled)
            },
        );
        if count == 4097 {
            assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
            assert!(!path.exists());
        } else {
            result.unwrap();
            let mut reader =
                PlotReader::open(&path, false, packed::layered_reader_bytes(K, 1)).unwrap();
            let range = Range {
                start,
                end: start + REGION - 1,
            };
            assert_eq!(reader.fragments_in_range(range, &RUN).unwrap().len(), count);
        }
    }
}

fn reject_second_member(bytes: Vec<u8>, budget: u64) {
    let point = Range { start: 0, end: 0 };
    let mut reader = PlotReader::from_reader(Cursor::new(bytes), false, budget).unwrap();
    assert_eq!(reader.fragments_in_range(point, &RUN).unwrap(), [0]);
    reader.select_group_member(1).unwrap();
    assert_eq!(
        reader.fragments_in_range(point, &RUN).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    reader.select_group_member(0).unwrap();
    assert_eq!(reader.fragments_in_range(point, &RUN).unwrap(), [0]);
}

#[test]
fn single_member_writers_default_to_dgxp_v1_for_both_signature_profiles() {
    use dg_xch_plotter::{create_compact_with_engine, falcon};
    let dir = tempfile::tempdir().unwrap();
    let limits = PlotLimits::default();
    let build = |params: ProofParams, _: PlotLimits, stop: &AtomicBool| {
        let values = fixture(&params, 0).values;
        let counts = [1 << K, 0, 0, values.len()];
        CompactPlot::from_sorted_fragments(params, values, counts, stop)
    };
    for profile in [SignatureProfile::Bls12381Aug, SignatureProfile::FnDsa512V2] {
        let path = dir.path().join(format!("{profile:?}.DGPLOT"));
        let info = if profile.is_bls() {
            create_compact_with_engine(&request(), &path, limits, &RUN, build)
        } else {
            let request = falcon::FalconPlotRequest {
                plot_public_key_id: [9; 48],
                pool: PoolBinding::PublicKey([8; 48]),
                k: K,
                strength: 2,
                index: 0,
                meta_group: 11,
                testnet: false,
            };
            falcon::create_with_engine(&request, &path, limits, &RUN, build)
        }
        .unwrap();
        assert_eq!(info.signature_profile, profile);
        assert!(info.is_packed());
        let bytes = fs::read(&path).unwrap();
        member_index(&bytes);
        let mut reader =
            PlotReader::open(&path, false, packed::layered_reader_bytes(K, 1)).unwrap();
        assert_eq!(
            reader
                .fragments_in_range(Range { start: 0, end: 0 }, &RUN)
                .unwrap(),
            [0]
        );
    }
    let failed = dir.path().join("failed.dgplot");
    let tiny = PlotLimits {
        memory_bytes: 1 << 20,
        ..limits
    };
    assert!(create_compact_with_engine(&request(), &failed, tiny, &RUN, build).is_err());
    assert!(!failed.exists());
}

#[test]
fn dgxp_roundtrips_standard_files_and_matches_challenges_across_members() {
    assert!(packed::layered_reader_bytes(28, 32) <= 256 << 20);
    assert_eq!(packed::layered_reader_bytes(27, 1), u64::MAX);
    assert_eq!(packed::layered_reader_bytes(28, 0), u64::MAX);
    for (k, members) in [(K, 1), (K, 2), (LARGER_K, 2)] {
        let dir = tempfile::tempdir().unwrap();
        let direct = dir.path().join("direct.dgplot");
        let standard = dir.path().join("standard.gplot");
        let converted = dir.path().join("converted.dgplot");
        let restored = dir.path().join("restored.gplot");
        let expected = create_group(&direct, k, members);
        let original = read_metadata(&direct).unwrap();
        let reference = packed::transcode(&direct, &standard, &RUN).unwrap();
        assert!(!reference.is_packed());
        assert_eq!(reference.group_id, original.info.group_id);
        assert!(read_metadata(&standard).unwrap().memo.as_slice() == original.memo.as_slice());
        assert_eq!(
            packed::transcode(&standard, &converted, &RUN).unwrap(),
            original.info
        );
        let budget = packed::layered_reader_bytes(k, members);
        // Force staging for multi-member groups by caching only one member.
        assert_eq!(
            packed::restore_with_memory(&converted, &restored, budget, &RUN).unwrap(),
            reference
        );
        let bytes = fs::read(&direct).unwrap();
        member_index(&bytes);
        assert!(bytes == fs::read(&converted).unwrap());
        assert!(fs::read(&standard).unwrap() == fs::read(&restored).unwrap());
        assert!(PlotReader::open_for_challenge(&direct, false, budget - 1).is_err());
        let mut layered = PlotReader::open_for_challenge(&direct, false, budget).unwrap();
        let mut plain = PlotReader::open(&standard, false, 16 << 20).unwrap();
        let limits = SearchLimits {
            max_hashes: 10_000_000,
            max_results: 1024,
        };
        for challenge in [[19; 32].into(), [91; 32].into()] {
            layered.prepare_group_challenge(challenge, &RUN).unwrap();
            plain.prepare_group_challenge(challenge, &RUN).unwrap();
            for member in (0..members).rev() {
                layered.select_group_member(member).unwrap();
                plain.select_group_member(member).unwrap();
                assert_eq!(layered.params(), plain.params());
                assert_eq!(
                    layered.qualities(challenge, limits, &RUN).unwrap(),
                    plain.qualities(challenge, limits, &RUN).unwrap()
                );
                let data = &expected[usize::from(member)];
                for &edge in &data.rectangle {
                    let span = Range {
                        start: edge,
                        end: edge,
                    };
                    assert_eq!(layered.fragments_in_range(span, &RUN).unwrap(), [edge]);
                }
                // Cross every DGXP v1 directory boundary, including the first
                // low-suffix transition and the very last fragment.
                let step = 1u64 << (k + packed::LAYERED_BITS);
                let space = 1u64 << (2 * k);
                for j in 0..=space / step {
                    let point = j * step;
                    let span = Range {
                        start: point.saturating_sub(128),
                        end: (point + 128).min(space - 1),
                    };
                    assert_eq!(
                        layered.fragments_in_range(span, &RUN).unwrap(),
                        plain.fragments_in_range(span, &RUN).unwrap()
                    );
                }
            }
        }
    }
}

#[test]
fn dgxp_requires_its_version_and_front_index_with_exact_member_coverage() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("group.dgplot");
    create_group(&path, K, 2);
    let bytes = fs::read(&path).unwrap();
    let index = member_index(&bytes);
    let budget = packed::layered_reader_bytes(K, 2);
    let reject = |data: &[u8]| {
        assert!(PlotReader::from_reader(Cursor::new(data), false, budget).is_err());
    };
    for cut in [4, 51, index - 1, index, index + 15, bytes.len() - 1] {
        reject(&bytes[..cut]);
    }
    for magic in [
        b"DGXP\x00",
        b"DGXP\x02",
        b"DGXP\xff",
        b"DGXTG",
        b"DGXTD",
        b"DGXTI",
        b"DGXTR",
        b"DGXTX",
        b"XXXXX",
    ] {
        let mut bad = bytes.clone();
        bad[..5].copy_from_slice(magic);
        assert!(dg_xch_plotter::inspect_reader(&mut Cursor::new(&bad)).is_err());
        reject(&bad);
    }
    for (offset, value) in [(37, 30), (39, 0), (50, 0)] {
        let mut bad = bytes.clone();
        bad[offset] = value;
        reject(&bad);
    }
    for (offset, value) in [
        (42, 0),
        (42, index as u64 + 1),
        (42, u64::MAX),
        (index, 0),
        (index, (index + 16) as u64),
        (index, bytes.len() as u64),
        (index + 8, bytes.len() as u64 - 1),
        (index + 8, bytes.len() as u64 + 1),
    ] {
        let mut bad = bytes.clone();
        bad[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
        reject(&bad);
    }
    // Move the index behind the payload while preserving the member lengths.
    let mut misplaced = bytes.clone();
    let ends = misplaced.drain(index..index + 16).collect::<Vec<_>>();
    let tail = misplaced.len() as u64;
    misplaced[42..50].copy_from_slice(&tail.to_le_bytes());
    for offset in [0, 8] {
        let end = (u64_at(&ends, offset) - 16) as u64;
        misplaced.extend_from_slice(&end.to_le_bytes());
    }
    assert!(dg_xch_plotter::inspect_reader(&mut Cursor::new(&misplaced)).is_err());
    reject(&misplaced);
}

#[test]
fn dgxp_rejects_bad_tables_endpoints_and_guides_on_the_affected_member() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("group.dgplot");
    create_group(&path, K, 2);
    let bytes = fs::read(&path).unwrap();
    let budget = packed::layered_reader_bytes(K, 2);
    let second = u64_at(&bytes, member_index(&bytes));
    // This fixture fits every bundle. The run table and its checksum
    // precede the length and checksum of the rectangle records.
    assert_eq!(u32_at(&bytes, second) >> 30, 3);
    let table_crc = second + 4 * (1 << (K - packed::LAYERED_BITS));
    let endpoints = table_crc + 4;
    let body = endpoints + 8;
    let len = u32_at(&bytes, endpoints);
    assert!(len > 28, "expected planted rectangle");
    let guide = body + len;
    let guide_bytes = 27_664usize << (K - 18);
    let reject = |data| reject_second_member(data, budget);

    for size in [0u32, 27, (1 << (K - 2)) + 1, u32::MAX] {
        let mut bad = bytes.clone();
        bad[endpoints..endpoints + 4].copy_from_slice(&size.to_le_bytes());
        reject(bad);
    }
    for offset in [
        second,
        second + 3,
        table_crc - 1,
        table_crc,
        endpoints + 4,
        body,
        guide - 1,
        guide,
        guide + guide_bytes / 2,
        guide + guide_bytes - 1,
    ] {
        let mut bad = bytes.clone();
        bad[offset] ^= if offset == second + 3 { 128 } else { 1 };
        reject(bad);
    }

    // A valid CRC does not exempt malformed counts from the expansion bound.
    let mut bad = bytes;
    bad[body..body + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    let crc = crc32fast::hash(&bad[body..guide]);
    bad[endpoints + 4..endpoints + 8].copy_from_slice(&crc.to_le_bytes());
    reject(bad.clone());
    fs::write(&path, bad).unwrap();
    let failed = dir.path().join("failed.gplot");
    assert!(packed::transcode(&path, &failed, &RUN).is_err());
    assert!(!failed.exists());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn dgxp_singleton_honors_cancellation_budgets_and_no_clobber() {
    let dir = tempfile::tempdir().unwrap();
    let direct = dir.path().join("direct.dgplot");
    let standard = dir.path().join("standard.gplot");
    let converted = dir.path().join("converted.dgplot");
    let failed = dir.path().join("failed.dgplot");
    let stop = AtomicBool::new(true);
    create_group(&direct, K, 1);
    packed::transcode(&direct, &standard, &RUN).unwrap();
    packed::transcode(&standard, &converted, &RUN).unwrap();
    assert!(fs::read(&direct).unwrap() == fs::read(&converted).unwrap());
    let mut reader = PlotReader::open(&direct, false, packed::layered_reader_bytes(K, 1)).unwrap();
    let range = Range { start: 0, end: 0 };
    assert_eq!(
        reader.fragments_in_range(range, &stop).unwrap_err().kind(),
        ErrorKind::Interrupted
    );
    assert_eq!(reader.fragments_in_range(range, &RUN).unwrap(), [0]);
    for (source, target) in [(&standard, &direct), (&direct, &standard)] {
        let before = fs::read(target).unwrap();
        assert_eq!(
            packed::transcode(source, target, &RUN).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        assert!(fs::read(target).unwrap() == before);
        let new = failed.with_extension(target.extension().unwrap());
        assert_eq!(
            packed::transcode(source, &new, &stop).unwrap_err().kind(),
            ErrorKind::Interrupted
        );
        assert!(!new.exists());
    }
    assert!(packed::transcode(&direct, &failed, &RUN).is_err());
    assert!(packed::transcode(&standard, &failed.with_extension("gplot"), &RUN).is_err());
    assert!(
        packed::restore_with_memory(&direct, &failed.with_extension("gplot"), 1, &RUN).is_err()
    );
    let tiny = PlotLimits {
        memory_bytes: 1 << 20,
        ..PlotLimits::default()
    };
    let err = packed::create_layered_with_engine(
        &request(),
        SignatureProfile::Bls12381Aug,
        &failed,
        1,
        tiny,
        &RUN,
        |params, _, cancelled| {
            let values = fixture(&params, 0).values;
            let counts = [1 << K, 0, 0, values.len()];
            CompactPlot::from_sorted_fragments(params, values, counts, cancelled)
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("memory"));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
}

#[test]
#[ignore = "builds a full k18 group and recovers a proof in release mode"]
fn dgxp_k18_roundtrips_and_proves_using_an_independent_validator() {
    use dg_xch_pos2::validator::ProofValidator;

    let dir = tempfile::tempdir().unwrap();
    let standard = dir.path().join("source.gplot");
    let packed = dir.path().join("packed.dgplot");
    let restored = dir.path().join("restored.GPLOT");
    let limits = PlotLimits::default();
    let original = dg_xch_plotter::create(&request(), &standard, limits, &RUN).unwrap();
    let encoded = packed::transcode(&standard, &packed, &RUN).unwrap();
    assert!(encoded.file_bytes < original.file_bytes);
    assert_eq!(
        packed::transcode(&packed, &restored, &RUN).unwrap(),
        original
    );
    assert!(fs::read(&standard).unwrap() == fs::read(&restored).unwrap());
    let mut reference = PlotReader::open(&standard, false, limits.memory_bytes).unwrap();
    let mut reader = PlotReader::open(&packed, false, limits.memory_bytes).unwrap();
    let validator = ProofValidator::new(reference.params().clone()).unwrap();
    let search = SearchLimits {
        max_hashes: 10_000_000,
        max_results: 1024,
    };
    for attempt in 0u8..=255 {
        let mut challenge = [0u8; 32];
        challenge[0] = attempt;
        let challenge = challenge.into();
        let chains = reference.qualities(challenge, search, &RUN).unwrap();
        assert_eq!(reader.qualities(challenge, search, &RUN).unwrap(), chains);
        if let Some(chain) = chains.first() {
            let proof = reader.prove(chain, challenge, limits, &RUN).unwrap();
            assert_eq!(
                validator.validate_packed_proof(&proof, challenge),
                Some(chain.fragments)
            );
            return;
        }
    }
    panic!("no quality chain in 256 k18 challenges");
}
