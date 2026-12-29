//! Chia 3.0.0-b1 PoS2 plot groups. Index and chunk suffix bits are little endian.
use crate::{PlotInfo, invalid};
use dg_xch_pos_common::finite_state_entropy::{
    compress::{CTable, build_ctable, compress_using_ctable_into},
    decompress::{DTable, build_dtable, decompress_using_dtable},
};
use dg_xch_pos2::{
    compute::{allocate, check_cancelled},
    params::ProofParams,
};
use rayon::prelude::*;
use std::io::{BufWriter, Error, Read, Seek, SeekFrom, Write};
use std::sync::{Arc, atomic::AtomicBool};

pub(crate) const HEADER_BYTES: u64 = 51;
const MAGIC: &[u8; 5] = b"PoS2\x02";
const LOG: u32 = 11;
const MAX_SYMBOL: u32 = 177;

// At 64 fragments per region, stage about 2 MiB of input per batch. Stop
// after a complete region even for large groups or a skewed distribution.
const BATCH_VALUES: usize = 262_144;
const BATCH_REGIONS: usize = 4096;
const MAX_ENCODERS: usize = 32;
const MAX_SORTED_ENCODERS: usize = 64;
const OUTPUT_BUFFER_BYTES: usize = 256 * 1024;

fn normalized_counts() -> [i16; 256] {
    // The plot format specifies round(2048 * exp(-i/256) / sum(weights)),
    // adjusting symbol zero to make the normalized table total exactly 2048.
    let weights: [f64; 178] = std::array::from_fn(|i| (-(i as f64) / 256.0).exp());
    let total: f64 = weights.iter().sum();
    let mut counts = [0i16; 256];
    for (count, weight) in counts.iter_mut().zip(weights) {
        *count = (2048.0 * weight / total).round() as i16;
    }
    counts[0] += 2048 - counts.iter().sum::<i16>();
    counts
}

#[derive(Default)]
struct Writer {
    bytes: Vec<u8>,
    word: u64,
    pending: u32,
}

impl Writer {
    fn put(&mut self, value: u64, count: u32) {
        debug_assert!((1..=64).contains(&count));
        let value = value & (u64::MAX >> (64 - count));
        self.word |= value << self.pending;
        self.pending += count;
        if self.pending >= 64 {
            self.bytes.extend_from_slice(&self.word.to_le_bytes());
            self.pending -= 64;
            self.word = if self.pending == 0 {
                0
            } else {
                value >> (count - self.pending)
            };
        }
    }

    fn finish(&mut self) {
        let len = self.pending.div_ceil(8) as usize;
        self.bytes
            .extend_from_slice(&self.word.to_le_bytes()[..len]);
        self.word = 0;
        self.pending = 0;
    }

    fn unary(&mut self, q: u64) -> Result<(), Error> {
        if q >= 64 {
            return Err(invalid("plot group unary quotient too large"));
        }
        self.put((1u64 << q) - 1, q as u32 + 1);
        Ok(())
    }

    #[inline]
    fn field_and_unary(&mut self, value: u64, width: u32, q: u64) -> Result<(), Error> {
        // Pack the field, q one bits and the terminating zero in a single append.
        if q < u64::from(64 - width) {
            let field = value & ((1u64 << width) - 1);
            self.put(field | (((1u64 << q) - 1) << width), width + q as u32 + 1);
            Ok(())
        } else {
            self.put(value, width);
            self.unary(q)
        }
    }
}

pub(crate) struct Bits<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Bits<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    pub(crate) fn take(&mut self, mut count: u32) -> Result<u64, Error> {
        let mut value = 0;
        let mut written = 0;
        while count > 0 {
            let byte = *self
                .bytes
                .get(self.position / 8)
                .ok_or_else(|| invalid("truncated group bitstream"))?;
            let shift = self.position % 8;
            let n = count.min(8 - shift as u32);
            value |= (u64::from(byte >> shift) & ((1 << n) - 1)) << written;
            self.position += n as usize;
            count -= n;
            written += n;
        }
        Ok(value)
    }

    fn unary(&mut self) -> Result<u64, Error> {
        for count in 0..64 {
            if self.take(1)? == 0 {
                return Ok(count);
            }
        }
        Err(invalid("invalid plot group unary quotient"))
    }

    /// A fixed-width field followed by the unary quotient. Both the group
    /// directory and fragment tails use this order. Most pairs fit in one
    /// word. Longer runs and the final bytes use the checked bit reader.
    #[inline]
    fn field_and_unary(&mut self, width: u32) -> Result<(u64, u64), Error> {
        debug_assert!((1..=20).contains(&width));
        let byte = self.position / 8;
        if let Some(&word) = self.bytes[byte..].first_chunk::<8>() {
            let shift = (self.position & 7) as u32;
            let bits = u64::from_le_bytes(word) >> shift;
            let q = (bits >> width).trailing_ones();
            let used = width + q + 1;
            if used + shift <= 64 {
                self.position += used as usize;
                return Ok((bits & ((1 << width) - 1), u64::from(q)));
            }
        }
        Ok((self.take(width)?, self.unary()?))
    }

    fn finish(&mut self) -> Result<(), Error> {
        let padding = (8 - self.position % 8) % 8;
        if self.take(padding as u32)? != 0 || self.position / 8 != self.bytes.len() {
            return Err(invalid("unexpected trailing group bitstream data"));
        }
        Ok(())
    }
}

fn index_params(group_size: u16) -> (u64, u32) {
    let g = u64::from(group_size);
    let median = (357 * g).isqrt();
    let floor = median.ilog2();
    let rice = floor + u32::from(median * median >= 1 << (2 * floor + 1));
    ((g * 60301) >> 8, rice)
}

/// A standard chunk's size delta has a unary quotient of at most 63.
/// Each fragment needs at least k-8 low bits and one unary stop bit.
pub(crate) fn max_chunk_fragments(k: u8, group_size: u16) -> usize {
    let (expected, rice) = index_params(group_size);
    let max_bytes = expected + (64 << rice) - 1;
    (max_bytes * 8 / u64::from(k - 7)) as usize
}

pub(crate) fn inspect(input: &mut (impl Read + Seek), file_bytes: u64) -> Result<PlotInfo, Error> {
    input.rewind()?;
    let mut header = [0; HEADER_BYTES as usize];
    input.read_exact(&mut header)?;
    let group_id: [u8; 32] = header[5..37]
        .try_into()
        .map_err(|_| invalid("invalid plot group ID"))?;
    let k = header[37];
    let strength = header[38];
    let group_size = u16::from_le_bytes([header[39], header[40]]);
    let meta_group = header[41];
    let index_offset = u64::from_le_bytes(
        header[42..50]
            .try_into()
            .map_err(|_| invalid("invalid group index offset"))?,
    );
    let memo_len = header[50] as usize;
    let packed = &header[..5] == crate::packed::MAGIC;
    if (!packed && &header[..5] != MAGIC) || group_size == 0 || ![112, 128].contains(&memo_len) {
        return Err(invalid("invalid PoS2 group header or farming memo length"));
    }
    let params = ProofParams::for_group(group_id.into(), 0, meta_group, k, strength)?;
    let region_bits = if packed {
        crate::packed::LAYERED_BITS
    } else {
        6
    };
    let chunks = 1u64 << (k - region_bits);
    let memo_end = HEADER_BYTES + memo_len as u64;
    let valid = if packed {
        if index_offset != memo_end {
            return Err(invalid("DGXP member index must follow the memo"));
        }
        let index_bytes = u64::from(group_size) * 8;
        let payload_bytes = file_bytes
            .checked_sub(memo_end + index_bytes)
            .ok_or_else(|| invalid("truncated DGXP member index"))?;
        crate::packed::ranked::valid_payload(k, group_size, payload_bytes)
    } else {
        if index_offset <= memo_end || index_offset >= file_bytes {
            return Err(invalid("invalid group index offset"));
        }
        let index_bytes = file_bytes - index_offset;
        let (_, rice) = index_params(group_size);
        ((chunks * u64::from(rice + 2)).div_ceil(8)..=(chunks * u64::from(rice + 65)).div_ceil(8))
            .contains(&index_bytes)
    };
    if !valid {
        return Err(invalid("invalid group index length"));
    }
    let mut memo = zeroize::Zeroizing::new(vec![0; memo_len]);
    input.read_exact(&mut memo)?;
    let signature_profile = if memo.starts_with(b"DGXFAL02")
        && crate::falcon_group_id(&memo, strength).is_ok_and(|id| id.const_bytes() == group_id)
    {
        crate::SignatureProfile::FnDsa512V2
    } else {
        crate::SignatureProfile::Bls12381Aug
    };
    if crate::group_id_for_profile(&memo, strength, signature_profile)?.as_ref() != group_id {
        return Err(invalid("plot group ID does not match farming memo"));
    }
    Ok(PlotInfo {
        signature_profile,
        group_id: Some(group_id),
        group_size,
        plot_id: params.plot_id().const_bytes(),
        k,
        strength,
        index: 0,
        meta_group,
        portable: memo_len == 112,
        chunks,
        file_bytes,
    })
}

/// Regions between two checkpoints of a group's size list.
const STRIDE: usize = if cfg!(test) { 1 << 8 } else { 1 << 12 };
/// Checkpoint sets kept for reopened files. One K28 set takes about 16 KiB.
const CACHED_GROUPS: usize = 4096;

/// The size list is Rice coded, so a region's offset is only known after
/// every size before it. Checkpoints let a reader decode from the nearest
/// multiple of [STRIDE] and read only that part of the list.
struct Checkpoints {
    // Payload offset of every STRIDE-th region, then the end of the payload.
    payload: Vec<u64>,
    // Bit position of that region's size within the list.
    bits: Vec<u64>,
}

// Group ID, size, member count, file length and list offset.
type GroupKey = ([u8; 32], u8, u16, u64, u64);

#[derive(Default)]
struct CheckpointCache {
    groups: std::collections::HashMap<GroupKey, Arc<Checkpoints>>,
    order: std::collections::VecDeque<GroupKey>,
}

static CHECKPOINTS: std::sync::LazyLock<std::sync::Mutex<CheckpointCache>> =
    std::sync::LazyLock::new(Default::default);

pub(crate) struct Directory {
    points: Arc<Checkpoints>,
    index_offset: u64,
    chunks: usize,
    group_size: u16,
    table: Arc<DTable>,
}

