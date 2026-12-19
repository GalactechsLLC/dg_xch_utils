use super::*;
use dg_xch_pos2::{ProofCore, ProofParams};
use std::sync::atomic::Ordering;
static RUN: AtomicBool = AtomicBool::new(false);

fn context(size: usize) -> Vec<AtomicU8> {
    (0..size)
        .map(|j| AtomicU8::new((j as u8).wrapping_mul(79)))
        .collect()
}

#[test]
fn fixed_masks_have_stable_order_and_wire_lengths() {
    for (k, expected) in [
        (18, [3320, 4976, 19368]),
        (20, [13280, 19904, 77472]),
        (28, [13280, 19904, 77472]),
    ] {
        let rules = plan(k);
        assert_eq!(rules.bytes, expected.iter().sum::<usize>());
        for (i, plane) in rules.planes.iter().enumerate() {
            assert_eq!(plane.bytes, expected[i]);
            let mut flags = Vec::new();
            for word in &plane.words {
                assert_eq!(word.mask & word.frozen, 0);
                flags.extend((0..64).map(|j| ((word.mask >> j) & 1) as u8));
            }
            assert_eq!(flags.iter().filter(|&&v| v == 1).count(), 8 * expected[i]);
            if k == 20 {
                assert_eq!(
                    crc32fast::hash(&flags),
                    [2753188728, 1225085920, 3892438691][i]
                );
            }
        }
    }
    assert_eq!(wire_bytes(28), 28_327_936);
}

// Rebuild each bit in its own byte. This checks the packed transform and
// both intermediate planes independently of the encoder and fast decoder.
fn reference(k: u8, src: &[u8], marks: &[AtomicU8]) -> Vec<u8> {
    let p = plan(k);
    let mut map = vec![0; codec::bitmap_len(k) * 2];
    for (block, mut wire) in src.chunks_exact(p.bytes).enumerate() {
        let mut indices = vec![0u8; p.labels];
        for plane in &p.planes {
            let mut bits = Vec::new();
            let mut read = 0;
            for word in &plane.words {
                for i in 0..64 {
                    bits.push(if word.mask >> i & 1 == 0 {
                        (word.frozen >> i & 1) as u8
                    } else {
                        let value = wire[read / 8] >> (read % 8) & 1;
                        read += 1;
                        value
                    });
                }
            }
            assert_eq!(read, plane.bytes * 8);
            wire = &wire[plane.bytes..];
            let mut shift = bits.len() / 2;
            while shift > 0 {
                for j in 0..p.labels {
                    if j & shift == 0 {
                        bits[j] ^= bits[j + shift];
                    }
                }
                shift /= 2;
            }
            for (index, bit) in indices.iter_mut().zip(bits) {
                *index = *index * 2 + bit;
            }
        }
        for (pos, bits) in indices.into_iter().enumerate() {
            let j = block * p.labels + pos;
            let class = if marks[j / 8].load(Relaxed) >> (j % 8) & 1 != 0 {
                1 + (bits >> 2)
            } else {
                [0, 1, 0, 1, 0, 1, 2, 1][bits as usize]
            };
            map[j / 4] |= class << ((j % 4) * 2);
        }
    }
    map
}

#[test]
fn packed_expansion_matches_scalar_with_marked_and_unmarked_labels() {
    let mut fingerprints = Vec::new();
    for k in [18, 20] {
        // Lock down the coordinate order and the frozen bits independently
        // of the scalar reference, which shares the decoder's plan.
        let mut plan_crc = crc32fast::Hasher::new();
        for plane in &plan(k).planes {
            for word in &plane.words {
                plan_crc.update(&word.mask.to_le_bytes());
                plan_crc.update(&word.frozen.to_le_bytes());
            }
        }
        let ctx = context(codec::bitmap_len(k));
        let wire: Vec<_> = (0..wire_bytes(k))
            .map(|i| (i as u32).wrapping_mul(0xd13a77bd).to_be_bytes()[0])
            .collect();
        let mut dst = vec![255; ctx.len() * 2];
        decode(k, &wire, &ctx, &mut dst, &RUN).unwrap();
        assert_eq!(dst, reference(k, &wire, &ctx));
        let mixed = crc32fast::hash(&dst);
        assert!(decode(k, &wire[1..], &ctx, &mut dst, &RUN).is_err());
        assert!(decode(k, &wire, &ctx[1..], &mut dst, &RUN).is_err());
        assert!(decode(k, &wire, &ctx, &mut dst[1..], &RUN).is_err());
        assert!(decode(k, &wire, &ctx, &mut dst, &AtomicBool::new(true)).is_err());
        let wire = vec![0; wire.len()];
        decode(k, &wire, &ctx, &mut dst, &RUN).unwrap();
        assert_eq!(dst, reference(k, &wire, &ctx));
        fingerprints.push((k, plan_crc.finalize(), mixed, crc32fast::hash(&dst)));
    }
    assert_eq!(
        fingerprints,
        [
            (18, 3_785_759_265, 1_639_713_228, 3_636_766_092),
            (20, 2_544_078_043, 1_836_421_724, 203_665_369)
        ]
    );
}

