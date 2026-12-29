use super::*;

#[test]
fn packing_round_trips() {
    for k in [8u8, 18, 24, 28, 32] {
        let mask = if k == 32 { u32::MAX } else { (1u32 << k) - 1 };
        let xs: Vec<u32> = (0..128u32)
            .map(|i| i.wrapping_mul(2_654_435_761) & mask)
            .collect();
        let packed = compact_bits(&xs, k);
        assert_eq!(packed.len(), (128 * usize::from(k)).div_ceil(8), "k{k}");
        assert_eq!(expand_bits(&packed, k).expect("expands"), xs, "k{k}");
    }
}

#[test]
fn a_k18_proof_is_288_bytes() {
    assert_eq!(compact_bits(&[0u32; 128], 18).len(), 288);
}

#[test]
fn fixed_size_decoding_matches_vector_decoding_and_padding_rules() {
    for k in 1..=32 {
        for length in 0..=65 {
            let proof: Vec<_> = (0..length)
                .map(|index| (index as u8).wrapping_mul(197).wrapping_add(83))
                .collect();
            let mut fixed = vec![0; length * 8 / usize::from(k)];
            let expected = expand_bits(&proof, k);
            assert_eq!(
                expand_bits_into(&proof, k, &mut fixed).is_some(),
                expected.is_some()
            );
            if let Some(expected) = expected {
                assert_eq!(fixed, expected);
            }
        }
    }
    let mut values = [0; 128];
    assert!(expand_bits_into(&[0; 128], 8, &mut values).is_some());
    assert!(expand_bits_into(&[0; 127], 8, &mut values).is_none());
    assert!(expand_bits_into(&[0; 129], 8, &mut values).is_none());
    assert!(expand_bits_into(&[], 0, &mut []).is_none());
    assert!(expand_bits_into(&[], 33, &mut []).is_none());
    // Existing zero-padding semantics remain unchanged for partial final values.
    assert!(expand_bits_into(&[0], 9, &mut []).is_some());
    assert!(expand_bits_into(&[1], 9, &mut []).is_none());
}