/// Decode one region size and return the offset where the region ends.
#[inline]
fn next_offset(
    bits: &mut Bits,
    (expected, rice): (u64, u32),
    offset: u64,
    index_offset: u64,
) -> Result<u64, Error> {
    let (field, quotient) = bits.field_and_unary(rice + 1)?;
    let magnitude = (quotient << rice) | (field >> 1);
    let size = if field & 1 != 0 {
        expected.checked_sub(magnitude)
    } else {
        expected.checked_add(magnitude)
    }
    .filter(|s| *s > 0)
    .ok_or_else(|| invalid("invalid group chunk size"))?;
    offset
        .checked_add(size)
        .filter(|o| *o <= index_offset)
        .ok_or_else(|| invalid("group chunk outside payload"))
}

fn decoding_table() -> Result<Arc<DTable>, Error> {
    static TABLE: std::sync::OnceLock<Arc<DTable>> = std::sync::OnceLock::new();
    if let Some(table) = TABLE.get() {
        return Ok(table.clone());
    }
    let table = Arc::new(build_dtable(&normalized_counts(), MAX_SYMBOL, LOG)?);
    Ok(TABLE.get_or_init(|| table).clone())
}

/// Absolute fragment values, grouped by member in the order stored on disk.
#[derive(Default)]
pub(crate) struct GroupChunk {
    pub(crate) fragments: Vec<u64>,
    pub(crate) bounds: Vec<usize>,
}

impl GroupChunk {
    pub(crate) fn member(&self, index: u16) -> Result<&[u64], Error> {
        let bounds = self
            .bounds
            .get(usize::from(index)..)
            .and_then(|tail| tail.first_chunk::<2>())
            .ok_or_else(|| invalid("group chunk member out of range"))?;
        Ok(&self.fragments[bounds[0]..bounds[1]])
    }

    pub(crate) fn memory_bytes(&self) -> u64 {
        self.fragments.capacity() as u64 * 8
            + self.bounds.capacity() as u64 * size_of::<usize>() as u64
    }
}

impl Directory {
    /// Open a group's size list. The first open of a file decodes the whole
    /// list and checks that it covers the payload. Later opens of the same
    /// group reuse its checkpoints and read nothing here.
    pub(crate) fn load(
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        budget: u64,
    ) -> Result<Self, Error> {
        input.seek(SeekFrom::Start(42))?;
        let index_offset = crate::read_u64(input)?;
        let index_bytes = info
            .file_bytes
            .checked_sub(index_offset)
            .ok_or_else(|| invalid("group index past end of file"))?;
        if index_bytes.saturating_add((info.chunks + 1) * 8) + 65536 > budget {
            return Err(invalid("plot group index exceeds memory budget"));
        }
        let key = (
            info.group_id
                .ok_or_else(|| invalid("missing plot group ID"))?,
            info.k,
            info.group_size,
            info.file_bytes,
            index_offset,
        );
        let cached = CHECKPOINTS
            .lock()
            .ok()
            .and_then(|cache| cache.groups.get(&key).cloned());
        let points = match cached {
            Some(points) => points,
            None => {
                let points = Arc::new(Self::scan(input, info, index_offset)?);
                if let Ok(mut cache) = CHECKPOINTS.lock()
                    && cache.groups.insert(key, points.clone()).is_none()
                {
                    cache.order.push_back(key);
                    if cache.order.len() > CACHED_GROUPS
                        && let Some(oldest) = cache.order.pop_front()
                    {
                        cache.groups.remove(&oldest);
                    }
                }
                points
            }
        };
        Ok(Self {
            points,
            index_offset,
            chunks: usize::try_from(info.chunks).map_err(Error::other)?,
            group_size: info.group_size,
            table: decoding_table()?,
        })
    }

    /// Decode every region size and check that they cover the payload exactly.
    pub(crate) fn verify(input: &mut (impl Read + Seek), info: &PlotInfo) -> Result<(), Error> {
        input.seek(SeekFrom::Start(42))?;
        let index_offset = crate::read_u64(input)?;
        Self::scan(input, info, index_offset).map(|_| ())
    }

    fn scan(
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        index_offset: u64,
    ) -> Result<Checkpoints, Error> {
        let index_bytes = info
            .file_bytes
            .checked_sub(index_offset)
            .ok_or_else(|| invalid("group index past end of file"))?;
        input.seek(SeekFrom::Start(index_offset))?;
        let len = usize::try_from(index_bytes).map_err(Error::other)?;
        let mut bytes = allocate(len)?;
        bytes.resize(len, 0);
        input.read_exact(&mut bytes)?;
        let mut bits = Bits::new(&bytes);
        let params = index_params(info.group_size);
        let chunks = usize::try_from(info.chunks).map_err(Error::other)?;
        let mut payload = allocate(chunks / STRIDE + 2)?;
        let mut marks = allocate(chunks / STRIDE + 2)?;
        let mut offset = HEADER_BYTES + if info.portable { 112 } else { 128 };
        for chunk in 0..chunks {
            if chunk % STRIDE == 0 {
                payload.push(offset);
                marks.push(bits.position as u64);
            }
            offset = next_offset(&mut bits, params, offset, index_offset)?;
        }
        payload.push(offset);
        marks.push(bits.position as u64);
        bits.finish()?;
        if offset != index_offset {
            return Err(invalid("group chunk sizes do not cover the payload"));
        }
        Ok(Checkpoints {
            payload,
            bits: marks,
        })
    }

    /// The offsets bounding `count` regions from `first`: one more than `count`.
    /// Reads only the part of the size list between two checkpoints.
    fn offsets(
        &self,
        input: &mut (impl Read + Seek),
        first: usize,
        count: usize,
    ) -> Result<Vec<u64>, Error> {
        let end = first
            .checked_add(count)
            .filter(|end| *end <= self.chunks && count > 0)
            .ok_or_else(|| invalid("group chunk out of range"))?;
        let from = first / STRIDE;
        let to = end.div_ceil(STRIDE).min(self.points.bits.len() - 1);
        let start_bit = self.points.bits[from];
        let bytes = start_bit / 8..self.points.bits[to].div_ceil(8);
        let len = usize::try_from(bytes.end - bytes.start).map_err(Error::other)?;
        let mut list = allocate(len)?;
        list.resize(len, 0);
        input.seek(SeekFrom::Start(self.index_offset + bytes.start))?;
        input.read_exact(&mut list)?;
        let mut bits = Bits::new(&list);
        bits.position = (start_bit % 8) as usize;
        let params = index_params(self.group_size);
        let mut offset = self.points.payload[from];
        for _ in from * STRIDE..first {
            offset = next_offset(&mut bits, params, offset, self.index_offset)?;
        }
        let mut offsets = allocate(count + 1)?;
        offsets.push(offset);
        for _ in 0..count {
            offset = next_offset(&mut bits, params, offset, self.index_offset)?;
            offsets.push(offset);
        }
        // A file that differs from the one first scanned shows here.
        if (end % STRIDE == 0 || end == self.chunks) && offset != self.points.payload[to] {
            return Err(invalid("group chunk sizes do not cover the payload"));
        }
        if end == self.chunks {
            bits.finish()?;
        }
        Ok(offsets)
    }

    /// Sequential conversion can decode many adjacent regions from one read.
    /// Bound both the contiguous input and the number of independently allocated lists.
    pub(crate) fn read_batch(
        &self,
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        first: usize,
        budget: u64,
        cancelled: &AtomicBool,
    ) -> Result<Vec<GroupChunk>, Error> {
        check_cancelled(cancelled)?;
        let limit = 8192usize
            .div_ceil(info.group_size as usize)
            .min(self.chunks.saturating_sub(first));
        if limit == 0 {
            return Err(invalid("standard batch starts outside plot"));
        }
        let offsets = self.offsets(input, first, limit)?;
        let origin = offsets[0];
        let count = offsets[1..=limit]
            .partition_point(|&end| end - origin <= 4 << 20)
            .max(1);
        let size = offsets[count] - origin;
        let scratch = budget.saturating_sub(65536 + (self.chunks as u64 + 1) * 8);
        let bounds = count as u64 * (u64::from(info.group_size) + 1) * size_of::<usize>() as u64;
        if size.saturating_mul(10).saturating_add(bounds) > scratch {
            return Err(invalid("standard input exceeds conversion memory"));
        }
        let mut buf = allocate(usize::try_from(size).map_err(Error::other)?)?;
        buf.resize(size as usize, 0);
        input.seek(SeekFrom::Start(origin))?;
        input.read_exact(&mut buf)?;
        let table = &self.table;
        offsets[..=count]
            .par_windows(2)
            .enumerate()
            .map(|(i, pair)| {
                check_cancelled(cancelled)?;
                let span = (pair[0] - origin) as usize..(pair[1] - origin) as usize;
                decode_chunk(
                    &buf[span],
                    info.k,
                    info.group_size,
                    None,
                    (first + i) as u64,
                    table.clone(),
                )
            })
            .collect()
    }

    pub(crate) fn read(
        &self,
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        chunk: usize,
        budget: u64,
    ) -> Result<Vec<u64>, Error> {
        self.read_chunk(input, info, chunk, Some(info.index), budget)?
            .map(|decoded| decoded.fragments)
            .ok_or_else(|| invalid("group chunk exceeds memory budget"))
    }

    /// With no member filter retain the whole chunk. Insufficient scratch space
    /// is a cache miss, while any malformed data is always an error.
    pub(crate) fn read_chunk(
        &self,
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        chunk: usize,
        member: Option<u16>,
        budget: u64,
    ) -> Result<Option<GroupChunk>, Error> {
        let pair = self.offsets(input, chunk, 1)?;
        let size = pair[1] - pair[0];
        let scratch_budget = budget.saturating_sub(65536 + (self.chunks as u64 + 1) * 8);
        // A decoded high byte requires at least k-7 suffix bits; the two
        // decoded vectors together use at most nine bytes per high byte.
        let bounds = if member.is_none() {
            (u64::from(info.group_size) + 1) * size_of::<usize>() as u64
        } else {
            0
        };
        if size.saturating_mul(10).saturating_add(bounds) > scratch_budget {
            return Ok(None);
        }
        input.seek(SeekFrom::Start(pair[0]))?;
        let size = usize::try_from(size).map_err(Error::other)?;
        let mut buf = allocate(size)?;
        buf.resize(size, 0);
        input.read_exact(&mut buf)?;
        decode_chunk(
            &buf,
            info.k,
            info.group_size,
            member,
            chunk as u64,
            self.table.clone(),
        )
        .map(Some)
    }
}

