//! Private scratch blocks for memory-bounded import and export. Each delta has a
//! zero run terminated by one, a truncated binary bucket, then k-4 low bits.
use crate::invalid;
use std::io::{Error, Result};

const REGION_BITS: u8 = 8;
pub(super) const MAX_FRAGMENTS: usize = 4096;
// The sum of all deltas is smaller than the span. Dividing the largest
// possible sum by 11 * 2^(k-4) also bounds the combined unary length.
const MAX_QUOTIENT: usize = ((1usize << (REGION_BITS + 4)) - 1) / 11;

fn region_last(k: u8, base: u64) -> Result<u64> {
    if !(18..=28).contains(&k) || !k.is_multiple_of(2) {
        return Err(invalid("invalid packed plot k"));
    }
    base.checked_add((1u64 << (k + REGION_BITS)) - 1)
        .ok_or_else(|| invalid("packed region exceeds fragment address space"))
}

fn max_bytes(k: u8, count: usize) -> usize {
    (count * (usize::from(k) + 1) + MAX_QUOTIENT).div_ceil(8)
}

pub(super) fn valid_size(k: u8, bytes: usize) -> bool {
    bytes == 0 || (usize::from(k).div_ceil(8)..=max_bytes(k, MAX_FRAGMENTS)).contains(&bytes)
}

/// Append one region. A zero first delta represents a fragment at the base.
pub(super) fn encode(values: &[u64], k: u8, base: u64, output: &mut Vec<u8>) -> Result<()> {
    let last = region_last(k, base)?;
    if values.len() > MAX_FRAGMENTS {
        return Err(invalid("too many packed fragments in one region"));
    }
    if values.is_empty() {
        return Ok(());
    }
    output
        .try_reserve(max_bytes(k, values.len()))
        .map_err(Error::other)?;
    let start = output.len();
    let low_bits = u32::from(k - 4);
    let mask = (1u64 << low_bits) - 1;
    let mut previous = base;
    let mut word = 0u64;
    let mut pending = 0u32;
    for (i, &value) in values.iter().enumerate() {
        if value > last || value < previous || (i != 0 && value == previous) {
            output.truncate(start);
            return Err(invalid(
                "packed fragments must increase within their region",
            ));
        }
        let delta = value - previous;
        previous = value;
        let high = (delta >> low_bits) as u32;
        pending += high / 11;
        while pending >= 64 {
            output.extend_from_slice(&word.to_le_bytes());
            word = 0;
            pending -= 64;
        }

        // For buckets 5..10 write the upper three bits of (bucket + 5)
        // first, then its last bit. The first three bits determine the width.
        const PREFIX: [u64; 11] = [0, 1, 2, 3, 4, 5, 13, 6, 14, 7, 15];
        let bucket = high % 11;
        let long = u32::from(bucket >= 5);
        let code = 1 | (PREFIX[bucket as usize] << 1) | ((delta & mask) << (4 + long));
        let width = u32::from(k) + long;
        word |= code << pending;
        pending += width;
        if pending >= 64 {
            output.extend_from_slice(&word.to_le_bytes());
            pending -= 64;
            word = code >> (width - pending);
        }
    }
    output.extend_from_slice(&word.to_le_bytes()[..pending.div_ceil(8) as usize]);
    Ok(())
}

/// Append the decoded region. On error the previous output remains intact.
pub(super) fn decode(bytes: &[u8], k: u8, base: u64, output: &mut Vec<u64>) -> Result<()> {
    let last = region_last(k, base)?;
    if bytes.len() > max_bytes(k, MAX_FRAGMENTS) {
        return Err(invalid("packed region exceeds maximum encoded length"));
    }
    let start = output.len();
    let result = decode_region(bytes, usize::from(k), base, last, output);
    if result.is_err() {
        output.truncate(start);
    }
    result
}

