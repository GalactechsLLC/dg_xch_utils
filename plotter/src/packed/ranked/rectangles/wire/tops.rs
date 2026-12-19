//! The top four bits of a sorted k28 triple are nondecreasing. There are
//! C(18,3) = 816 triples and C(19,4) = 3876 quadruples, including ties.
//! Number them in order of last nibble, then next-to-last, and so on.
use super::{get, put};
use crate::invalid;
use std::io::Result;

pub(super) const LOW: u32 = 24;
pub(super) const MASK: u32 = (1 << LOW) - 1;

pub(super) fn count(n: usize) -> u64 {
    match n {
        3 => 816,
        4 => 3876,
        _ => 1, // A two-label side uses the original circular pair.
    }
}

pub(super) fn bits(n: usize) -> u32 {
    if n == 3 { 10 } else { 12 }
}

// Add the number of triples or quadruples with a smaller final nibble
// to the rank of the preceding labels.
pub(super) fn rank(labels: &[u32]) -> u64 {
    let a = labels[0] >> LOW;
    let b = labels[1] >> LOW;
    let c = labels[2] >> LOW;
    let mut index = a + b * (b + 1) / 2 + c * (c + 1) * (c + 2) / 6;
    if labels.len() == 4 {
        let d = labels[3] >> LOW;
        index += d * (d + 1) * (d + 2) * (d + 3) / 24;
    }
    u64::from(index)
}

// Both inverse tables together occupy less than 10 KiB.
const fn inverse<const N: usize>() -> [u16; N] {
    let mut out = [0; N];
    let mut i = 0;
    let mut d = 0;
    while i < N {
        let mut c = 0;
        while c <= if N == 816 { 15 } else { d } {
            let mut b = 0;
            while b <= c {
                let mut a = 0;
                while a <= b {
                    out[i] = a | b << 4 | c << 8 | d << 12;
                    i += 1;
                    a += 1;
                }
                b += 1;
            }
            c += 1;
        }
        d += 1;
    }
    out
}

pub(super) fn write(body: &mut [u8], pos: &mut usize, labels: &[u32]) {
    for &label in labels {
        put(body, pos, u64::from(label & MASK), LOW);
    }
}

pub(super) fn read(
    body: &[u8],
    pos: &mut usize,
    labels: &mut [u32],
    rank: u64,
    first_low: Option<u32>,
) -> Result<()> {
    static THREE: [u16; 816] = inverse();
    static FOUR: [u16; 3876] = inverse();
    let table: &[u16] = if labels.len() == 3 { &THREE } else { &FOUR };
    let mut packed = *table
        .get(rank as usize)
        .ok_or_else(|| invalid("invalid rectangle endpoint rank"))?;
    let mut previous = None;
    let mut first = first_low;
    for label in labels {
        let low = first.take().unwrap_or_else(|| get(body, pos, LOW) as u32);
        let value = (u32::from(packed & 15) << LOW) | low;
        if previous.is_some_and(|p| p >= value) {
            return Err(invalid("unordered ranked rectangle endpoints"));
        }
        *label = value;
        previous = Some(value);
        packed >>= 4;
    }
    Ok(())
}

#[test]
fn every_rank_round_trips_and_rejects_unordered_ties() {
    for n in [3, 4] {
        let mut labels = [0u32; 4];
        let labels = &mut labels[..n];
        let mut body = [0; 12];
        for (i, bytes) in body.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            bytes[0] = i as u8;
        }
        for index in 0..count(n) {
            let mut pos = 0;
            read(&body, &mut pos, labels, index, None).unwrap();
            assert_eq!(pos, 24 * n);
            assert_eq!(rank(labels), index);
            let mut buf = [0; 12];
            write(&mut buf, &mut 0, labels);
            assert_eq!(buf[..3 * n], body[..3 * n]);
        }
        assert!(read(&body, &mut 0, labels, count(n), None).is_err());
        assert!(read(&body, &mut 0, labels, 0, Some(1)).is_err());
    }
}
