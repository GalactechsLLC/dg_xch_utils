#[cfg(test)]
mod tests {
    use super::*;
    use dg_xch_pos1::finite_state_entropy::compress::compress_using_ctable;
    use dg_xch_pos1::finite_state_entropy::decompress::{build_dtable, decompress_using_dtable};
    use std::sync::Arc;

    #[test]
    fn sampled_bitmap_model_never_expands_sample_or_changes_c30() {
        let mut bytes = vec![0u8; BITMAP_BYTES];
        let step = [77, 39, 19, 10, 5][(LEVEL - 29) as usize];
        for bit in (0..bytes.len() * 8).step_by(step) {
            bytes[bit / 8] |= 1 << (bit % 8);
        }
        let (frequency, table) = choose_bitmap_model(&bytes).unwrap();
        let encoded = encode_bitmap(&bytes, &table).unwrap();
        let fixed = encode_bitmap(&bytes, &binary_table(BITMAP_FREQUENCY).unwrap()).unwrap();
        if LEVEL == 30 {
            assert_eq!(frequency, BITMAP_FREQUENCY);
            assert_eq!(encoded, fixed);
        } else {
            assert!(encoded.len() <= fixed.len());
        }
        let table =
            Arc::new(build_dtable(&[(16384 - frequency) as i16, frequency as i16], 1, 14).unwrap());
        let mut decoded = vec![0; BITMAP_BYTES * 8];
        let size = decoded.len();
        assert_eq!(
            decompress_using_dtable(&mut decoded, size, &encoded, encoded.len(), table).unwrap(),
            size
        );
        for (i, bit) in decoded.into_iter().enumerate() {
            assert_eq!(bit, (bytes[i / 8] >> (i % 8)) & 1);
        }
    }

    #[test]
    fn scratch_level_prevents_cross_level_resume() {
        let directory = tempfile::tempdir().unwrap();
        scratch_level(directory.path(), true).unwrap();
        scratch_level(directory.path(), false).unwrap();
        std::fs::write(
            directory.path().join("compression-level"),
            if LEVEL == 29 { "30" } else { "29" },
        )
        .unwrap();
        assert!(scratch_level(directory.path(), true).is_err());
        assert!(scratch_level(directory.path(), false).is_err());
        let legacy = tempfile::tempdir().unwrap();
        std::fs::write(legacy.path().join("phase-1.done"), "").unwrap();
        assert_eq!(scratch_level(legacy.path(), true).is_ok(), LEVEL == 30);
    }

    #[test]
    fn packed_binary_encoder_matches_reference_bit_for_bit() {
        let mut rng = 0x19f3_8027_u32;
        for frequency in [BITMAP_FREQUENCY, FLAG_FREQUENCY] {
            let table = binary_table(frequency).unwrap();
            for length in [1, 2, 3, 7, 8, 31, 255, 4096, BITMAP_BYTES] {
                for pattern in 0..5 {
                    let bytes: Vec<u8> = (0..length)
                        .map(|_| {
                            rng ^= rng << 13;
                            rng ^= rng >> 17;
                            rng ^= rng << 5;
                            match pattern {
                                0 => 0,
                                1 => 255,
                                2 => 0x55,
                                3 => {
                                    if rng.is_multiple_of(4) {
                                        1 << (rng % 8)
                                    } else {
                                        0
                                    }
                                }
                                _ => rng as u8,
                            }
                        })
                        .collect();
                    let symbols: Vec<_> = bytes
                        .iter()
                        .flat_map(|byte| (0..8).map(move |bit| (byte >> bit) & 1))
                        .collect();
                    assert_eq!(
                        compress_binary_packed(&bytes, &table),
                        compress_using_ctable(&symbols, &table.base).unwrap(),
                        "frequency={frequency} length={length} pattern={pattern}"
                    );
                }
            }
        }
    }

