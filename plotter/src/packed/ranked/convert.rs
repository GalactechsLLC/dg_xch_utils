//! Standard files interleave members by region. Stage a multi-member source
//! in a single private file, linked backwards per member. Order is irrelevant
//! when collecting the bitmap, so that pass also discovers the forward order.
use super::{Alphabet, BATCH, Batch, CONVERSION_MEMORY, MapBuilder, codec, write_group};
use crate::{
    PlotInfo, PreparedGroup, group, invalid,
    packed::{codec as golomb, destination},
    reader::{GroupDirectory, PlotReader},
};
use dg_xch_pos2::compute::{allocate, check_cancelled};
use std::fs::File;
use std::io::{BufWriter, Error, Read, Result, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;

const BUFFER_BYTES: usize = 16 << 20;
const MAX_BLOCK: usize = 1 << 20;
const NONE: u64 = u64::MAX;

// Include the back link so a damaged offset cannot silently splice in
// another member's earlier blocks at the same region boundary.
fn checksum(header: &[u8], data: &[u8]) -> u32 {
    let mut hash = crc32fast::Hasher::new();
    hash.update(header);
    hash.update(data);
    hash.finalize()
}

fn visit_single(
    input: &mut File,
    dir: &group::Directory,
    info: &PlotInfo,
    cancelled: &AtomicBool,
    mut visit: impl FnMut(&[u64], usize) -> Result<()>,
) -> Result<()> {
    // Standard batches can end between the two halves of a ranked region.
    let mut values = Vec::new();
    let mut first = 0;
    let mut pending = 0;
    while first < info.chunks as usize {
        let chunks = dir.read_batch(input, info, first, CONVERSION_MEMORY, cancelled)?;
        first += chunks.len();
        for chunk in chunks {
            let slice = chunk.member(0)?;
            if slice.len() > codec::MAX_COUNT / 2 {
                return Err(invalid("standard list too large for ranked storage"));
            }
            values.try_reserve(slice.len()).map_err(Error::other)?;
            values.extend_from_slice(slice);
            pending += 1;
            if pending % 2 == 0 && (pending >= BATCH * 2 || values.len() >= 1 << 20) {
                visit(&values, pending / 2)?;
                values.clear();
                pending = 0;
            }
        }
    }
    if pending != 0 {
        visit(&values, pending / 2)?;
    }
    Ok(())
}

// Each block contains complete pairs of standard lists. The list lengths
// precede their Golomb-coded deltas, with a fresh base for every list.
struct Column {
    previous: u64,
    first: usize,
    data: Vec<u8>,
}

impl Column {
    fn new() -> Self {
        Self {
            previous: NONE,
            first: 0,
            data: Vec::new(),
        }
    }

    fn append(&mut self, k: u8, region: usize, list: &[u64]) -> Result<()> {
        if !(1..=codec::MAX_COUNT / 2).contains(&list.len()) {
            return Err(invalid("invalid standard list for ranked storage"));
        }
        let pos = self.data.len();
        self.data.extend_from_slice(&[0; 2]);
        golomb::encode(list, k, (region as u64) << (k + 6), &mut self.data)?;
        let len = u16::try_from(self.data.len() - pos - 2).map_err(Error::other)?;
        self.data[pos..pos + 2].copy_from_slice(&len.to_le_bytes());
        Ok(())
    }

    fn flush(&mut self, file: &mut (impl Write + Seek), end: usize, limit: usize) -> Result<()> {
        let offset = file.stream_position()?;
        let mut header = [0; 20];
        header[..8].copy_from_slice(&self.previous.to_le_bytes());
        header[8..12].copy_from_slice(&(self.first as u32).to_le_bytes());
        header[12..16].copy_from_slice(&(self.data.len() as u32).to_le_bytes());
        let crc = checksum(&header[..16], &self.data);
        header[16..].copy_from_slice(&crc.to_le_bytes());
        file.write_all(&header)?;
        file.write_all(&self.data)?;
        self.previous = offset;
        self.first = end;
        self.data.clear();
        if self.data.capacity() > 2 * limit {
            self.data = Vec::new();
        }
        Ok(())
    }
}

fn transpose(
    input: &mut File,
    dir: &group::Directory,
    info: &PlotInfo,
    target: &Path,
    cancelled: &AtomicBool,
) -> Result<(File, Vec<u64>)> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut file = tempfile::tempfile_in(parent)?;
    let members = usize::from(info.group_size);
    let limit = (BUFFER_BYTES / members).min(MAX_BLOCK);
    let mut columns = allocate(members)?;
    columns.resize_with(members, Column::new);
    let mut output = BufWriter::with_capacity(256 << 10, &mut file);
    let mut region = 0;
    while region < info.chunks as usize {
        let chunks = dir.read_batch(input, info, region, CONVERSION_MEMORY, cancelled)?;
        for chunk in chunks {
            let end = region + 1;
            for (id, column) in columns.iter_mut().enumerate() {
                check_cancelled(cancelled)?;
                column.append(info.k, region, chunk.member(id as u16)?)?;
                if end.is_multiple_of(2)
                    && (column.data.len() >= limit
                        || end - column.first >= 2 * BATCH
                        || end == info.chunks as usize)
                {
                    column.flush(&mut output, end, limit)?;
                }
            }
            region = end;
        }
    }
    output.flush()?;
    drop(output);
    Ok((file, columns.into_iter().map(|c| c.previous).collect()))
}

