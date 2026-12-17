use blst::min_pk::SecretKey;
use dg_xch_plotter::{
    PlotRequest, PoolBinding, create_group_with_engine, packed, read_metadata, reader::PlotReader,
};
use dg_xch_pos2::{Range, chainer::SearchLimits, compact::CompactPlot, plotting::PlotLimits};
use rand::{RngExt, SeedableRng, rngs::StdRng};
use std::fs;
use std::io::{Cursor, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

const K: u8 = 18;
const SPAN: u64 = 1 << (K + 6);
const MEMORY: u64 = 16 << 20;
static RUN: AtomicBool = AtomicBool::new(false);

// Vary the length by both coordinates and include both endpoints of every list.
fn region(member: u16, index: u64) -> impl Iterator<Item = u64> {
    let count = 62 + (index + u64::from(member)) % 5;
    (0..count).map(move |i| index * SPAN + i * (SPAN - 1) / (count - 1))
}

fn request() -> PlotRequest {
    let key = |seed| {
        SecretKey::key_gen_v3(&[seed; 32], &[])
            .unwrap()
            .sk_to_pk()
            .to_bytes()
    };
    PlotRequest {
        farmer_public_key: key(7),
        pool: PoolBinding::PublicKey(key(23)),
        k: K,
        strength: 3,
        index: 0,
        meta_group: 9,
        testnet: false,
    }
}

fn fixture(dir: &Path, members: u16) -> (PathBuf, PathBuf) {
    let source = dir.join("source.gplot");
    let indexed = dir.join("indexed.dgplot");
    let request = request();
    let mut member = 0;
    create_group_with_engine(
        &request,
        &source,
        members,
        PlotLimits::default(),
        &RUN,
        |params, _, cancelled| {
            let fragments: Vec<_> = (0..1u64 << (K - 6))
                .flat_map(|index| region(member, index))
                .collect();
            member += 1;
            let counts = [1 << K, 0, 0, fragments.len()];
            CompactPlot::from_sorted_fragments(params, fragments, counts, cancelled)
        },
    )
    .unwrap();
    let info = packed::transcode_indexed(&source, &indexed, &RUN).unwrap();
    assert_eq!(info, read_metadata(&indexed).unwrap().info);
    (source, indexed)
}

#[test]
fn indexed_preserves_member_identity_ranges_and_canonical_bytes() {
    for members in [1, 3] {
        let dir = tempfile::tempdir().unwrap();
        let (source, indexed) = fixture(dir.path(), members);
        let original = read_metadata(&source).unwrap();
        let encoded = read_metadata(&indexed).unwrap();
        assert!(!original.info.is_indexed());
        assert!(encoded.info.is_indexed() && encoded.info.is_packed() && !encoded.info.is_dense());
        assert!(encoded.memo.as_slice() == original.memo.as_slice());
        let mut expected = original.info.clone();
        expected.chunks = 1 << (K - packed::INDEXED_BITS);
        expected.file_bytes = fs::metadata(&indexed).unwrap().len();
        assert_eq!(encoded.info, expected);

        let mut a = PlotReader::open(&source, false, MEMORY).unwrap();
        let mut b = PlotReader::open(&indexed, false, MEMORY).unwrap();
        assert!(b.is_packed());
        assert!(b.select_group_member(members).is_err());
        let stripe = 1u64 << (K + packed::INDEXED_BITS);
        let last = (1u64 << (2 * K)) - 1;
        for member in 0..members {
            a.select_group_member(member).unwrap();
            b.select_group_member(member).unwrap();
            assert_eq!(a.params(), b.params());
            assert_eq!(a.info.plot_id, b.info.plot_id);
            for (start, end) in [(0, 0), (SPAN - 1, SPAN), (stripe - 1, stripe), (last, last)] {
                let values = b.fragments_in_range(Range { start, end }, &RUN).unwrap();
                assert!(values.into_iter().eq(start..=end));
            }
        }
        let mut rng = StdRng::seed_from_u64(42);
        for _ in 0..128 {
            let member = rng.random_range(0..members);
            let index = rng.random_range(0..original.info.chunks);
            b.select_group_member(member).unwrap();
            let start = index * SPAN;
            let end = start + SPAN - 1;
            let values = b.fragments_in_range(Range { start, end }, &RUN).unwrap();
            assert_eq!(
                values,
                region(member, index).collect::<Vec<_>>(),
                "member {member}, region {index}"
            );
        }
        let limits = SearchLimits {
            max_hashes: 10_000_000,
            max_results: 1024,
        };
        for challenge in [[5u8; 32].into(), [8u8; 32].into()] {
            a.prepare_group_challenge(challenge, &RUN).unwrap();
            b.prepare_group_challenge(challenge, &RUN).unwrap();
            for member in 0..members {
                a.select_group_member(member).unwrap();
                b.select_group_member(member).unwrap();
                assert_eq!(
                    a.qualities(challenge, limits, &RUN).unwrap(),
                    b.qualities(challenge, limits, &RUN).unwrap()
                );
            }
        }
        let restored = dir.path().join("restored.gplot");
        assert_eq!(
            packed::transcode(&indexed, &restored, &RUN).unwrap(),
            original.info
        );
        assert!(fs::read(&source).unwrap() == fs::read(&restored).unwrap());
    }
}

#[test]
fn direct_group_matches_conversion_keeps_budgets_and_canonicalizes_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("direct.dgplot");
    let mut member = 0;
    let mut budget = PlotLimits::default();
    let mut compact = Vec::new();
    let info = packed::create_indexed_with_engine(
        &request(),
        dg_xch_plotter::SignatureProfile::Bls12381Aug,
        &output,
        3,
        budget,
        &RUN,
        |params, limits, cancelled| {
            assert_eq!(limits.memory_bytes, budget.memory_bytes);
            let mut values: Vec<u64> = (0..1u64 << (K - 6))
                .flat_map(|id| region(member, id))
                .collect();
            values.extend(std::iter::repeat_n(*values.last().unwrap(), 9000));
            let counts = [1 << K, 0, 0, values.len()];
            budget.memory_bytes -= values.len() as u64 * 8;
            member += 1;
            compact.push(CompactPlot::from_sorted_fragments(
                params.clone(),
                values.clone(),
                counts,
                cancelled,
            )?);
            CompactPlot::from_sorted_fragments(params, values, counts, cancelled)
        },
    )
    .unwrap();
    assert!(info.is_indexed());
    assert_eq!(member, 3);
    let meta = read_metadata(&output).unwrap();
    let restored = dir.path().join("restored.gplot");
    let converted = dir.path().join("convert.dgplot");
    packed::transcode(&output, &restored, &RUN).unwrap();
    packed::transcode_indexed(&restored, &converted, &RUN).unwrap();
    assert!(fs::read(&output).unwrap() == fs::read(&converted).unwrap());
    let mut copy = Cursor::new(Vec::new());
    packed::write_indexed_compact(&mut copy, &compact, info.meta_group, &meta.memo, &RUN).unwrap();
    assert_eq!(copy.position(), info.file_bytes);
    assert!(copy.into_inner() == fs::read(&output).unwrap());
    compact.swap(1, 2);
    let mut sink = Cursor::new(Vec::new());
    assert!(
        packed::write_indexed_compact(&mut sink, &compact, info.meta_group, &meta.memo, &RUN)
            .is_err()
    );
    assert!(sink.get_ref().is_empty());
    let mut reader = PlotReader::open(&output, false, MEMORY).unwrap();
    for m in 0..3 {
        reader.select_group_member(m).unwrap();
        let start = (1u64 << (2 * K)) - SPAN;
        let values = reader
            .fragments_in_range(
                Range {
                    start,
                    end: start + SPAN - 1,
                },
                &RUN,
            )
            .unwrap();
        assert!(values.into_iter().eq(region(m, start / SPAN)));
    }
}