    #[test]
    #[ignore = "CPU throughput benchmark; run explicitly with --nocapture"]
    fn packed_bitmap_encoding_benchmark() {
        use std::hint::black_box;
        use std::time::Instant;
        let table = binary_table(BITMAP_FREQUENCY).unwrap();
        let mut bytes = vec![0_u8; BITMAP_BYTES];
        for bit in (0..BITMAP_BYTES * 8).step_by(47) {
            bytes[bit / 8] |= 1 << (bit % 8);
        }
        let start = Instant::now();
        for _ in 0..128 {
            let symbols: Vec<_> = black_box(&bytes)
                .iter()
                .flat_map(|byte| (0..8).map(move |bit| (byte >> bit) & 1))
                .collect();
            black_box(compress_using_ctable(&symbols, &table.base).unwrap());
        }
        let baseline = start.elapsed();
        let start = Instant::now();
        for _ in 0..128 {
            black_box(compress_binary_packed(black_box(&bytes), &table));
        }
        let optimized = start.elapsed();
        eprintln!(
            "128 C30 bitmaps: reference={baseline:?}, packed={optimized:?}, speedup={:.2}x",
            baseline.as_secs_f64() / optimized.as_secs_f64()
        );
    }

    #[test]
    fn single_pass_indexes_match_separate_park_encoders() {
        for count in [1, 4, 9999, 10000, 10001, 16384, 20000, 32768, 40001] {
            let rows: Vec<_> = (0..count)
                .map(|i| F7 {
                    y: (i * 2 / 3) as u32,
                    flags: u32::from(i % 17 == 0),
                    point: 2 + i as u64 * 123,
                })
                .collect();
            let mut input = Vec::new();
            for row in &rows {
                input.extend_from_slice(&row.y.to_le_bytes());
                input.extend_from_slice(&row.flags.to_le_bytes());
                input.extend_from_slice(&row.point.to_le_bytes());
            }
            let mut t7 = Vec::new();
            let mut c3 = Vec::new();
            let c1 = encode_f7_once(
                &mut std::io::Cursor::new(input),
                count as u64,
                false,
                &mut t7,
                &mut c3,
            )
            .unwrap();
            let flags = binary_table(FLAG_FREQUENCY).unwrap();
            let expected_t7: Vec<_> = rows
                .chunks(T7_ENTRIES)
                .flat_map(|park| t7_park(park, &flags).unwrap())
                .collect();
            assert_eq!(t7, expected_t7, "T7 count {count}");
            let mut expected_c1 = Vec::new();
            let mut expected_c3 = Vec::new();
            for park in rows.chunks(K_CHECKPOINT1INTERVAL as usize) {
                expected_c1.push(park[0].y);
                let deltas: Vec<_> = park
                    .windows(2)
                    .map(|pair| (pair[1].y - pair[0].y) as u8)
                    .collect();
                let encoded = ans_encode_deltas(&deltas, K_C3R).unwrap();
                let mut bytes = vec![0; C3_PARK];
                bytes[..2].copy_from_slice(&(encoded.len() as u16).to_be_bytes());
                bytes[2..2 + encoded.len()].copy_from_slice(&encoded);
                expected_c3.extend(bytes);
            }
            assert_eq!(c1, expected_c1, "C1 count {count}");
            assert_eq!(c3, expected_c3, "C3 count {count}");
        }
    }