fn decode_chunk(
    bytes: &[u8],
    k: u8,
    group_size: u16,
    member: Option<u16>,
    chunk: u64,
    table: Arc<DTable>,
) -> Result<GroupChunk, Error> {
    let mut ans_size = 0u64;
    let mut cursor = 0;
    loop {
        let b = *bytes
            .get(cursor)
            .ok_or_else(|| invalid("truncated group ANS size"))?;
        if cursor == 9 && b > 1 {
            return Err(invalid("group ANS size overflow"));
        }
        ans_size |= u64::from(b & 127) << (cursor * 7);
        cursor += 1;
        if b < 128 {
            break;
        }
    }
    let (ans, tail) = bytes[cursor..]
        .split_at_checked(usize::try_from(ans_size).map_err(Error::other)?)
        .ok_or_else(|| invalid("group ANS size exceeds chunk"))?;
    if ans.is_empty() || tail.is_empty() {
        return Err(invalid("missing group chunk data"));
    }
    let capacity = tail
        .len()
        .checked_mul(8)
        .ok_or_else(|| invalid("group chunk size overflow"))?
        / usize::from(k - 7);
    let mut high = allocate(capacity)?;
    high.resize(capacity, 0);
    let count = decompress_using_dtable(&mut high, capacity, ans, ans.len(), table)?;
    let mut bits = Bits::new(tail);
    let low_bits = u32::from(k - 8);
    let threshold = 178u64 << low_bits;
    let span = 1u64 << (k + 6);
    let mut prev = 0u64;
    let mut last_member = 0;
    let mut fragments = allocate(if member.is_none() || group_size == 1 {
        count
    } else {
        count.min(64)
    })?;
    let mut bounds = if member.is_none() {
        let mut bounds = allocate(usize::from(group_size) + 1)?;
        bounds.push(0);
        bounds
    } else {
        Vec::new()
    };
    for (i, h) in high[..count].iter().enumerate() {
        let (low, quotient) = bits.field_and_unary(low_bits)?;
        let remainder = (u64::from(*h) << low_bits) | low;
        let delta = quotient * threshold + remainder;
        prev = prev
            .checked_add(delta)
            .ok_or_else(|| invalid("group fragment overflow"))?;
        let plot = prev / span;
        if plot >= u64::from(group_size)
            || (i == 0 && plot != 0)
            || plot > last_member + 1
            || (i > 0 && delta == 0)
        {
            return Err(invalid("invalid grouped fragment sequence"));
        }
        if member.is_none() && plot != last_member {
            bounds.push(fragments.len());
        }
        last_member = plot;
        if member.is_none_or(|selected| plot == u64::from(selected)) {
            fragments.push(chunk * span + (prev % span));
        }
    }
    bits.finish()?;
    if count == 0 || last_member + 1 != u64::from(group_size) {
        return Err(invalid("group chunk missing member fragments"));
    }
    if member.is_none() {
        bounds.push(fragments.len());
    }
    Ok(GroupChunk { fragments, bounds })
}

// Keep adjacent workers' frequently updated vector headers off the same cache line.
#[repr(align(64))]
#[derive(Default)]
struct Encoder {
    high: Vec<u8>,
    low: Writer,
    ans: Vec<u8>,
    payload: Vec<u8>,
    sizes: Vec<u64>,
    offset: u64,
}

impl Encoder {
    fn encode<'a>(
        &mut self,
        regions: impl Iterator<Item = (u64, &'a [u64])>,
        k: u8,
        group_size: u16,
        table: &CTable,
        cancelled: &AtomicBool,
    ) -> Result<(), Error> {
        self.payload.clear();
        self.sizes.clear();
        let low_bits = u32::from(k - 8);
        let limit = max_chunk_fragments(k, group_size);
        for (base, values) in regions {
            check_cancelled(cancelled)?;
            // Reject impossible regions before allocating their encoding.
            // A long run of duplicate fragments still counts only once.
            if values.len() > limit
                && values
                    .windows(2)
                    .filter(|p| p[0] != p[1])
                    .nth(limit - 1)
                    .is_some()
            {
                return Err(invalid("group chunk has too many distinct fragments"));
            }
            self.high.clear();
            self.low.bytes.clear();
            let mut prev = base;
            for (i, &v) in values.iter().enumerate() {
                if i > 0 && v == prev {
                    continue;
                }
                let delta = v
                    .checked_sub(prev)
                    .ok_or_else(|| invalid("unsorted group fragments"))?;
                prev = v;
                self.delta(delta, low_bits)?;
            }
            self.finish_region(table)?;
        }
        Ok(())
    }

    #[inline]
    fn delta(&mut self, delta: u64, low_bits: u32) -> Result<(), Error> {
        let upper = delta >> low_bits;
        self.high.push((upper % 178) as u8);
        self.low.field_and_unary(delta, low_bits, upper / 178)
    }

    fn finish_region(&mut self, table: &CTable) -> Result<(), Error> {
        self.low.finish();
        compress_using_ctable_into(&self.high, table, &mut self.ans)?;
        if self.ans.is_empty() {
            return Err(invalid("group chunk has too few fragments for FSE"));
        }
        let start = self.payload.len();
        let mut len = self.ans.len();
        while len >= 128 {
            self.payload.push((len as u8) | 128);
            len >>= 7;
        }
        self.payload.push(len as u8);
        self.payload.extend_from_slice(&self.ans);
        self.payload.extend_from_slice(&self.low.bytes);
        self.sizes.push((self.payload.len() - start) as u64);
        Ok(())
    }

    /// Encode a run of regions directly from each member's packed fragments.
    /// A member's values move up by its index times the region span, so only
    /// the first delta of each member depends on the member before it.
    fn encode_members(
        &mut self,
        members: &[GroupMember],
        chunks: std::ops::Range<u64>,
        k: u8,
        table: &CTable,
        cancelled: &AtomicBool,
    ) -> Result<(), Error> {
        self.payload.clear();
        self.sizes.clear();
        let low_bits = u32::from(k - 8);
        let span = 1u64 << (k + 6);
        let limit = max_chunk_fragments(k, members.len() as u16);
        for chunk in chunks {
            check_cancelled(cancelled)?;
            self.high.clear();
            self.low.bytes.clear();
            // Distance from the previous member's last value to this member's origin.
            let mut bias = 0u64;
            for member in members {
                let mut last = None;
                for (bucket, lows) in member.region(chunk) {
                    for &low in lows {
                        let value = bucket | u64::from(low);
                        match last {
                            None => self.delta(value + bias, low_bits)?,
                            Some(prev) if value == prev => continue,
                            Some(prev) => self.delta(
                                value
                                    .checked_sub(prev)
                                    .ok_or_else(|| invalid("unsorted group fragments"))?,
                                low_bits,
                            )?,
                        }
                        last = Some(value);
                    }
                }
                let Some(last) = last else {
                    return Err(invalid("plot group region missing member fragments"));
                };
                bias = span - last;
                if self.high.len() > limit {
                    return Err(invalid("group chunk has too many distinct fragments"));
                }
            }
            self.finish_region(table)?;
        }
        Ok(())
    }
}

