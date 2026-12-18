//! A V4 member begins with a bitmap, V5 with endpoints and a raw or coded
//! bitmap. Region bodies are followed
//! by count/length streams and a six-byte row for each run of 256 regions.
//! A CRC covers the bitmap and fixed table, whose integrity affects unrelated
//! challenges. The final group trailer stores one absolute end per member.
//! A V5 run can code each region's terminal byte jointly with its length.
//! The high bit of the stream length marks this mode, consistently across
//! the member. Old V5 runs and V4 use the unchanged byte-aligned format.
use super::codec::{self, Alphabet, MAX_COUNT};
use super::rectangles;
use crate::packed::{
    RANKED_BITS,
    indexed::{
        model::{MAX, MODEL, Row},
        range::{Decoder, Encoder},
    },
};
use crate::{PlotInfo, group::HEADER_BYTES, invalid, read_u64};
use dg_xch_pos2::{
    ProofParams,
    compute::{allocate, check_cancelled},
    constants::NUM_CHALLENGE_SETS,
};
use rayon::prelude::*;
use std::io::{Read, Result, Seek, SeekFrom, Write};
use std::sync::{LazyLock, atomic::AtomicBool};

pub(super) const RUN: usize = 256;
const ROW: usize = 6;
const CHECKSUM: u64 = 4;
const MAX_BODY: usize = 8 * MAX_COUNT;
const MAX_STREAM: usize = 4 + RUN * 8;
const JOINT: u16 = 1 << 15;
const _: () = assert!(MAX_STREAM < JOINT as usize);
const WORK: u64 = 1 << 19;
static COUNTS: LazyLock<Row> = LazyLock::new(|| Row::poisson(128));
static RESIDUAL_COUNTS: LazyLock<Row> = LazyLock::new(|| Row::poisson(122));
static LENGTHS: LazyLock<Row> = LazyLock::new(|| Row::new(&[1, 5, 80, 165, 36, 2, 1]));

// An aligned terminal byte has s trailing zero bits. Its other bits apart
// from the first one are nearly uniform. Model the byte length relative to
// the prediction in half-bit units, conditioned on s. These fixed masses
// and centers were fitted to k28 strength-2 residuals. They cost no bytes
// per member. The integer curve is round(100000 * exp(-i² / 72)), so the
// wire format never depends on floating point or a runtime training file.
static TERMINALS: LazyLock<[Row; 8]> = LazyLock::new(|| {
    const MASS: [u64; 9] = [35, 80, 103, 114, 119, 122, 123, 124, 180];
    const CENTER: [i32; 9] = [-18, -17, -16, -14, -12, -11, -9, -7, -6];
    const CURVE: [u64; 30] = [
        100000, 98621, 94596, 88250, 80074, 70665, 60653, 50634, 41111, 32465, 24935, 18627, 13534,
        9563, 6573, 4394, 2857, 1806, 1111, 665, 387, 219, 120, 64, 34, 17, 8, 4, 2, 1,
    ];
    std::array::from_fn(|phase| {
        let mut weights = [0; 7 * 256];
        for (symbol, w) in weights.iter_mut().enumerate() {
            let s = (symbol as u8).trailing_zeros() as usize;
            let delta = (symbol >> 8) as i32 - 3;
            let distance = (2 * (8 * delta - phase as i32)).abs_diff(CENTER[s]);
            let density = CURVE.get(distance as usize).copied().unwrap_or(0);
            *w = (MASS[s] * density) << s.min(7);
        }
        Row::new(&weights)
    })
});

fn runs(k: u8) -> usize {
    (1usize << (k - RANKED_BITS)) / RUN
}
fn size_range(k: u8, rectangular: bool) -> (u64, u64) {
    let fixed = codec::bitmap_len(k) as u64 + CHECKSUM;
    let n = runs(k) as u64;
    (
        fixed + n * (ROW + 4 + RUN) as u64 + if rectangular { 36 } else { 0 }
            - if rectangular {
                codec::bitmap_len(k) as u64 / 2
            } else {
                0
            },
        fixed
            + n * (ROW + MAX_STREAM + RUN * MAX_BODY) as u64
            + if rectangular {
                8 + (1u64 << (k - 2))
            } else {
                0
            },
    )
}

