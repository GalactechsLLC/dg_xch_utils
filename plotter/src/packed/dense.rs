//! Single-state tANS for the middle part of each delta. The encoder pushes
//! fragments in reverse so a reader can reconstruct absolute values in order.
use super::DENSE_BITS;
use crate::invalid;
use dg_xch_pos_common::finite_state_entropy::{
    compress::{CTable, build_ctable},
    decompress::{DTable, build_dtable},
};
use std::io::{Error, Result};
use std::sync::LazyLock;

const LOG: u32 = 11;
const STATES: u32 = 1 << LOG;
const SYMBOLS: u32 = 44;
const MAX_COUNT: usize = 4096;
const MAX_Q: u32 = ((1 << (DENSE_BITS + 6)) - 1) / SYMBOLS;
const HEADER_BITS: u32 = LOG + 12 + 1;

// Normalized exp(-i/64) weights, rounded to a total of 2048. Keep these
// integer frequencies fixed across platforms. Each symbol costs 5 or 6 bits.
const COUNTS: [i16; 44] = [
    64, 63, 62, 61, 60, 59, 58, 57, 56, 55, 55, 54, 53, 52, 51, 50, 50, 49, 48, 47, 47, 46, 45, 45,
    44, 43, 43, 42, 41, 41, 40, 39, 39, 38, 38, 37, 36, 36, 35, 35, 34, 34, 33, 33,
];

pub(super) fn counts() -> [i16; 256] {
    let mut frequencies = [0; 256];
    frequencies[..COUNTS.len()].copy_from_slice(&COUNTS);
    frequencies
}

static ENCODER: LazyLock<Result<CTable>> =
    LazyLock::new(|| build_ctable(&counts(), SYMBOLS - 1, LOG));
static DECODER: LazyLock<Result<DTable>> =
    LazyLock::new(|| build_dtable(&counts(), SYMBOLS - 1, LOG));

fn max_bytes(k: u8, count: usize) -> usize {
    // The sum of all deltas fits the region, bounding the combined unary run.
    (count * (usize::from(k) + 1) + (MAX_Q + HEADER_BITS) as usize).div_ceil(8)
}

pub(super) fn valid_size(k: u8, bytes: usize) -> bool {
    let min = (usize::from(k) + HEADER_BITS as usize).div_ceil(8);
    (18..=28).contains(&k)
        && k.is_multiple_of(2)
        && (bytes == 0 || (min..=max_bytes(k, MAX_COUNT)).contains(&bytes))
}

fn last_fragment(k: u8, base: u64) -> Result<u64> {
    if !(18..=28).contains(&k) || !k.is_multiple_of(2) {
        return Err(invalid("invalid dense plot k"));
    }
    base.checked_add((1u64 << (k + DENSE_BITS)) - 1)
        .ok_or_else(|| invalid("dense region exceeds fragment address space"))
}

#[derive(Default)]
struct Writer {
    word: u64,
    pending: u32,
}

impl Writer {
    // All fields fit in 29 bits. A long unary run may span many words.
    #[inline]
    fn put(&mut self, out: &mut Vec<u8>, field: u64, width: u32, zeros: u32) {
        self.word |= field << self.pending;
        self.pending += width;
        if self.pending >= 64 {
            out.extend_from_slice(&self.word.to_le_bytes());
            self.pending -= 64;
            self.word = field >> (width - self.pending);
        }
        self.pending += zeros;
        while self.pending >= 64 {
            out.extend_from_slice(&self.word.to_le_bytes());
            self.word = 0;
            self.pending -= 64;
        }
    }
}