#[derive(Default)]
struct Block {
    data: Vec<u8>,
    values: Vec<u64>,
    first: usize,
    end: usize,
}

impl Block {
    fn read(
        &mut self,
        file: &mut (impl Read + Seek),
        offset: u64,
        k: u8,
        cancelled: &AtomicBool,
    ) -> Result<u64> {
        check_cancelled(cancelled)?;
        file.seek(SeekFrom::Start(offset))?;
        let mut header = [[0u8; 4]; 5];
        file.read_exact(header.as_flattened_mut())?;
        let [lo, hi, first, size, crc] = header.map(u32::from_le_bytes);
        let previous = u64::from(lo) | (u64::from(hi) << 32);
        let size = size as usize;
        self.first = first as usize;
        let chunks = 1usize << (k - 6);
        // The size check occurs after a complete pair has been appended.
        if (previous != NONE && previous >= offset)
            || !self.first.is_multiple_of(2)
            || self.first >= chunks
            || size == 0
            || size > MAX_BLOCK + 2 * (2 + u16::MAX as usize)
        {
            return Err(invalid("invalid ranked staging block"));
        }
        self.data.resize(size, 0);
        file.read_exact(&mut self.data)?;
        if checksum(&header.as_flattened()[..16], &self.data) != crc {
            return Err(invalid("ranked staging block checksum mismatch"));
        }
        self.values.clear();
        self.end = self.first;
        let mut data = self.data.as_slice();
        while !data.is_empty() {
            check_cancelled(cancelled)?;
            let (len, tail) = data
                .split_first_chunk::<2>()
                .ok_or_else(|| invalid("truncated ranked staging length"))?;
            let (list, rest) = tail
                .split_at_checked(usize::from(u16::from_le_bytes(*len)))
                .ok_or_else(|| invalid("truncated ranked staging list"))?;
            if list.is_empty() || self.end >= chunks || self.end - self.first >= 2 * BATCH {
                return Err(invalid("invalid ranked staging list"));
            }
            let base = (self.end as u64) << (k + 6);
            golomb::decode(list, k, base, &mut self.values)?;
            if self
                .values
                .last()
                .is_none_or(|v| *v >> (k + 6) != self.end as u64)
            {
                return Err(invalid("fragment outside ranked staging list"));
            }
            self.end += 1;
            data = rest;
        }
        if !self.end.is_multiple_of(2) {
            return Err(invalid("incomplete ranked staging pair"));
        }
        Ok(previous)
    }
}

/// Convert a standard group. A single member uses two source passes. Larger
/// groups use one pass and one temporary file beside the target, roughly the
/// size of the input. No temporary file contains the farming memo.
pub fn transcode_ranked(source: &Path, target: &Path, cancelled: &AtomicBool) -> Result<PlotInfo> {
    convert(source, target, crate::packed::RANKED_MAGIC, cancelled)
}