pub(crate) fn valid_index(
    k: u8,
    group_size: u16,
    payload: u64,
    index_bytes: u64,
    rectangular: bool,
) -> bool {
    if !(18..=28).contains(&k) || group_size == 0 {
        return false;
    }
    let (lo, hi) = size_range(k, rectangular);
    let count = u64::from(group_size);
    index_bytes == count * 8 && (count * lo..=count * hi).contains(&payload)
}

// A list spans twice as many addresses as a v3 list. At typical occupancy
// the rank saves about 1.55 bits per value. A wrong estimate only changes
// the length code. Both tails have a literal escape.
fn estimate_bits(k: u8, n: usize) -> usize {
    let shape = MODEL.list(k, n);
    let delta = (71 * n + 64) / 128;
    8 * shape.bytes + shape.radix.ilog2() as usize + 8 - delta
}

#[derive(Default)]
pub(super) struct Writer {
    pub(super) joint: bool,
    code: Encoder,
    streams: Vec<u8>,
    table: Vec<u8>,
    bytes: u32,
    count: usize,
}
impl Writer {
    pub fn new(joint: bool) -> Self {
        Self {
            joint,
            ..Self::default()
        }
    }

    pub fn push(&mut self, k: u8, n: usize, stored: usize, terminal: Option<u8>) -> Result<()> {
        let len = stored + usize::from(terminal.is_some());
        if stored == 0
            || (self.joint && n <= MAX) != terminal.is_some()
            || !codec::valid_region(n, len)
        {
            return Err(invalid("invalid ranked descriptor"));
        }
        if self.count.is_multiple_of(RUN) {
            self.code.start_directory();
        }
        let counts = if self.joint {
            &RESIDUAL_COUNTS
        } else {
            &COUNTS
        };
        self.code.put(counts, n.min(MAX + 1));
        if n > MAX {
            self.code.uniform((n - 1) as u16, MAX_COUNT as u32);
        } else {
            let bits = estimate_bits(k, n);
            let symbol = (len as i32 - (bits / 8) as i32 + 3).clamp(0, 6) as usize;
            if let Some(byte) = terminal {
                self.code
                    .put(&TERMINALS[bits & 7], (symbol << 8) | byte as usize);
            } else {
                self.code.put(&LENGTHS, symbol);
            }
            if matches!(symbol, 0 | 6) {
                self.code.uniform((len - 1) as u16, (MAX * 8) as u32);
            }
        }
        self.bytes += stored as u32;
        self.count += 1;
        if self.count.is_multiple_of(RUN) {
            let bytes = if self.joint {
                self.code.finish_short()
            } else {
                self.code.finish_directory()
            };
            if bytes.len() > MAX_STREAM {
                return Err(invalid("oversized ranked index stream"));
            }
            self.streams.extend_from_slice(bytes);
            self.table.extend_from_slice(&self.bytes.to_le_bytes());
            let size = bytes.len() as u16 | if self.joint { JOINT } else { 0 };
            self.table.extend_from_slice(&size.to_le_bytes());
            self.bytes = 0;
        }
        Ok(())
    }
    pub fn finish(
        self,
        output: &mut impl Write,
        k: u8,
        bitmap: &[u8],
        cancelled: &AtomicBool,
    ) -> Result<()> {
        check_cancelled(cancelled)?;
        if self.count != runs(k) * RUN || bitmap.len() != codec::bitmap_len(k) {
            return Err(invalid("incomplete ranked member"));
        }
        output.write_all(&self.streams)?;
        output.write_all(&self.table)?;
        output.write_all(&checksum(bitmap, &self.table).to_le_bytes())
    }
}

