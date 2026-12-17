//! One little-endian u32 length per 64 KiB of output, then the blocks in order.
//! Equal lengths denote raw bytes. Shorter blocks start with a little-endian
//! rANS state and decode each byte's low nibble before its high nibble.
use crate::invalid;
use dg_xch_pos2::compute::{allocate, check_cancelled};
use rayon::prelude::*;
use std::io::Result;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

const BLOCK: usize = 64 << 10;
const MAX_BLOCKS: usize = (32 << 20) / BLOCK;
const LANES: usize = 2;
const LOWER: u32 = 1 << 23;
const LOG: u32 = 11;
const SCALE: u32 = 1 << LOG;

#[derive(Clone, Copy)]
struct Symbol {
    start: u32,
    freq: u32,
}

const fn models() -> [[Symbol; 16]; 16] {
    let mut table = [[Symbol { start: 0, freq: 0 }; 16]; 16];
    let mut context = 0usize;
    while context < 16 {
        let mut cumulative = 0u32;
        let mut start = 0;
        let mut value = 0usize;
        while value < 16 {
            let mut weight = 1u32;
            let mut mask = 1usize;
            while mask < 16 {
                let p = if context & mask == 0 { 9 } else { 15 };
                weight *= if value & mask == 0 { 16 - p } else { p };
                mask <<= 1;
            }
            // Total weight is 16^4. Round cumulative boundaries, reserving
            // at least one slot for this symbol and each remaining symbol.
            cumulative += weight;
            let mut end = (cumulative * SCALE + (1 << 15)) >> 16;
            if end <= start {
                end = start + 1;
            }
            let limit = SCALE - (15 - value as u32);
            if end > limit {
                end = limit;
            }
            table[context][value] = Symbol {
                start,
                freq: end - start,
            };
            start = end;
            value += 1;
        }
        context += 1;
    }
    table
}

const MODELS: [[Symbol; 16]; 16] = models();

// A single 32-bit lookup yields the nibble, slot within the symbol, and
// frequency. The complete shared lookup table occupies 128 KiB.
const fn decoder() -> [[u32; SCALE as usize]; 16] {
    let mut table = [[0; SCALE as usize]; 16];
    let mut context = 0;
    while context < 16 {
        let mut value = 0;
        while value < 16 {
            let Symbol { start, freq } = MODELS[context][value];
            let mut offset = 0;
            while offset < freq {
                table[context][(start + offset) as usize] =
                    (freq << 16) | (offset << 4) | value as u32;
                offset += 1;
            }
            value += 1;
        }
        context += 1;
    }
    table
}

static DECODE: [[u32; SCALE as usize]; 16] = decoder();

// The encoded bytes occupy the tail of the block, so no reversal or
// additional per-worker allocation is needed.
fn encode_block(map: &[u8], marks: &[AtomicU8], dest: &mut [u8]) -> usize {
    let mut cursor = dest.len();
    let mut state = LOWER;
    for (&byte, mark) in map.iter().zip(marks).rev() {
        let m = mark.load(Ordering::Relaxed);
        for shift in [4u32, 0] {
            let model = &MODELS[usize::from((m >> shift) & 15)];
            let Symbol { start, freq } = model[usize::from((byte >> shift) & 15)];
            while state >= ((LOWER >> LOG) << 8) * freq {
                if cursor <= 5 {
                    dest.copy_from_slice(map);
                    return dest.len();
                }
                cursor -= 1;
                dest[cursor] = state as u8;
                state >>= 8;
            }
            state = ((state / freq) << LOG) + state % freq + start;
        }
    }
    if cursor <= 4 {
        dest.copy_from_slice(map);
        return dest.len();
    }
    cursor -= 4;
    dest[cursor..cursor + 4].copy_from_slice(&state.to_le_bytes());
    dest.len() - cursor
}

fn block_count(size: usize, marks: &[AtomicU8]) -> Result<usize> {
    if size != marks.len() || size > MAX_BLOCKS * BLOCK {
        return Err(invalid("invalid rectangle bitmap dimensions"));
    }
    Ok(size.div_ceil(BLOCK))
}