    #[test]
    fn single_pass_rejects_truncated_or_unsorted_rows() {
        let mut input = Vec::new();
        for y in [10_u32, 9, 11, 12] {
            input.extend_from_slice(&y.to_le_bytes());
            input.extend_from_slice(&0_u32.to_le_bytes());
            input.extend_from_slice(&2_u64.to_le_bytes());
        }
        assert!(
            encode_f7_once(
                &mut input.as_slice(),
                4,
                false,
                &mut Vec::new(),
                &mut Vec::new()
            )
            .is_err()
        );
        assert!(
            encode_f7_once(
                &mut &input[..15],
                1,
                false,
                &mut Vec::new(),
                &mut Vec::new()
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn failed_producer_is_rejected_even_after_a_complete_payload() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "printf payload; exit 7"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = child.stdout.take().unwrap();
        let mut producer = BitmapProducer {
            child,
            output,
            finished: false,
        };
        let mut payload = [0; 7];
        producer.read_exact(&mut payload).unwrap();
        assert_eq!(&payload, b"payload");
        assert!(producer.read(&mut [0; 1]).is_err());
        assert!(producer.finished);
    }

    #[test]
    fn unrepresentable_bucket_pairs_do_not_shift_checkpoint_indices() {
        let high = BUCKETS as u64 - 1;
        let outside = (high * (high + 1) / 2 + high) * 2;
        assert!(outside >= 1 << POINTER_BITS);
        let points = [2, outside, (1 << POINTER_BITS) - 1, outside, 20];
        let mut bytes = Vec::new();
        for (i, point) in points.into_iter().enumerate() {
            bytes.extend_from_slice(&(42_u32 + i as u32).to_le_bytes());
            bytes.extend_from_slice(&0_u32.to_le_bytes());
            bytes.extend_from_slice(&point.to_le_bytes());
        }
        let mut reader = std::io::Cursor::new(bytes);
        assert_eq!(scan_f7(&mut reader, 5).unwrap(), 3);
        reader.set_position(0);
        let first = read_encodable_f7(&mut reader, 2).unwrap();
        let second = read_encodable_f7(&mut reader, 1).unwrap();
        assert_eq!(first.iter().map(|row| row.y).collect::<Vec<_>>(), [42, 44]);
        assert_eq!(second[0].y, 46);
        assert_eq!(reader.position(), 5 * 16);
    }

    #[test]
    fn full_table7_park_preserves_all_pointer_bits_and_byte_alignments() {
        let rows: Vec<F7> = (0..T7_ENTRIES)
            .map(|index| F7 {
                y: index as u32,
                flags: 0,
                point: ((1_u64 << POINTER_BITS) - 1)
                    ^ ((index as u64 * 0x1234567) & ((1_u64 << POINTER_BITS) - 1)),
            })
            .collect();
        let park = t7_park(&rows, &binary_table(FLAG_FREQUENCY).unwrap()).unwrap();
        for (index, row) in rows.iter().enumerate() {
            let mut value = 0;
            for bit in index * POINTER_BITS..(index + 1) * POINTER_BITS {
                value = (value << 1) | u64::from((park[bit / 8] >> (7 - bit % 8)) & 1);
            }
            assert_eq!(value, row.point);
        }
    }

    #[test]
    fn bitmap_encoding_round_trips() {
        let mut bits = vec![0; BITMAP_BYTES];
        for index in (0..BITMAP_BYTES * 8).step_by(47) {
            bits[index / 8] |= 1 << (index % 8);
        }
        let encoded = encode_bitmap(&bits, &binary_table(BITMAP_FREQUENCY).unwrap()).unwrap();
        let table = Arc::new(
            build_dtable(
                &[(16384 - BITMAP_FREQUENCY) as i16, BITMAP_FREQUENCY as i16],
                1,
                14,
            )
            .unwrap(),
        );
        let mut decoded = vec![0; BITMAP_BYTES * 8];
        let size = decoded.len();
        assert_eq!(
            decompress_using_dtable(&mut decoded, size, &encoded, encoded.len(), table).unwrap(),
            size
        );
        for (i, bit) in decoded.iter().enumerate() {
            assert_eq!(*bit, (bits[i / 8] >> (i % 8)) & 1);
        }
    }

    #[test]
    fn og_identity_and_header_round_trip() {
        let mut memo = [0; 128];
        memo[..48].copy_from_slice(
            &SecretKey::key_gen(&[1; 32], &[])
                .unwrap()
                .sk_to_pk()
                .to_bytes(),
        );
        memo[48..96].copy_from_slice(
            &SecretKey::key_gen(&[2; 32], &[])
                .unwrap()
                .sk_to_pk()
                .to_bytes(),
        );
        memo[96..].copy_from_slice(&SecretKey::key_gen(&[3; 32], &[]).unwrap().to_bytes());
        let id = identity(&memo).unwrap();
        let mut bytes = header(
            &id,
            &memo,
            [249, 512, 1024, 1032, 2048],
            65535,
            BITMAP_FREQUENCY,
        );
        assert_eq!(bytes.len(), HEADER_SIZE);
        bytes.resize(4096, 0);
        let parsed =
            dg_xch_pos1::gigahorse::Gh3Header::read(&mut std::io::Cursor::new(bytes)).unwrap();
        let recovered = parsed.decrypt_og_memo().unwrap();
        assert_eq!(recovered.local_master_secret_key.as_slice(), &memo[96..]);
        assert_eq!(parsed.compression_parameters, [0, 38 - LEVEL, LEVEL - 19]);
    }

    #[test]
    fn a_matching_header_without_recoverable_proofs_is_never_published() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("finished.plot");
        let mut temporary = tempfile::NamedTempFile::new_in(directory.path()).unwrap();
        let farmer = SecretKey::key_gen(&[7; 32], &[]).unwrap();
        let local = SecretKey::key_gen(&[8; 32], &[]).unwrap();
        let pool = SecretKey::key_gen(&[9; 32], &[]).unwrap();
        let mut memo = [0; 128];
        memo[..48].copy_from_slice(&pool.sk_to_pk().to_bytes());
        memo[48..96].copy_from_slice(&farmer.sk_to_pk().to_bytes());
        memo[96..].copy_from_slice(&local.to_bytes());
        let id = identity(&memo).unwrap();
        let mut bytes = header(&id, &memo, [249, 257, 258, 266, 274], 65535, BITMAP_FREQUENCY);
        bytes.resize(275, 0);
        // One out-of-range checkpoint, so none of the sampled challenges have a proof.
        bytes[258..262].copy_from_slice(&u32::MAX.to_be_bytes());
        temporary.write_all(&bytes).unwrap();
        let error = crate::gh3::publish(temporary, &destination, &id, LEVEL, 0).unwrap_err();
        assert!(error.to_string().contains("no proofs found"), "{error}");
        assert!(!destination.exists());
    }

    #[test]
    fn table7_sides_duplicates_and_checkpoint_lookup_round_trip() {
        // Line points 1, 8 and 10 decode to (0,0), (3,1), and (3,3).
        // This exercises equal buckets and both possible proof-side orderings.
        let rows = [
            F7 {
                y: 42,
                flags: 0,
                point: 2,
            },
            F7 {
                y: 42,
                flags: 1,
                point: 16,
            },
            F7 {
                y: 43,
                flags: 2,
                point: 17,
            },
            F7 {
                y: 45,
                flags: 3,
                point: 20,
            },
            F7 {
                y: 46,
                flags: 0,
                point: 21,
            },
        ];
        let t7 = t7_park(&rows, &binary_table(FLAG_FREQUENCY).unwrap()).unwrap();
        let offsets = [
            249,
            257,
            257 + T7_PARK as u64,
            257 + T7_PARK as u64 + 8,
            257 + T7_PARK as u64 + 16,
        ];
        let mut bytes = header(&[0; 32], &[0; 128], offsets, 65535, BITMAP_FREQUENCY);
        bytes.extend_from_slice(&[0; 8]);
        bytes.extend_from_slice(&t7);
        bytes.extend_from_slice(&42_u32.to_be_bytes());
        bytes.extend_from_slice(&0_u32.to_be_bytes());
        bytes.extend_from_slice(&42_u32.to_be_bytes());
        bytes.extend_from_slice(&0_u32.to_be_bytes());
        let encoded = ans_encode_deltas(&[0, 1, 2, 1], K_C3R).unwrap();
        bytes.extend_from_slice(&(encoded.len() as u16).to_be_bytes());
        bytes.extend_from_slice(&encoded);
        bytes.resize(offsets[4] as usize + C3_PARK, 0);
        let mut reader = Gh3Reader::new(std::io::Cursor::new(bytes)).unwrap();
        let mut challenge = [0; 32];
        challenge[..4].copy_from_slice(&42_u32.to_be_bytes());
        assert_eq!(reader.matching_f7_indices(&challenge).unwrap(), vec![0, 1]);
        assert_eq!(reader.bucket_indices(0).unwrap(), vec![0]);
        assert_eq!(reader.bucket_indices(1).unwrap(), vec![1, 3, 4]);
        assert_eq!(reader.bucket_indices(2).unwrap(), vec![1, 2, 3]);
        assert_eq!(reader.bucket_indices(3).unwrap(), vec![3, 4]);
        assert_eq!(
            reader.quality_bucket_indices(1, &challenge).unwrap(),
            vec![1]
        );
        assert_eq!(
            reader.quality_bucket_indices(2, &challenge).unwrap(),
            vec![3]
        );
        challenge[31] = 16;
        assert_eq!(
            reader.quality_bucket_indices(1, &challenge).unwrap(),
            vec![3, 4]
        );
        assert_eq!(
            reader.quality_bucket_indices(2, &challenge).unwrap(),
            vec![1, 2]
        );
        challenge[..4].copy_from_slice(&46_u32.to_be_bytes());
        assert_eq!(reader.matching_f7_indices(&challenge).unwrap(), vec![4]);
        challenge[..4].copy_from_slice(&44_u32.to_be_bytes());
        assert!(reader.matching_f7_indices(&challenge).unwrap().is_empty());
    }
}