fn checksum(bitmap: &[u8], table: &[u8]) -> u32 {
    let mut crc = crc32fast::Hasher::new();
    if bitmap.len() >= 4 << 20 {
        let pieces: Vec<_> = bitmap
            .par_chunks(2 << 20)
            .map(|part| {
                let mut chunk = crc32fast::Hasher::new();
                chunk.update(part);
                chunk
            })
            .collect();
        for part in pieces {
            crc.combine(&part);
        }
    } else {
        crc.update(bitmap);
    }
    crc.update(table);
    crc.finalize()
}

#[derive(Default, Clone, Copy)]
struct Region {
    offset: u32,
    bytes: u32,
    count: usize,
    terminal: Option<u8>,
}

fn decode_stream(
    k: u8,
    stream: &[u8],
    payload: u64,
    regions: &mut [Region],
    joint: bool,
) -> Result<()> {
    let mut code = if joint {
        Decoder::short(stream)?
    } else {
        Decoder::directory(stream)?
    };
    let counts = if joint { &RESIDUAL_COUNTS } else { &COUNTS };
    let mut offset = 0;
    for region in regions {
        let n = code.get(counts);
        let mut terminal = None;
        let (count, len) = if n > MAX {
            let count = usize::from(code.uniform(MAX_COUNT as u32)) + 1;
            if count <= MAX {
                return Err(invalid("invalid ranked count escape"));
            }
            (count, count * 8)
        } else {
            if n == 0 {
                return Err(invalid("empty ranked region"));
            }
            let bits = estimate_bits(k, n);
            let symbol = if joint {
                let both = code.get(&TERMINALS[bits & 7]);
                terminal = Some(both as u8);
                both >> 8
            } else {
                code.get(&LENGTHS)
            };
            let pred = (bits / 8) as i32;
            let len = if matches!(symbol, 0 | 6) {
                let len = usize::from(code.uniform((MAX * 8) as u32)) + 1;
                if (len as i32 - pred + 3).clamp(0, 6) as usize != symbol {
                    return Err(invalid("invalid ranked length escape"));
                }
                len
            } else {
                (pred + symbol as i32 - 3) as usize
            };
            (n, len)
        };
        if !codec::valid_region(count, len) || (terminal.is_some() && len < 2) {
            return Err(invalid("ranked region length out of bounds"));
        }
        let stored = len as u32 - u32::from(terminal.is_some());
        *region = Region {
            offset,
            bytes: stored,
            count,
            terminal,
        };
        offset += stored;
    }
    if u64::from(offset) != payload {
        return Err(invalid("ranked region sizes do not cover run"));
    }
    if joint {
        code.finish_short()
    } else {
        code.finish_directory()
    }
}

#[derive(Clone, Copy)]
struct Position {
    payload: u64,
    stream: u64,
}

#[derive(Default)]
struct MapSource {
    #[cfg(unix)]
    file: Option<std::fs::File>,
}

impl MapSource {
    // The rectangle and raw bitmap streams carry checksums over the exact
    // bytes we read. A coded bitmap is checked only after expansion. In that
    // case skip hashing the compressed bytes and return the empty CRC.
    fn read(
        &self,
        input: &mut (impl Read + Seek),
        start: u64,
        map: &mut [u8],
        table: Option<&[u8]>,
        cancelled: &AtomicBool,
    ) -> Result<u32> {
        const BLOCK: usize = 2 << 20;
        // Pread leaves the normal file cursor alone. Check each block on
        // its reading thread, then combine the CRCs in physical byte order.
        #[cfg(unix)]
        if let Some(file) = &self.file
            && map.len() > BLOCK
        {
            use std::os::unix::fs::FileExt;
            let read_block = |(i, block): (usize, &mut [u8])| -> Result<()> {
                check_cancelled(cancelled)?;
                file.read_exact_at(block, start + (i * BLOCK) as u64)
            };
            let blocks = map.par_chunks_mut(BLOCK).enumerate();
            let Some(table) = table else {
                blocks.try_for_each(read_block)?;
                return Ok(0);
            };
            let parts: Vec<Result<crc32fast::Hasher>> = blocks
                .map(|(i, block)| {
                    read_block((i, block))?;
                    let mut crc = crc32fast::Hasher::new();
                    crc.update(block);
                    Ok(crc)
                })
                .collect();
            let mut crc = crc32fast::Hasher::new();
            for part in parts {
                crc.combine(&part?);
            }
            crc.update(table);
            return Ok(crc.finalize());
        }
        input.seek(SeekFrom::Start(start))?;
        for block in map.chunks_mut(BLOCK) {
            check_cancelled(cancelled)?;
            input.read_exact(block)?;
        }
        Ok(table.map_or(0, |rows| checksum(map, rows)))
    }
}

