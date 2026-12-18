use super::{
    Batch, append_restored, directory,
    model::{LISTS, MAX, MODEL, SCALE},
    page::{self, PageEncoder, Token},
};
use rand::{Rng, RngExt, SeedableRng, rngs::StdRng};
use std::sync::atomic::AtomicBool;

type Lists = [Vec<u64>; LISTS];

#[test]
fn restore_caps_a_region_across_pages_before_growing_the_batch() {
    // A 32-member group has an expected size of 7537 bytes and 7 Rice bits.
    let limit = crate::group::max_chunk_fragments(28, 32);
    assert_eq!(limit, (7537 + 8191) * 8 / 21);
    let mut room = limit;
    let mut values = vec![7]; // Previous region in the same batch.
    let first = vec![0; limit / 2];
    append_restored(&mut values, &first, &mut room).unwrap();
    let second = vec![1; room + 1];
    let capacity = values.capacity();
    assert!(append_restored(&mut values, &second, &mut room).is_err());
    assert_eq!(values.capacity(), capacity);
    assert_eq!(values.len(), 1 + first.len());
    append_restored(&mut values, &second[..second.len() - 1], &mut room).unwrap();
    assert_eq!(values.len(), 1 + limit);
    assert_eq!(room, 0);
}

#[test]
fn batch_releases_raw_page_buffers_and_reuses_normal_slots() {
    let mut batch = Batch::default();
    batch.bounds.push(0);
    let mut index = directory::Writer::default();
    let large: Vec<_> = (0..page::LIST_LIMIT as u64).collect();
    for raw in 0..2 {
        for slot in 0..2 {
            for _ in 0..LISTS {
                batch
                    .append(if slot == raw { &large } else { &[9] })
                    .unwrap();
            }
        }
        let mut bytes = Vec::new();
        batch
            .flush(28, &mut bytes, &mut index, &AtomicBool::new(false))
            .unwrap();
        assert_eq!(
            bytes.len(),
            MODEL.page(28, page::LIMIT).bytes + MODEL.page(28, LISTS).bytes
        );
        assert_eq!(batch.encoded[raw].bytes.capacity(), 0);
        assert!(batch.encoded[1 - raw].bytes.capacity() > 0);
    }
}

fn check(k: u8, lists: &Lists) -> (Token, Vec<u8>) {
    let mut bytes = Vec::new();
    let token = PageEncoder::default()
        .encode(k, lists.each_ref().map(Vec::as_slice), &mut bytes)
        .unwrap();
    assert_eq!(bytes.len(), MODEL.page(k, token.count).bytes);
    assert_eq!(token.count, lists.iter().map(Vec::len).sum::<usize>());
    let decoded = page::split(k, token, &bytes).unwrap();
    // Intentionally request members out of order without decoding their neighbors.
    for (list, expected) in decoded.iter().zip(lists).rev() {
        let base = expected[0] & !((1u64 << (k + 6)) - 1);
        let mut actual = Vec::new();
        list.decode(k, base, &mut actual).unwrap();
        assert_eq!(&actual, expected);
    }
    (token, bytes)
}

#[test]
fn k28_page_has_stable_wire_bytes() {
    // Pin the DGXT indexed radix, count splits, suffix order and nested prefixes.
    // A reader and writer changing together must not silently invalidate old plots.
    let lists: Lists = std::array::from_fn(|_| vec![1, (1 << 33) + 3]);
    let (token, bytes) = check(28, &lists);
    assert_eq!(
        token,
        Token {
            count: 32,
            prefix: 0x02b7
        }
    );
    let expected = "ffff7d7dfcffff7f7fff7f7f7fff7f7f7fff7f7fff7f7f80".to_owned()
        + &"00000600000001".repeat(LISTS);
    assert_eq!(hex::encode(bytes), expected);
}

#[test]
fn tables_cover_the_domain_and_all_subdivisions_have_mass() {
    for row in MODEL.splits.iter().chain([&MODEL.counts]) {
        assert_eq!(row.cut(0), 0);
        for i in 0..row.symbols {
            assert!(row.cut(i + 1) >= row.cut(i) + 2);
        }
        assert_eq!(row.cut(row.symbols), SCALE);
    }
    for k in 18..=28 {
        for n in 1..=MAX {
            for shape in [MODEL.list(k, n), MODEL.page(k, n)] {
                assert!((256..65536).contains(&shape.radix));
                assert!(shape.bytes > 0);
            }
        }
    }
}