#[test]
fn direct_writer_rejects_invalid_options_without_invoking_engine() {
    let dir = tempfile::tempdir().unwrap();
    for (file, index, members) in [
        ("invalid.gplot", 0, 3),
        ("invalid.dgplot", 1, 3),
        ("invalid.dgplot", 0, 0),
    ] {
        let output = dir.path().join(file);
        let mut req = request();
        req.index = index;
        assert!(
            packed::create_indexed_with_engine(
                &req,
                dg_xch_plotter::SignatureProfile::Bls12381Aug,
                &output,
                members,
                PlotLimits::default(),
                &RUN,
                |_, _, _| panic!("invalid request entered the engine")
            )
            .is_err()
        );
        assert!(!output.exists());
    }
}

#[test]
fn indexed_conversion_respects_cancellation_and_existing_files() {
    let dir = tempfile::tempdir().unwrap();
    let (source, indexed) = fixture(dir.path(), 1);
    let cancelled = AtomicBool::new(true);
    for (from, to) in [(&source, &indexed), (&indexed, &source)] {
        let convert = if from == &source {
            packed::transcode_indexed
        } else {
            packed::transcode
        };
        let unused = dir
            .path()
            .join("unused")
            .with_extension(to.extension().unwrap());
        let error = convert(from, &unused, &cancelled).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Interrupted);
        assert!(!unused.exists());
        let before = fs::read(to).unwrap();
        assert_eq!(
            convert(from, to, &RUN).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        assert!(fs::read(to).unwrap() == before);
    }
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn indexed_reader_rejects_invalid_headers_and_incomplete_directories() {
    let dir = tempfile::tempdir().unwrap();
    let (_, indexed) = fixture(dir.path(), 1);
    let mut bytes = fs::read(&indexed).unwrap();
    assert_eq!(&bytes[..5], packed::INDEXED_MAGIC);
    let directory = u64::from_le_bytes(bytes[42..50].try_into().unwrap()) as usize;
    let reject = |data: &[u8]| {
        assert!(PlotReader::from_reader(Cursor::new(data), false, MEMORY).is_err());
    };
    for len in [4, 50, directory, directory + 1, bytes.len() - 1] {
        reject(&bytes[..len]);
    }
    bytes[5] ^= 1;
    reject(&bytes);
    bytes[5] ^= 1;
    bytes[42..50].copy_from_slice(&u64::MAX.to_le_bytes());
    reject(&bytes);
}

#[test]
fn indexed_resident_and_streamed_directories_reject_damaged_runs() {
    let dir = tempfile::tempdir().unwrap();
    let (_, indexed) = fixture(dir.path(), 2);
    let mut bytes = fs::read(&indexed).unwrap();
    let directory = u64::from_le_bytes(bytes[42..50].try_into().unwrap()) as usize;
    let region_query = |n| Range {
        start: n * SPAN,
        end: n * SPAN + SPAN - 1,
    };
    // Streamed, compressed in RAM, and expanded in RAM.
    // One run of entries plus space for two short run streams and the
    // position table. Exclude the 4 KiB expansion even on 32-bit platforms.
    let compressed = (1 << 20) + 256 * (8 + 3 * size_of::<usize>() as u64) + 2048;
    for memory in [1 << 20, compressed, MEMORY] {
        let mut reader = PlotReader::from_reader(Cursor::new(&bytes), false, memory).unwrap();
        for i in [0, 1023, 1024, 2047, 2048, 4095] {
            assert!(
                reader
                    .fragments_in_range(region_query(i), &RUN)
                    .unwrap()
                    .into_iter()
                    .eq(region(0, i))
            );
        }
    }
    bytes[directory..directory + 4].fill(255);
    assert!(PlotReader::from_reader(Cursor::new(&bytes), false, MEMORY).is_err());
    fs::write(&indexed, &bytes).unwrap();
    let mut lazy = PlotReader::open_for_challenge(&indexed, false, MEMORY).unwrap();
    assert!(lazy.fragments_in_range(region_query(2048), &RUN).is_ok());
    assert!(lazy.fragments_in_range(region_query(0), &RUN).is_err());
    for memory in [1 << 20, compressed] {
        let mut reader = PlotReader::from_reader(Cursor::new(&bytes), false, memory).unwrap();
        for _ in 0..2 {
            assert!(
                reader
                    .fragments_in_range(region_query(2048), &RUN)
                    .unwrap()
                    .into_iter()
                    .eq(region(0, 2048))
            );
            assert!(reader.fragments_in_range(region_query(0), &RUN).is_err());
        }
    }
}

#[test]
fn indexed_group_reads_across_page_and_directory_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let (source, indexed) = fixture(dir.path(), 17);
    let mut a = PlotReader::open(&source, false, MEMORY).unwrap();
    let mut b = PlotReader::open_for_challenge(&indexed, false, 1 << 20).unwrap();
    let challenge = [6; 32].into();
    a.prepare_group_challenge(challenge, &RUN).unwrap();
    b.prepare_group_challenge(challenge, &RUN).unwrap();
    let limits = SearchLimits {
        max_hashes: 10_000_000,
        max_results: 1024,
    };
    for member in 0..17 {
        a.select_group_member(member).unwrap();
        b.select_group_member(member).unwrap();
        assert_eq!(
            a.qualities(challenge, limits, &RUN).unwrap(),
            b.qualities(challenge, limits, &RUN).unwrap()
        );
    }
    // Run zero ends after 256 * 16 lists. In region 240 member 15
    // is the final list in that run and member 16 begins the next.
    for member in [0, 8, 15, 16] {
        b.select_group_member(member).unwrap();
        for i in [239, 240, 241, 4095] {
            let start = i * SPAN;
            let result = b
                .fragments_in_range(
                    Range {
                        start,
                        end: start + SPAN - 1,
                    },
                    &RUN,
                )
                .unwrap();
            assert!(result.into_iter().eq(region(member, i)));
        }
    }
}