struct Request {
    index: u16,
    span: std::ops::Range<u64>,
    focus: Option<rectangles::Regions>,
}

#[derive(Default)]
struct Buffers {
    map: Vec<u8>,
    scratch: rectangles::Scratch,
}

struct Member {
    index: u16,
    joint: bool,
    focus: Option<rectangles::Regions>,
    codec: codec::Fields,
    buffers: Buffers,
    extra: Vec<u64>,
    positions: Vec<Position>,
    regions: Vec<Region>,
    cached: Option<usize>,
}

impl Member {
    fn load(
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        request: Request,
        source: &MapSource,
        buffers: Buffers,
        cancelled: &AtomicBool,
    ) -> Result<Self> {
        check_cancelled(cancelled)?;
        let Request { index, span, focus } = request;
        let Buffers {
            mut map,
            mut scratch,
        } = buffers;
        let id = info
            .group_id
            .ok_or_else(|| invalid("missing ranked group ID"))?;
        let params =
            ProofParams::for_group(id.into(), index, info.meta_group, info.k, info.strength)?;
        let codec = codec::Fields::new(params)?;
        let n = runs(info.k);
        let table_offset = span.end - CHECKSUM - (ROW * n) as u64;
        input.seek(SeekFrom::Start(table_offset))?;
        let mut table = allocate(ROW * n)?;
        table.resize(ROW * n, 0);
        input.read_exact(&mut table)?;
        let mut check = [0; 4];
        input.read_exact(&mut check)?;
        let mut positions = allocate(n + 1)?;
        let mut payload = 0u64;
        let mut stream = 0;
        let joint = table[5] & 128 != 0;
        if joint && !info.is_rectangular() {
            return Err(invalid("unexpected ranked terminal coding"));
        }
        for row in table.as_chunks::<ROW>().0 {
            positions.push(Position { payload, stream });
            let size = u32::from_le_bytes([row[0], row[1], row[2], row[3]]) as usize;
            let raw = u16::from_le_bytes([row[4], row[5]]);
            if (raw & JOINT != 0) != joint {
                return Err(invalid("inconsistent ranked terminal coding"));
            }
            let len = (raw & !JOINT) as usize;
            if !(RUN..=RUN * MAX_BODY).contains(&size) || !(4..=MAX_STREAM).contains(&len) {
                return Err(invalid("invalid ranked run length"));
            }
            payload += size as u64;
            stream += len as u64;
        }
        positions.push(Position { payload, stream });
        // Counts and byte lengths determine where the first region starts.
        // Subtracting the endpoint section then gives the exact bitmap size.
        let start = table_offset
            .checked_sub(payload + stream)
            .filter(|pos| *pos >= span.start)
            .ok_or_else(|| invalid("ranked runs exceed member length"))?;
        for pos in &mut positions {
            pos.payload += start;
            pos.stream += start + payload;
        }
        let size = codec::bitmap_len(info.k);
        let prefix = if info.is_rectangular() {
            // A full expansion may use the entire scratch allowance. The
            // smaller streamed scan leaves space to recycle these buffers.
            if focus.is_none() || info.k < 26 {
                map = Vec::new();
                scratch = rectangles::Scratch::default();
            }
            input.seek(SeekFrom::Start(span.start))?;
            rectangles::read(
                input,
                &codec,
                start - span.start,
                &mut scratch,
                focus,
                cancelled,
                |input, bytes| source.read(input, span.start + 8, bytes, Some(&[]), cancelled),
            )?
        } else {
            if start - span.start != size as u64 {
                return Err(invalid("ranked runs do not cover member"));
            }
            rectangles::Prefix::plain(info.k)
        };
        let map_start = start - prefix.stored as u64;
        if map.len() != size {
            map.clear();
            map.try_reserve_exact(size).map_err(std::io::Error::other)?;
            if size >= 4 << 20 {
                rayon::iter::repeat_n(0u8, size)
                    .with_min_len(1 << 20)
                    .collect_into_vec(&mut map);
            } else {
                map.resize(size, 0);
            }
        }
        let actual = if prefix.stored == size {
            source.read(input, map_start, &mut map, Some(&table), cancelled)?
        } else {
            let bytes = scratch.coded(prefix.stored)?;
            source.read(input, map_start, bytes, None, cancelled)?;
            scratch.decode_map(&mut map, cancelled)?;
            checksum(&map, &table)
        };
        if actual != u32::from_le_bytes(check) {
            return Err(invalid("ranked bitmap or run table checksum mismatch"));
        }
        if focus.is_none() || info.k < 26 {
            scratch = rectangles::Scratch::default();
        }
        let mut regions = allocate(RUN)?;
        regions.resize(RUN, Region::default());
        Ok(Self {
            index,
            joint,
            focus,
            codec,
            buffers: Buffers { map, scratch },
            extra: prefix.extra,
            positions,
            regions,
            cached: None,
        })
    }