pub(super) fn encode(values: &[u64], k: u8, base: u64, output: &mut Vec<u8>) -> Result<()> {
    let last = last_fragment(k, base)?;
    if values.is_empty() {
        return Ok(());
    }
    if values.len() > MAX_COUNT {
        return Err(invalid("too many dense fragments"));
    }
    let table = ENCODER
        .as_ref()
        .map_err(|_| invalid("invalid dense FSE table"))?;
    output
        .try_reserve(max_bytes(k, values.len()))
        .map_err(Error::other)?;
    let start = output.len();
    let low_bits = u32::from(k - 6);
    let mask = (1u64 << low_bits) - 1;
    let mut writer = Writer::default();
    let mut state = STATES;
    for i in (0..values.len()).rev() {
        let value = values[i];
        let previous = if i == 0 { base } else { values[i - 1] };
        if previous < base || value > last || value < previous || (i != 0 && value == previous) {
            output.truncate(start);
            return Err(invalid("dense fragments must increase within their region"));
        }
        let delta = value - previous;
        let high = (delta >> low_bits) as u32;
        let transform = table.symbol_tt[(high % SYMBOLS) as usize];
        let width = state.wrapping_add(transform.delta_nb_bits) >> 16;
        let index = (state >> width).wrapping_add_signed(transform.delta_find_state);
        let transition = (state & ((1 << width) - 1)) | (1 << width);
        writer.put(
            output,
            (delta & mask) | (u64::from(transition) << low_bits),
            low_bits + width + 1,
            high / SYMBOLS,
        );
        state = u32::from(table.state_table[index as usize]);
    }
    // Low to high: state, count minus one, stop bit, then zero padding.
    let header = (state - STATES) | (((values.len() - 1) as u32) << LOG) | (1 << 23);
    writer.put(output, u64::from(header), HEADER_BITS, 0);
    output.extend_from_slice(&writer.word.to_le_bytes()[..writer.pending.div_ceil(8) as usize]);
    Ok(())
}

struct Reader<'a> {
    bytes: &'a [u8],
    word: u64,
    available: u32,
}

impl Reader<'_> {
    // Left-align up to 63 valid bits. The short first word of the region
    // contributes only its real bits, so a truncated stream cannot borrow zeros.
    #[inline]
    fn refill(&mut self) {
        if self.available < 32 && !self.bytes.is_empty() {
            let (next, width) = if let Some((rest, full)) = self.bytes.split_last_chunk::<4>() {
                self.bytes = rest;
                (u32::from_le_bytes(*full), 32)
            } else {
                let mut head = [0; 4];
                let len = self.bytes.len();
                head[..len].copy_from_slice(self.bytes);
                self.bytes = &[];
                (u32::from_le_bytes(head), len as u32 * 8)
            };
            self.available += width;
            self.word |= u64::from(next) << (64 - self.available);
        }
    }

    #[inline]
    fn consume(&mut self, bits: u32) {
        self.word <<= bits;
        self.available -= bits;
    }

    #[inline]
    fn field(&mut self, width: u32) -> Result<(u64, u32)> {
        let mut q = 0;
        loop {
            self.refill();
            let run = self.word.leading_zeros();
            let bits = run + width;
            if bits <= self.available {
                let code = self.word >> (64 - bits);
                self.consume(bits);
                return Ok((code, q + run));
            }
            if self.bytes.is_empty() {
                return Err(invalid("truncated dense fragment"));
            }
            let zeros = run.min(self.available);
            q += zeros;
            if q > MAX_Q {
                return Err(invalid("dense quotient exceeds region"));
            }
            self.consume(zeros);
        }
    }
}

pub(super) fn decode(bytes: &[u8], k: u8, base: u64, output: &mut Vec<u64>) -> Result<()> {
    let last = last_fragment(k, base)?;
    if bytes.is_empty() {
        return Ok(());
    }
    if !valid_size(k, bytes.len()) {
        return Err(invalid("invalid dense region length"));
    }
    let start = output.len();
    let result = decode_region(bytes, k, base, last, output);
    if result.is_err() {
        output.truncate(start);
    }
    result
}

