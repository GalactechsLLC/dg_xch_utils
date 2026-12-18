use blst::min_pk::SecretKey;
use dg_xch_plotter::{
    PlotRequest, PoolBinding, PreparedGroup, SignatureProfile, create, create_compact_with_engine,
    packed, read_metadata, reader::PlotReader,
};
use dg_xch_pos2::{
    chainer::SearchLimits, compact::CompactPlot, params::Range, plotting::PlotLimits,
    validator::ProofValidator,
};
use std::fs;
use std::io::{Cursor, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

const K: u8 = 18;
const SPAN: u64 = 1 << (K + 6);
const MEMORY: u64 = 4 << 20;
static RUN: AtomicBool = AtomicBool::new(false);

fn request() -> PlotRequest {
    PlotRequest {
        farmer_public_key: SecretKey::key_gen_v3(&[7; 32], &[])
            .unwrap()
            .sk_to_pk()
            .to_bytes(),
        pool: PoolBinding::Contract([8; 32]),
        k: K,
        strength: 2,
        index: 0,
        meta_group: 3,
        testnet: false,
    }
}

// Skip the expensive matching tables for format tests. Include both endpoints
// of every standard region and force both short and escaped directory lengths.
fn fixture(dir: &Path) -> (PathBuf, PathBuf) {
    let standard = dir.join("source.gplot");
    let packed = dir.join("packed.dgplot");
    create_compact_with_engine(
        &request(),
        &standard,
        PlotLimits::default(),
        &RUN,
        |params, _, cancelled| {
            let mut fragments = Vec::new();
            for region in 0..1u64 << (K - 6) {
                let count = match region / 4 {
                    0 => 128,
                    1 => 32,
                    _ => 64,
                };
                fragments.extend((0..count).map(|i| region * SPAN + i * (SPAN - 1) / (count - 1)));
            }
            let counts = [1 << K, 0, 0, fragments.len()];
            CompactPlot::from_sorted_fragments(params, fragments, counts, cancelled)
        },
    )
    .unwrap();
    let info = packed::transcode_golomb(&standard, &packed, &RUN).unwrap();
    assert_eq!(info, read_metadata(&packed).unwrap().info);
    (standard, packed)
}

fn check_round_trip(standard: &Path, packed: &Path, dense: bool) {
    let original = read_metadata(standard).unwrap();
    let encoded = read_metadata(packed).unwrap();
    assert!(!original.info.is_packed());
    assert!(!original.info.is_dense());
    assert!(encoded.info.is_packed());
    assert_eq!(encoded.info.is_dense(), dense);
    let bits = if dense {
        packed::DENSE_BITS
    } else {
        packed::REGION_BITS
    };
    let mut expected = original.info.clone();
    expected.chunks = 1u64 << (expected.k - bits);
    expected.file_bytes = fs::metadata(packed).unwrap().len();
    assert_eq!(encoded.info, expected);
    assert!(original.memo.as_slice() == encoded.memo.as_slice());

    let restored = packed.with_extension("restored.GPLOT");
    let info = packed::transcode(packed, &restored, &RUN).unwrap();
    assert_eq!(info, original.info);
    // The source uses the canonical CPU group encoder. Avoid printing the
    // farming memo or the entire plot if the bytes differ.
    assert!(fs::read(standard).unwrap() == fs::read(restored).unwrap());
}

#[test]
fn conversion_preserves_identity_memo_and_inclusive_region_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let (standard, packed) = fixture(dir.path());
    let dense = dir.path().join("dense.dgplot");
    let info = packed::transcode_dense(&standard, &dense, &RUN).unwrap();
    assert_eq!(info, read_metadata(&dense).unwrap().info);
    let repacked = dir.path().join("repacked.dgplot");
    assert_eq!(
        packed::transcode_dense(&packed, &repacked, &RUN).unwrap(),
        info
    );
    assert!(fs::read(&dense).unwrap() == fs::read(&repacked).unwrap());
    check_round_trip(&standard, &packed, false);
    check_round_trip(&standard, &dense, true);
    let mut a = PlotReader::open(&standard, false, MEMORY).unwrap();
    let mut readers = [&packed, &dense].map(|path| PlotReader::open(path, false, MEMORY).unwrap());
    assert!(!a.is_packed());
    for reader in &readers {
        assert!(reader.is_packed());
        assert_eq!(a.params(), reader.params());
    }
    for index in 0..a.info.chunks {
        let start = index * SPAN;
        let end = start + SPAN - 1;
        let range = Range { start, end };
        let expected = a.fragments_in_range(range, &RUN).unwrap();
        assert_eq!(expected.first(), Some(&start));
        assert_eq!(expected.last(), Some(&end));
        for reader in &mut readers {
            assert_eq!(reader.fragments_in_range(range, &RUN).unwrap(), expected);
        }
    }
    for bits in [6, packed::REGION_BITS, packed::DENSE_BITS] {
        let start = (1u64 << (K + bits)) - 1;
        let range = Range {
            start,
            end: start + 1,
        };
        for reader in &mut readers {
            assert_eq!(
                reader.fragments_in_range(range, &RUN).unwrap(),
                [start, start + 1]
            );
        }
    }
}