    fn run(&mut self, input: &mut (impl Read + Seek), run: usize) -> Result<(u64, usize)> {
        let pair = self
            .positions
            .get(run..)
            .and_then(|p| p.first_chunk::<2>())
            .ok_or_else(|| invalid("ranked run outside member"))?;
        let [a, b] = *pair;
        if self.cached != Some(run) {
            let mut buf = [0; MAX_STREAM];
            let stream = &mut buf[..(b.stream - a.stream) as usize];
            input.seek(SeekFrom::Start(a.stream))?;
            input.read_exact(stream)?;
            self.cached = None;
            decode_stream(
                self.codec.k() as u8,
                stream,
                b.payload - a.payload,
                &mut self.regions,
                self.joint,
            )?;
            self.cached = Some(run);
        }
        Ok((a.payload, (b.payload - a.payload) as usize))
    }
    fn dict(&self) -> Alphabet<'_> {
        Alphabet {
            codec: &self.codec,
            map: &self.buffers.map,
        }
    }

    fn decode(
        &self,
        index: u64,
        region: Region,
        data: &[u8],
        cancelled: &AtomicBool,
    ) -> Result<Vec<u64>> {
        let base = codec::decode(
            self.dict(),
            index,
            region.count,
            data,
            region.terminal,
            cancelled,
        )?;
        rectangles::merge(base, &self.extra, index, self.codec.k() as u8)
    }
}

pub(crate) struct Directory {
    ends: Vec<u64>,
    capacity: usize,
    single_challenge: bool,
    loaded: Vec<Member>,
    source: MapSource,
    k: u8,
    rectangular: bool,
}

fn member_bytes(k: u8) -> u64 {
    (codec::bitmap_len(k)
        + (runs(k) + 1) * size_of::<Position>()
        + RUN * size_of::<Region>()
        + size_of::<Member>()) as u64
}

fn fixed_bytes(group_size: u16) -> u64 {
    WORK + (u64::from(group_size) + 1) * 8
}