fn decode_region(bytes: &[u8], k: u8, base: u64, last: u64, output: &mut Vec<u64>) -> Result<()> {
    let table = DECODER
        .as_ref()
        .map_err(|_| invalid("invalid dense FSE table"))?;
    let mut reader = Reader {
        bytes,
        word: 0,
        available: 0,
    };
    reader.refill();
    let padding = reader.word.leading_zeros();
    if padding > 7 {
        return Err(invalid("missing dense stop bit"));
    }
    let header = (reader.word >> (64 - HEADER_BITS - padding)) as u32;
    reader.consume(HEADER_BITS + padding);
    let count = ((header >> LOG) & 4095) as usize + 1;
    let mut state = (header & (STATES - 1)) as usize;
    if bytes.len() > max_bytes(k, count)
        || bytes.len() * 8 < count * usize::from(k) + (HEADER_BITS + padding) as usize
    {
        return Err(invalid("dense count does not fit region"));
    }
    output.try_reserve(count).map_err(Error::other)?;
    let low_bits = u32::from(k - 6);
    let mask = (1u64 << low_bits) - 1;
    let mut previous = base;
    for i in 0..count {
        let entry = &table.table[state];
        let width = u32::from(entry.nb_bits);
        let (code, q) = reader.field(low_bits + width + 1)?;
        let transition = ((code >> low_bits) as usize) & ((1 << width) - 1);
        state = usize::from(entry.new_state) + transition;
        let high = q * SYMBOLS + u32::from(entry.symbol);
        let delta = (u64::from(high) << low_bits) | (code & mask);
        if delta > last - previous || (i != 0 && delta == 0) {
            return Err(invalid("duplicate or out-of-region dense fragment"));
        }
        previous += delta;
        output.push(previous);
    }
    if state != 0 || reader.available != 0 || !reader.bytes.is_empty() {
        return Err(invalid(
            "unexpected trailing dense data or nonzero terminal state",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(values: &[u64], k: u8, base: u64) -> Vec<u8> {
        let mut bytes = vec![0xff];
        encode(values, k, base, &mut bytes).unwrap();
        assert_eq!(bytes[0], 0xff);
        assert!(valid_size(k, bytes.len() - 1));
        let mut decoded = vec![42];
        decode(&bytes[1..], k, base, &mut decoded).unwrap();
        assert_eq!(decoded[0], 42);
        assert_eq!(&decoded[1..], values);
        bytes[1..].to_vec()
    }

    #[test]
    fn dense_wire_order_and_single_symbol_state() {
        assert_eq!(COUNTS.iter().sum::<i16>(), 2048);
        assert!(round_trip(&[], 18, 0).is_empty());
        // Symbol zero leaves the initial state unchanged with five zero
        // transition bits. The stop bit follows the 11+12 header bits.
        assert_eq!(round_trip(&[0], 18, 0), [0, 0, 2, 0, 0, 2]);
        assert_eq!(round_trip(&[0], 28, 0), [0, 0, 0, 8, 0, 0, 8]);
        assert_eq!(round_trip(&[0, 1], 18, 0), [1, 0, 2, 0, 8, 128, 0, 8]);
    }

    #[test]
    fn dense_all_symbols_long_runs_and_maximum_count() {
        for k in (18..=28).step_by(2) {
            let span = 1u64 << (k + DENSE_BITS);
            let base = u64::MAX - (span - 1);
            let unit = 1u64 << (k - 6);
            let mut values = vec![base];
            for i in 0..MAX_COUNT - 1 {
                let high = (i as u64 * 17) % 44;
                let delta = high * unit + 1 + (i as u64 * 7919) % (unit - 1);
                values.push(values.last().unwrap() + delta);
            }
            round_trip(&values, k, base);
            round_trip(&[base, base + 1, u64::MAX], k, base);
            for q in [0, 1, 31, 32, 33, 63, 64, 65, 127, 128, u64::from(MAX_Q)] {
                let delta = q * 44 * unit + 1;
                for n in 0..32 {
                    let mut values = vec![base + delta];
                    values.extend((1..=n).map(|i| base + delta + i));
                    round_trip(&values, k, base);
                }
            }
        }
    }

    #[test]
    fn dense_rejects_malformed_streams_without_partial_output() {
        let reject = |bytes: &[u8]| {
            let mut out = vec![99];
            assert!(decode(bytes, 18, 0, &mut out).is_err());
            assert_eq!(out, [99]);
        };
        let bytes = round_trip(&[0, 1, 2, 3, 4, 5], 18, 0);
        for skipped in 1..bytes.len() {
            reject(&bytes[skipped..]);
        }
        reject(&[&bytes[..], &[0]].concat());
        reject(&[&[0][..], &bytes].concat());
        reject(&[0, 0, 2, 0, 8, 128, 0, 8]); // duplicate fragment
        reject(&[0, 16, 2, 0, 0, 2]); // nonzero terminal state
        reject(&[0; 16]);
        reject(&vec![0; max_bytes(18, MAX_COUNT) + 1]);
    }

    #[test]
    fn dense_rejects_invalid_input_without_partial_bytes() {
        let mut bytes = vec![23];
        for values in [
            vec![1, 2, 3, 4, 5, 6, 7],
            vec![2, 3, 3, 4, 5, 6, 7],
            vec![3, 2, 4, 5, 6, 7],
            vec![2 + (1u64 << (18 + DENSE_BITS))],
            (2..=2 + MAX_COUNT as u64).collect(),
        ] {
            assert!(encode(&values, 18, 2, &mut bytes).is_err());
            assert_eq!(bytes, [23]);
        }
        for k in [0, 16, 19, 30, 255] {
            assert!(!valid_size(k, 0));
            assert!(encode(&[], k, 0, &mut bytes).is_err());
            assert!(decode(&[], k, 0, &mut Vec::new()).is_err());
        }
    }
}