/// Ask for huge pages under a large reservation that is about to be filled.
/// Gigabytes of small pages are slow to fault in and to release.
fn huge_pages(rows: &mut Vec<u32>) {
    #[cfg(target_os = "linux")]
    {
        const HUGE: usize = 2 << 20;
        let start = rows.as_mut_ptr().cast::<u8>();
        let skip = start.align_offset(HUGE);
        let bytes = rows.capacity() * size_of::<u32>();
        if skip < bytes && (bytes - skip) / HUGE > 0 {
            // SAFETY: whole pages inside this allocation. The hint is optional.
            let _ = unsafe {
                rustix::mm::madvise(
                    start.add(skip).cast(),
                    (bytes - skip) / HUGE * HUGE,
                    rustix::mm::Advice::LinuxHugepage,
                )
            };
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = rows;
}

/// One member's sorted fragments, held until the whole group is written.
/// Each fragment keeps its low 32 bits. An index of bucket boundaries
/// supplies the rest, which roughly halves the memory of 64-bit fragments.
pub struct GroupMember {
    params: ProofParams,
    // Bits kept per fragment: the region offset, or its low 32 bits.
    shift: u32,
    starts: Vec<u32>,
    lows: Vec<u32>,
}

impl GroupMember {
    /// Memory retained by a member of this plot size, with room for the
    /// usual variation in fragment count.
    pub fn expected_bytes(k: u8) -> u64 {
        let shift = (u32::from(k) + 6).min(32);
        let rows = 4u64 << k;
        rows + (4u64 << (2 * u32::from(k) - shift)) + (rows / 8).min(32 << 20)
    }

    pub fn memory_bytes(&self) -> u64 {
        (self.starts.capacity() + self.lows.capacity()) as u64 * 4
    }

    pub fn params(&self) -> &ProofParams {
        &self.params
    }

    pub fn from_plot(
        plot: dg_xch_pos2::compact::CompactPlot,
        cancelled: &AtomicBool,
    ) -> Result<Self, Error> {
        Self::from_sorted(plot.params().clone(), plot.fragments(), cancelled)
    }

    /// Check that the fragments are sorted and in range, then pack them.
    pub fn from_sorted(
        params: ProofParams,
        fragments: &[u64],
        cancelled: &AtomicBool,
    ) -> Result<Self, Error> {
        const BUCKETS_PER_JOB: usize = 1 << 14;
        const ROWS_PER_JOB: usize = 1 << 16;
        check_cancelled(cancelled)?;
        let k = u32::from(params.k());
        let shift = (k + 6).min(32);
        let maximum = u64::MAX >> (64 - 2 * k);
        let stopped = || cancelled.load(std::sync::atomic::Ordering::Relaxed);
        if fragments.len() > u32::MAX as usize
            || fragments.last().is_some_and(|&last| last > maximum)
            || fragments
                .par_chunks(ROWS_PER_JOB)
                .enumerate()
                .any(|(job, rows)| {
                    stopped()
                        || (job > 0 && fragments[job * ROWS_PER_JOB - 1] > rows[0])
                        || rows.windows(2).any(|pair| pair[0] > pair[1])
                })
        {
            check_cancelled(cancelled)?;
            return Err(invalid(
                "group member fragments are unsorted or exceed the plot size",
            ));
        }
        let buckets = 1usize << (2 * k - shift);
        let mut starts: Vec<u32> = allocate(buckets + 1)?;
        starts.resize(buckets + 1, fragments.len() as u32);
        starts[..buckets]
            .par_chunks_mut(BUCKETS_PER_JOB)
            .enumerate()
            .for_each(|(job, starts)| {
                let first = (job * BUCKETS_PER_JOB) as u64;
                let mut position = fragments.partition_point(|&v| v >> shift < first);
                for (bucket, start) in (first..).zip(starts) {
                    *start = position as u32;
                    position += fragments[position..]
                        .iter()
                        .take_while(|&&v| v >> shift == bucket)
                        .count();
                }
            });
        check_cancelled(cancelled)?;
        let mut lows: Vec<u32> = allocate(fragments.len())?;
        huge_pages(&mut lows);
        fragments
            .par_iter()
            .map(|&v| v as u32 & (u32::MAX >> (32 - shift)))
            .collect_into_vec(&mut lows);
        Ok(Self {
            params,
            shift,
            starts,
            lows,
        })
    }

    /// The fragments of one region as offsets from its origin: each
    /// bucket's high bits and the low bits of its fragments.
    #[inline]
    fn region(&self, chunk: u64) -> impl Iterator<Item = (u64, &[u32])> {
        let per_region = u32::from(self.params.k()) + 6 - self.shift;
        let first = (chunk << per_region) as usize;
        (0..1usize << per_region).map(move |bucket| {
            let rows =
                self.starts[first + bucket] as usize..self.starts[first + bucket + 1] as usize;
            ((bucket as u64) << self.shift, &self.lows[rows])
        })
    }
}

/// Device-friendly FSE transforms and state transitions, respectively.
pub type GroupEncodingTables = (Vec<[u32; 4]>, Vec<u32>);

/// Build the same FSE tables used by the grouped plot writer.
/// The third transform word is the initial state for that symbol.
pub fn group_encoding_tables() -> Result<GroupEncodingTables, Error> {
    encoding_tables(&normalized_counts(), MAX_SYMBOL)
}

pub(crate) fn encoding_tables(
    counts: &[i16],
    max_symbol: u32,
) -> Result<GroupEncodingTables, Error> {
    let table = build_ctable(counts, max_symbol, LOG)?;
    let mut transforms = Vec::with_capacity(table.symbol_tt.len());
    for symbol in table.symbol_tt {
        let bits = symbol.delta_nb_bits.wrapping_add(1 << 15) >> 16;
        let value = (bits << 16).wrapping_sub(symbol.delta_nb_bits);
        let slot = (value >> bits).wrapping_add_signed(symbol.delta_find_state);
        let initial = table
            .state_table
            .get(slot as usize)
            .ok_or_else(|| invalid("invalid group FSE state"))?;
        transforms.push([
            symbol.delta_nb_bits,
            symbol.delta_find_state as u32,
            u32::from(*initial),
            0,
        ]);
    }
    Ok((
        transforms,
        table.state_table.into_iter().map(u32::from).collect(),
    ))
}

pub(crate) fn write_header(
    output: &mut impl Write,
    magic: &[u8; 5],
    params: &ProofParams,
    meta_group: u8,
    group_size: u16,
    memo: &[u8],
    index_offset: u64,
) -> Result<(), Error> {
    let group = params
        .group_id()
        .ok_or_else(|| invalid("missing plot group ID"))?;
    if params.plot_id() != crate::plot_id_from_group(group, 0, meta_group) {
        return Err(invalid(
            "group header requires member zero and matching meta group",
        ));
    }
    if group_size == 0 || ![112, 128].contains(&memo.len()) {
        return Err(invalid("invalid plot group size or memo"));
    }
    output.write_all(magic)?;
    output.write_all(group.as_ref())?;
    output.write_all(&[params.k(), params.strength()])?;
    output.write_all(&group_size.to_le_bytes())?;
    output.write_all(&[meta_group])?;
    output.write_all(&index_offset.to_le_bytes())?;
    output.write_all(&[memo.len() as u8])?;
    output.write_all(memo)
}

fn index_size(index: &mut Writer, size: u64, expected: u64, rice: u32) -> Result<(), Error> {
    let magnitude = size.abs_diff(expected);
    let field = (magnitude << 1) | u64::from(size < expected);
    index.field_and_unary(field, rice + 1, magnitude >> rice)
}

/// Publish pre-encoded regions of one grouped plot in canonical order. Offsets
/// are relative to the start of the payload, including an end sentinel.
pub fn write_encoded_group<W: Write + Seek>(
    output: &mut W,
    params: &ProofParams,
    meta_group: u8,
    memo: &[u8],
    offsets: &[u32],
    cancelled: &AtomicBool,
    payload: impl FnOnce(&mut W) -> Result<(), Error>,
) -> Result<(), Error> {
    check_cancelled(cancelled)?;
    if offsets.len() != (1usize << (params.k() - 6)) + 1 || offsets[0] != 0 {
        return Err(invalid("invalid encoded group directory"));
    }
    let (expected, rice) = index_params(1);
    // Validate the full directory before writing any payload. The unary
    // part of the code has room for at most 63 one bits.
    const CHECK_ROWS: usize = 1 << 16;
    for start in (0..offsets.len() - 1).step_by(CHECK_ROWS) {
        check_cancelled(cancelled)?;
        let end = (start + CHECK_ROWS + 1).min(offsets.len());
        if offsets[start..end]
            .windows(2)
            .any(|p| p[0] >= p[1] || (u64::from(p[1] - p[0]).abs_diff(expected) >> rice) >= 64)
        {
            return Err(invalid("invalid encoded group region size"));
        }
    }
    let directory = || {
        let mut index = Writer::default();
        index
            .bytes
            .try_reserve(offsets.len())
            .map_err(Error::other)?;
        for (i, pair) in offsets.windows(2).enumerate() {
            if i % CHECK_ROWS == 0 {
                check_cancelled(cancelled)?;
            }
            index_size(&mut index, u64::from(pair[1] - pair[0]), expected, rice)?;
        }
        index.finish();
        Ok::<_, Error>(index.bytes)
    };
    let offset = HEADER_BYTES + memo.len() as u64 + u64::from(offsets[offsets.len() - 1]);
    let write = |out: &mut W| {
        write_header(out, MAGIC, params, meta_group, 1, memo, offset)?;
        payload(out)?;
        check_cancelled(cancelled)?;
        if out.stream_position()? != offset {
            return Err(invalid("encoded group payload length mismatch"));
        }
        Ok(())
    };
    // Large GPU batches can spend tens of milliseconds building a Rice
    // directory. Write the payload concurrently so the pinned slot can
    // be reused sooner. Only the calling thread touches the output.
    let bytes = std::thread::scope(|scope| {
        if offsets.len() > 1 << 20
            && let Ok(worker) = std::thread::Builder::new().spawn_scoped(scope, directory)
        {
            let result = write(output);
            let bytes = worker
                .join()
                .map_err(|_| Error::other("group directory worker panicked"))?;
            result?;
            bytes
        } else {
            // Small directories and hosts without a spare thread stay serial.
            let bytes = directory()?;
            write(output)?;
            Ok(bytes)
        }
    })?;
    output.write_all(&bytes)
}

/// `fill` appends one region to the batch in increasing chunk order. It must
/// leave any fragments already in the vector intact.
pub(crate) fn write(
    output: &mut (impl Write + Seek),
    params: &ProofParams,
    meta_group: u8,
    group_size: u16,
    memo: &[u8],
    cancelled: &AtomicBool,
    mut fill: impl FnMut(u64, &mut Vec<u64>) -> Result<(), Error>,
) -> Result<(), Error> {
    check_cancelled(cancelled)?;
    let mut values = allocate(BATCH_VALUES)?;
    let mut bounds = allocate(BATCH_REGIONS + 1)?;
    write_batches(
        output,
        params,
        meta_group,
        group_size,
        memo,
        cancelled,
        |chunks, table, emit| {
            let mut encoders: [Encoder; MAX_ENCODERS] = std::array::from_fn(|_| Encoder::default());
            let mut start = 0;
            while start < chunks {
                values.clear();
                bounds.clear();
                bounds.push(0);
                for chunk in start..(start + BATCH_REGIONS as u64).min(chunks) {
                    check_cancelled(cancelled)?;
                    fill(chunk, &mut values)?;
                    bounds.push(values.len());
                    if values.len() >= BATCH_VALUES {
                        break;
                    }
                }
                let regions = bounds.len() - 1;
                let jobs = MAX_ENCODERS.min(regions);
                encoders[..jobs]
                    .par_iter_mut()
                    .enumerate()
                    .try_for_each(|(i, encoder)| {
                        let first = i * regions / jobs;
                        let end = (i + 1) * regions / jobs;
                        let run = bounds[first..=end]
                            .windows(2)
                            .map(|b| (0, &values[b[0]..b[1]]));
                        encoder.encode(run, params.k(), group_size, table, cancelled)
                    })?;
                emit(&encoders[..jobs])?;
                start += regions as u64;
            }
            Ok(())
        },
    )
}

/// The single-member compact plot already has globally sorted fragments.
/// Give each encoder a run of regions and start each delta at its region
/// origin, avoiding a serial copy and subtraction for every fragment.
pub(crate) fn write_sorted(
    output: &mut (impl Write + Seek),
    plot: &dg_xch_pos2::compact::CompactPlot,
    meta_group: u8,
    memo: &[u8],
    cancelled: &AtomicBool,
) -> Result<(), Error> {
    let params = plot.params();
    let mut remaining = plot.fragments();
    write_batches(
        output,
        params,
        meta_group,
        1,
        memo,
        cancelled,
        |chunks, table, emit| {
            let jobs = rayon::current_num_threads().clamp(MAX_ENCODERS, MAX_SORTED_ENCODERS);
            let mut storage = allocate(2 * jobs)?;
            storage.resize_with(2 * jobs, Encoder::default);
            let (mut current, mut next) = storage.split_at_mut(jobs);
            let mut encode = |start: u64, encoders: &mut [Encoder]| {
                let stop = (start + BATCH_REGIONS as u64).min(chunks);
                encode_sorted_batch(
                    &mut remaining,
                    start..stop,
                    encoders,
                    params.k(),
                    table,
                    cancelled,
                )
            };
            // No staging copy is needed here. Use that space for one batch
            // of lookahead, keeping the non-Send output on the calling thread.
            let mut regions = encode(0, current)?;
            let mut start = regions as u64;
            while start < chunks {
                let mut pending = Ok(0);
                rayon::in_place_scope(|scope| {
                    scope.spawn(|_| pending = encode(start, next));
                    emit(&current[..jobs.min(regions)])
                })?;
                regions = pending?;
                start += regions as u64;
                std::mem::swap(&mut current, &mut next);
            }
            emit(&current[..jobs.min(regions)])
        },
    )
}

/// Output that accepts writes at independent offsets from several threads.
pub trait PositionedWrite: Sync {
    fn write_all_at(&self, bytes: &[u8], offset: u64) -> Result<(), Error>;
}

impl PositionedWrite for std::fs::File {
    fn write_all_at(&self, bytes: &[u8], offset: u64) -> Result<(), Error> {
        #[cfg(unix)]
        {
            std::os::unix::fs::FileExt::write_all_at(self, bytes, offset)
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileExt;
            let (mut bytes, mut offset) = (bytes, offset);
            while !bytes.is_empty() {
                let n = self.seek_write(bytes, offset)?;
                if n == 0 {
                    return Err(Error::from(std::io::ErrorKind::WriteZero));
                }
                bytes = &bytes[n..];
                offset += n as u64;
            }
            Ok(())
        }
    }
}

// About 2 MiB of payload per encoder, whatever the group size.
const MEMBER_FRAGMENTS_PER_JOB: usize = 1 << 19;

/// Write a group from every member's packed fragments and return the file
/// length. Encoders work on
/// contiguous runs of regions and write their own payload, while the caller
/// assigns offsets and builds the directory in region order. One window of
/// encoded payload is written while the next is being encoded.
pub fn write_members(
    output: &impl PositionedWrite,
    params: &ProofParams,
    meta_group: u8,
    memo: &[u8],
    members: &[GroupMember],
    cancelled: &AtomicBool,
) -> Result<u64, Error> {
    check_cancelled(cancelled)?;
    let group_size = u16::try_from(members.len())
        .ok()
        .filter(|size| *size > 0)
        .ok_or_else(|| invalid("invalid plot group size"))?;
    let k = params.k();
    let chunks = 1u64 << (k - 6);
    if members
        .iter()
        .any(|member| member.params.k() != k || member.lows.is_empty())
    {
        return Err(invalid("plot group member is empty or has another size"));
    }
    let header = |offset: u64| {
        let mut bytes = zeroize::Zeroizing::new(Vec::with_capacity(HEADER_BYTES as usize + 128));
        write_header(
            &mut *bytes,
            MAGIC,
            params,
            meta_group,
            group_size,
            memo,
            offset,
        )?;
        Ok::<_, Error>(bytes)
    };
    output.write_all_at(&header(0)?, 0)?;
    let table = build_ctable(&normalized_counts(), MAX_SYMBOL, LOG)?;
    let (expected, rice) = index_params(group_size);
    let jobs = rayon::current_num_threads().clamp(1, MAX_SORTED_ENCODERS);
    let regions = (MEMBER_FRAGMENTS_PER_JOB / 64 / members.len()).max(1) as u64;
    let mut storage = allocate(2 * jobs)?;
    storage.resize_with(2 * jobs, Encoder::default);
    let (mut current, mut next) = storage.split_at_mut(jobs);
    let encode = |start: u64, encoders: &mut [Encoder]| {
        let stop = (start + regions * encoders.len() as u64).min(chunks);
        let active = (stop - start).div_ceil(regions) as usize;
        encoders[..active]
            .par_iter_mut()
            .enumerate()
            .try_for_each(|(i, encoder)| {
                let first = start + i as u64 * regions;
                let run = first..(first + regions).min(stop);
                encoder.encode_members(members, run, k, &table, cancelled)
            })?;
        Ok::<_, Error>(active)
    };
    let write = |encoders: &[Encoder]| {
        encoders
            .par_iter()
            .try_for_each(|encoder| output.write_all_at(&encoder.payload, encoder.offset))
    };
    let mut offset = HEADER_BYTES + memo.len() as u64;
    let mut index = Writer::default();
    index
        .bytes
        .try_reserve(chunks as usize * 2)
        .map_err(Error::other)?;
    let mut place = |encoders: &mut [Encoder]| {
        for encoder in encoders {
            encoder.offset = offset;
            offset = offset
                .checked_add(encoder.payload.len() as u64)
                .ok_or_else(|| invalid("group index offset overflow"))?;
            for &size in &encoder.sizes {
                index_size(&mut index, size, expected, rice)?;
            }
        }
        Ok::<_, Error>(())
    };
    let profile = std::env::var_os("DGX_POS2_PROFILE").map(|_| std::time::Instant::now());
    let mut active = encode(0, current)?;
    let mut start = regions * active as u64;
    loop {
        place(&mut current[..active])?;
        if start >= chunks {
            write(&current[..active])?;
            break;
        }
        let (written, encoded) = rayon::join(|| write(&current[..active]), || encode(start, next));
        written?;
        active = encoded?;
        start += regions * active as u64;
        std::mem::swap(&mut current, &mut next);
    }
    check_cancelled(cancelled)?;
    index.finish();
    output.write_all_at(&index.bytes, offset)?;
    output.write_all_at(&header(offset)?, 0)?;
    if let Some(started) = profile {
        eprintln!(
            "pos2_group_write members={group_size} encoders={jobs} regions_per_encoder={regions} bytes={} seconds={:.3}",
            offset + index.bytes.len() as u64,
            started.elapsed().as_secs_f64()
        );
    }
    Ok(offset + index.bytes.len() as u64)
}

fn encode_sorted_batch(
    remaining: &mut &[u64],
    chunks: std::ops::Range<u64>,
    encoders: &mut [Encoder],
    k: u8,
    table: &CTable,
    cancelled: &AtomicBool,
) -> Result<usize, Error> {
    // As in the streaming writer, finish the region containing the last
    // budgeted fragment, even if the distribution is skewed.
    let shift = k + 6;
    let mut end = chunks.end;
    if let Some(&last) = remaining.get(BATCH_VALUES - 1) {
        end = end.min((last >> shift) + 1);
    }
    let regions = (end - chunks.start) as usize;
    let count = remaining.partition_point(|&v| v < end << shift);
    let (batch, tail) = remaining.split_at(count);
    *remaining = tail;
    let jobs = encoders.len().min(regions);
    encoders[..jobs]
        .par_iter_mut()
        .enumerate()
        .try_for_each(|(i, encoder)| {
            let first = chunks.start + (i * regions / jobs) as u64;
            let stop = chunks.start + ((i + 1) * regions / jobs) as u64;
            let start = batch.partition_point(|&v| v < first << shift);
            let mut rows = &batch[start..];
            let run = (first..stop).map(|chunk| {
                let limit = (chunk + 1) << shift;
                let len = rows.iter().position(|&v| v >= limit).unwrap_or(rows.len());
                let (values, rest) = rows.split_at(len);
                rows = rest;
                (chunk << shift, values)
            });
            encoder.encode(run, k, 1, table, cancelled)
        })?;
    Ok(regions)
}

type Emit<'a> = dyn FnMut(&[Encoder]) -> Result<(), Error> + 'a;

fn write_batches(
    output: &mut (impl Write + Seek),
    params: &ProofParams,
    meta_group: u8,
    group_size: u16,
    memo: &[u8],
    cancelled: &AtomicBool,
    encode: impl FnOnce(u64, &CTable, &mut Emit<'_>) -> Result<(), Error>,
) -> Result<(), Error> {
    check_cancelled(cancelled)?;
    // Keep the plot-local master key out of the payload buffer, including
    // when cancellation or an early error prevents the first full batch.
    write_header(output, MAGIC, params, meta_group, group_size, memo, 0)?;
    let mut output = BufWriter::with_capacity(OUTPUT_BUFFER_BYTES, output);
    let mut offset = HEADER_BYTES + memo.len() as u64;
    let table = build_ctable(&normalized_counts(), MAX_SYMBOL, LOG)?;
    let chunks = 1u64 << (params.k() - 6);
    let (expected, rice) = index_params(group_size);
    let mut index = Writer::default();
    encode(chunks, &table, &mut |active| {
        // Each encoder owns a contiguous run. Only the caller writes the
        // payload and the continuous Rice bitstream, both in original order.
        for encoder in active {
            check_cancelled(cancelled)?;
            output.write_all(&encoder.payload)?;
            offset = offset
                .checked_add(encoder.payload.len() as u64)
                .ok_or_else(|| invalid("group index offset overflow"))?;
            for &size in &encoder.sizes {
                index_size(&mut index, size, expected, rice)?;
            }
        }
        Ok(())
    })?;
    check_cancelled(cancelled)?;
    index.finish();
    output.write_all(&index.bytes)?;
    output.seek(SeekFrom::Start(42))?;
    output.write_all(&offset.to_le_bytes())?;
    output.seek(SeekFrom::Start(offset + index.bytes.len() as u64))?;
    output.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reader::PlotReader;
    use blst::min_pk::SecretKey;
    use dg_xch_pos2::{Chain, ProofCore, Range, chainer::SearchLimits, plotting::PlotLimits};
    use std::cell::Cell;
    use std::io::Cursor;

    fn memo() -> Vec<u8> {
        let farmer = SecretKey::key_gen_v3(&[13; 32], &[]).unwrap();
        let master = SecretKey::key_gen_v3(&[29; 32], &[]).unwrap();
        [
            vec![4; 32],
            farmer.sk_to_pk().to_bytes().to_vec(),
            master.to_bytes().to_vec(),
        ]
        .concat()
    }

    fn fixture(size: u16) -> (Vec<u8>, Vec<u64>) {
        fixture_for_memo(size, memo(), crate::SignatureProfile::Bls12381Aug)
    }

    #[test]
    fn combined_group_writes_match_separate_fields_across_word_boundaries() {
        let mut packed = Writer::default();
        let mut reference = Writer::default();
        for width in 1..=20 {
            for q in 0..=63 {
                let value = !q;
                packed.field_and_unary(value, width, q).unwrap();
                reference.put(value, width);
                reference.unary(q).unwrap();
            }
        }
        packed.finish();
        reference.finish();
        assert_eq!(packed.bytes, reference.bytes);
        assert!(packed.field_and_unary(0, 20, 64).is_err());
    }

    #[test]
    fn combined_group_fields_match_the_checked_bit_reader() {
        for prefix in 0..8 {
            for width in 1..=20 {
                for quotient in 0..=63 {
                    let mut writer = Writer::default();
                    if prefix > 0 {
                        writer.put(0, prefix);
                    }
                    writer.put(0x9df37, width);
                    writer.unary(quotient).unwrap();
                    writer.finish();
                    for extra in [0, 8] {
                        writer.bytes.extend(std::iter::repeat_n(0xff, extra));
                        let mut fast = Bits::new(&writer.bytes);
                        fast.take(prefix).unwrap();
                        let mut reference = Bits::new(&writer.bytes);
                        reference.take(prefix).unwrap();
                        let expected = (reference.take(width).unwrap(), reference.unary().unwrap());
                        assert_eq!(fast.field_and_unary(width).unwrap(), expected);
                        assert_eq!(fast.position, reference.position);
                    }
                }
            }
        }
        for len in 0..=12 {
            assert!(Bits::new(&[0xff; 12][..len]).field_and_unary(12).is_err());
        }
    }

    #[test]
    fn dgxp_index_must_immediately_follow_the_memo() {
        let memo = memo();
        let id =
            crate::group_id_for_profile(&memo, 2, crate::SignatureProfile::Bls12381Aug).unwrap();
        let params = ProofParams::for_group(id, 0, 3, 18, 2).unwrap();
        let mut header = Vec::new();
        let index_offset = HEADER_BYTES + memo.len() as u64;
        write_header(
            &mut header,
            crate::packed::MAGIC,
            &params,
            3,
            1,
            &memo,
            index_offset,
        )
        .unwrap();
        let file_bytes = index_offset + 8 + (1 << 20);
        let info = inspect(&mut Cursor::new(&header), file_bytes).unwrap();
        assert_eq!(info.chunks, 4);
        assert!(info.is_packed());
        assert!(inspect(&mut Cursor::new(&header), index_offset + 7).is_err());
        for offset in [0, index_offset - 1, index_offset + 1, file_bytes - 8] {
            header[42..50].copy_from_slice(&offset.to_le_bytes());
            assert!(inspect(&mut Cursor::new(&header), file_bytes).is_err());
        }
    }

    fn fixture_for_memo(
        size: u16,
        memo: Vec<u8>,
        profile: crate::SignatureProfile,
    ) -> (Vec<u8>, Vec<u64>) {
        let id = crate::group_id_for_profile(&memo, 2, profile).unwrap();
        let params = ProofParams::for_group(id, 0, 0, 18, 2).unwrap();
        let mut value = 0;
        let values: Vec<_> = (0..64u64)
            .map(|i| {
                value += (11 + (i % 19) * 7003 + (i % 7) * 5107) * u64::from(size);
                value
            })
            .collect();
        let mut dest = Cursor::new(Vec::new());
        write(
            &mut dest,
            &params,
            0,
            size,
            &memo,
            &AtomicBool::new(false),
            |_, region| {
                for i in 0..size {
                    region.extend(values.iter().map(|v| v + u64::from(i) * ((1 << 24) + 13)));
                }
                Ok(())
            },
        )
        .unwrap();
        (dest.into_inner(), values)
    }

    #[derive(Default)]
    struct TestOutput {
        inner: Cursor<Vec<u8>>,
        writes: usize,
        fail_flush: bool,
    }

    impl Write for TestOutput {
        fn write(&mut self, bytes: &[u8]) -> Result<usize, Error> {
            self.writes += 1;
            self.inner.write(bytes)
        }

        fn flush(&mut self) -> Result<(), Error> {
            if self.fail_flush {
                return Err(Error::other("flush failed"));
            }
            Ok(())
        }
    }

    impl Seek for TestOutput {
        fn seek(&mut self, pos: SeekFrom) -> Result<u64, Error> {
            self.inner.seek(pos)
        }
    }

    #[test]
    fn grouped_batches_preserve_region_order_and_coalesce_writes() {
        let memo = memo();
        let id =
            crate::group_id_for_profile(&memo, 2, crate::SignatureProfile::Bls12381Aug).unwrap();
        let params = ProofParams::for_group(id, 0, 0, 18, 2).unwrap();
        let mut dest = TestOutput::default();
        let span = 1u64 << 24;
        // Vary chunk lengths across multiple batches and both ANS prefix lengths.
        let region = |chunk: u64| {
            let count = 64 + chunk % 136;
            (0..count).map(move |i| chunk + i * (span / count))
        };
        let mut next = 0;
        write(
            &mut dest,
            &params,
            0,
            1,
            &memo,
            &AtomicBool::new(false),
            |chunk, values| {
                assert_eq!(chunk, next);
                next += 1;
                values.push(chunk); // Duplicate the first fragment.
                values.extend(region(chunk));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(next, 4096);
        // Reproduce the same regions through the compact single-member path.
        // Chunk zero starts exactly at its origin and every chunk has a duplicate.
        let fragments: Vec<_> = (0..next)
            .flat_map(|chunk| {
                std::iter::once(chunk)
                    .chain(region(chunk))
                    .map(move |v| v + chunk * span)
            })
            .collect();
        let counts = [1 << 18, 0, 0, fragments.len()];
        let cancelled = AtomicBool::new(false);
        let compact = dg_xch_pos2::compact::CompactPlot::from_sorted_fragments(
            params, fragments, counts, &cancelled,
        )
        .unwrap();
        let mut borrowed = TestOutput::default();
        crate::format::write_compact(&mut borrowed, &compact, 0, 0, &memo, &cancelled).unwrap();
        assert_eq!(borrowed.inner, dest.inner);
        // The two paths may split work across different numbers of encoders.
        // Both coalesce payload and index writes after eight header writes.
        assert!(dest.writes < 24);
        assert!(borrowed.writes < 24);
        let bytes = dest.inner.get_ref().len() as u64;
        assert_eq!(dest.inner.position(), bytes);
        let info = inspect(&mut dest.inner, bytes).unwrap();
        let directory = Directory::load(&mut dest.inner, &info, 1 << 20).unwrap();
        for chunk in 0..info.chunks {
            let decoded = directory
                .read(&mut dest.inner, &info, chunk as usize, 1 << 20)
                .unwrap();
            assert!(
                decoded
                    .into_iter()
                    .eq(region(chunk).map(|v| v + chunk * span))
            );
        }
    }

    #[derive(Default)]
    struct Positioned(std::sync::Mutex<Vec<u8>>);

    impl PositionedWrite for Positioned {
        fn write_all_at(&self, bytes: &[u8], offset: u64) -> Result<(), Error> {
            let mut data = self.0.lock().unwrap();
            let end = offset as usize + bytes.len();
            if data.len() < end {
                data.resize(end, 0);
            }
            data[offset as usize..end].copy_from_slice(bytes);
            Ok(())
        }
    }

    #[test]
    fn member_writer_matches_the_streaming_writer_for_every_group_size() {
        let memo = memo();
        let id =
            crate::group_id_for_profile(&memo, 2, crate::SignatureProfile::Bls12381Aug).unwrap();
        let params = ProofParams::for_group(id, 0, 0, 18, 2).unwrap();
        let cancelled = AtomicBool::new(false);
        let span = 1u64 << 24;
        // Members differ in density. Each region repeats its first fragment,
        // and member zero of region zero starts exactly at the origin.
        let region = |member: u64, chunk: u64| {
            let count = 40 + (chunk * 7 + member * 13) % 90;
            std::iter::once(member.min(1) * 5 + chunk % 3)
                .chain((0..count).map(move |i| member.min(1) * 5 + chunk % 3 + i * (span / count)))
                .map(move |v| v + chunk * span)
        };
        for size in [1u64, 2, 5] {
            let members: Vec<Vec<u64>> = (0..size)
                .map(|member| (0..4096).flat_map(|chunk| region(member, chunk)).collect())
                .collect();
            let mut expected = TestOutput::default();
            write(
                &mut expected,
                &params,
                0,
                size as u16,
                &memo,
                &cancelled,
                |chunk, values| {
                    for member in 0..size {
                        values.extend(
                            region(member, chunk).map(|v| v - chunk * span + member * span),
                        );
                    }
                    Ok(())
                },
            )
            .unwrap();
            let pack = |rows: &[u64]| GroupMember::from_sorted(params.clone(), rows, &cancelled);
            let slices: Vec<GroupMember> = members.iter().map(|rows| pack(rows).unwrap()).collect();
            for threads in [1, 3] {
                let actual = Positioned::default();
                rayon::ThreadPoolBuilder::new()
                    .num_threads(threads)
                    .build()
                    .unwrap()
                    .install(|| write_members(&actual, &params, 0, &memo, &slices, &cancelled))
                    .unwrap();
                assert!(actual.0.into_inner().unwrap() == *expected.inner.get_ref());
            }
        }
        // Every member needs a fragment in every region, in sorted order.
        let pack = |rows: &[u64]| GroupMember::from_sorted(params.clone(), rows, &cancelled);
        let full: Vec<u64> = (0..4096).flat_map(|chunk| region(0, chunk)).collect();
        let sparse: Vec<u64> = full.iter().copied().filter(|v| v / span != 77).collect();
        let mut unsorted = full.clone();
        unsorted.swap(1000, 1001);
        assert!(pack(&unsorted).is_err());
        assert!(pack(&[1 << 36]).is_err());
        for bad in [&sparse[..], &[][..]] {
            let output = Positioned::default();
            let members = [pack(&full).unwrap(), pack(bad).unwrap()];
            assert!(write_members(&output, &params, 0, &memo, &members, &cancelled).is_err());
        }
        let members = [pack(&full).unwrap()];
        assert!(members[0].memory_bytes() < full.len() as u64 * 5);
        cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        let output = Positioned::default();
        assert!(write_members(&output, &params, 0, &memo, &members, &cancelled).is_err());
        assert!(output.0.into_inner().unwrap().is_empty());
        assert!(pack(&full).is_err());
    }

    /// K28 fragments are wider than a region's 32 kept bits, so each region
    /// spans four buckets. Sparse buckets and bucket edges must round-trip.
    #[test]
    fn packed_members_keep_every_fragment_across_region_buckets() {
        let id =
            crate::group_id_for_profile(&memo(), 2, crate::SignatureProfile::Bls12381Aug).unwrap();
        let params = ProofParams::for_group(id, 0, 0, 28, 2).unwrap();
        let cancelled = AtomicBool::new(false);
        let span = 1u64 << 34;
        let rows = vec![
            0,
            u64::from(u32::MAX),
            1 << 32,
            (3 << 32) + 7,
            span - 1,
            span,
            5 * span + (2 << 32),
            5 * span + (2 << 32),
            (1 << 56) - 1,
        ];
        let member = GroupMember::from_sorted(params, &rows, &cancelled).unwrap();
        let unpack = |chunk: u64| -> Vec<u64> {
            member
                .region(chunk)
                .flat_map(|(bucket, lows)| lows.iter().map(move |&low| bucket | u64::from(low)))
                .map(|offset| chunk * span + offset)
                .collect()
        };
        assert_eq!(unpack(0), rows[..5]);
        assert_eq!(unpack(1), rows[5..6]);
        assert_eq!(unpack(5), rows[6..8]);
        assert!(unpack(6).is_empty());
        assert_eq!(unpack((1 << 22) - 1), rows[8..]);
    }

    #[test]
    fn rejects_impossible_distinct_counts_before_encoding() {
        let mut encoder = Encoder::default();
        let table = build_ctable(&normalized_counts(), MAX_SYMBOL, LOG).unwrap();
        let values: Vec<_> = (0..=max_chunk_fragments(28, 1) as u64).collect();
        let cancelled = AtomicBool::new(false);
        let err = encoder
            .encode(
                std::iter::once((0, values.as_slice())),
                28,
                1,
                &table,
                &cancelled,
            )
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(encoder.high.is_empty());
    }

    #[test]
    fn sorted_writer_handles_one_worker_and_a_region_larger_than_the_batch() {
        let (expected, values) = fixture(1);
        let memo = memo();
        let id = crate::group_id_for_profile(&memo, 2, Default::default()).unwrap();
        let params = ProofParams::for_group(id, 0, 0, 18, 2).unwrap();
        let cancelled = AtomicBool::new(false);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let write_skewed = |chunks: u64| -> Result<Vec<u8>, Error> {
            // Duplicates force the first batch to end after just one region.
            // The remaining distinct values still have to be encoded with it.
            let mut fragments = vec![values[0]; BATCH_VALUES + 1];
            for chunk in 0..chunks {
                fragments.extend(values.iter().map(|v| v + (chunk << 24)));
            }
            let counts = [1 << 18, 0, 0, fragments.len()];
            let plot = dg_xch_pos2::compact::CompactPlot::from_sorted_fragments(
                params.clone(),
                fragments,
                counts,
                &cancelled,
            )?;
            let mut output = Cursor::new(Vec::new());
            pool.install(|| write_sorted(&mut output, &plot, 0, &memo, &cancelled))?;
            Ok(output.into_inner())
        };
        assert_eq!(write_skewed(4096).unwrap(), expected);
        // A missing final region fails in the lookahead batch.
        let error = write_skewed(4095).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn sorted_single_member_rejects_missing_regions_and_honors_cancellation() {
        let memo = memo();
        let id = crate::group_id_for_profile(&memo, 2, Default::default()).unwrap();
        let params = ProofParams::for_group(id, 0, 3, 18, 2).unwrap();
        let cancelled = AtomicBool::new(false);
        let compact = dg_xch_pos2::compact::CompactPlot::from_sorted_fragments(
            params,
            vec![0, 12, 34, 2 << 24],
            [1 << 18, 0, 0, 4],
            &cancelled,
        )
        .unwrap();
        let mut dest = TestOutput::default();
        assert!(write_sorted(&mut dest, &compact, 3, &memo, &cancelled).is_err());
        cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut dest = TestOutput::default();
        let error = write_sorted(&mut dest, &compact, 3, &memo, &cancelled).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
        assert_eq!(dest.writes, 0);
    }

    /// Regions read through checkpoints must match a decode of the whole
    /// size list, on a first open and on a cached one. A file whose list
    /// differs from the cached checkpoints is an error, never wrong data.
    #[test]
    fn checkpointed_offsets_match_the_whole_size_list() {
        let (mut bytes, _) = fixture(3);
        let info = inspect(&mut Cursor::new(&bytes), bytes.len() as u64).unwrap();
        let chunks = info.chunks as usize;
        assert!(chunks > 4 * STRIDE);
        let mut input = Cursor::new(&bytes);
        Directory::verify(&mut input, &info).unwrap();
        let first = Directory::load(&mut input, &info, 1 << 20).unwrap();
        let all = first.offsets(&mut input, 0, chunks).unwrap();
        assert_eq!(all.len(), chunks + 1);
        assert_eq!(*all.last().unwrap(), first.index_offset);
        let cached = Directory::load(&mut input, &info, 1 << 20).unwrap();
        assert!(Arc::ptr_eq(&first.points, &cached.points));
        for (start, count) in [
            (0, 1),
            (STRIDE - 1, 1),
            (STRIDE - 1, 2),
            (STRIDE, STRIDE),
            (3 * STRIDE + 17, 300),
            (chunks - 1, 1),
        ] {
            assert_eq!(
                cached.offsets(&mut input, start, count).unwrap(),
                all[start..=start + count]
            );
        }
        assert!(cached.offsets(&mut input, chunks, 1).is_err());
        assert!(cached.offsets(&mut input, 0, 0).is_err());
        // Swap two neighbouring sizes inside the list. Its length and the
        // header stay the same, so the cached checkpoints are still found.
        let list = first.index_offset as usize;
        let before = bytes.clone();
        let target = (list + 40..bytes.len() - 8)
            .find(|&i| bytes[i] != bytes[i + 1])
            .unwrap();
        bytes.swap(target, target + 1);
        assert_ne!(bytes, before);
        let mut input = Cursor::new(&bytes);
        assert!(Directory::verify(&mut input, &info).is_err());
        let stale = Directory::load(&mut input, &info, 1 << 20).unwrap();
        assert!(Arc::ptr_eq(&first.points, &stale.points));
        assert!(stale.offsets(&mut input, 0, chunks).is_err());
    }

    #[test]
    fn k18_preencoded_group_matches_canonical_file() {
        let (expected, _) = fixture(1);
        let mut input = Cursor::new(&expected);
        let info = inspect(&mut input, expected.len() as u64).unwrap();
        let directory = Directory::load(&mut input, &info, 1 << 20).unwrap();
        let all = directory.offsets(&mut input, 0, directory.chunks).unwrap();
        let start = all[0];
        let end = *all.last().unwrap();
        let offsets: Vec<u32> = all
            .iter()
            .map(|offset| u32::try_from(*offset - start).unwrap())
            .collect();
        let params = ProofParams::for_group(info.group_id.unwrap().into(), 0, 0, 18, 2).unwrap();
        let mut dest = Cursor::new(Vec::new());
        write_encoded_group(
            &mut dest,
            &params,
            0,
            &expected[HEADER_BYTES as usize..start as usize],
            &offsets,
            &AtomicBool::new(false),
            |output| output.write_all(&expected[start as usize..end as usize]),
        )
        .unwrap();
        assert_eq!(dest.position(), expected.len() as u64);
        assert_eq!(dest.into_inner(), expected);
    }

    #[test]
    fn large_preencoded_directory_overlaps_payload_and_checks_boundaries() {
        let memo = memo();
        let id =
            crate::group_id_for_profile(&memo, 2, crate::SignatureProfile::Bls12381Aug).unwrap();
        let params = ProofParams::for_group(id, 0, 0, 26, 2).unwrap();
        let cancelled = AtomicBool::new(false);
        let mut offsets: Vec<u32> = (0..=1 << 20).collect();
        let mut dest = Cursor::new(Vec::new());
        let end = offsets.len() - 1;
        for (i, bad) in [(65536, 65535), (65537, 65535), (end, end as u32 + 2048)] {
            offsets[i] = bad;
            let err =
                write_encoded_group(&mut dest, &params, 0, &memo, &offsets, &cancelled, |_| {
                    panic!("invalid directory reached the payload writer")
                })
                .unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
            assert!(dest.get_ref().is_empty());
            offsets[i] = i as u32;
        }
        write_encoded_group(&mut dest, &params, 0, &memo, &offsets, &cancelled, |out| {
            out.write_all(&vec![0; end])
        })
        .unwrap();
        let start = HEADER_BYTES as usize + memo.len() + end;
        let mut serial = Writer::default();
        let (expected, rice) = index_params(1);
        for _ in 0..end {
            index_size(&mut serial, 1, expected, rice).unwrap();
        }
        serial.finish();
        assert_eq!(&dest.get_ref()[start..], serial.bytes);
    }

    #[test]
    fn k18_preencoded_group_rejects_bad_offsets_lengths_and_cancellation() {
        let memo = memo();
        let id =
            crate::group_id_for_profile(&memo, 2, crate::SignatureProfile::Bls12381Aug).unwrap();
        let params = ProofParams::for_group(id, 0, 0, 18, 2).unwrap();
        let offsets: Vec<u32> = (0..=4096).map(|chunk| chunk * 235).collect();
        let cancelled = AtomicBool::new(false);
        let reject = |offsets: &[u32]| {
            let mut dest = Cursor::new(Vec::new());
            let error =
                write_encoded_group(&mut dest, &params, 0, &memo, offsets, &cancelled, |_| {
                    panic!("invalid directory reached the payload writer")
                })
                .unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
            assert!(dest.get_ref().is_empty());
        };
        reject(&[]);
        reject(&offsets[1..]);
        reject(&offsets[..offsets.len() - 1]);
        for (position, value) in [(0, 1), (2, offsets[1]), (2, offsets[1] - 1)] {
            let mut invalid = offsets.clone();
            invalid[position] = value;
            reject(&invalid);
        }
        let mut dest = Cursor::new(Vec::new());
        let error = write_encoded_group(
            &mut dest,
            &params,
            0,
            &memo,
            &offsets,
            &cancelled,
            |output| output.write_all(&[0; 4]),
        )
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        let mut dest = Cursor::new(Vec::new());
        let error = write_encoded_group(&mut dest, &params, 0, &memo, &offsets, &cancelled, |_| {
            cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
        assert_eq!(dest.position(), HEADER_BYTES + memo.len() as u64);
    }

    #[test]
    fn grouped_writer_stops_on_cancellation_and_reports_flush_failure() {
        let memo = memo();
        let id =
            crate::group_id_for_profile(&memo, 2, crate::SignatureProfile::Bls12381Aug).unwrap();
        let params = ProofParams::for_group(id, 0, 0, 18, 2).unwrap();
        let cancelled = AtomicBool::new(false);
        let mut dest = TestOutput::default();
        let error = write(
            &mut dest,
            &params,
            0,
            1,
            &memo,
            &cancelled,
            |chunk, values| {
                assert!(chunk <= 17);
                values.extend([0, 12, 34]);
                if chunk == 17 {
                    cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
                }
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
        let mut dest = TestOutput {
            fail_flush: true,
            ..TestOutput::default()
        };
        let error = write(
            &mut dest,
            &params,
            0,
            1,
            &memo,
            &AtomicBool::new(false),
            |_, values| {
                values.extend([0, 12, 34]);
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "flush failed");
    }

    #[test]
    fn group_bit_writer_handles_full_width_unary_across_word_boundaries() {
        let mut writer = Writer::default();
        for prefix in 1..=64 {
            writer.put(u64::MAX, prefix);
            writer.unary(63).unwrap();
        }
        writer.finish();
        let mut bits = Bits::new(&writer.bytes);
        for prefix in 1..=64 {
            assert_eq!(bits.take(prefix).unwrap(), u64::MAX >> (64 - prefix));
            assert_eq!(bits.unary().unwrap(), 63);
        }
        bits.finish().unwrap();
    }

    #[test]
    fn reference_group_chunk_and_directory_match_chia_pos2_1_0_1() {
        // Chia's PlotGroupFile::writeData with the same 64 fragments per
        // region emits this exact payload and Rice-coded directory at k18.
        let (bytes, values) = fixture(1);
        assert_eq!(
            hex::encode(dg_xch_core::utils::hash_256(&bytes[51 + 112..])),
            "11798b4f1822854380efcface7ca831bcfd687844d09ce87ca8c3c958ecd0548"
        );
        let mut reader = PlotReader::from_reader(Cursor::new(&bytes), false, 1 << 20).unwrap();
        assert_eq!(reader.info.chunks, 4096);
        let base = 4095 * (1u64 << 24);
        assert_eq!(
            reader
                .fragments_in_range(
                    Range {
                        start: base,
                        end: base + (1 << 24) - 1
                    },
                    &AtomicBool::new(false)
                )
                .unwrap(),
            values.iter().map(|v| v + base).collect::<Vec<_>>()
        );
        let mut invalid_bytes = bytes.clone();
        *invalid_bytes.last_mut().unwrap() ^= 16;
        // The size list was decoded once above. A reopened file is checked
        // where it is read, so the damaged end shows with the last region.
        assert!(
            PlotReader::from_reader(Cursor::new(invalid_bytes), false, 1 << 20)
                .and_then(|mut reader| {
                    reader.fragments_in_range(
                        Range {
                            start: base,
                            end: base + (1 << 24) - 1,
                        },
                        &AtomicBool::new(false),
                    )
                })
                .is_err()
        );
        let mut invalid_bytes = bytes;
        invalid_bytes[5] ^= 1;
        assert!(crate::inspect_reader(&mut Cursor::new(invalid_bytes)).is_err());
    }

    #[test]
    fn grouped_falcon_memo_binds_each_member_to_public_key_commitments() {
        let req = crate::falcon::FalconPlotRequest {
            plot_public_key_id: [7; 48],
            pool: crate::PoolBinding::Contract([13; 32]),
            k: 18,
            strength: 2,
            index: 0,
            meta_group: 0,
            testnet: true,
        };
        let (base, memo) = req.identity_for_format(true).unwrap();
        let (bytes, _) = fixture_for_memo(2, memo.clone(), crate::SignatureProfile::FnDsa512V2);
        let mut disk = PlotReader::from_reader(Cursor::new(&bytes), true, 1 << 20).unwrap();
        assert_eq!(disk.params(), &base);
        assert_eq!(
            disk.info.signature_profile,
            crate::SignatureProfile::FnDsa512V2
        );
        disk.select_group_member(1).unwrap();
        assert_ne!(disk.params().plot_id(), base.plot_id());
        let mut corrupt = bytes;
        corrupt[51 + 40] ^= 1;
        assert!(crate::inspect_reader(&mut Cursor::new(corrupt)).is_err());
    }
    #[test]
    fn group_member_selection_returns_its_own_fragments_and_plot_id() {
        let (bytes, values) = fixture(2);
        let mut reader = PlotReader::from_reader(Cursor::new(bytes), true, 1 << 20).unwrap();
        let cancelled = AtomicBool::new(false);
        assert!(reader.group_chunk(0, 1024, &cancelled).unwrap().is_none());
        let chunk = reader.group_chunk(0, 1 << 20, &cancelled).unwrap().unwrap();
        assert_eq!(chunk.member(0).unwrap(), values);
        assert_eq!(
            chunk.member(1).unwrap(),
            values.iter().map(|v| v + 13).collect::<Vec<_>>()
        );
        assert!(chunk.member(2).is_err());
        let first = reader.info.plot_id;
        let range = Range {
            start: 0,
            end: (1 << 24) - 1,
        };
        assert_eq!(
            reader
                .fragments_in_range(range, &AtomicBool::new(false))
                .unwrap(),
            values
        );
        reader.select_group_member(1).unwrap();
        assert_ne!(first, reader.info.plot_id);
        assert_eq!(reader.params().plot_id().const_bytes(), reader.info.plot_id);
        assert_eq!(
            reader
                .fragments_in_range(range, &AtomicBool::new(false))
                .unwrap(),
            values.iter().map(|v| v + 13).collect::<Vec<_>>()
        );
        assert!(reader.select_group_member(2).is_err());
    }

    struct LimitedReads<'a> {
        input: Cursor<&'a [u8]>,
        left: &'a Cell<usize>,
    }

    impl Read for LimitedReads<'_> {
        fn read(&mut self, buf: &mut [u8]) -> Result<usize, Error> {
            let Some(left) = self.left.get().checked_sub(1) else {
                return Err(Error::other("source unavailable"));
            };
            self.left.set(left);
            self.input.read(buf)
        }
    }

    impl Seek for LimitedReads<'_> {
        fn seek(&mut self, pos: SeekFrom) -> Result<u64, Error> {
            self.input.seek(pos)
        }
    }

    fn limited_reader<'a>(bytes: &'a [u8], left: &'a Cell<usize>) -> PlotReader<LimitedReads<'a>> {
        let input = LimitedReads {
            input: Cursor::new(bytes),
            left,
        };
        PlotReader::from_reader(input, false, 1 << 20).unwrap()
    }

    const SEARCH: SearchLimits = SearchLimits {
        max_hashes: 10_000_000,
        max_results: 1024,
    };

    #[test]
    fn group_scan_reads_four_regions_and_matches_independent_member_lookups() {
        let running = AtomicBool::new(false);
        for size in [1, 3] {
            let (bytes, _) = fixture(size);
            let left = Cell::new(usize::MAX);
            let mut reader = limited_reader(&bytes, &left);
            let mut reference =
                PlotReader::from_reader(Cursor::new(&bytes), false, 1 << 20).unwrap();
            for nonce in 0..4 {
                let challenge = [nonce; 32].into();
                // Each region takes one read of the size list and one of the payload.
                left.set(8);
                reader.prepare_group_challenge(challenge, &running).unwrap();
                assert_eq!(left.get(), if size == 1 { 8 } else { 0 });
                for index in 0..size {
                    reader.select_group_member(index).unwrap();
                    reference.select_group_member(index).unwrap();
                    assert_eq!(
                        reader.qualities(challenge, SEARCH, &running).unwrap(),
                        reference.qualities(challenge, SEARCH, &running).unwrap()
                    );
                }
                assert_eq!(left.get(), 0);
                reader.select_group_member(0).unwrap();
                assert!(reader.qualities(challenge, SEARCH, &running).is_err());
            }
        }
    }

    #[test]
    fn group_snapshot_is_discarded_on_errors_new_scans_and_proofs() {
        let (bytes, values) = fixture(2);
        let left = Cell::new(usize::MAX);
        let mut reader = limited_reader(&bytes, &left);
        let running = AtomicBool::new(false);
        let challenge = [7; 32].into();
        let prepare = |reader: &mut PlotReader<LimitedReads<'_>>| {
            reader.select_group_member(0).unwrap();
            left.set(8);
            reader.prepare_group_challenge(challenge, &running).unwrap();
            assert_eq!(left.get(), 0);
        };

        prepare(&mut reader);
        assert!(reader.qualities([8; 32].into(), SEARCH, &running).is_err());
        assert!(reader.qualities(challenge, SEARCH, &running).is_err());

        prepare(&mut reader);
        reader.select_group_member(1).unwrap();
        assert!(reader.qualities(challenge, SEARCH, &running).is_err());

        prepare(&mut reader);
        let cancelled = AtomicBool::new(true);
        assert!(reader.qualities(challenge, SEARCH, &cancelled).is_err());
        assert!(reader.qualities(challenge, SEARCH, &running).is_err());

        prepare(&mut reader);
        let limited = SearchLimits {
            max_hashes: 0,
            ..SEARCH
        };
        assert!(reader.qualities(challenge, limited, &running).is_err());
        reader.select_group_member(1).unwrap();
        assert!(reader.qualities(challenge, SEARCH, &running).is_err());

        prepare(&mut reader);
        left.set(2);
        assert!(reader.prepare_group_challenge(challenge, &running).is_err());
        assert!(reader.qualities(challenge, SEARCH, &running).is_err());

        prepare(&mut reader);
        let core = ProofCore::new(reader.params().clone()).unwrap();
        let range = core.select_challenge_sets(challenge).ranges[0];
        let chain = Chain {
            fragments: [range.start + values[0]; 16],
        };
        // Even an exact hit must check the fragment against the source again.
        let error = reader
            .prove(&chain, challenge, PlotLimits::default(), &running)
            .unwrap_err();
        assert_eq!(error.to_string(), "source unavailable");
        assert!(reader.qualities(challenge, SEARCH, &running).is_err());
    }
}