#[test]
fn conversion_rejects_wrong_extensions_cancellation_and_existing_destinations() {
    let dir = tempfile::tempdir().unwrap();
    let (standard, packed) = fixture(dir.path());
    let cancelled = AtomicBool::new(true);
    for (source, target) in [(&standard, &packed), (&packed, &standard)] {
        let wrong = dir
            .path()
            .join("wrong")
            .with_extension(source.extension().unwrap());
        assert!(packed::transcode(source, &wrong, &RUN).is_err());
        assert!(!wrong.exists());
        let unused = dir
            .path()
            .join("unused")
            .with_extension(target.extension().unwrap());
        let error = packed::transcode(source, &unused, &cancelled).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Interrupted);
        assert!(!unused.exists());
        let before = fs::read(target).unwrap();
        let error = packed::transcode(source, target, &RUN).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::AlreadyExists);
        assert!(fs::read(target).unwrap() == before);
    }
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn packed_reader_rejects_truncation_invalid_directory_and_damaged_payload() {
    let dir = tempfile::tempdir().unwrap();
    let (_, packed) = fixture(dir.path());
    let bytes = fs::read(&packed).unwrap();
    assert_eq!(&bytes[..5], b"DGXTG");
    let start = 51 + usize::from(bytes[50]);
    let index = u64::from_le_bytes(bytes[42..50].try_into().unwrap()) as usize;
    let rejects = |data: &[u8]| {
        assert!(PlotReader::from_reader(Cursor::new(data), false, MEMORY).is_err());
    };
    for len in [
        4,
        50,
        start - 1,
        index - 1,
        index,
        index + 1,
        bytes.len() - 1,
    ] {
        rejects(&bytes[..len]);
    }
    let mut bad = bytes.clone();
    // The old Golomb prototype used the current v1 signature. Its
    // single-member byte directory cannot be a DGXP v1 trailer.
    bad[..5].copy_from_slice(b"DGXP\x01");
    assert!(dg_xch_plotter::inspect_reader(&mut Cursor::new(&bad)).is_err());
    rejects(&bad);
    bad.copy_from_slice(&bytes);
    bad[42..50].copy_from_slice(&u64::MAX.to_le_bytes());
    rejects(&bad);
    bad.copy_from_slice(&bytes);
    bad[39..41].copy_from_slice(&2u16.to_le_bytes());
    rejects(&bad);
    bad.copy_from_slice(&bytes);
    assert_eq!(bad[index], 255);
    bad[index + 1..index + 3].fill(255);
    rejects(&bad);
    bad.copy_from_slice(&bytes);
    bad.push(0);
    rejects(&bad);

    let mut damaged = bytes;
    damaged[start..index].fill(0);
    fs::write(&packed, damaged).unwrap();
    let target = dir.path().join("failed.gplot");
    assert!(packed::transcode(&packed, &target, &RUN).is_err());
    assert!(!target.exists());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn dense_reader_rejects_truncated_and_inconsistent_directory() {
    let dir = tempfile::tempdir().unwrap();
    let (standard, _) = fixture(dir.path());
    let dense = dir.path().join("dense.dgplot");
    packed::transcode_dense(&standard, &dense, &RUN).unwrap();
    let mut bytes = fs::read(&dense).unwrap();
    assert_eq!(&bytes[..5], b"DGXTD");
    let start = 51 + usize::from(bytes[50]);
    let index = u64::from_le_bytes(bytes[42..50].try_into().unwrap()) as usize;
    assert_eq!(
        bytes.len() - index,
        2 * (1usize << (K - packed::DENSE_BITS))
    );
    let (lengths, tail) = bytes[index..].as_chunks::<2>();
    assert!(tail.is_empty());
    let total: usize = lengths
        .iter()
        .map(|pair| usize::from(u16::from_le_bytes(*pair)))
        .sum();
    assert_eq!(total, index - start);
    let rejects = |data: &[u8]| {
        assert!(PlotReader::from_reader(Cursor::new(data), false, MEMORY).is_err());
    };
    rejects(&bytes[..bytes.len() - 1]);
    bytes.push(0);
    rejects(&bytes);
    bytes.truncate(bytes.len() - 1);
    bytes[index] ^= 1;
    rejects(&bytes);
    fs::write(&dense, bytes).unwrap();
    let target = dir.path().join("failed.gplot");
    assert!(packed::transcode(&dense, &target, &RUN).is_err());
    assert!(!target.exists());
}

#[test]
fn packed_directory_honors_reader_memory_budget() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sparse.dgplot");
    // At k26 the expanded offsets alone take more than the 1 MiB minimum.
    // Store just the first fragment of each region to keep this fixture small.
    let request = PlotRequest { k: 26, ..request() };
    let count = 1usize << (request.k - 8);
    let mut region = Vec::new();
    packed::encode_region(&[0], request.k, 0, &mut region).unwrap();
    let offsets: Vec<_> = (0..=count).map(|i| (i * region.len()) as u32).collect();
    PreparedGroup::new(&request, SignatureProfile::Bls12381Aug)
        .unwrap()
        .publish(&path, &RUN, |params, file, memo| {
            packed::Layout::Packed.write_encoded(
                file,
                &params,
                request.meta_group,
                memo,
                &offsets,
                &RUN,
                |out| out.write_all(&region.repeat(count)),
            )
        })
        .unwrap();
    assert!(PlotReader::open(&path, false, 1 << 20).is_err());
    let mut reader = PlotReader::open(&path, false, MEMORY).unwrap();
    let start = (count as u64 - 1) << (request.k + 8);
    let range = Range { start, end: start };
    assert_eq!(reader.fragments_in_range(range, &RUN).unwrap(), [start]);
    let target = dir.path().join("too_sparse.gplot");
    assert!(packed::transcode(&path, &target, &RUN).is_err());
    assert!(!target.exists());
}