/// Minimum reader budget for one active member and a ranked group directory.
/// Returns `u64::MAX` for an unsupported k or an empty group.
pub fn ranked_reader_bytes(k: u8, group_size: u16) -> u64 {
    if !(18..=28).contains(&k) || !k.is_multiple_of(2) || group_size == 0 {
        return u64::MAX;
    }
    (fixed_bytes(group_size) + member_bytes(k)).max(1 << 20)
}

/// V5 reserves an expanded edge array for each resident member and one
/// temporary compressed endpoint stream while loading a new member.
pub fn rectangle_reader_bytes(k: u8, group_size: u16) -> u64 {
    if ranked_reader_bytes(k, group_size) == u64::MAX {
        return u64::MAX;
    }
    (fixed_bytes(group_size) + member_bytes(k) + (1u64 << (k - 1)) + (1u64 << (k - 2))).max(1 << 20)
}

impl Directory {
    pub(crate) fn release_challenge_buffers(&mut self) {
        if self.single_challenge {
            self.loaded.clear();
        }
    }

    #[cfg(unix)]
    pub(crate) fn use_file(&mut self, file: &std::fs::File) {
        if self.k >= 26 {
            // Running out of descriptors only disables parallel bitmap reads.
            self.source.file = file.try_clone().ok();
        }
    }
    pub(crate) fn load(
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        budget: u64,
        single_challenge: bool,
    ) -> Result<Self> {
        if !info.is_ranked() {
            return Err(invalid("expected a ranked group"));
        }
        let first = HEADER_BYTES + if info.portable { 112 } else { 128 };
        let count = usize::from(info.group_size);
        let table = info
            .file_bytes
            .checked_sub(count as u64 * 8)
            .ok_or_else(|| invalid("invalid ranked file size"))?;
        input.seek(SeekFrom::Start(42))?;
        if read_u64(input)? != table {
            return Err(invalid("invalid ranked table start"));
        }
        let rectangular = info.is_rectangular();
        let bytes = member_bytes(info.k) + if rectangular { 1u64 << (info.k - 1) } else { 0 };
        let fixed =
            fixed_bytes(info.group_size) + if rectangular { 1u64 << (info.k - 2) } else { 0 };
        let max = if single_challenge { 1 } else { count };
        let capacity = (budget.saturating_sub(fixed) / bytes).min(max as u64) as usize;
        if capacity == 0 || budget < 1 << 20 {
            return Err(invalid(
                "ranked reader needs enough memory for one member bitmap and directory",
            ));
        }
        let mut ends = allocate(count + 1)?;
        input.seek(SeekFrom::Start(table))?;
        let (lo, hi) = size_range(info.k, rectangular);
        let mut prev = first;
        ends.push(prev);
        for _ in 0..count {
            let next = read_u64(input)?;
            if next > table || !(lo..=hi).contains(&next.saturating_sub(prev)) {
                return Err(invalid("invalid ranked member length"));
            }
            ends.push(next);
            prev = next;
        }
        if prev != table {
            return Err(invalid("ranked members do not cover plot"));
        }
        Ok(Self {
            ends,
            capacity,
            single_challenge,
            loaded: allocate(capacity)?,
            source: MapSource::default(),
            k: info.k,
            rectangular,
        })
    }