pub(super) fn encode(
    map: &[u8],
    marks: &[AtomicU8],
    cancelled: &AtomicBool,
) -> Result<Option<Vec<u8>>> {
    check_cancelled(cancelled)?;
    let blocks = block_count(map.len(), marks)?;
    let header = blocks * 4;
    if header >= map.len() {
        return Ok(None);
    }
    let mut bytes = allocate(header + map.len())?;
    bytes.resize(header + map.len(), 0u8);
    let (lengths, data) = bytes.split_at_mut(header);
    data.par_chunks_mut(BLOCK)
        .zip(marks.par_chunks(BLOCK))
        .zip(map.par_chunks(BLOCK))
        .zip(lengths.par_chunks_mut(4))
        .try_for_each(|(((dest, marks), map), slot)| -> Result<()> {
            check_cancelled(cancelled)?;
            let len = encode_block(map, marks, dest);
            slot.copy_from_slice(&(len as u32).to_le_bytes());
            Ok(())
        })?;

    let mut used = 0;
    for (i, raw) in lengths.as_chunks::<4>().0.iter().enumerate() {
        check_cancelled(cancelled)?;
        let len = u32::from_le_bytes(*raw) as usize;
        let end = ((i + 1) * BLOCK).min(data.len());
        data.copy_within(end - len..end, used);
        used += len;
    }
    let total = header + used;
    if !(map.len().div_ceil(2)..map.len()).contains(&total) {
        return Ok(None);
    }
    bytes.truncate(total);
    Ok(Some(bytes))
}

#[inline]
fn nibble(context: u8, state: &mut u32, input: &mut &[u8]) -> Result<u8> {
    let entry = DECODE[context as usize][(*state & (SCALE - 1)) as usize];
    *state = (entry >> 16) * (*state >> LOG) + ((entry >> 4) & (SCALE - 1));
    while *state < LOWER {
        let (&byte, rest) = input
            .split_first()
            .ok_or_else(|| invalid("truncated rectangle bitmap state"))?;
        *state = (*state << 8) | u32::from(byte);
        *input = rest;
    }
    Ok((entry & 15) as u8)
}

fn initial_state(bytes: &[u8]) -> Result<(u32, &[u8])> {
    let (initial, input) = bytes
        .split_first_chunk::<4>()
        .ok_or_else(|| invalid("missing rectangle bitmap state"))?;
    let state = u32::from_le_bytes(*initial);
    if !(LOWER..(LOWER << 8)).contains(&state) {
        return Err(invalid("invalid initial rectangle bitmap state"));
    }
    Ok((state, input))
}

fn decode_block(bytes: &[u8], marks: &[AtomicU8], map: &mut [u8]) -> Result<()> {
    let (mut state, mut input) = initial_state(bytes)?;
    for (byte, mark) in map.iter_mut().zip(marks) {
        let m = mark.load(Ordering::Relaxed);
        let low = nibble(m & 15, &mut state, &mut input)?;
        let high = nibble(m >> 4, &mut state, &mut input)?;
        *byte = low | (high << 4);
    }
    if state != LOWER || !input.is_empty() {
        return Err(invalid("invalid final rectangle bitmap state or length"));
    }
    Ok(())
}

// Decode independent blocks together so their arithmetic dependencies can
// overlap without changing their wire order. Each state is checked separately.
fn decode_pair(mut blocks: [&[u8]; LANES], marks: &[AtomicU8], dest: &mut [u8]) -> Result<()> {
    let mut state = [0; LANES];
    for j in 0..LANES {
        (state[j], blocks[j]) = initial_state(blocks[j])?;
    }
    let out = dest.as_chunks_mut::<BLOCK>().0;
    let hints = marks.as_chunks::<BLOCK>().0;
    for i in 0..BLOCK {
        let mut contexts = [0u8; LANES];
        let mut low = [0; LANES];
        for j in 0..LANES {
            contexts[j] = hints[j][i].load(Ordering::Relaxed);
            low[j] = nibble(contexts[j] & 15, &mut state[j], &mut blocks[j])?;
        }
        for j in 0..LANES {
            let high = nibble(contexts[j] >> 4, &mut state[j], &mut blocks[j])?;
            out[j][i] = low[j] | high << 4;
        }
    }
    if state != [LOWER; LANES] || blocks.iter().any(|b| !b.is_empty()) {
        return Err(invalid("invalid final rectangle bitmap state or length"));
    }
    Ok(())
}