#[test]
fn adjusted_k28_scores_use_the_existing_guide_decoder() {
    // A k28 block has the same plane layout as an entire k20 guide.
    let rules = plan(28);
    let marks = context(rules.labels / 8);
    let mut state: Vec<_> = (0..rules.labels)
        .map(|j| {
            let mark = (marks[j / 8].load(Relaxed) >> (j % 8)) & 1;
            (j % 28) as u8 | (mark << 7)
        })
        .collect();
    let mut scratch = quantize::Scratch::new(rules.labels, 28, 3).unwrap();
    let mut wire = vec![0; rules.bytes];
    let mut rest = wire.as_mut_slice();
    for (layer, plane) in rules.planes.iter().enumerate() {
        let (chunk, next) = rest.split_at_mut(plane.bytes);
        scratch.encode(plane, layer, &mut state, chunk);
        rest = next;
    }
    assert!(rest.is_empty());
    let mut map = vec![0; rules.labels / 4];
    expand(rules, &wire, &marks, &mut map);
    assert_eq!(map, reference(20, &wire, &marks));
}

#[test]
fn count_and_shape_guide_ignore_repeated_fragments_and_saturate() {
    let k = 18;
    let params = ProofParams::for_group([37; 32].into(), 0, 1, k, 2).unwrap();
    let codec = Fields::new(params.clone()).unwrap();
    let r = ProofCore::new(params).unwrap().fragment_codec;
    let mut values = Vec::new();
    for j in 0..320u64 {
        values.extend([r.encode_bits(j); 2]);
    }
    values.sort_unstable();
    let counts = degrees(&codec, &values, &RUN).unwrap();
    assert_eq!(counts[0], 27);
    assert!(counts[1..320].iter().all(|&x| x == 1));
    assert!(counts[320..].iter().all(|&x| x == 0));
    let marks = context(codec::bitmap_len(k));
    let (wire, map) = shape(k, 2, counts.clone(), &marks, &RUN).unwrap();
    assert_eq!(map, reference(k, &wire, &marks));
    let cancel = AtomicBool::new(false);
    assert!(shape(k, 2, counts.clone(), &marks[1..], &cancel).is_err());
    assert!(shape(k, 2, vec![], &marks, &cancel).is_err());
    cancel.store(true, Ordering::Relaxed);
    assert!(shape(k, 2, counts, &marks, &cancel).is_err());
    assert!(degrees(&codec, &values, &cancel).is_err());
}

// Compute the whole partition from the public codec and the class bytes.
// Sort by number of rare endpoints, then class sum, then literal suffix.
// This avoids relying on the production masks or their iteration order.
fn check_intervals(codec: &Fields, map: &[u8], prefix: u64) {
    use crate::packed::indexed::range::{Decoder, Encoder};

    let class = |x: u64| usize::from((map[(x / 4) as usize] >> (2 * (x % 4))) & 3);
    let weights = [1u64, 137, 342];
    let mut symbols: Vec<_> = (0..128u64)
        .map(|suffix| {
            let labels = codec.reference.decode(prefix | suffix);
            let a = class(labels >> codec.k());
            let b = class(labels & ((1 << codec.k()) - 1));
            let rare = usize::from(a == 0) + usize::from(b == 0);
            (rare, a + b, suffix, weights[a] * weights[b])
        })
        .collect();
    symbols.sort_unstable();
    let total: u64 = symbols.iter().map(|s| s.3).sum();
    let bound = |x: u64| (x * u64::from(u32::MAX) / total) as u32;
    let choices = alphabet::Choices::new(codec, map, prefix);
    let mut start = 0;
    for (_, _, suffix, weight) in symbols {
        let lo = bound(start);
        start += weight;
        let hi = bound(start);
        assert!(hi > lo);
        // The full termination exposes the exact lower endpoint and enough
        // zero bytes to account for every byte of normalization.
        let mut expected = lo.to_be_bytes().to_vec();
        let mut width = hi - lo;
        while width < 1 << 24 {
            width <<= 8;
            expected.push(0);
        }
        let mut code = Encoder::default();
        code.start_directory();
        choices.encode(&mut code, prefix | suffix).unwrap();
        assert_eq!(code.finish_directory(), expected);
        for point in [lo, hi - 1] {
            let bytes = point.to_be_bytes();
            let mut decoder = Decoder::directory(&bytes).unwrap();
            assert_eq!(choices.decode(&mut decoder).unwrap(), suffix);
        }
    }
    assert_eq!(start, total);
}