#[test]
fn compact_output_checks_identity_cancellation_and_large_duplicate_runs() {
    use dg_xch_pos2::params::ProofParams;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("direct.DGPLOT");
    let build = |params, _, cancelled: &AtomicBool| {
        CompactPlot::from_sorted_fragments(params, vec![1; 8193], [1 << K, 0, 0, 8193], cancelled)
    };
    let info = dg_xch_plotter::create_with_writer(&request(), &path, &RUN, |params, out, memo| {
        let plot = build(params, PlotLimits::default(), &RUN)?;
        packed::Layout::Packed.write_compact(out, &plot, request().meta_group, memo, &RUN)
    })
    .unwrap();
    assert!(info.is_packed());
    let mut reader = PlotReader::open(&path, false, MEMORY).unwrap();
    assert_eq!(
        reader
            .fragments_in_range(
                Range {
                    start: 0,
                    end: SPAN - 1
                },
                &RUN
            )
            .unwrap(),
        [1]
    );
    let params = reader.params().clone();
    let plot = build(params.clone(), PlotLimits::default(), &RUN).unwrap();
    let mut out = Cursor::new(Vec::new());
    let memo = [0; 112];
    let cancelled = AtomicBool::new(true);
    assert_eq!(
        packed::Layout::Packed
            .write_compact(&mut out, &plot, info.meta_group, &memo, &cancelled)
            .unwrap_err()
            .kind(),
        ErrorKind::Interrupted
    );
    assert!(
        packed::Layout::Packed
            .write_compact(&mut out, &plot, info.meta_group + 1, &memo, &RUN)
            .is_err()
    );
    let other =
        ProofParams::for_group(params.group_id().unwrap(), 1, info.meta_group, K, 2).unwrap();
    let other = build(other, PlotLimits::default(), &RUN).unwrap();
    assert!(
        packed::Layout::Packed
            .write_compact(&mut out, &other, info.meta_group, &memo, &RUN)
            .is_err()
    );
    assert!(out.get_ref().is_empty());
    let crowded =
        CompactPlot::from_sorted_fragments(params, (0..4097).collect(), [1 << K, 0, 0, 4097], &RUN)
            .unwrap();
    assert!(
        packed::Layout::Packed
            .write_compact(&mut out, &crowded, info.meta_group, &memo, &RUN)
            .is_err()
    );
}

#[test]
#[ignore = "builds a full k18 group and recovers a proof; run in release mode"]
fn packed_k18_is_smaller_and_recovers_independently_validated_proof() {
    let dir = tempfile::tempdir().unwrap();
    let standard = dir.path().join("source.gplot");
    let packed = dir.path().join("packed.dgplot");
    let dense = dir.path().join("dense.dgplot");
    let limits = PlotLimits::default();
    let original = create(&request(), &standard, limits, &RUN).unwrap();
    let encoded = packed::transcode_golomb(&standard, &packed, &RUN).unwrap();
    let compressed = packed::transcode_dense(&standard, &dense, &RUN).unwrap();
    assert!(encoded.file_bytes < original.file_bytes);
    assert!(compressed.file_bytes < original.file_bytes);
    check_round_trip(&standard, &packed, false);
    check_round_trip(&standard, &dense, true);
    let mut a = PlotReader::open(&standard, false, limits.memory_bytes).unwrap();
    let mut readers =
        [&packed, &dense].map(|path| PlotReader::open(path, false, limits.memory_bytes).unwrap());
    let validator = ProofValidator::new(a.params().clone()).unwrap();
    let search = SearchLimits {
        max_hashes: 10_000_000,
        max_results: 1024,
    };
    for attempt in 0u8..=255 {
        let mut challenge = [0u8; 32];
        challenge[0] = attempt;
        let challenge = challenge.into();
        let chains = a.qualities(challenge, search, &RUN).unwrap();
        for reader in &mut readers {
            assert_eq!(reader.qualities(challenge, search, &RUN).unwrap(), chains);
        }
        if let Some(chain) = chains.first() {
            for reader in &mut readers {
                let proof = reader.prove(chain, challenge, limits, &RUN).unwrap();
                assert_eq!(
                    validator.validate_packed_proof(&proof, challenge),
                    Some(chain.fragments)
                );
            }
            return;
        }
    }
    panic!("no quality chain in 256 k18 challenges");
}