pub(super) fn decode(
    bytes: &[u8],
    marks: &[AtomicU8],
    map: &mut [u8],
    cancelled: &AtomicBool,
) -> Result<()> {
    check_cancelled(cancelled)?;
    let blocks = block_count(map.len(), marks)?;
    if !(map.len().div_ceil(2)..map.len()).contains(&bytes.len()) {
        return Err(invalid("invalid compressed rectangle bitmap size"));
    }
    let mut offsets = [0usize; MAX_BLOCKS + 1];
    offsets[0] = blocks * 4;
    let lengths = bytes
        .get(..offsets[0])
        .ok_or_else(|| invalid("truncated rectangle bitmap directory"))?;
    for (i, raw) in lengths.as_chunks::<4>().0.iter().enumerate() {
        let len = u32::from_le_bytes(*raw) as usize;
        let size = (map.len() - i * BLOCK).min(BLOCK);
        if len > size || (len != size && len < 4) || len > bytes.len() - offsets[i] {
            return Err(invalid("invalid rectangle bitmap block length"));
        }
        offsets[i + 1] = offsets[i] + len;
    }
    if offsets[blocks] != bytes.len() {
        return Err(invalid("unexpected trailing rectangle bitmap data"));
    }
    map.par_chunks_mut(BLOCK * LANES)
        .zip(marks.par_chunks(BLOCK * LANES))
        .enumerate()
        .try_for_each(|(group, (dest, marks))| -> Result<()> {
            check_cancelled(cancelled)?;
            let block = |j: usize| {
                let i = group * LANES + j;
                &bytes[offsets[i]..offsets[i + 1]]
            };
            if dest.len() == LANES * BLOCK && (0..LANES).all(|j| block(j).len() < BLOCK) {
                return decode_pair(std::array::from_fn(block), marks, dest);
            }
            for (j, (m, out)) in marks.chunks(BLOCK).zip(dest.chunks_mut(BLOCK)).enumerate() {
                let data = block(j);
                if data.len() == out.len() {
                    out.copy_from_slice(data);
                } else {
                    decode_block(data, m, out)?;
                }
            }
            Ok(())
        })?;
    check_cancelled(cancelled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;

    static RUN: AtomicBool = AtomicBool::new(false);

    fn marks(bytes: &[u8]) -> Vec<AtomicU8> {
        bytes.iter().copied().map(AtomicU8::new).collect()
    }

    // Compute cumulative probabilities directly and use a 64-bit state and
    // forward byte stack. This reference does not consult either lookup table.
    fn reference(map: &[u8], hints: &[u8]) -> Vec<u8> {
        let mut stack = Vec::new();
        let mut state = 1u64 << 23;
        for (&byte, &hint) in map.iter().zip(hints).rev() {
            for (value, mask) in [(byte >> 4, hint >> 4), (byte & 15, hint & 15)] {
                let mut weight = 0u64;
                let mut start = 0;
                let mut end = 0;
                for symbol in 0..=value {
                    start = end;
                    weight += (0..4)
                        .map(|bit| {
                            let p: u64 = if mask & (1 << bit) == 0 { 9 } else { 15 };
                            if symbol & (1 << bit) == 0 { 16 - p } else { p }
                        })
                        .product::<u64>();
                    end = ((weight + 16) / 32).clamp(start + 1, 2033 + u64::from(symbol));
                }
                let freq = end - start;
                while state / freq >= 1 << 20 {
                    stack.push(state as u8);
                    state /= 256;
                }
                state = (state / freq) * 2048 + start + state % freq;
            }
        }
        let mut expected = (state as u32).to_le_bytes().to_vec();
        expected.extend(stack.into_iter().rev());
        expected
    }

    #[test]
    fn matches_reference_for_every_context_and_symbol() {
        let mut map = vec![0xff; 4096];
        let mut hints = vec![0; map.len()];
        for i in 0..256 {
            map[i] = i as u8;
            hints[i] = (i as u8).rotate_left(4);
        }
        let body = reference(&map, &hints);
        let marks = marks(&hints);
        let bytes = encode(&map, &marks, &RUN).unwrap().unwrap();
        assert_eq!(&bytes[..4], &(body.len() as u32).to_le_bytes());
        assert_eq!(&bytes[4..], body.as_slice());
        let mut output = vec![0; map.len()];
        decode(&bytes, &marks, &mut output, &RUN).unwrap();
        assert_eq!(output, map);
    }

    #[test]
    fn interleaved_states_match_single_blocks_and_reject_a_bad_lane() {
        let mut map = vec![0xff; 2 * BLOCK];
        for (i, byte) in map.iter_mut().enumerate().step_by(13) {
            *byte = i as u8;
        }
        let marks = marks(&vec![0; map.len()]);
        let mut bytes = encode(&map, &marks, &RUN).unwrap().unwrap();
        let a = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
        let b = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
        assert!(a < BLOCK && b < BLOCK);
        let mut output = vec![0; map.len()];
        decode(&bytes, &marks, &mut output, &RUN).unwrap();
        assert_eq!(output, map);
        for (j, block) in [&bytes[8..8 + a], &bytes[8 + a..]].into_iter().enumerate() {
            let mut single = vec![0; BLOCK];
            let off = j * BLOCK;
            decode_block(block, &marks[off..off + BLOCK], &mut single).unwrap();
            assert_eq!(output[off..off + BLOCK], single);
        }
        for offset in [8, 8 + a] {
            let mut bad = bytes.clone();
            bad[offset..offset + 4].fill(0);
            assert!(decode(&bad, &marks, &mut output, &RUN).is_err());
        }
        bytes[4..8].copy_from_slice(&((b - 1) as u32).to_le_bytes());
        bytes.pop();
        assert!(decode(&bytes, &marks, &mut output, &RUN).is_err());
    }

    #[test]
    fn mixes_compressed_raw_and_short_final_blocks() {
        let mut map = vec![0; 2 * BLOCK + 3];
        map[..BLOCK].fill(0xff);
        map[2 * BLOCK..].copy_from_slice(&[1, 2, 3]);
        let marks = marks(&map);
        let bytes = encode(&map, &marks, &RUN).unwrap().unwrap();
        let first = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as usize;
        assert!(first < BLOCK / 2);
        assert_eq!(&bytes[4..8], &(BLOCK as u32).to_le_bytes());
        assert_eq!(&bytes[8..12], &3u32.to_le_bytes());
        assert_eq!(&bytes[12 + first..], &map[BLOCK..]);
        let mut output = vec![0x55; map.len()];
        decode(&bytes, &marks, &mut output, &RUN).unwrap();
        assert_eq!(output, map);
    }

    #[test]
    fn skips_nonshrinking_or_out_of_bounds_sizes_and_honors_cancellation() {
        let zeros = [0; 1024];
        let ones = [0xff; 1024];
        assert!(encode(&[], &[], &RUN).unwrap().is_none());
        assert!(encode(&zeros, &marks(&zeros), &RUN).unwrap().is_none());
        assert!(encode(&ones, &marks(&ones), &RUN).unwrap().is_none());
        assert!(encode(&ones, &[], &RUN).is_err());
        let marks = marks(&zeros);
        let bytes = encode(&ones, &marks, &RUN).unwrap().unwrap();
        let mut out = zeros;
        assert!(decode(&bytes, &[], &mut out, &RUN).is_err());
        assert!(decode(&zeros, &marks, &mut out, &RUN).is_err());
        assert!(decode(&zeros[..511], &marks, &mut out, &RUN).is_err());
        let stop = AtomicBool::new(true);
        assert_eq!(
            encode(&ones, &marks, &stop).unwrap_err().kind(),
            ErrorKind::Interrupted
        );
        assert_eq!(
            decode(&bytes, &marks, &mut out, &stop).unwrap_err().kind(),
            ErrorKind::Interrupted
        );
    }

    #[test]
    fn rejects_bad_lengths_states_and_unconsumed_bytes() {
        let marks = marks(&[0; 1024]);
        let bytes = encode(&[0xff; 1024], &marks, &RUN).unwrap().unwrap();
        let mut out = [0; 1024];
        for len in [0, 1, 3, 1024, u32::MAX] {
            let mut bad = bytes.clone();
            bad[..4].copy_from_slice(&len.to_le_bytes());
            assert!(decode(&bad, &marks, &mut out, &RUN).is_err());
        }
        for state in [0, LOWER - 1, LOWER << 8, u32::MAX] {
            let mut bad = bytes.clone();
            bad[4..8].copy_from_slice(&state.to_le_bytes());
            assert!(decode(&bad, &marks, &mut out, &RUN).is_err());
        }
        let mut short = bytes[..bytes.len() - 1].to_vec();
        let mut long = bytes;
        long.push(0);
        for bad in [&mut short, &mut long] {
            assert!(decode(bad, &marks, &mut out, &RUN).is_err());
            let len = (bad.len() - 4) as u32;
            bad[..4].copy_from_slice(&len.to_le_bytes());
            assert!(decode(bad, &marks, &mut out, &RUN).is_err());
        }
        assert!(decode_block(&(LOWER + 1).to_le_bytes(), &[], &mut []).is_err());
    }
}
