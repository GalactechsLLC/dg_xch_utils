use crate::finite_state_entropy::FSE_MAX_SYMBOL_VALUE;
use crate::finite_state_entropy::bitstream::{BitDstream, BitDstreamStatus, highbit_32};
use crate::finite_state_entropy::{
    FSE_MAX_TABLELOG, FSE_TABLELOG_ABSOLUTE_MAX, fse_dtable_size_u32, fse_tablestep,
};
use std::io::{Cursor, Error, ErrorKind, Read};
use std::sync::Arc;

#[derive(Default, Clone)]
pub struct DTableH {
    pub table_log: u16,
    pub fast_mode: u16,
}

#[derive(Default, Clone)]
pub struct DTableEntry {
    pub new_state: u16,
    pub symbol: u8,
    pub nb_bits: u8,
}

#[derive(Default, Clone)]
pub struct DTable {
    pub header: DTableH,
    pub table: Vec<DTableEntry>,
}
#[must_use]
pub fn parse_d_table(bytes: &[u8]) -> DTable {
    let mut cursor = Cursor::new(bytes);
    let mut u16_buf: [u8; 2] = [0; 2];
    let mut u8_buf: [u8; 1] = [0; 1];
    cursor.read_exact(&mut u16_buf).unwrap();
    let table_log = u16::from_le_bytes(u16_buf);
    cursor.read_exact(&mut u16_buf).unwrap();
    let fast_mode = u16::from_le_bytes(u16_buf);
    let mut table = vec![];
    let max_size = fse_dtable_size_u32(u32::from(table_log));
    for _ in 0..max_size {
        let new_state = match cursor.read_exact(&mut u16_buf) {
            Ok(()) => u16::from_le_bytes(u16_buf),
            Err(_) => 0,
        };
        let symbol = match cursor.read_exact(&mut u8_buf) {
            Ok(()) => u8::from_le_bytes(u8_buf),
            Err(_) => 0,
        };
        let nb_bits = match cursor.read_exact(&mut u8_buf) {
            Ok(()) => u8::from_le_bytes(u8_buf),
            Err(_) => 0,
        };
        table.push(DTableEntry {
            new_state,
            symbol,
            nb_bits,
        });
    }
    DTable {
        header: DTableH {
            table_log,
            fast_mode,
        },
        table,
    }
}

pub struct DState {
    pub state: usize,
    pub table: Arc<DTable>,
}
impl DState {
    pub fn new(bit_d: &mut BitDstream, dt: Arc<DTable>) -> Self {
        let state = bit_d.read_bits(u32::from(dt.header.table_log));
        bit_d.reload();
        DState { state, table: dt }
    }
}

fn create_dtable(table_log: u32) -> DTable {
    let size = if table_log > FSE_TABLELOG_ABSOLUTE_MAX as u32 {
        fse_dtable_size_u32(FSE_TABLELOG_ABSOLUTE_MAX as u32)
    } else {
        fse_dtable_size_u32(table_log)
    } as usize;
    DTable {
        header: DTableH {
            table_log: 0,
            fast_mode: 0,
        },
        table: vec![DTableEntry::default(); size],
    }
}

#[allow(clippy::cast_possible_truncation)]
#[allow(clippy::cast_sign_loss)]
pub fn build_dtable(
    normalized_counter: &[i16],
    max_symbol_value: u32,
    table_log: u32,
) -> Result<DTable, Error> {
    let mut dt = create_dtable(table_log);
    let mut symbol_next = [0u16; (FSE_MAX_SYMBOL_VALUE + 1) as usize];
    let max_sv1 = max_symbol_value + 1;
    let table_size = 1 << table_log;

    /* Sanity Checks */
    if max_symbol_value > FSE_MAX_SYMBOL_VALUE {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "max_symbol_value too large",
        ));
    }
    if table_log > FSE_MAX_TABLELOG {
        return Err(Error::new(ErrorKind::InvalidInput, "table_log too large"));
    }

    /* Init, lay down lowprob symbols */
    dt.header.table_log = table_log as u16;
    dt.header.fast_mode = 1;
    let large_limit = (1 << (table_log - 1)) as i16;
    let mut high_threshold: u32 = table_size - 1;
    for (index, (normalize, symbol_next)) in normalized_counter
        .iter()
        .zip(symbol_next.iter_mut())
        .enumerate()
        .take(max_sv1 as usize)
    {
        if *normalize == -1 {
            dt.table[high_threshold as usize].symbol = index as u8;
            high_threshold = high_threshold.wrapping_sub(1);
            *symbol_next = 1;
        } else {
            if *normalize >= large_limit {
                dt.header.fast_mode = 0;
            }
            *symbol_next = *normalize as u16;
        }
    }
    /* Spread symbols */
    let table_mask = table_size - 1;
    let step = fse_tablestep(table_size);
    let mut position: u32 = 0;
    for s in 0..max_sv1 {
        for _ in 0..normalized_counter[s as usize] {
            dt.table[position as usize].symbol = s as u8;
            position = (position + step) & table_mask;
            while position > high_threshold {
                /* lowprob area */
                position = (position + step) & table_mask;
            }
        }
    }
    if position != 0 {
        /* position must reach all cells once, otherwise normalizedCounter is incorrect */
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "normalized_counter is incorrect",
        ));
    }
    /* Build Decoding table */
    for table in &mut dt.table[0..(table_size as usize)] {
        let next_state = symbol_next[table.symbol as usize];
        symbol_next[table.symbol as usize] += 1;
        table.nb_bits = (table_log - highbit_32(u32::from(next_state))) as u8;
        table.new_state = (u32::from(next_state << table.nb_bits) - table_size) as u16;
    }
    Ok(dt)
}