/// Convert standard groups using per-member rectangle detection. This path
/// uses up to 12 GiB of managed memory and the same group scratch as DGXT ranked.
pub fn transcode_rectangles(
    source: &Path,
    target: &Path,
    cancelled: &AtomicBool,
) -> Result<PlotInfo> {
    convert(source, target, crate::packed::RECTANGLE_MAGIC, cancelled)
}

/// Store an existing standard group as DGXP v1 with weighted suffixes.
/// Detection and staging use the same limits as DGXT rectangles.
pub fn transcode_layered(source: &Path, target: &Path, cancelled: &AtomicBool) -> Result<PlotInfo> {
    convert(source, target, crate::packed::LAYERED_MAGIC, cancelled)
}

fn convert(
    source: &Path,
    target: &Path,
    magic: &[u8; 5],
    cancelled: &AtomicBool,
) -> Result<PlotInfo> {
    check_cancelled(cancelled)?;
    let rectangular = magic != crate::packed::RANKED_MAGIC;
    let layered = magic == crate::packed::LAYERED_MAGIC;
    let meta = crate::read_metadata(source)?;
    let info = meta.info;
    if info.group_id.is_none() || info.is_packed() || !destination(target) {
        return Err(invalid(
            "ranked conversion requires .gplot input and .dgplot output",
        ));
    }
    let reader = PlotReader::open(source, false, CONVERSION_MEMORY)?;
    if reader.info != info {
        return Err(invalid("source changed before ranked conversion"));
    }
    let job = PreparedGroup {
        params: reader.params().clone(),
        memo: meta.memo,
    };
    let (mut input, GroupDirectory::Standard(dir)) = reader.into_group()? else {
        return Err(invalid("expected standard group"));
    };
    job.publish(target, cancelled, |first, file, memo| {
        let mut scratch = if info.group_size > 1 {
            Some(transpose(&mut input, &dir, &info, target, cancelled)?)
        } else {
            None
        };
        write_group(
            file,
            magic,
            super::Header {
                first: &first,
                meta_group: info.meta_group,
                group_size: info.group_size,
                memo,
            },
            cancelled,
            |out, i, params| {
                let codec = codec::Fields::new(params.clone())?;
                let builder = (!rectangular)
                    .then(|| MapBuilder::new(info.k))
                    .transpose()?;
                let capacity = (1usize << info.k) + (1usize << (info.k - 2));
                let mut full = if rectangular {
                    allocate(capacity)?
                } else {
                    Vec::new()
                };
                let mut add = |values: &[u64]| -> Result<()> {
                    if let Some(builder) = &builder {
                        return builder.mark(&codec, values, cancelled);
                    }
                    if full.len() + values.len() > capacity {
                        return Err(invalid("rectangle conversion exceeds member limit"));
                    }
                    full.extend_from_slice(values);
                    Ok(())
                };
                let mut order = Vec::new();
                let mut block = Block::default();
                if let Some((file, tails)) = &mut scratch {
                    let mut offset = tails[usize::from(i)];
                    let mut end = info.chunks as usize;
                    while offset != NONE {
                        if !rectangular {
                            order.try_reserve(1).map_err(Error::other)?;
                            order.push(offset);
                        }
                        offset = block.read(file, offset, info.k, cancelled)?;
                        if block.end != end {
                            return Err(invalid("discontinuous ranked staging blocks"));
                        }
                        if rectangular {
                            block.values.reverse();
                        }
                        add(&block.values)?;
                        end = block.first;
                    }
                    if end != 0 {
                        return Err(invalid("incomplete ranked staging blocks"));
                    }
                } else {
                    visit_single(&mut input, &dir, &info, cancelled, |values, _| add(values))?;
                }
                let Some(builder) = builder else {
                    // A linked column was traversed tail first. Reversing
                    // the assembled stream restores all original boundaries.
                    if scratch.is_some() {
                        full.reverse();
                    }
                    let counts = [1usize << info.k, 0, 0, full.len()];
                    let plot = dg_xch_pos2::compact::CompactPlot::from_sorted_fragments(
                        params.clone(),
                        full,
                        counts,
                        cancelled,
                    )?;
                    let (table, member) = super::RectangleTable::split(
                        plot,
                        (12 << 30) - CONVERSION_MEMORY,
                        layered,
                        cancelled,
                    )?;
                    return if layered {
                        super::write_layered_member(
                            out,
                            params,
                            super::LayeredMember::Compact {
                                table,
                                plot: member,
                            },
                            cancelled,
                        )
                    } else {
                        super::write_member(
                            out,
                            params,
                            super::RankedMember::Compact(member),
                            Some(table),
                            cancelled,
                        )
                    };
                };
                let map = builder.finish(cancelled)?;
                let dict = Alphabet {
                    bundled: false,
                    codec: &codec,
                    map: &map,
                };
                out.write_all(&map)?;
                let mut batch = Batch::new(info.k, false);
                if let Some((file, _)) = &mut scratch {
                    for offset in order.into_iter().rev() {
                        block.read(file, offset, info.k, cancelled)?;
                        if block.first != batch.next * 2 {
                            return Err(invalid("out-of-order ranked staging block"));
                        }
                        let n = (block.end - block.first) / 2;
                        batch.append(out, &block.values, n, Some(dict), None, cancelled)?;
                    }
                } else {
                    visit_single(&mut input, &dir, &info, cancelled, |values, n| {
                        batch.append(out, values, n, Some(dict), None, cancelled)
                    })?;
                }
                batch.directory.finish(out, info.k, &map, cancelled)
            },
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, ErrorKind};

    static RUN: AtomicBool = AtomicBool::new(false);

    fn list(region: usize, member: usize) -> [u64; 3] {
        let base = (region as u64) << 24;
        [base, base + 1 + member as u64, base + (1 << 24) - 1]
    }

    #[test]
    fn staging_links_recover_interleaved_members_with_different_block_sizes() {
        let mut file = Cursor::new(Vec::new());
        let mut columns = [Column::new(), Column::new()];
        for region in 0..6 {
            for (member, column) in columns.iter_mut().enumerate() {
                column.append(18, region, &list(region, member)).unwrap();
                let end = region + 1;
                if end == 6 || end.is_multiple_of(2 + member * 2) {
                    column.flush(&mut file, end, MAX_BLOCK).unwrap();
                }
            }
        }
        let mut block = Block::default();
        for (member, column) in columns.into_iter().enumerate() {
            let mut offset = column.previous;
            let mut order = Vec::new();
            let mut end = 6;
            while offset != NONE {
                order.push(offset);
                offset = block.read(&mut file, offset, 18, &RUN).unwrap();
                assert_eq!(block.end, end);
                end = block.first;
            }
            assert_eq!(end, 0);
            assert_eq!(order.len(), 3 - member);
            let mut values = Vec::new();
            for offset in order.into_iter().rev() {
                block.read(&mut file, offset, 18, &RUN).unwrap();
                values.extend_from_slice(&block.values);
            }
            let expected: Vec<_> = (0..6).flat_map(|i| list(i, member)).collect();
            assert_eq!(values, expected);
        }
    }

    #[test]
    fn staging_rejects_incomplete_corrupt_or_cancelled_blocks() {
        let mut file = Cursor::new(Vec::new());
        let mut column = Column::new();
        assert!(column.append(18, 0, &[]).is_err());
        assert!(column.append(18, 0, &[1; 4097]).is_err());
        column.append(18, 0, &list(0, 0)).unwrap();
        column.append(18, 1, &list(1, 0)).unwrap();
        column.flush(&mut file, 2, MAX_BLOCK).unwrap();
        let mut block = Block::default();
        let err = block
            .read(&mut file, 0, 18, &AtomicBool::new(true))
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::Interrupted);
        for (start, bytes) in [(0, 0u32), (8, 1), (12, u32::MAX)] {
            let mut bad = file.clone();
            bad.get_mut()[start..start + 4].copy_from_slice(&bytes.to_le_bytes());
            assert!(block.read(&mut bad, 0, 18, &RUN).is_err());
        }
        *file.get_mut().last_mut().unwrap() ^= 1;
        assert!(block.read(&mut file, 0, 18, &RUN).is_err());
        file.get_mut().pop();
        assert_eq!(
            block.read(&mut file, 0, 18, &RUN).unwrap_err().kind(),
            ErrorKind::UnexpectedEof
        );
    }
}
