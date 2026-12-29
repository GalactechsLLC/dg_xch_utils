use dg_xch_pos2::compute::check_cancelled;
use dg_xch_pos2::plotting::NativePlot;
use rayon::prelude::*;
use std::io::{Error, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, Ordering};

pub use crate::group::{group_encoding_tables, write_encoded_group};
pub use dg_xch_pos2::compact::PackedChunk;

pub fn write_plot(
    output: &mut (impl Write + Seek),
    plot: &NativePlot,
    index: u16,
    meta_group: u8,
    memo: &[u8],
    cancelled: &AtomicBool,
) -> Result<(), Error> {
    let fragments = plot.witnesses();
    write_values(
        output,
        plot.params(),
        fragments.len(),
        |index| fragments[index].fragment,
        index,
        meta_group,
        memo,
        cancelled,
    )
}

pub fn write_compact(
    output: &mut (impl Write + Seek),
    plot: &dg_xch_pos2::compact::CompactPlot,
    index: u16,
    meta_group: u8,
    memo: &[u8],
    cancelled: &AtomicBool,
) -> Result<(), Error> {
    if plot.params().group_id().is_some() {
        return crate::group::write_sorted(output, plot, meta_group, memo, cancelled);
    }
    write_values(
        output,
        plot.params(),
        plot.fragments().len(),
        |index| plot.fragments()[index],
        index,
        meta_group,
        memo,
        cancelled,
    )
}