pub fn decompress_using_dtable(
    mut dst: impl AsMut<[u8]>,
    dst_size: usize,
    src: impl AsRef<[u8]>,
    src_size: usize,
    dt: Arc<DTable>,
) -> Result<usize, Error> {
    let fast = dt.header.fast_mode > 0;
    fse_decompress_using_dtable_generic(dst.as_mut(), dst_size, src.as_ref(), src_size, dt, fast)
}

trait SymbolFn {
    fn decode_symbol(&self, state: &mut DState, bit_d: &mut BitDstream) -> u8;
}

pub fn fse_decompress_using_dtable_generic(
    dst: &mut [u8],
    dst_size: usize,
    src: &[u8],
    src_size: usize,
    dt: Arc<DTable>,
    fast: bool,
) -> Result<usize, Error> {
    if fast {
        decompress_symbols(dst, dst_size, src, src_size, dt, FastDecodeSymbol {})
    } else {
        decompress_symbols(dst, dst_size, src, src_size, dt, DecodeSymbol {})
    }
}

fn decompress_symbols(
    dst: &mut [u8],
    dst_size: usize,
    src: &[u8],
    src_size: usize,
    dt: Arc<DTable>,
    symbol_fn: impl SymbolFn,
) -> Result<usize, Error> {
    if dst_size < 3 || dst_size > dst.len() || src_size > src.len() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "invalid FSE buffer sizes",
        ));
    }
    let mut bit_d = match BitDstream::new(src, src_size) {
        Ok(b) => b,
        Err(e) => {
            return Err(e);
        }
    };
    /* Init */
    let mut index = 0;
    let limit = dst_size - 3;
    let mut state1 = DState::new(&mut bit_d, dt.clone());
    let mut state2 = DState::new(&mut bit_d, dt);
    /* 4 symbols per loop */
    while bit_d.reload().eq(BitDstreamStatus::Unfinished) & (index < limit) {
        dst[index] = symbol_fn.decode_symbol(&mut state1, &mut bit_d);
        if FSE_MAX_TABLELOG * 2 + 7 > usize::BITS {
            bit_d.reload();
        }
        dst[index + 1] = symbol_fn.decode_symbol(&mut state2, &mut bit_d);
        if FSE_MAX_TABLELOG * 4 + 7 > usize::BITS && bit_d.reload().gt(BitDstreamStatus::Unfinished)
        {
            index += 2;
            break;
        }
        dst[index + 2] = symbol_fn.decode_symbol(&mut state1, &mut bit_d);
        if FSE_MAX_TABLELOG * 2 + 7 > usize::BITS {
            bit_d.reload();
        }
        dst[index + 3] = symbol_fn.decode_symbol(&mut state2, &mut bit_d);
        index += 4;
    }
    loop {
        if index > dst_size - 2 {
            return Err(Error::new(ErrorKind::InvalidInput, "dst_size too small"));
        }
        dst[index] = symbol_fn.decode_symbol(&mut state1, &mut bit_d);
        index += 1;
        if bit_d.reload().eq(BitDstreamStatus::Overflow) {
            dst[index] = symbol_fn.decode_symbol(&mut state2, &mut bit_d);
            index += 1;
            break;
        }
        if index > dst_size - 2 {
            return Err(Error::new(ErrorKind::InvalidInput, "dst_size too small"));
        }
        dst[index] = symbol_fn.decode_symbol(&mut state2, &mut bit_d);
        index += 1;
        if bit_d.reload().eq(BitDstreamStatus::Overflow) {
            dst[index] = symbol_fn.decode_symbol(&mut state1, &mut bit_d);
            index += 1;
            break;
        }
    }
    Ok(index)
}