    fn member(
        &mut self,
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        index: u16,
        requested: Option<rectangles::Regions>,
        cancelled: &AtomicBool,
    ) -> Result<&mut Member> {
        check_cancelled(cancelled)?;
        let i = usize::from(index);
        if i + 1 >= self.ends.len() || self.k != info.k || self.rectangular != info.is_rectangular()
        {
            return Err(invalid("ranked member out of range"));
        }
        // A one-shot scan only needs the four regions of this challenge.
        // Reuse those same regions to check the chain before solving. On a
        // different request for the same member upgrade to a full table.
        let stream_slot =
            self.capacity < usize::from(info.group_size) && self.loaded.len() + 1 >= self.capacity;
        let mut focus = if self.rectangular && (self.single_challenge || stream_slot) {
            requested
        } else {
            None
        };
        let reuse = if let Some(slot) = self.loaded.iter().position(|m| m.index == index) {
            let hit = self.loaded[slot].focus.is_none_or(|stored| {
                requested.is_some_and(|want| want.iter().all(|i| stored.contains(i)))
            });
            if hit {
                return Ok(&mut self.loaded[slot]);
            }
            focus = None;
            self.loaded.swap_remove(slot).buffers
        } else if self.loaded.len() == self.capacity {
            // Keep the first cached members across repeated linear scans.
            // The final slot streams the remainder within the budget.
            self.loaded.pop().map(|m| m.buffers).unwrap_or_default()
        } else {
            Buffers::default()
        };
        let request = Request {
            index,
            span: self.ends[i]..self.ends[i + 1],
            focus,
        };
        let member = Member::load(input, info, request, &self.source, reuse, cancelled)?;
        let slot = self.loaded.len();
        self.loaded.push(member);
        Ok(&mut self.loaded[slot])
    }

    pub(crate) fn read(
        &mut self,
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        region: usize,
        cancelled: &AtomicBool,
    ) -> Result<Vec<u64>> {
        let m = self.member(
            input,
            info,
            info.index,
            Some([region as u32; NUM_CHALLENGE_SETS]),
            cancelled,
        )?;
        let (start, _) = m.run(input, region / RUN)?;
        let desc = m.regions[region % RUN];
        input.seek(SeekFrom::Start(start + u64::from(desc.offset)))?;
        let mut data = allocate(desc.bytes as usize)?;
        data.resize(desc.bytes as usize, 0);
        input.read_exact(&mut data)?;
        m.decode(region as u64, desc, &data, cancelled)
    }

    /// Each challenge needs four lists from this member. Read the directory
    /// streams in order and then the bodies in order, before parallel decoding.
    pub(crate) fn challenge_sets(
        &mut self,
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        indexes: [u32; NUM_CHALLENGE_SETS],
        cancelled: &AtomicBool,
    ) -> Result<[Vec<u64>; NUM_CHALLENGE_SETS]> {
        let member = self.member(
            input,
            info,
            info.index,
            Some(indexes.map(|i| i / 2)),
            cancelled,
        )?;
        let mut order = std::array::from_fn::<_, NUM_CHALLENGE_SETS, _>(|i| i);
        order.sort_unstable_by_key(|&i| indexes[i]);
        let mut descriptors = [(0u64, Region::default()); NUM_CHALLENGE_SETS];
        let mut bodies = std::array::from_fn::<_, NUM_CHALLENGE_SETS, _>(|_| Vec::new());
        for i in order {
            check_cancelled(cancelled)?;
            let index = indexes[i] as usize / 2;
            let (start, _) = member.run(input, index / RUN)?;
            let region = member.regions[index % RUN];
            descriptors[i] = (start + u64::from(region.offset), region);
        }
        for i in order {
            let (offset, region) = descriptors[i];
            let len = region.bytes as usize;
            let mut body = allocate(len)?;
            body.resize(len, 0);
            input.seek(SeekFrom::Start(offset))?;
            input.read_exact(&mut body)?;
            bodies[i] = body;
        }
        let mut sets = std::array::from_fn(|_| Vec::new());
        sets.par_iter_mut()
            .enumerate()
            .try_for_each(|(i, list)| -> Result<()> {
                let index = indexes[i];
                let mut values = member.decode(
                    u64::from(index / 2),
                    descriptors[i].1,
                    &bodies[i],
                    cancelled,
                )?;
                values.retain(|&v| v >> (info.k + 6) == u64::from(index));
                *list = values;
                Ok(())
            })?;
        Ok(sets)
    }