#[test]
fn bundled_intervals_match_scalar_ranks_and_reject_invalid_device_output() {
    use super::super::codec::{Alphabet, Region};
    let k = 18;
    let codec = Fields::new(ProofParams::for_group([71; 32].into(), 0, 1, k, 2).unwrap()).unwrap();
    let map: Vec<u8> = (0..2 * codec::bitmap_len(k))
        .map(|i| [0x64, 0x19, 0x86, 0xaa][i % 4])
        .collect();
    let dict = Alphabet {
        codec: &codec,
        map: &map,
        bundled: true,
    };
    let class = |label: u64| (map[label as usize / 4] >> ((label % 4) * 2)) & 3;
    let rank = |v: u64| {
        let labels = codec.reference.decode(v);
        let a = class(labels >> k);
        let b = class(labels & ((1 << k) - 1));
        let kind = match (a.min(b), a.max(b)) {
            (1, 1) => 0,
            (1, 2) => 1,
            (2, 2) => 2,
            (0, 1) => 3,
            (0, 2) => 4,
            (0, 0) => 5,
            _ => unreachable!(),
        };
        (kind, v & 127)
    };
    let weights = [18769u32, 46854, 116964, 137, 342, 1];
    // All 512 suffixes of a high coordinate, then the far endpoint of
    // each of the other fifteen challenge sets in the final bundle.
    let index = 255;
    let first = index << (k + 10);
    let values: Vec<u64> = (first..first + 512)
        .chain((2..=16).map(|i| first + (i << (k + 6)) - 1))
        .collect();
    let mut intervals: Vec<_> = values
        .iter()
        .map(|&v| {
            let mut sums = [0u32; 4];
            let mut start = 0;
            let key = rank(v);
            let band = (v as usize >> 7) & 3;
            for i in 0..512 {
                let other = rank(v & !511 | i);
                let w = weights[other.0];
                let j = (i >> 7) as usize;
                sums[j] += w;
                if band == j && other < key {
                    start += w;
                }
            }
            let widths = sums.map(|x| x.div_ceil(4));
            let tag = widths[..band].iter().sum::<u32>() | (key.0 as u32) << 24;
            [tag, widths.iter().sum(), start, sums[band]]
        })
        .collect();
    let mut cpu = Region::default();
    cpu.encode(k, index, &values, Some(dict), true, &RUN)
        .unwrap();
    let mut device = Region::default();
    device
        .encode_device_bundle(k, index, &values, &intervals, &RUN)
        .unwrap();
    assert_eq!(device.bytes, cpu.bytes);
    let terminal = cpu.bytes.pop();
    assert_eq!(
        codec::decode(dict, index, values.len(), &cpu.bytes, terminal, &RUN).unwrap(),
        values
    );
    let n = values.len() - 1;
    assert!(
        cpu.encode(k, index, &values[..n], Some(dict), true, &RUN)
            .is_err()
    );
    assert!(
        device
            .encode_device_bundle(k, index, &values, &intervals[..n], &RUN)
            .is_err()
    );
    assert!(
        device
            .encode_device_bundle(k, index - 1, &values, &intervals, &RUN)
            .is_err()
    );
    for i in 0..4 {
        let good = intervals[0][i];
        intervals[0][i] = u32::MAX;
        assert!(
            device
                .encode_device_bundle(k, index, &values, &intervals, &RUN)
                .is_err()
        );
        intervals[0][i] = good;
    }
}

#[test]
fn weighted_suffixes_are_exact_for_every_class_and_both_size_escapes() {
    use super::super::codec::{Alphabet, Region};
    for k in [18, 28] {
        let p = ProofParams::for_group([65; 32].into(), 5, 7, k, 2).unwrap();
        let codec = Fields::new(p).unwrap();
        let mut map = vec![0; 2 * codec::bitmap_len(k)];
        let index = (1u64 << (k - 7)) - 1;
        let origin = index << (k + 7);
        let last = (1u64 << (2 * k)) - 1;
        for pattern in [0, 0x55, 0xaa, 0x64] {
            map.fill(pattern);
            for prefix in [0, origin, last & !127] {
                check_intervals(&codec, &map, prefix);
            }
            let dict = Alphabet {
                bundled: false,
                codec: &codec,
                map: &map,
            };
            // Every low symbol occurs at each end of the high tree.
            for n in [256, 2048, 2049, 8192] {
                let mut values: Vec<_> = (0..n / 2).map(|i| origin + i).collect();
                values.extend(last + 1 - n.div_ceil(2)..=last);
                assert_eq!(values.len(), n as usize);
                let mut region = Region::default();
                region
                    .encode(k, index, &values, Some(dict), true, &RUN)
                    .unwrap();
                region.validate_halves(k, true).unwrap();
                assert_eq!(region.count, values.len());
                let terminal = if n <= 2048 { region.bytes.pop() } else { None };
                let exact =
                    codec::decode(dict, index, n as usize, &region.bytes, terminal, &RUN).unwrap();
                assert_eq!(exact, values);
                assert!(
                    codec::decode(dict, index, n as usize, &region.bytes[1..], terminal, &RUN)
                        .is_err()
                );
                if n > 2048 {
                    region.bytes[..8].fill(255);
                    assert!(
                        codec::decode(dict, index, n as usize, &region.bytes, None, &RUN).is_err()
                    );
                } else {
                    assert!(
                        codec::decode(dict, index, n as usize, &region.bytes, None, &RUN).is_err()
                    );
                }
            }
        }
    }
}