pub struct DecodeSymbol {}
impl SymbolFn for DecodeSymbol {
    fn decode_symbol(&self, state: &mut DState, bit_d: &mut BitDstream) -> u8 {
        let entry = &state.table.table[state.state];
        let low_bits: usize = bit_d.read_bits(u32::from(entry.nb_bits));
        state.state = entry.new_state as usize + low_bits;
        entry.symbol
    }
}

// FSE_decodeSymbolFast():unsafe, only works if no symbol has a probability > 50%
pub struct FastDecodeSymbol {}
impl SymbolFn for FastDecodeSymbol {
    fn decode_symbol(&self, state: &mut DState, bit_d: &mut BitDstream) -> u8 {
        let entry = &state.table.table[state.state];
        let low_bits: usize = bit_d.read_bits_fast(u32::from(entry.nb_bits));
        state.state = entry.new_state as usize + low_bits;
        entry.symbol
    }
}

#[cfg(test)]
mod bounds_tests {
    use super::*;
    use crate::finite_state_entropy::compress::{build_ctable, compress_using_ctable};

    #[test]
    fn both_decoder_modes_round_trip_tail_boundaries() {
        let mut cases = vec![(vec![1i16; 256], 8)];
        for log in [5, 9, 14] {
            cases.push((vec![(1 << log) - 1, 1], log));
            cases.push((vec![(1 << log) - 1, 0, -1], log));
        }
        for (counts, log) in cases {
            let maximum = counts.len() as u32 - 1;
            let encoder = build_ctable(&counts, maximum, log).unwrap();
            let decoder = Arc::new(build_dtable(&counts, maximum, log).unwrap());
            let symbols: Vec<u8> = counts
                .iter()
                .enumerate()
                .filter(|(_, count)| **count != 0)
                .map(|(symbol, _)| symbol as u8)
                .collect();
            for length in (3..=80).chain([127, 128, 255, 256, 1023, 65_537]) {
                let source: Vec<u8> = (0..length)
                    .map(|index| symbols[(index * 73) % symbols.len()])
                    .collect();
                let encoded = compress_using_ctable(&source, &encoder).unwrap();
                for fast in [false, true] {
                    if fast && decoder.header.fast_mode == 0 {
                        continue;
                    }
                    let mut decoded = vec![0; length + 4];
                    decoded[length..].fill(0xa5);
                    assert_eq!(
                        fse_decompress_using_dtable_generic(
                            &mut decoded,
                            length,
                            &encoded,
                            encoded.len(),
                            decoder.clone(),
                            fast,
                        )
                        .unwrap(),
                        length
                    );
                    assert_eq!(&decoded[..length], source);
                    assert_eq!(&decoded[length..], &[0xa5; 4]);
                }
            }
        }
    }

    #[test]
    fn both_decoder_modes_reject_missing_end_marks_and_small_buffers() {
        let counts = [8, 8, 8, 8];
        let encoder = build_ctable(&counts, 3, 5).unwrap();
        let decoder = Arc::new(build_dtable(&counts, 3, 5).unwrap());
        let source: Vec<u8> = (0..100).map(|index| (index % 4) as u8).collect();
        let encoded = compress_using_ctable(&source, &encoder).unwrap();
        for fast in [false, true] {
            for src in [&[][..], &[0][..], &[1, 2, 3, 0][..]] {
                assert!(
                    fse_decompress_using_dtable_generic(
                        &mut [0; 100],
                        100,
                        src,
                        src.len(),
                        decoder.clone(),
                        fast,
                    )
                    .is_err()
                );
            }
            assert!(
                fse_decompress_using_dtable_generic(
                    &mut [0; 3],
                    3,
                    &encoded,
                    encoded.len(),
                    decoder.clone(),
                    fast,
                )
                .is_err()
            );
        }
    }

    #[test]
    fn plot_decoder_rejects_small_or_mismatched_buffers() {
        let normalized = [16, 16];
        let table = Arc::new(build_dtable(&normalized, 1, 5).unwrap());
        for size in 0..3 {
            assert!(decompress_using_dtable(vec![0; size], size, [128], 1, table.clone()).is_err());
        }
        assert!(decompress_using_dtable([0; 3], 4, [128], 1, table.clone()).is_err());
        assert!(decompress_using_dtable([0; 3], 3, [128], 2, table).is_err());
    }

    #[test]
    fn all_low_probability_symbols_build_without_unsigned_underflow() {
        let table = build_dtable(&[-1; 32], 31, 5).unwrap();
        let mut symbols = table.table[..32]
            .iter()
            .map(|entry| entry.symbol)
            .collect::<Vec<_>>();
        symbols.sort_unstable();
        assert_eq!(symbols, (0..32).collect::<Vec<_>>());
    }
}
