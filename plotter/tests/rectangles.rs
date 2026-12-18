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
const PREDICTIVE_K: u8 = 20;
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
    if k == PREDICTIVE_K && member == 1 {
        // Fill each 64 KiB bitmap block to the model's 9/16 occupancy.
        // Each new label occurs exactly once, so these pairs cannot form
        // other rectangles. Member zero keeps a sparse, incompressible map.
        for label in [a, b, c, x, y] {
            used[label as usize] = true;
        }
        for (block, labels) in used.chunks(8 * 65536).enumerate() {
            let occupied = labels.iter().filter(|&&v| v).count();
            let mut free = labels
                .iter()
                .enumerate()
                .filter(|&(_, &v)| !v)
                .map(|(i, _)| (block * labels.len() + i) as u64);
            for _ in 0..(labels.len() * 9 / 16 - occupied) / 2 {
                let left = free.next().unwrap();
                let right = free.next().unwrap();
                values.push(codec.encode_bits((left << k) | right));
            }
        }
    }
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

fn create(path: &Path, k: u8, members: u16) -> Vec<Expected> {
    let mut expected = Vec::new();
    let info = packed::create_rectangles_with_engine(
        &PlotRequest { k, ..request() },
        SignatureProfile::Bls12381Aug,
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
    assert_eq!(info.chunks, 1 << (k - packed::RECTANGLE_BITS));
    assert!(info.is_rectangular() && info.is_ranked() && info.is_packed());
    assert!(!info.is_dense() && !info.is_indexed());
    assert_eq!(info, read_metadata(path).unwrap().info);
    expected
}

fn u64_at(data: &[u8], offset: usize) -> usize {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap()) as usize
}

fn u32_at(data: &[u8], offset: usize) -> usize {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap()) as usize
}

// The rectangle test layout puts the endpoint table before each otherwise ordinary ranked member.
// Substitute empty endpoint tables to check that only the merge returns
// the six edges. This fixture uses k18 with uncompressed bitmaps.
fn residual_only(data: &[u8]) -> Vec<u8> {
    assert_eq!(&data[..5], packed::RECTANGLE_MAGIC);
    let trailer = u64_at(data, 42);
    let mut start = 51 + usize::from(data[50]);
    let mut residual = data[..start].to_vec();
    let mut ends = Vec::new();
    for offset in (trailer..data.len()).step_by(8) {
        let end = u64_at(data, offset);
        let len = u32_at(data, start);
        assert!(len > 28, "expected nonempty endpoint records");
        assert!(u32_at(data, start + 8 + 4) > 0, "missing three-by-two row");
        residual.extend_from_slice(&28u32.to_le_bytes());
        residual.extend_from_slice(&crc32fast::hash(&[0; 28]).to_le_bytes());
        residual.extend_from_slice(&[0; 28]);
        residual.extend_from_slice(&data[start + 8 + len..end]);
        ends.push(residual.len() as u64);
        start = end;
    }
    assert_eq!(start, trailer);
    let trailer = residual.len() as u64;
    residual[42..50].copy_from_slice(&trailer.to_le_bytes());
    for end in ends {
        residual.extend_from_slice(&end.to_le_bytes());
    }
    residual
}