#[test]
fn page_margin_covers_all_list_radices_and_split_levels() {
    let range = 1u64 << 24;
    for r in 256u64..=65535 {
        assert!(1000 * r * range < 1004 * (r - 1) * (range - r));
    }
    let levels = LISTS.ilog2() as usize;
    let reserved = 2 * (MAX * levels + LISTS - 1);
    let scale = f64::from(SCALE);
    assert!(1.004f64.powi(LISTS as i32) * scale / (scale - reserved as f64) < 1.075);
}

#[test]
fn all_sizes_near_page_limits_and_extreme_prefixes() {
    for k in (18..=28).step_by(2) {
        let span = 1u64 << (k + 6);
        for n in [1, 2, 3, 4, 7, 8, 31, 32, 63, 64, 127, 128, 129, 4096] {
            let lists = std::array::from_fn(|i| {
                let base = span * i as u64;
                (0..n)
                    .map(|j| {
                        base + match i % 4 {
                            0 => j,
                            1 => span - n + j,
                            2 => j * span / n,
                            _ => span / 2 - n / 2 + j,
                        }
                    })
                    .collect()
            });
            check(k, &lists);
        }
        for count in [MAX - 1, MAX, MAX + 1] {
            let mut lists: Lists = std::array::from_fn(|_| vec![span - 1]);
            lists[7] = (0..(count - LISTS + 1) as u64).map(|x| x * 5).collect();
            check(k, &lists);
        }
    }
}

#[test]
fn random_pages_with_unequal_lists_round_trip() {
    let mut rng = StdRng::seed_from_u64(3903);
    for i in 0..1024 {
        let k = 18 + (i % 6) as u8 * 2;
        let mask = (1u64 << (k + 6)) - 1;
        let lists = std::array::from_fn(|_| {
            let n = rng.random_range(1..=130);
            let mut list: Vec<_> = (0..n).map(|_| rng.next_u64() & mask).collect();
            list.sort_unstable();
            list.dedup();
            list
        });
        check(k, &lists);
    }
}

#[test]
fn invalid_lists_and_malformed_raw_pages_are_rejected() {
    let mut lists: Lists = std::array::from_fn(|_| vec![5]);
    let encode = |v: &Lists| {
        PageEncoder::default().encode(18, v.each_ref().map(Vec::as_slice), &mut Vec::new())
    };
    for items in [
        vec![],
        vec![8, 7],
        vec![9, 9],
        vec![0, 1 << 24],
        (0..4097).collect(),
    ] {
        lists[2] = items;
        assert!(encode(&lists).is_err());
    }
    lists[2] = (0..4096).collect();
    let (token, mut bytes) = check(18, &lists);
    assert!(page::split(18, token, &bytes[1..]).is_err());
    bytes[LISTS * 2..LISTS * 2 + 8].fill(255);
    assert!(
        page::split(18, token, &bytes).unwrap()[0]
            .decode(18, 0, &mut Vec::new())
            .is_err()
    );
    bytes[0..2].fill(0);
    assert!(page::split(18, token, &bytes).is_err());
}

#[test]
fn damaged_codes_never_decode_to_out_of_range_or_duplicate_values() {
    let k = 28;
    let span = 1u64 << (k + 6);
    let lists: Lists = std::array::from_fn(|i| {
        (0..i as u64 + 8)
            .map(|j| span * j / (i as u64 + 8))
            .collect()
    });
    let (token, mut bytes) = check(k, &lists);
    for count in [0, 1, LISTS - 1, page::LIMIT + 1, usize::MAX] {
        assert!(page::split(k, Token { count, ..token }, &bytes).is_err());
    }
    assert!(
        page::split(
            k,
            Token {
                prefix: u16::MAX,
                ..token
            },
            &bytes
        )
        .is_err()
    );
    for i in 0..bytes.len() * 8 {
        bytes[i / 8] ^= 1 << (i % 8);
        // Unchecked literal bits can legitimately encode a different set.
        if let Ok(lists) = page::split(k, token, &bytes) {
            for list in lists {
                let mut values = vec![];
                if list.decode(k, 0, &mut values).is_ok() {
                    assert_eq!(values.len(), list.count);
                    assert!(values.iter().all(|&v| v < span));
                    assert!(values.windows(2).all(|w| w[0] < w[1]));
                }
            }
        }
        bytes[i / 8] ^= 1 << (i % 8);
    }
}