fn decode_region(
    mut bytes: &[u8],
    k: usize,
    base: u64,
    last: u64,
    output: &mut Vec<u64>,
) -> Result<()> {
    let mut remaining = bytes.len() * 8;
    output
        .try_reserve((remaining / k).min(MAX_FRAGMENTS))
        .map_err(Error::other)?;
    let start = output.len();
    let low_bits = k - 4;
    let mask = (1u64 << low_bits) - 1;
    let mut previous = base;
    let mut word = 0u64;
    let mut available = 0usize;
    let mut skipped = 0usize;
    while remaining >= k {
        if output.len() - start == MAX_FRAGMENTS {
            return Err(invalid("too many packed fragments in one region"));
        }
        // Keep 32..=63 lookahead bits without loading the same bytes twice.
        // Only remaining counts real input, excluding any tail zero extension.
        if available < 32 {
            let next = if let Some((full, rest)) = bytes.split_first_chunk::<4>() {
                bytes = rest;
                u32::from_le_bytes(*full)
            } else {
                let mut tail = [0; 4];
                tail[..bytes.len()].copy_from_slice(bytes);
                bytes = &[];
                u32::from_le_bytes(tail)
            };
            word |= u64::from(next) << available;
            available += 32;
        }
        let run = word.trailing_zeros() as usize;
        if run + k + 1 > available {
            // Remove the visible part of a long unary run. The delimiter
            // stays in the reservoir if it was visible before the refill.
            let zeros = run.min(available);
            skipped += zeros;
            if skipped > MAX_QUOTIENT || zeros + k > remaining {
                return Err(invalid("unterminated packed quotient"));
            }
            word >>= zeros;
            available -= zeros;
            remaining -= zeros;
            continue;
        }
        // The fourth bit is the first low bit for short buckets. Both
        // possible values map to the same bucket in that case.
        const BUCKET: [u8; 16] = [0, 1, 2, 3, 4, 5, 7, 9, 0, 1, 2, 3, 4, 6, 8, 10];
        let code = word >> run;
        let long = usize::from(code & 0b1110 >= 0b1010);
        let width = run + k + long;
        if width > remaining {
            return Err(invalid("truncated packed remainder"));
        }
        word >>= width;
        available -= width;
        remaining -= width;
        let bucket = u64::from(BUCKET[((code >> 1) & 15) as usize]);
        let low = (code >> (4 + long)) & mask;
        let q = skipped + run;
        skipped = 0;
        let delta = ((q as u64 * 11 + bucket) << low_bits) | low;
        if delta > last - previous || (delta == 0 && output.len() != start) {
            return Err(invalid("duplicate or out-of-region packed fragment"));
        }
        previous += delta;
        output.push(previous);
    }
    // An unread byte would leave at least eight bits, so every legal
    // padding bit is already in the reservoir.
    if remaining > 7 || word != 0 {
        return Err(invalid("noncanonical packed region padding"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(values: &[u64], k: u8, base: u64) -> Vec<u8> {
        let mut bytes = vec![0x5a];
        encode(values, k, base, &mut bytes).unwrap();
        assert_eq!(bytes[0], 0x5a);
        let mut decoded = vec![123];
        decode(&bytes[1..], k, base, &mut decoded).unwrap();
        assert_eq!(decoded[0], 123);
        assert_eq!(&decoded[1..], values);
        bytes[1..].to_vec()
    }

    #[test]
    fn golomb_wire_order_and_byte_padding() {
        assert!(round_trip(&[], 18, 0).is_empty());
        assert_eq!(round_trip(&[0], 28, 0), [1, 0, 0, 0]);
        assert_eq!(round_trip(&[(4 << 14) + 0x1fff], 18, 0), [0xf9, 0xff, 1]);
        assert_eq!(
            round_trip(&[(10 << 24) + 0xabcdef], 28, 0),
            [0xff, 0xbd, 0x79, 0x15]
        );
        // Short zero, both extensions of prefix 5, then one full divisor.
        // The four codes start at bit positions 0, 28, 57 and 86.
        assert_eq!(
            round_trip(&[0, 5 << 24, 11 << 24, 22 << 24], 28, 0),
            [1, 0, 0, 0xb0, 0, 0, 0, 0x36, 0, 0, 0x80, 0, 0, 0, 0]
        );
    }

    #[test]
    fn all_sizes_buckets_and_long_unary_runs_round_trip() {
        for k in (18..=28).step_by(2) {
            let span = 1u64 << (k + REGION_BITS);
            let base = u64::MAX - (span - 1);
            let unit = 1u64 << (k - 4);
            let mut values = vec![base];
            for bucket in 0..11 {
                values.push(values.last().unwrap() + (bucket + 1) * unit - 1);
            }
            round_trip(&values, k, base);
            for q in 0..=MAX_QUOTIENT as u64 {
                for count in 0..8 {
                    let mut values: Vec<_> = (0..count).map(|i| base + i).collect();
                    values.push(base + count + q * 11 * unit + 1);
                    round_trip(&values, k, base);
                }
            }
            round_trip(&[base, base + 1, u64::MAX], k, base);
            let values: Vec<_> = (0..MAX_FRAGMENTS as u64).map(|i| base + 137 * i).collect();
            round_trip(&values, k, base);
        }
    }

    #[test]
    fn reservoir_handles_every_refill_alignment_and_truncated_tail() {
        for k in (18..=28).step_by(2) {
            let unit = 1u64 << (k - 4);
            for offset in 0..32 {
                // Vary the first unary run to start the next code at each
                // bit of a refill word. Exercise both bucket widths.
                let first = (offset * 11 + 5) * unit + 3;
                for q in [0, 4, 31, 32, 33, 63, 64, 65, MAX_QUOTIENT as u64 - 34] {
                    for bucket in [0, 4, 5, 10] {
                        let second = first + (q * 11 + bucket) * unit + 1;
                        let bytes = round_trip(&[first, second], k, 0);
                        let mut decoded = vec![7];
                        assert!(decode(&bytes[..bytes.len() - 1], k, 0, &mut decoded).is_err());
                        assert_eq!(decoded, [7]);
                    }
                }
            }
        }
    }

    #[test]
    fn invalid_region_input_does_not_append_partial_bytes() {
        let mut bytes = vec![99];
        for values in [
            vec![9],
            vec![10, 11, 12, 13, 13],
            vec![10, 11, 12, 13, 12],
            vec![10, 11, 12, 13, 10 + (1 << (18 + REGION_BITS))],
            (10..=10 + MAX_FRAGMENTS as u64).collect(),
        ] {
            assert!(encode(&values, 18, 10, &mut bytes).is_err());
            assert_eq!(bytes, [99]);
        }
        for k in [0, 16, 19, 30, 255] {
            assert!(encode(&[], k, 0, &mut bytes).is_err());
            assert!(decode(&[], k, 0, &mut Vec::new()).is_err());
        }
        assert!(encode(&[], 28, u64::MAX, &mut bytes).is_err());
        assert!(decode(&[], 28, u64::MAX, &mut Vec::new()).is_err());
    }

    #[test]
    fn malformed_streams_restore_the_original_output() {
        let reject = |bytes: &[u8], k| {
            let mut values = vec![42];
            assert!(decode(bytes, k, 0, &mut values).is_err());
            assert_eq!(values, [42]);
        };
        reject(&[0], 18);
        reject(&[1, 0], 18);
        reject(&[1, 0, 0x80], 18); // nonzero padding
        reject(&[1, 0, 0, 0], 18); // extra zero byte
        reject(&[1, 0, 4, 0, 0], 18); // second zero delta
        reject(&[0x0b, 0, 0], 24); // long bucket missing its final low bit
        reject(&[0; 16], 28);
        let q = MAX_QUOTIENT + 1;
        let mut long = vec![0; (q + 18).div_ceil(8)];
        long[q / 8] = 1 << (q % 8);
        reject(&long, 18);
        reject(&vec![0; max_bytes(28, MAX_FRAGMENTS)], 28);
        let span = 1u64 << (18 + REGION_BITS);
        let mut outside = round_trip(&[0, span - 1], 18, 0);
        outside[0] |= 1 << 4; // Increase the first delta to push the second out of bounds.
        reject(&outside, 18);
        reject(&[0x11, 0, 0].repeat(MAX_FRAGMENTS + 1), 24);
        reject(&vec![0; max_bytes(28, MAX_FRAGMENTS) + 1], 28);
    }
}