#[allow(clippy::too_many_arguments)]
fn write_values(
    output: &mut (impl Write + Seek),
    params: &dg_xch_pos2::params::ProofParams,
    count: usize,
    fragment: impl Fn(usize) -> u64 + Sync,
    index: u16,
    meta_group: u8,
    memo: &[u8],
    cancelled: &AtomicBool,
) -> Result<(), Error> {
    if params.group_id().is_some() {
        let mut pos = 0;
        let span = 1u64 << (params.k() + 6);
        return crate::group::write(
            output,
            params,
            meta_group,
            1,
            memo,
            cancelled,
            |chunk, values| {
                let start = chunk * span;
                while pos < count && fragment(pos) < start + span {
                    values.push(
                        fragment(pos)
                            .checked_sub(start)
                            .ok_or_else(|| Error::other("unsorted grouped fragments"))?,
                    );
                    pos += 1;
                }
                Ok(())
            },
        );
    }
    let last = count
        .checked_sub(1)
        .ok_or_else(|| Error::other("native plot contains no fragments"))?;
    let span_bits = u32::from(params.k()) + 16;
    let chunks = (fragment(last) >> span_bits) + 1;
    let stub_bits = u32::from(params.k()) - 2;
    // Where each chunk starts in the sorted fragments.
    let start_of = |chunk: u64| {
        let (mut low, mut high) = (0, count);
        while low < high {
            let middle = low + (high - low) / 2;
            if fragment(middle) >> span_bits < chunk {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        low
    };
    let encode = |chunk: u64| -> Result<Vec<u8>, Error> {
        check_cancelled(cancelled)?;
        let (start, end) = (start_of(chunk), start_of(chunk + 1));
        let values = end - start;
        let mut deltas = Vec::with_capacity(values);
        let mut stubs = Vec::with_capacity((values * stub_bits as usize).div_ceil(8));
        let mut previous = chunk << span_bits;
        let mut buffer = 0u64;
        let mut pending = 0u32;
        for index in start..end {
            let value = fragment(index);
            let delta = value
                .checked_sub(previous)
                .filter(|_| value >> span_bits == chunk)
                .ok_or_else(|| Error::other("unsorted plot fragments"))?;
            previous = value;
            deltas.push(
                u8::try_from(delta >> stub_bits)
                    .map_err(|_| Error::other("fragment delta exceeds PoS2 chunk format"))?,
            );
            buffer |= (delta & ((1u64 << stub_bits) - 1)) << pending;
            pending += stub_bits;
            while pending >= 8 {
                stubs.push(buffer as u8);
                buffer >>= 8;
                pending -= 8;
            }
        }
        if pending > 0 {
            stubs.push(buffer as u8);
        }
        record(
            PackedChunk {
                count: u32::try_from(values)
                    .map_err(|_| Error::other("plot chunk entry count overflow"))?,
                deltas,
                stubs,
            },
            stub_bits,
        )
    };
    // Chunks are independent. Encode a window of them on every thread and
    // write the window in order, so the file stays sequential.
    let window = rayon::current_num_threads() as u64 * 4;
    write_records(
        output,
        params,
        chunks,
        index,
        meta_group,
        memo,
        cancelled,
        |chunk| {
            (chunk..(chunk + window).min(chunks))
                .into_par_iter()
                .map(encode)
                .collect()
        },
    )
}

#[allow(clippy::too_many_arguments)]
pub fn write_packed_chunks(
    output: &mut (impl Write + Seek),
    params: &dg_xch_pos2::params::ProofParams,
    chunks: u64,
    index: u16,
    meta_group: u8,
    memo: &[u8],
    cancelled: &AtomicBool,
    mut next_chunk: impl FnMut(u64) -> Result<PackedChunk, Error>,
) -> Result<(), Error> {
    if params.group_id().is_some() {
        // Device backends export sorted deltas in 2^(k+16) blocks. Each
        // contains 1024 of the 2^(k+6) regions used by the group format.
        let mut block = Vec::new();
        let mut pos = 0;
        let span = 1u64 << (params.k() + 6);
        return crate::group::write(
            output,
            params,
            meta_group,
            1,
            memo,
            cancelled,
            |chunk, values| {
                if chunk % 1024 == 0 {
                    let packed = next_chunk(chunk / 1024)?;
                    let count = packed.count as usize;
                    let stub_bits = u32::from(params.k() - 2);
                    if count != packed.deltas.len()
                        || packed.stubs.len() != (count * stub_bits as usize).div_ceil(8)
                    {
                        return Err(Error::other("invalid packed group fragment block"));
                    }
                    let mut bits = crate::group::Bits::new(&packed.stubs);
                    let mut prev = chunk * span;
                    block.clear();
                    for high in packed.deltas {
                        prev = prev
                            .checked_add((u64::from(high) << stub_bits) | bits.take(stub_bits)?)
                            .ok_or_else(|| Error::other("packed group fragment overflow"))?;
                        if prev >= (chunk + 1024) * span {
                            return Err(Error::other("packed fragment outside group block"));
                        }
                        block.push(prev);
                    }
                    pos = 0;
                }
                let start = chunk * span;
                while pos < block.len() && block[pos] < start + span {
                    values.push(block[pos] - start);
                    pos += 1;
                }
                Ok(())
            },
        );
    }
    let stub_bits = u32::from(params.k()) - 2;
    write_records(
        output,
        params,
        chunks,
        index,
        meta_group,
        memo,
        cancelled,
        |chunk| Ok(vec![record(next_chunk(chunk)?, stub_bits)?]),
    )
}

/// One chunk as stored in a legacy plot: its length, three counts, the
/// entropy-coded high bytes and the packed low bits.
fn record(chunk: PackedChunk, stub_bits: u32) -> Result<Vec<u8>, Error> {
    let PackedChunk {
        count,
        deltas,
        stubs,
    } = chunk;
    let values = count as usize;
    if values > 1_048_576
        || deltas.len() != values
        || stubs.len() != (values * stub_bits as usize).div_ceil(8)
    {
        return Err(Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid packed plot chunk layout",
        ));
    }
    if values == 0 {
        let mut bytes = 12u64.to_le_bytes().to_vec();
        bytes.extend_from_slice(&[0; 12]);
        return Ok(bytes);
    }
    if values <= 2 {
        return Err(Error::other(
            "native FSE writer does not yet support one/two-entry chunks",
        ));
    }
    let compressed = dg_xch_pos_common::finite_state_entropy::encode::compress(&deltas)?;
    let mut bytes = Vec::with_capacity(20 + compressed.len() + stubs.len());
    bytes.extend_from_slice(&(12 + compressed.len() as u64 + stubs.len() as u64).to_le_bytes());
    bytes.extend_from_slice(&(values as u32).to_le_bytes());
    bytes.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&(stubs.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&compressed);
    bytes.extend_from_slice(&stubs);
    Ok(bytes)
}

/// Write a legacy plot. `next` returns the records of one or more chunks
/// in order, starting at the chunk it is given.
#[allow(clippy::too_many_arguments)]
fn write_records(
    output: &mut (impl Write + Seek),
    params: &dg_xch_pos2::params::ProofParams,
    chunks: u64,
    index: u16,
    meta_group: u8,
    memo: &[u8],
    cancelled: &AtomicBool,
    mut next: impl FnMut(u64) -> Result<Vec<Vec<u8>>, Error>,
) -> Result<(), Error> {
    if !matches!(memo.len(), 112 | 128) {
        return Err(Error::new(
            std::io::ErrorKind::InvalidInput,
            "plot memo must contain 112 or 128 bytes",
        ));
    }
    if chunks == 0 || chunks > 1u64 << (params.k() - 16) {
        return Err(Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid plot chunk count",
        ));
    }
    check_cancelled(cancelled)?;
    // Keep the bounded directory in memory so payload writes stay sequential.
    // Even k32 needs only 512 KiB.
    let mut offsets = dg_xch_pos2::compute::allocate(chunks as usize * 8)?;
    offsets.resize(chunks as usize * 8, 0u8);
    let profile = if memo.starts_with(b"DGXFAL02") { 2 } else { 1 };
    output.write_all(&[b'p', b'o', b's', b'2', profile])?;
    output.write_all(params.plot_id().as_ref())?;
    output.write_all(&[params.k(), params.strength()])?;
    output.write_all(&index.to_le_bytes())?;
    output.write_all(&[meta_group, memo.len() as u8])?;
    output.write_all(memo)?;
    output.write_all(&chunks.to_le_bytes())?;
    let directory = output.stream_position()?;
    output.write_all(&offsets)?;
    let mut offset = directory
        .checked_add(offsets.len() as u64)
        .ok_or_else(|| Error::other("plot offset overflow"))?;
    let mut chunk = 0;
    while chunk < chunks {
        if cancelled.load(Ordering::Relaxed) {
            return Err(Error::new(
                std::io::ErrorKind::Interrupted,
                "native plot writing cancelled",
            ));
        }
        let records = next(chunk)?;
        check_cancelled(cancelled)?;
        if records.is_empty() || records.len() as u64 > chunks - chunk {
            return Err(Error::other("plot chunk records out of range"));
        }
        for record in records {
            let entry = chunk as usize * 8;
            offsets[entry..entry + 8].copy_from_slice(&offset.to_le_bytes());
            output.write_all(&record)?;
            offset = offset
                .checked_add(record.len() as u64)
                .ok_or_else(|| Error::other("plot offset overflow"))?;
            chunk += 1;
        }
    }
    output.seek(SeekFrom::Start(directory))?;
    output.write_all(&offsets)?;
    output.seek(SeekFrom::Start(offset))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn packed_writer_batches_directory_without_changing_bytes_or_final_position() {
        use std::io::{Cursor, Seek, SeekFrom, Write};

        struct CountedOutput {
            inner: Cursor<Vec<u8>>,
            seeks: usize,
        }
        impl Write for CountedOutput {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.inner.write(bytes)
            }

            fn flush(&mut self) -> std::io::Result<()> {
                self.inner.flush()
            }
        }
        impl Seek for CountedOutput {
            fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
                self.seeks += 1;
                self.inner.seek(position)
            }
        }

        let params = dg_xch_pos2::params::ProofParams::new([42; 32].into(), 28, 2, false).unwrap();
        let deltas: Vec<u8> = (0..256).map(|position| (position % 2) as u8).collect();
        let compressed =
            dg_xch_pos_common::finite_state_entropy::encode::compress(&deltas).unwrap();
        for memo_size in [112, 128] {
            let memo = vec![0; memo_size];
            let prefix = vec![0xa5; 17];
            let mut output = CountedOutput {
                inner: Cursor::new(prefix.clone()),
                seeks: 0,
            };
            output.inner.set_position(prefix.len() as u64);
            super::write_packed_chunks(
                &mut output,
                &params,
                3,
                9,
                4,
                &memo,
                &std::sync::atomic::AtomicBool::new(false),
                |chunk| {
                    Ok(if chunk == 1 {
                        super::PackedChunk {
                            count: 256,
                            deltas: deltas.clone(),
                            stubs: vec![0; 832],
                        }
                    } else {
                        super::PackedChunk {
                            count: 0,
                            deltas: Vec::new(),
                            stubs: Vec::new(),
                        }
                    })
                },
            )
            .unwrap();

            let first = (prefix.len() + 43 + memo_size + 8 + 3 * 8) as u64;
            let second = first + 20;
            let third = second + 20 + compressed.len() as u64 + 832;
            let mut expected = prefix;
            expected.extend_from_slice(b"pos2\x01");
            expected.extend_from_slice(&[42; 32]);
            expected.extend_from_slice(&[28, 2, 9, 0, 4, memo_size as u8]);
            expected.extend_from_slice(&memo);
            expected.extend_from_slice(&3u64.to_le_bytes());
            for offset in [first, second, third] {
                expected.extend_from_slice(&offset.to_le_bytes());
            }
            expected.extend_from_slice(&12u64.to_le_bytes());
            expected.extend_from_slice(&[0; 12]);
            expected.extend_from_slice(&(844 + compressed.len() as u64).to_le_bytes());
            expected.extend_from_slice(&256u32.to_le_bytes());
            expected.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            expected.extend_from_slice(&832u32.to_le_bytes());
            expected.extend_from_slice(&compressed);
            expected.extend_from_slice(&[0; 832]);
            expected.extend_from_slice(&12u64.to_le_bytes());
            expected.extend_from_slice(&[0; 12]);

            assert_eq!(output.inner.position(), expected.len() as u64);
            assert_eq!(output.inner.into_inner(), expected);
            assert_eq!(
                output.seeks, 3,
                "directory patching must use constant seeks"
            );
        }
    }

    #[test]
    fn packed_writer_rejects_invalid_layout_and_cancellation() {
        let params = dg_xch_pos2::params::ProofParams::new([42; 32].into(), 28, 2, false).unwrap();
        for (count, deltas, stubs) in [(3, 2, 10), (3, 3, 9), (0, 1, 0), (1, 1, 4), (2, 2, 7)] {
            let mut output = std::io::Cursor::new(Vec::new());
            assert!(
                super::write_packed_chunks(
                    &mut output,
                    &params,
                    1,
                    0,
                    0,
                    &[0; 112],
                    &std::sync::atomic::AtomicBool::new(false),
                    |_| Ok(super::PackedChunk {
                        count,
                        deltas: vec![0; deltas],
                        stubs: vec![0; stubs],
                    }),
                )
                .is_err()
            );
        }
        for chunks in [0, 4097] {
            let mut output = std::io::Cursor::new(Vec::new());
            let error = super::write_packed_chunks(
                &mut output,
                &params,
                chunks,
                0,
                0,
                &[0; 112],
                &std::sync::atomic::AtomicBool::new(false),
                |_| panic!("invalid chunk count must be rejected before callback"),
            )
            .unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
            assert!(output.get_ref().is_empty());
        }
        let mut output = std::io::Cursor::new(Vec::new());
        let error = super::write_packed_chunks(
            &mut output,
            &params,
            1,
            0,
            0,
            &[0; 112],
            &std::sync::atomic::AtomicBool::new(true),
            |_| panic!("cancelled writer must not request chunks"),
        )
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
        assert!(output.get_ref().is_empty());
    }

    /// The windowed writer must produce the bytes of the chunk-at-a-time
    /// writer, including an empty chunk between two occupied ones.
    #[test]
    fn parallel_chunks_match_the_serial_writer_and_reject_unsorted_input() {
        use super::PackedChunk;
        use dg_xch_pos2::params::ProofParams;
        use std::io::Cursor;
        use std::sync::atomic::{AtomicBool, Ordering};
        let params = ProofParams::new([7; 32].into(), 18, 2, false).unwrap();
        let cancelled = AtomicBool::new(false);
        let memo = [9u8; 112];
        let (span_bits, stub_bits) = (34u32, 16u32);
        let mut value = 0u64;
        let mut fragments: Vec<u64> = (0..9000u64)
            .map(|i| {
                value += 1 + (i * 2_654_435_761 % (1 << 21));
                value
            })
            .collect();
        // Leave chunk 1 empty and end in chunk 3.
        fragments.retain(|v| v >> span_bits == 0);
        let base = 2u64 << span_bits;
        fragments.extend((1..5000u64).map(|i| base + i * i * 97));
        let base = 3u64 << span_bits;
        fragments.extend((1..3000u64).map(|i| base + i * i * 211));
        assert!(fragments.is_sorted());
        let write = |fragments: &[u64]| {
            let mut output = Cursor::new(Vec::new());
            super::write_values(
                &mut output,
                &params,
                fragments.len(),
                |i| fragments[i],
                3,
                1,
                &memo,
                &cancelled,
            )
            .map(|()| output.into_inner())
        };
        let mut expected = Cursor::new(Vec::new());
        let mut position = 0;
        super::write_packed_chunks(
            &mut expected,
            &params,
            4,
            3,
            1,
            &memo,
            &cancelled,
            |chunk| {
                let start = position;
                while position < fragments.len() && fragments[position] >> span_bits == chunk {
                    position += 1;
                }
                let mut previous = chunk << span_bits;
                let mut bits = Vec::new();
                let deltas = fragments[start..position]
                    .iter()
                    .map(|&value| {
                        let delta = value - previous;
                        previous = value;
                        bits.extend((0..stub_bits).map(|bit| delta >> bit & 1 != 0));
                        (delta >> stub_bits) as u8
                    })
                    .collect();
                let stubs = bits
                    .chunks(8)
                    .map(|byte| {
                        byte.iter()
                            .enumerate()
                            .fold(0u8, |acc, (i, &bit)| acc | u8::from(bit) << i)
                    })
                    .collect();
                Ok(PackedChunk {
                    count: (position - start) as u32,
                    deltas,
                    stubs,
                })
            },
        )
        .unwrap();
        for threads in [1, 3] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();
            assert_eq!(
                pool.install(|| write(&fragments)).unwrap(),
                *expected.get_ref()
            );
        }
        fragments.swap(10, 11);
        assert!(write(&fragments).is_err());
        cancelled.store(true, Ordering::Relaxed);
        fragments.swap(10, 11);
        assert!(write(&fragments).is_err());
    }

    #[test]
    fn k28_writer_rejects_invalid_memo_before_writing() {
        let params = dg_xch_pos2::params::ProofParams::new([42; 32].into(), 28, 2, false).unwrap();
        for length in [0, 111, 113, 127, 129, 256] {
            let mut output = std::io::Cursor::new(Vec::new());
            let error = super::write_values(
                &mut output,
                &params,
                3,
                |position| position as u64,
                0,
                0,
                &vec![0; length],
                &std::sync::atomic::AtomicBool::new(false),
            )
            .unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
            assert!(output.get_ref().is_empty());
        }
    }

    use super::write_values;
    use crate::{PlotRequest, PoolBinding, create_identity, reader::PlotReader};
    use blst::min_pk::SecretKey;
    use dg_xch_pos2::params::Range;
    use std::io::Cursor;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn synthetic_k32_format_round_trips_high_fragments_and_chunk_limit() {
        let cancelled = AtomicBool::new(false);
        let request = PlotRequest {
            farmer_public_key: SecretKey::key_gen_v3(&[7; 32], &[])
                .unwrap()
                .sk_to_pk()
                .to_bytes(),
            pool: PoolBinding::Contract([8; 32]),
            k: 32,
            strength: 2,
            index: u16::MAX,
            meta_group: u8::MAX,
            testnet: false,
        };
        let (params, memo) = create_identity(&request, false).unwrap();
        let span = 1u64 << 48;
        let occupied_chunks = [0u64, 0x7fff, 0x8000, 0xffff];
        let fragments: Vec<_> = occupied_chunks
            .into_iter()
            .flat_map(|chunk| {
                (0..2048u64).map(move |position| (chunk << 48) + (span - 1) * position / 2047)
            })
            .collect();
        assert_eq!(fragments.first(), Some(&0));
        assert_eq!(fragments.last(), Some(&u64::MAX));
        let mut output = Cursor::new(Vec::new());
        write_values(
            &mut output,
            &params,
            fragments.len(),
            |index| fragments[index],
            request.index,
            request.meta_group,
            &memo,
            &cancelled,
        )
        .unwrap();
        assert!(output.get_ref().len() < 4 * 1024 * 1024);
        let mut reader = PlotReader::from_reader(&mut output, false, 8 * 1024 * 1024).unwrap();
        assert_eq!(reader.info.chunks, 65_536);
        for (position, chunk) in occupied_chunks.into_iter().enumerate() {
            let start = chunk << 48;
            let actual = reader
                .fragments_in_range(
                    Range {
                        start,
                        end: start | (span - 1),
                    },
                    &cancelled,
                )
                .unwrap();
            assert_eq!(actual, fragments[position * 2048..(position + 1) * 2048]);
        }
        assert_eq!(
            reader
                .fragments_in_range(
                    Range {
                        start: (1u64 << 63) - 1,
                        end: 1u64 << 63,
                    },
                    &cancelled,
                )
                .unwrap(),
            [(1u64 << 63) - 1, 1u64 << 63]
        );
        assert_eq!(
            reader
                .fragments_in_range(
                    Range {
                        start: u64::MAX,
                        end: u64::MAX,
                    },
                    &cancelled,
                )
                .unwrap(),
            [u64::MAX]
        );
        assert!(
            reader
                .fragments_in_range(
                    Range {
                        start: span,
                        end: 2 * span - 1,
                    },
                    &cancelled,
                )
                .unwrap()
                .is_empty()
        );
        drop(reader);
        let chunk_count_offset = 43 + memo.len();
        output.get_mut()[chunk_count_offset..chunk_count_offset + 8]
            .copy_from_slice(&65_537u64.to_le_bytes());
        assert!(PlotReader::from_reader(output, false, 8 * 1024 * 1024).is_err());
    }
}
