//! One independently decodable run per 256 consecutive pages. All run streams
//! precede the fixed-size table of (payload bytes, stream bytes). Opening a
//! large group only requires the table. Smaller directories can stay in RAM.
use super::{
    model::{LISTS, MAX, MODEL},
    page::{self, LIMIT, Token},
    range::{Decoder, Encoder},
};
use crate::{
    PlotInfo,
    group::{GroupChunk, HEADER_BYTES},
    invalid, read_u64,
};
use dg_xch_pos2::compute::{allocate, check_cancelled};
use rayon::prelude::*;
use std::io::{BufReader, Error, Read, Result, Seek, SeekFrom, Write};
use std::sync::atomic::AtomicBool;
use tempfile::{SpooledTempFile, spooled_tempfile};

const RUN: usize = 256;
const TRAILER: u64 = 6;
const STRIDE: usize = 128;
const MIN_BYTES: usize = 4;
// At most three normalization bytes per symbol, two symbols per page.
const MAX_BYTES: usize = MIN_BYTES + 6 * RUN;
const _: () = assert!(MAX_BYTES <= u16::MAX as usize);

pub(crate) fn valid_index(pages: u64, bytes: u64) -> bool {
    let runs = pages / RUN as u64;
    pages != 0
        && pages.is_multiple_of(RUN as u64)
        && (runs * (TRAILER + MIN_BYTES as u64)..=runs * (TRAILER + MAX_BYTES as u64))
            .contains(&bytes)
}

pub(super) struct Writer {
    coder: Encoder,
    streams: SpooledTempFile,
    table: SpooledTempFile,
    size: u32,
    used: usize,
}

impl Default for Writer {
    fn default() -> Self {
        // Keep typical outputs in memory. Very large groups use anonymous
        // temporary files, removed on cancellation or any early return.
        Self {
            coder: Encoder::default(),
            streams: spooled_tempfile(32 << 20),
            table: spooled_tempfile(4 << 20),
            size: 0,
            used: 0,
        }
    }
}

impl Writer {
    pub(super) fn push(&mut self, k: u8, token: Token) -> Result<()> {
        if self.used == 0 {
            self.coder.start_directory();
        }
        let shape = MODEL.page(k, token.count);
        self.size += shape.bytes as u32;
        self.coder.put(&MODEL.counts, token.count.min(MAX + 1));
        if token.count > MAX {
            self.coder.uniform((token.count - 1) as u16, 1 << 16);
        } else {
            self.coder.uniform(token.prefix, shape.radix);
        }
        self.used += 1;
        if self.used == RUN {
            let bytes = self.coder.finish_directory();
            if bytes.len() > MAX_BYTES {
                return Err(invalid("oversized indexed run"));
            }
            self.streams.write_all(bytes)?;
            self.table.write_all(&self.size.to_le_bytes())?;
            self.table.write_all(&(bytes.len() as u16).to_le_bytes())?;
            self.used = 0;
            self.size = 0;
        }
        Ok(())
    }