    // Restore a bounded slice of a run. The caller controls the maximum
    // decoded size across members, even for adversarial, dense regions.
    pub(super) fn batch(
        &mut self,
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        index: u16,
        first: usize,
        amount: usize,
        cancelled: &AtomicBool,
    ) -> Result<Vec<Vec<u64>>> {
        let m = self.member(input, info, index, None, cancelled)?;
        let (start, _) = m.run(input, first / RUN)?;
        let slot = first % RUN;
        let list = &m.regions[slot..slot + amount];
        let origin = list[0].offset;
        let size = list.iter().map(|v| v.bytes as usize).sum();
        let mut buf = allocate(size)?;
        buf.resize(size, 0);
        input.seek(SeekFrom::Start(start + u64::from(origin)))?;
        input.read_exact(&mut buf)?;
        list.par_iter()
            .enumerate()
            .map(|(i, desc)| {
                let begin = (desc.offset - origin) as usize;
                m.decode(
                    (first + i) as u64,
                    *desc,
                    &buf[begin..begin + desc.bytes as usize],
                    cancelled,
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_streams_cover_terminals_length_tails_and_literal_counts() {
        for k in (18..=28).step_by(2) {
            for joint in [false, true] {
                let mut writer = Writer::new(joint);
                let mut cursor = 0;
                for case in 0..12 {
                    let mut payload = 0;
                    let mut expected = Vec::new();
                    for i in 0..RUN {
                        let n = match case {
                            0..=6 => 80 + i,
                            7 => 1,
                            8 | 9 => MAX,
                            10 => MAX + 1,
                            _ => MAX_COUNT,
                        };
                        let terminal = (joint && n <= MAX).then_some(i as u8);
                        let len = match case {
                            0..=6 => estimate_bits(k, n) / 8 + case - 3,
                            7 | 8 => 2,
                            _ => n * 8,
                        };
                        let stored = len - usize::from(terminal.is_some());
                        writer.push(k, n, stored, terminal).unwrap();
                        expected.push((payload, stored, n, terminal));
                        payload += stored;
                    }
                    let row = &writer.table[case * ROW..];
                    let size = u16::from_le_bytes([row[4], row[5]]);
                    assert_eq!(size & JOINT != 0, joint);
                    let stream = &writer.streams[cursor..];
                    assert_eq!(usize::from(size & !JOINT), stream.len());
                    let mut regions = [Region::default(); RUN];
                    decode_stream(k, stream, payload as u64, &mut regions, joint).unwrap();
                    for (r, e) in regions.iter().zip(expected) {
                        assert_eq!(
                            (r.offset as usize, r.bytes as usize, r.count, r.terminal),
                            e
                        );
                    }
                    assert!(
                        decode_stream(k, stream, 1 + payload as u64, &mut regions, joint).is_err()
                    );
                    // The CRC-protected row fixes the precise length. A
                    // shorter stream can itself be a different valid code.
                    let shorter = &stream[..stream.len() - 1];
                    if decode_stream(k, shorter, payload as u64, &mut regions, joint).is_ok() {
                        let mut check = Writer::new(joint);
                        for r in regions {
                            check
                                .push(k, r.count, r.bytes as usize, r.terminal)
                                .unwrap();
                        }
                        assert_eq!(check.streams, shorter, "k={k} joint={joint} case={case}");
                    }
                    let mut longer = stream.to_vec();
                    longer.push(0);
                    assert!(
                        decode_stream(k, &longer, payload as u64, &mut regions, joint).is_err()
                    );
                    cursor += stream.len();
                }
            }
        }
    }

    #[test]
    fn terminal_mode_is_mandatory_only_for_coded_joint_regions() {
        let mut joint = Writer::new(true);
        assert!(joint.push(28, 1, 0, Some(0)).is_err());
        assert!(joint.push(28, 1, 8, Some(0)).is_err());
        assert!(joint.push(28, MAX, 255, None).is_err());
        assert!(joint.push(28, MAX + 1, (MAX + 1) * 8 - 1, Some(0)).is_err());
        assert!(Writer::new(false).push(28, 1, 2, Some(0)).is_err());
    }
}