#[test]
fn rectangles_restore_exactly_and_merge_every_challenge_range() {
    let dir = tempfile::tempdir().unwrap();
    let direct = dir.path().join("direct.dgplot");
    let standard = dir.path().join("reference.gplot");
    let converted = dir.path().join("converted.dgplot");
    let restored = dir.path().join("restored.gplot");
    let expected = create(&direct, K, 2);
    let original = read_metadata(&direct).unwrap();
    let reference = packed::transcode(&direct, &standard, &RUN).unwrap();
    assert!(!reference.is_packed());
    assert_eq!(reference.group_id, original.info.group_id);
    assert!(read_metadata(&standard).unwrap().memo.as_slice() == original.memo.as_slice());
    assert_eq!(
        packed::transcode_rectangles(&standard, &converted, &RUN).unwrap(),
        original.info
    );
    assert_eq!(
        packed::transcode(&converted, &restored, &RUN).unwrap(),
        reference
    );
    let bytes = fs::read(&direct).unwrap();
    assert!(bytes == fs::read(&converted).unwrap());
    assert!(fs::read(&standard).unwrap() == fs::read(&restored).unwrap());

    let minimum = packed::rectangle_reader_bytes(K, 2);
    assert!(PlotReader::open_for_challenge(&direct, false, minimum - 1).is_err());
    let mut reader = PlotReader::open_for_challenge(&converted, false, minimum).unwrap();
    let mut plain = PlotReader::open(&standard, false, 8 << 20).unwrap();
    let residual = residual_only(&bytes);
    let mut base = PlotReader::from_reader(Cursor::new(residual), false, 8 << 20).unwrap();
    assert!(base.info.is_rectangular() && base.info.file_bytes < original.info.file_bytes);
    assert!(reader.select_group_member(2).is_err());
    let mut rng = StdRng::seed_from_u64(0x0507);
    for member in [1, 0] {
        let data = &expected[usize::from(member)];
        reader.select_group_member(member).unwrap();
        plain.select_group_member(member).unwrap();
        base.select_group_member(member).unwrap();
        assert_eq!(reader.params(), plain.params());
        assert_eq!(reader.params(), base.params());
        for &value in &data.rectangle {
            let range = Range {
                start: value,
                end: value,
            };
            assert!(base.fragments_in_range(range, &RUN).unwrap().is_empty());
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
        for start in (0..SPACE).step_by(REGION as usize) {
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

    // Alternate ownership of the one-member cache across full scans.
    let limits = SearchLimits {
        max_hashes: 10_000_000,
        max_results: 1024,
    };
    for challenge in [[5; 32].into(), [19; 32].into()] {
        reader.prepare_group_challenge(challenge, &RUN).unwrap();
        plain.prepare_group_challenge(challenge, &RUN).unwrap();
        for member in 0..2 {
            reader.select_group_member(member).unwrap();
            plain.select_group_member(member).unwrap();
            assert_eq!(
                reader.qualities(challenge, limits, &RUN).unwrap(),
                plain.qualities(challenge, limits, &RUN).unwrap()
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
        let result = packed::create_rectangles_with_engine(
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
            let mut reader = PlotReader::open(&path, false, 8 << 20).unwrap();
            let range = Range {
                start,
                end: start + REGION - 1,
            };
            assert_eq!(reader.fragments_in_range(range, &RUN).unwrap().len(), count);
        }
    }
}

// Locate the first region independently of the optional bitmap coding. Each
// run accounts for both its region bodies and its count/length stream.
fn bitmap(bytes: &[u8], start: usize, end: usize) -> std::ops::Range<usize> {
    let runs = 1usize << (PREDICTIVE_K - packed::RECTANGLE_BITS);
    let table = end - 4 - 6 * runs;
    let mut first = table;
    for row in (table..end - 4).step_by(6) {
        first -= u32_at(bytes, row);
        let encoded = u16::from_le_bytes([bytes[row + 4], bytes[row + 5]]);
        assert_ne!(encoded & 0x8000, 0);
        first -= usize::from(encoded & 0x7fff);
    }
    assert!(u32_at(bytes, start + 12) > 0, "missing planted rectangle");
    start + 8 + u32_at(bytes, start)..first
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
        assert!(info.is_layered());
        let mut bytes = fs::read(&path).unwrap();
        assert_eq!(&bytes[..5], b"DGXP\x01");
        let mut reader =
            PlotReader::open(&path, false, packed::layered_reader_bytes(K, 1)).unwrap();
        assert_eq!(
            reader
                .fragments_in_range(Range { start: 0, end: 0 }, &RUN)
                .unwrap(),
            [0]
        );
        for version in 2..=6 {
            bytes[4] = version;
            assert!(dg_xch_plotter::inspect_reader(&mut Cursor::new(&bytes)).is_err());
        }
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
fn layered_guide_roundtrips_staging_challenges_and_each_marker() {
    assert!(packed::layered_reader_bytes(28, 32) <= 256 << 20);
    assert_eq!(packed::layered_reader_bytes(27, 1), u64::MAX);
    assert_eq!(packed::layered_reader_bytes(28, 0), u64::MAX);
    for (k, members) in [(K, 1), (K, 2), (PREDICTIVE_K, 2)] {
        let dir = tempfile::tempdir().unwrap();
        let direct = dir.path().join("direct.dgplot");
        let standard = dir.path().join("standard.gplot");
        let converted = dir.path().join("converted.dgplot");
        let restored = dir.path().join("restored.gplot");
        let mut expected = Vec::new();
        let info = dg_xch_plotter::create_group_with_engine(
            &PlotRequest { k, ..request() },
            &direct,
            members,
            PlotLimits::default(),
            &RUN,
            |params, _, stop| {
                let data = fixture(&params, expected.len() as u64);
                let values: Vec<_> = data.values.iter().flat_map(|&v| [v, v]).collect();
                expected.push(data);
                let counts = [1 << k, 0, 0, values.len()];
                CompactPlot::from_sorted_fragments(params, values, counts, stop)
            },
        )
        .unwrap();
        assert_eq!(info.chunks, 1 << (k - packed::LAYERED_BITS));
        assert!(info.is_layered() && info.is_rectangular() && info.is_ranked() && info.is_packed());
        let reference = packed::transcode(&direct, &standard, &RUN).unwrap();
        assert_eq!(reference.group_id, info.group_id);
        assert_eq!(
            packed::transcode(&standard, &converted, &RUN).unwrap(),
            info
        );
        assert_eq!(
            packed::transcode(&converted, &restored, &RUN).unwrap(),
            reference
        );
        let bytes = fs::read(&direct).unwrap();
        assert_eq!(&bytes[..5], b"DGXP\x01");
        assert!(bytes == fs::read(&converted).unwrap());
        assert!(fs::read(&standard).unwrap() == fs::read(&restored).unwrap());
        let budget = packed::layered_reader_bytes(k, members);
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
        if members == 2 {
            let trailer = u64_at(&bytes, 42);
            let second = u64_at(&bytes, trailer);
            let end = u64_at(&bytes, trailer + 8);
            let first = second + 8 + u32_at(&bytes, second);
            let size = 27664usize << (k - 18);
            let index = end - 4 - 6 * (info.chunks as usize);
            for off in [
                first,
                first + size / 2,
                first + size - 1,
                second + 4,
                index + 5,
                end - 1,
            ] {
                let mut bad = bytes.clone();
                bad[off] ^= if off == index + 5 { 128 } else { 1 };
                reject_second_member(bad, budget);
            }
        }
        let cancel = AtomicBool::new(true);
        let no_file = dir.path().join("cancel.dgplot");
        assert_eq!(
            packed::transcode_layered(&standard, &no_file, &cancel)
                .unwrap_err()
                .kind(),
            ErrorKind::Interrupted
        );
        assert!(!no_file.exists());
    }
}

#[test]
fn predictive_bitmap_and_raw_fallback_survive_challenge_and_member_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("predictive.dgplot");
    let expected = create(&path, PREDICTIVE_K, 2);
    let bytes = fs::read(&path).unwrap();
    let trailer = u64_at(&bytes, 42);
    let second = u64_at(&bytes, trailer);
    let raw = bitmap(&bytes, 51 + usize::from(bytes[50]), second);
    let coded = bitmap(&bytes, second, u64_at(&bytes, trailer + 8));
    assert_eq!(raw.len(), 1usize << (PREDICTIVE_K - 3));
    assert!((raw.len() / 2..raw.len()).contains(&coded.len()));
    let first_len = u32_at(&bytes, coded.start);
    let last_len = u32_at(&bytes, coded.start + 4);
    assert!((4..65536).contains(&first_len));
    assert!((4..65536).contains(&last_len));
    assert_eq!(coded.len(), 8 + first_len + last_len);

    let budget = packed::rectangle_reader_bytes(PREDICTIVE_K, 2);
    let mut once = PlotReader::open_for_challenge(&path, false, budget).unwrap();
    let mut full = PlotReader::open(&path, false, 8 << 20).unwrap();
    let stop = AtomicBool::new(true);
    let limits = SearchLimits {
        max_hashes: 10_000_000,
        max_results: 1024,
    };
    let span = 1u64 << (PREDICTIVE_K + packed::RANKED_BITS);
    for (pass, member) in [1u16, 0, 1].into_iter().enumerate() {
        let data = &expected[usize::from(member)];
        once.select_group_member(member).unwrap();
        full.select_group_member(member).unwrap();
        let mut ranges = Vec::new();
        if pass == 0 {
            // Focus on a different region first. Repeating that request is a
            // cache hit, then fetching the planted edge requires a full reload.
            let start = (data.rectangle[0] & !(span - 1)) ^ span;
            let adjacent = Range {
                start,
                end: start + span - 1,
            };
            assert_eq!(
                once.fragments_in_range(adjacent, &stop).unwrap_err().kind(),
                ErrorKind::Interrupted
            );
            ranges.extend([adjacent, adjacent]);
        } else {
            let challenge = [pass as u8; 32].into();
            let core = ProofCore::new(once.params().clone()).unwrap();
            assert_eq!(
                once.qualities(challenge, limits, &RUN).unwrap(),
                full.qualities(challenge, limits, &RUN).unwrap()
            );
            ranges.extend(core.select_challenge_sets(challenge).ranges);
        }
        for &v in &data.rectangle {
            ranges.push(Range { start: v, end: v });
        }
        let boundary = 256 * span;
        ranges.push(Range {
            start: boundary - 1,
            end: boundary + 1,
        });
        for range in ranges {
            let lo = data.values.partition_point(|&v| v < range.start);
            let hi = data.values.partition_point(|&v| v <= range.end);
            let actual = once.fragments_in_range(range, &RUN).unwrap();
            assert_eq!(actual, &data.values[lo..hi], "member {member} {range:?}");
            assert_eq!(actual, full.fragments_in_range(range, &RUN).unwrap());
        }
    }

    // An oversized prefix leaves less than half a bitmap. Corrupt the
    // directory and both initial states independently as well.
    for (offset, value) in [
        (second, u32_at(&bytes, second) as u32 + 65536),
        (coded.start, 65537),
        (coded.start + 8, 0),
        (coded.start + 8 + first_len, 1 << 31),
    ] {
        let mut bad = bytes.clone();
        bad[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        reject_second_member(bad, budget);
    }
    // Moving the block boundary keeps the total length correct.
    let mut bad = bytes;
    bad[coded.start..coded.start + 4].copy_from_slice(&(first_len as u32 - 1).to_le_bytes());
    bad[coded.start + 4..coded.start + 8].copy_from_slice(&(last_len as u32 + 1).to_le_bytes());
    reject_second_member(bad, budget);
}

#[test]
fn rectangle_corruption_is_detected_on_the_affected_member() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("group.dgplot");
    create(&path, K, 2);
    let bytes = fs::read(&path).unwrap();
    let budget = packed::rectangle_reader_bytes(K, 2);
    let open = |data: Vec<u8>| PlotReader::from_reader(Cursor::new(data), false, budget);
    for cut in [4, 51, bytes.len() / 2, bytes.len() - 1] {
        assert!(open(bytes[..cut].to_vec()).is_err());
    }
    let mut bad = bytes.clone();
    bad[4] = 0xff;
    assert!(open(bad).is_err());
    let trailer = u64_at(&bytes, 42);
    let second = u64_at(&bytes, trailer);
    let len = u32_at(&bytes, second);
    let body = second + 8;
    let map = body + len;
    let mut bad = bytes.clone();
    bad[trailer..trailer + 8].copy_from_slice(&0u64.to_le_bytes());
    assert!(open(bad).is_err());

    let reject = |bad| reject_second_member(bad, budget);
    for size in [0u32, 27, (1 << (K - 2)) + 1, u32::MAX] {
        let mut bad = bytes.clone();
        bad[second..second + 4].copy_from_slice(&size.to_le_bytes());
        reject(bad);
    }
    for offset in [second + 4, body, map - 1, map, trailer - 1] {
        let mut bad = bytes.clone();
        bad[offset] ^= 1;
        reject(bad);
    }
    // Keep the CRC valid while changing just one run to the legacy mode.
    let mut bad = bytes.clone();
    let table = trailer - 4 - 6 * (1 << (K - packed::RECTANGLE_BITS));
    assert_ne!(bad[table + 11] & 128, 0);
    bad[table + 11] ^= 128;
    let mut crc = crc32fast::Hasher::new();
    crc.update(&bad[map..map + (1 << (K - 3))]);
    crc.update(&bad[table..trailer - 4]);
    bad[trailer - 4..trailer].copy_from_slice(&crc.finalize().to_le_bytes());
    reject(bad);
    // A valid CRC does not exempt malformed counts from the expansion bound.
    let mut bad = bytes;
    bad[body..body + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    let crc = crc32fast::hash(&bad[body..map]);
    bad[second + 4..second + 8].copy_from_slice(&crc.to_le_bytes());
    reject(bad.clone());
    fs::write(&path, bad).unwrap();
    let failed = dir.path().join("failed.gplot");
    assert!(packed::transcode(&path, &failed, &RUN).is_err());
    assert!(!failed.exists());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn rectangle_singleton_honors_cancellation_budgets_and_no_clobber() {
    let dir = tempfile::tempdir().unwrap();
    let direct = dir.path().join("direct.dgplot");
    let standard = dir.path().join("standard.gplot");
    let converted = dir.path().join("converted.dgplot");
    let failed = dir.path().join("failed.dgplot");
    let stop = AtomicBool::new(true);
    create(&direct, K, 1);
    packed::transcode(&direct, &standard, &RUN).unwrap();
    packed::transcode_rectangles(&standard, &converted, &RUN).unwrap();
    assert!(fs::read(&direct).unwrap() == fs::read(&converted).unwrap());
    let mut reader =
        PlotReader::open(&direct, false, packed::rectangle_reader_bytes(K, 1)).unwrap();
    let range = Range { start: 0, end: 0 };
    assert_eq!(
        reader.fragments_in_range(range, &stop).unwrap_err().kind(),
        ErrorKind::Interrupted
    );
    assert_eq!(reader.fragments_in_range(range, &RUN).unwrap(), [0]);
    for (source, target) in [(&standard, &direct), (&direct, &standard)] {
        let convert = if source == &standard {
            packed::transcode_rectangles
        } else {
            packed::transcode
        };
        let before = fs::read(target).unwrap();
        assert_eq!(
            convert(source, target, &RUN).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        assert!(fs::read(target).unwrap() == before);
        let new = failed.with_extension(target.extension().unwrap());
        assert_eq!(
            convert(source, &new, &stop).unwrap_err().kind(),
            ErrorKind::Interrupted
        );
        assert!(!new.exists());
    }
    assert!(packed::transcode_rectangles(&direct, &failed, &RUN).is_err());
    assert!(
        packed::transcode_rectangles(&standard, &failed.with_extension("gplot"), &RUN).is_err()
    );
    let tiny = PlotLimits {
        memory_bytes: 1 << 20,
        ..PlotLimits::default()
    };
    let err = packed::create_rectangles_with_engine(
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