    pub(super) fn finish(mut self, output: &mut impl Write, cancelled: &AtomicBool) -> Result<()> {
        if self.used != 0 {
            return Err(invalid("incomplete indexed directory"));
        }
        let mut buf = [0u8; 32768];
        for part in [&mut self.streams, &mut self.table] {
            part.rewind()?;
            loop {
                check_cancelled(cancelled)?;
                let n = part.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                output.write_all(&buf[..n])?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Default)]
struct Entry {
    offset: u64,
    token: Token,
    bytes: usize,
}

/// Eight bytes per page in RAM. Relative offsets fit even if every page
/// in this run uses the raw escape, and count - 1 fits at the 65,536 limit.
#[derive(Clone, Copy, Default)]
struct PageOffset {
    bytes_before: u32,
    count_minus_one: u16,
    prefix: u16,
}

fn expand(k: u8, positions: &[Position], streams: &[u8]) -> Result<Vec<PageOffset>> {
    let len = (positions.len() - 1) * RUN;
    let mut pages = allocate(len)?;
    pages.resize(len, PageOffset::default());
    pages
        .par_chunks_exact_mut(RUN)
        .zip(positions.par_windows(2))
        .try_for_each(|(chunk, pair)| -> Result<()> {
            let (start, end) = (pair[0], pair[1]);
            let mut entries = [Entry::default(); RUN];
            decode_run(
                k,
                &streams[start.stream as usize..end.stream as usize],
                start.payload,
                end.payload,
                &mut entries,
            )?;
            for (page, entry) in chunk.iter_mut().zip(entries) {
                *page = PageOffset {
                    bytes_before: (entry.offset - start.payload) as u32,
                    count_minus_one: (entry.token.count - 1) as u16,
                    prefix: entry.token.prefix,
                };
            }
            Ok(())
        })?;
    Ok(pages)
}

fn decode_run(k: u8, stream: &[u8], start: u64, end: u64, entries: &mut [Entry]) -> Result<()> {
    let model = &*MODEL;
    let mut decoder = Decoder::directory(stream)?;
    let mut offset = start;
    for entry in entries {
        let symbol = decoder.page_count(model);
        let token = if symbol > MAX {
            let count = usize::from(decoder.uniform(1 << 16)) + 1;
            if !(MAX + 1..=LIMIT).contains(&count) {
                return Err(invalid("invalid indexed count escape"));
            }
            Token { count, prefix: 0 }
        } else {
            if symbol < LISTS {
                return Err(invalid("indexed page too sparse"));
            }
            Token {
                count: symbol,
                prefix: decoder.uniform(model.page(k, symbol).radix),
            }
        };
        let bytes = model.page(k, token.count).bytes;
        *entry = Entry {
            offset,
            token,
            bytes,
        };
        offset += bytes as u64;
    }
    if offset != end {
        return Err(invalid("indexed page sizes do not cover run"));
    }
    decoder.finish_directory()
}

#[derive(Clone, Copy)]
struct Position {
    payload: u64,
    stream: u64,
}

impl Position {
    fn next(self, row: [u8; TRAILER as usize], k: u8) -> Result<Self> {
        let size = u32::from_le_bytes([row[0], row[1], row[2], row[3]]) as usize;
        let len = usize::from(u16::from_le_bytes([row[4], row[5]]));
        let smallest = RUN * MODEL.page(k, LISTS).bytes;
        let largest = RUN * MODEL.page(k, LIMIT).bytes;
        if !(smallest..=largest).contains(&size) || !(MIN_BYTES..=MAX_BYTES).contains(&len) {
            return Err(invalid("invalid indexed run length"));
        }
        Ok(Self {
            payload: self.payload + size as u64,
            stream: self.stream + len as u64,
        })
    }
}

pub(crate) struct Directory {
    positions: Vec<Position>,
    stride: usize,
    runs: usize,
    streams: Vec<u8>,
    pages: Vec<PageOffset>,
    cached: Option<usize>,
    entries: Vec<Entry>,
    resident: u64,
}

/// Lists in standard group order. The values are relative to their region,
/// with the member number in the high bits for the standard writer.
pub(super) struct RestoredPage {
    pub values: Vec<u64>,
    pub bounds: [usize; LISTS + 1],
}

impl Directory {
    pub(crate) fn load(
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        budget: u64,
        single_challenge: bool,
    ) -> Result<Self> {
        let pages = info.chunks * u64::from(info.group_size);
        let runs = pages / RUN as u64;
        input.seek(SeekFrom::Start(42))?;
        let index_offset = read_u64(input)?;
        let index_bytes = info
            .file_bytes
            .checked_sub(index_offset)
            .filter(|&size| valid_index(pages, size))
            .ok_or_else(|| invalid("invalid indexed directory length"))?;
        let payload_start = HEADER_BYTES + if info.portable { 112 } else { 128 };
        let smallest = pages * MODEL.page(info.k, LISTS).bytes as u64;
        let largest = pages * MODEL.page(info.k, LIMIT).bytes as u64;
        if !(payload_start + smallest..=payload_start + largest).contains(&index_offset) {
            return Err(invalid("invalid indexed payload length"));
        }
        let stream_bytes = index_bytes - runs * TRAILER;
        // With a constrained reader, sample the fixed table. Even a k28
        // group with all 65,535 members then needs only 8 MiB of positions.
        let stride = if (runs + 1) * size_of::<Position>() as u64 > budget / 4 {
            STRIDE
        } else {
            1
        };
        let locations = runs.div_ceil(stride as u64) + 1;
        let mut resident =
            locations * size_of::<Position>() as u64 + (RUN * size_of::<Entry>()) as u64;
        if resident + 65536 > budget {
            return Err(invalid("indexed directory exceeds memory budget"));
        }
        let mut positions = allocate(usize::try_from(locations).map_err(Error::other)?)?;
        let mut position = Position {
            payload: payload_start,
            stream: 0,
        };
        // Validate all fixed-size rows and both totals before reserving RAM
        // for the much larger variable-length streams.
        input.seek(SeekFrom::Start(index_offset + stream_bytes))?;
        let runs = usize::try_from(runs).map_err(Error::other)?;
        {
            let mut table = BufReader::new(&mut *input);
            for run in 0..runs {
                if run.is_multiple_of(stride) {
                    positions.push(position);
                }
                let mut row = [0u8; TRAILER as usize];
                table.read_exact(&mut row)?;
                position = position.next(row, info.k)?;
                if position.payload > index_offset || position.stream > stream_bytes {
                    return Err(invalid("indexed run exceeds file bounds"));
                }
            }
        }
        if position.payload != index_offset || position.stream != stream_bytes {
            return Err(invalid("indexed directory does not cover file"));
        }
        positions.push(position);
        let mut streams = Vec::new();
        // Leave room for the actual page and its decoded lists.
        if !single_challenge && stride == 1 && resident + stream_bytes + 1024 * 1024 <= budget {
            let len = usize::try_from(stream_bytes).map_err(Error::other)?;
            streams = allocate(len)?;
            streams.resize(len, 0);
            input.seek(SeekFrom::Start(index_offset))?;
            input.read_exact(&mut streams)?;
            resident += stream_bytes;
        }
        // Keep the expanded index no larger than a standard k28 reader's
        // offsets. The peak budget includes both copies during expansion.
        let expanded_bytes = pages * size_of::<PageOffset>() as u64;
        let pages = if !streams.is_empty()
            && expanded_bytes <= 32 << 20
            && resident + expanded_bytes + (1 << 20) <= budget
        {
            let expanded = expand(info.k, &positions, &streams)?;
            streams = Vec::new();
            resident = resident - stream_bytes + expanded_bytes;
            expanded
        } else {
            Vec::new()
        };
        let mut entries = allocate(RUN)?;
        entries.resize(RUN, Entry::default());
        Ok(Self {
            positions,
            stride,
            runs,
            streams,
            pages,
            cached: None,
            entries,
            resident,
        })
    }

    fn entry(&mut self, input: &mut (impl Read + Seek), k: u8, page: u64) -> Result<Entry> {
        let run = usize::try_from(page / RUN as u64).map_err(Error::other)?;
        if !self.pages.is_empty() {
            let pos = self
                .pages
                .get(usize::try_from(page).map_err(Error::other)?)
                .ok_or_else(|| invalid("indexed page out of range"))?;
            let token = Token {
                count: usize::from(pos.count_minus_one) + 1,
                prefix: pos.prefix,
            };
            return Ok(Entry {
                offset: self.positions[run].payload + u64::from(pos.bytes_before),
                token,
                bytes: MODEL.page(k, token.count).bytes,
            });
        }
        if self.cached != Some(run) {
            let &[mut start, mut end] = self
                .positions
                .get(run / self.stride..)
                .and_then(|tail| tail.first_chunk::<2>())
                .ok_or_else(|| invalid("indexed page out of range"))?;
            if self.stride > 1 {
                if run >= self.runs {
                    return Err(invalid("indexed page out of range"));
                }
                let last = self.positions[self.positions.len() - 1];
                let first = run / self.stride * self.stride;
                input.seek(SeekFrom::Start(
                    last.payload + last.stream + first as u64 * TRAILER,
                ))?;
                let mut rows = [[0u8; TRAILER as usize]; STRIDE];
                let n = self.stride.min(self.runs - first);
                input.read_exact(rows[..n].as_flattened_mut())?;
                let mut position = start;
                let limit = end;
                for (i, &row) in rows[..n].iter().enumerate() {
                    let next = position.next(row, k)?;
                    if first + i == run {
                        start = position;
                        end = next;
                    }
                    position = next;
                }
                if position.payload != limit.payload || position.stream != limit.stream {
                    return Err(invalid("changed indexed run table"));
                }
            }
            let mut buf = [0; MAX_BYTES];
            let stream = if self.streams.is_empty() {
                let bytes = &mut buf[..(end.stream - start.stream) as usize];
                let index = self.positions[self.positions.len() - 1].payload;
                input.seek(SeekFrom::Start(index + start.stream))?;
                input.read_exact(bytes)?;
                bytes
            } else {
                &self.streams[start.stream as usize..end.stream as usize]
            };
            // A failed decode must never make a partial run observable.
            self.cached = None;
            decode_run(k, stream, start.payload, end.payload, &mut self.entries)?;
            self.cached = Some(run);
        }
        Ok(self.entries[(page % RUN as u64) as usize])
    }

    /// Read every page exactly once during restoration. A page may contain
    /// multiple regions, or a region may span many pages.
    pub(super) fn restore_pages(
        &mut self,
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        first: u64,
        cancelled: &AtomicBool,
    ) -> Result<Vec<RestoredPage>> {
        check_cancelled(cancelled)?;
        let group = u64::from(info.group_size);
        let limit = (info.chunks * group).min(first + 512);
        let mut entries = Vec::with_capacity(512);
        let mut size = 0;
        let mut count = 0;
        for page in first..limit {
            let entry = self.entry(input, info.k, page)?;
            if entries
                .first()
                .is_some_and(|start: &Entry| start.offset + size as u64 != entry.offset)
            {
                return Err(invalid("indexed page offsets changed"));
            }
            size += entry.bytes;
            count += entry.token.count;
            entries.push(entry);
            if size >= 4 << 20 || count >= 1 << 20 {
                break;
            }
        }
        let origin = entries
            .first()
            .ok_or_else(|| invalid("indexed page batch is empty"))?
            .offset;
        let mut bytes = allocate(size)?;
        bytes.resize(size, 0);
        input.seek(SeekFrom::Start(origin))?;
        input.read_exact(&mut bytes)?;
        entries
            .into_par_iter()
            .enumerate()
            .map(|(i, entry)| {
                check_cancelled(cancelled)?;
                let pos = (entry.offset - origin) as usize;
                let lists = page::split(info.k, entry.token, &bytes[pos..pos + entry.bytes])?;
                let mut values = allocate(entry.token.count)?;
                let mut bounds = [0; LISTS + 1];
                for (j, list) in lists.into_iter().enumerate() {
                    let member = ((first + i as u64) * LISTS as u64 + j as u64) % group;
                    list.decode(info.k, member << (info.k + 6), &mut values)?;
                    bounds[j + 1] = values.len();
                }
                Ok(RestoredPage { values, bounds })
            })
            .collect()
    }

    pub(crate) fn read_chunk(
        &mut self,
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        region: usize,
        member: Option<u16>,
        budget: u64,
    ) -> Result<Option<GroupChunk>> {
        let group = u64::from(info.group_size);
        if region as u64 >= info.chunks * LISTS as u64
            || member.is_some_and(|i| i >= info.group_size)
        {
            return Err(invalid("indexed region or member out of bounds"));
        }
        let count = if member.is_none() { group } else { 1 };
        let first = region as u64 * group + u64::from(member.unwrap_or(0));
        self.read_lists(input, info, first, count, budget)
    }

    /// For a single member the consecutive lists in a page form a
    /// continuous range. Decode all requested lists after a single read.
    pub(crate) fn read_regions(
        &mut self,
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        first: u64,
        last: u64,
        budget: u64,
    ) -> Result<Vec<u64>> {
        if info.group_size != 1
            || last < first
            || last >= info.chunks * LISTS as u64
            || first / LISTS as u64 != last / LISTS as u64
        {
            return Err(invalid("invalid indexed page span"));
        }
        self.read_lists(input, info, first, last - first + 1, budget)?
            .map(|chunk| chunk.fragments)
            .ok_or_else(|| invalid("indexed page exceeds memory budget"))
    }

    fn read_lists(
        &mut self,
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        first: u64,
        count: u64,
        budget: u64,
    ) -> Result<Option<GroupChunk>> {
        let end = first + count;
        let pages = first / LISTS as u64..end.div_ceil(LISTS as u64);
        let num = pages.end - pages.start;
        let fixed = self.resident
            + num * size_of::<Entry>() as u64
            + (count + 1) * size_of::<usize>() as u64;
        if fixed > budget {
            return Ok(None);
        }
        let single;
        let mut multiple;
        let entries = if num == 1 {
            single = self.entry(input, info.k, pages.start)?;
            std::slice::from_ref(&single)
        } else {
            multiple = allocate(num as usize)?;
            for id in pages.clone() {
                multiple.push(self.entry(input, info.k, id)?);
            }
            &multiple[..]
        };
        let size = entries.iter().map(|e| e.bytes as u64).sum::<u64>();
        let records = entries
            .iter()
            .map(|e| e.token.count as u64)
            .sum::<u64>()
            .min(count * 4096);
        if fixed + size + records * 8 > budget {
            return Ok(None);
        }
        let mut data = allocate(size as usize)?;
        data.resize(size as usize, 0);
        input.seek(SeekFrom::Start(entries[0].offset))?;
        input.read_exact(&mut data)?;
        let mut chunk = GroupChunk {
            fragments: allocate(records as usize)?,
            bounds: allocate(count as usize + 1)?,
        };
        chunk.bounds.push(0);
        let group = u64::from(info.group_size);
        let mut base = (first / group) << (info.k + 6);
        let mut tail = &data[..];
        for (id, entry) in pages.zip(entries) {
            let (bytes, rest) = tail.split_at(entry.bytes);
            tail = rest;
            let lists = page::split(info.k, entry.token, bytes)?;
            let offset = id * LISTS as u64;
            let lo = first.saturating_sub(offset) as usize;
            let hi = (end - offset).min(LISTS as u64) as usize;
            for list in &lists[lo..hi] {
                list.decode(info.k, base, &mut chunk.fragments)?;
                chunk.bounds.push(chunk.fragments.len());
                if group == 1 {
                    base += 1u64 << (info.k + 6);
                }
            }
        }
        Ok(Some(chunk))
    }
}

#[cfg(test)]
mod tests {
    use super::super::page::PageEncoder;
    use super::*;
    use crate::SignatureProfile;

    #[test]
    fn spills_and_restores_full_count_escapes() {
        let mut writer = Writer {
            streams: spooled_tempfile(0),
            table: spooled_tempfile(0),
            ..Writer::default()
        };
        let mut expected = Vec::new();
        let mut size = 0;
        for i in 0..RUN {
            let count = [LISTS, MAX, MAX + 1, LIMIT, 1024][i % 5];
            let shape = MODEL.page(28, count);
            let token = Token {
                count,
                prefix: (shape.radix - 1) as u16,
            };
            expected.push(token);
            size += shape.bytes as u64;
            writer.push(28, token).unwrap();
        }
        assert!(writer.streams.is_rolled() && writer.table.is_rolled());
        let mut data = Vec::new();
        writer.finish(&mut data, &AtomicBool::new(false)).unwrap();
        let stream = &data[..data.len() - TRAILER as usize];
        let mut entries = [Entry::default(); RUN];
        decode_run(28, stream, 0, size, &mut entries).unwrap();
        assert!(entries.iter().map(|e| e.token).eq(expected));
        assert!(decode_run(28, stream, 0, size + 1, &mut entries).is_err());
        assert!(decode_run(28, &stream[..stream.len() - 1], 0, size, &mut entries).is_err());
    }

    fn plot_info(members: u16) -> PlotInfo {
        PlotInfo {
            signature_profile: SignatureProfile::Bls12381Aug,
            group_id: Some([0; 32]),
            group_size: members,
            k: 18,
            strength: 2,
            index: 0,
            meta_group: 0,
            portable: true,
            chunks: 256,
            plot_id: [0; 32],
            file_bytes: 0,
        }
    }

    #[test]
    fn checks_payload_bounds_and_reads_trailer_before_streams() {
        let mut info = plot_info(1);
        let start = HEADER_BYTES + 112;
        let min = start + info.chunks * MODEL.page(info.k, LISTS).bytes as u64;
        let max = start + info.chunks * MODEL.page(info.k, LIMIT).bytes as u64;
        // The file was truncated after inspection. The first attempted read
        // beyond the header must be the fixed table, even on a roomy budget.
        let mut file = std::io::Cursor::new([0u8; 50]);
        for offset in [min - 1, max + 1, min, max] {
            file.get_mut()[42..].copy_from_slice(&offset.to_le_bytes());
            info.file_bytes = offset + MAX_BYTES as u64 + TRAILER;
            let Err(error) = Directory::load(&mut file, &info, 2 << 20, false) else {
                panic!("accepted truncated indexed directory");
            };
            if (min..=max).contains(&offset) {
                assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
                assert_eq!(file.position(), offset + MAX_BYTES as u64);
            } else {
                assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
                assert_eq!(file.position(), 50);
            }
        }
    }

    #[test]
    fn sparse_directory_last_run_and_changed_table() {
        let members = 16385u16;
        let mut info = plot_info(members);
        let k = info.k;
        let pages = info.chunks * u64::from(members);
        let runs = pages / RUN as u64;
        let mut bytes = Vec::new();
        let token = PageEncoder::default()
            .encode(k, [&[9u64][..]; LISTS], &mut bytes)
            .unwrap();
        let mut writer = Writer::default();
        for _ in 0..RUN {
            writer.push(k, token).unwrap();
        }
        let mut data = Vec::new();
        writer.finish(&mut data, &AtomicBool::new(false)).unwrap();
        let (stream, table) = data.split_at(data.len() - TRAILER as usize);
        let offset = HEADER_BYTES + 112 + pages * bytes.len() as u64;
        info.file_bytes = offset + runs * data.len() as u64;
        // Only materialize the final page, its run, and the fixed trailer.
        let mut file = tempfile::tempfile().unwrap();
        file.seek(SeekFrom::Start(42)).unwrap();
        file.write_all(&offset.to_le_bytes()).unwrap();
        file.seek(SeekFrom::Start(offset - bytes.len() as u64))
            .unwrap();
        file.write_all(&bytes).unwrap();
        file.seek(SeekFrom::Start(offset + (runs - 1) * stream.len() as u64))
            .unwrap();
        file.write_all(stream).unwrap();
        file.write_all(&table.repeat(runs as usize)).unwrap();
        let mut dir = Directory::load(&mut file, &info, 1 << 20, false).unwrap();
        assert_eq!(dir.stride, STRIDE);
        let last = info.chunks * LISTS as u64 - 1;
        let chunk = dir
            .read_chunk(&mut file, &info, last as usize, Some(members - 1), 1 << 20)
            .unwrap()
            .unwrap();
        assert_eq!(chunk.fragments, vec![(last << (k + 6)) + 9]);
        // Keep the row individually valid but change the sampled total.
        let size = u32::from_le_bytes(table[..4].try_into().unwrap());
        file.seek(SeekFrom::End(-(TRAILER as i64))).unwrap();
        file.write_all(&(size + 1).to_le_bytes()).unwrap();
        dir.cached = None;
        let Err(error) = dir.entry(&mut file, k, pages - 1) else {
            panic!("accepted changed indexed run table");
        };
        assert_eq!(error.to_string(), "changed indexed run table");
    }
}
