//! Experimental DGX storage for PoS2 groups. The plot identity,
//! fragment space, challenge selection and proof format are unchanged.
//!
//! DGXP v1 follows a grouped plot header. Each member stores complete
//! rectangles and a three-level guide for coding residual suffixes. Bundled
//! rows use nine weighted bits, individual regions use seven. Only the
//! probabilities are approximate.
//!
//! The separate DGXT namespace keeps the earlier experiments available
//! for comparisons without assigning them published DGXP versions.
mod codec;
mod dense;
pub(crate) mod indexed;
pub(crate) mod ranked;
pub use indexed::accelerator::{
    INDEXED_LIST_LIMIT, IndexedMember, indexed_encoding_tables, write_indexed_encoded,
    write_indexed_members,
};
pub use indexed::{create_indexed_with_engine, transcode_indexed, write_indexed_compact};
pub use ranked::{
    LayeredGuide, LayeredMember, RankedMember, RectangleTable, create_layered_with_engine,
    create_ranked_with_engine, create_rectangles_with_engine, layered_reader_bytes,
    ranked_reader_bytes, rectangle_reader_bytes, restore_ranked, transcode_layered,
    transcode_ranked, transcode_rectangles, write_layered_group, write_ranked_group,
    write_rectangle_group,
};

use crate::{
    PlotInfo, PlotRequest, PreparedGroup, SignatureProfile, group, invalid, reader::PlotReader,
};
use dg_xch_pos2::{
    compact::CompactPlot,
    compute::{allocate, check_cancelled},
    params::ProofParams,
    plotting::PlotLimits,
};
use std::io::{BufWriter, Read, Result, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;

/// DGXP v1 stores one eight-byte absolute end per member. New k28 groups
/// put this index immediately after the memo. Older groups and smaller
/// sizes put it at EOF. A private Golomb test build used this signature
/// with at least 1,024 trailer bytes for exactly one member. Group
/// inspection rejects that layout before opening any regions.
pub const MAGIC: &[u8; 5] = b"DGXP\x01";
pub const LAYERED_MAGIC: &[u8; 5] = MAGIC;
pub const GOLOMB_MAGIC: &[u8; 5] = b"DGXTG";
pub const DENSE_MAGIC: &[u8; 5] = b"DGXTD";
pub const INDEXED_MAGIC: &[u8; 5] = b"DGXTI";
pub const RANKED_MAGIC: &[u8; 5] = b"DGXTR";
pub const RECTANGLE_MAGIC: &[u8; 5] = b"DGXTX";
pub const REGION_BITS: u8 = 8;
pub const DENSE_BITS: u8 = 11;
pub const INDEXED_BITS: u8 = 10;
pub const RANKED_BITS: u8 = 7;
/// A rectangle test directory entry indexes a run of 256 ranked regions.
pub const RECTANGLE_BITS: u8 = RANKED_BITS + 8;
/// DGXP v1 has one directory entry per 512 weighted regions.
pub const LAYERED_BITS: u8 = RANKED_BITS + 9;

/// Recognize the canonical format and explicitly tagged test layouts.
pub fn known_magic(magic: &[u8]) -> bool {
    [
        MAGIC,
        GOLOMB_MAGIC,
        DENSE_MAGIC,
        INDEXED_MAGIC,
        RANKED_MAGIC,
        RECTANGLE_MAGIC,
    ]
    .iter()
    .any(|&tag| tag == magic)
}

const ESCAPE: u8 = 255;

/// Select a single-member DGXT test layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    Packed,
    Dense,
}

impl Layout {
    fn bits(self) -> u8 {
        match self {
            Self::Packed => REGION_BITS,
            Self::Dense => DENSE_BITS,
        }
    }

    fn magic(self) -> &'static [u8; 5] {
        match self {
            Self::Packed => GOLOMB_MAGIC,
            Self::Dense => DENSE_MAGIC,
        }
    }
}

pub fn destination(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("dgplot"))
}

// A region typically occupies about (k + 1.5) * 2^REGION_BITS bits.
// Center the 255 one-byte lengths around that estimate.
fn bias(k: u8) -> usize {
    ((2 * usize::from(k) + 3) << (REGION_BITS - 4)) - 127
}

fn put_size(layout: Layout, directory: &mut Vec<u8>, k: u8, len: usize) -> Result<()> {
    if layout == Layout::Dense {
        if !dense::valid_size(k, len) {
            return Err(invalid("invalid dense region length"));
        }
        let size = u16::try_from(len).map_err(|_| invalid("dense region too large"))?;
        directory.extend_from_slice(&size.to_le_bytes());
        return Ok(());
    }
    if !codec::valid_size(k, len) {
        return Err(invalid("invalid packed region length"));
    }
    let relative = len.wrapping_sub(bias(k));
    if relative < usize::from(ESCAPE) {
        directory.push(relative as u8);
    } else {
        directory.push(ESCAPE);
        directory.extend_from_slice(&(len as u16).to_le_bytes());
    }
    Ok(())
}

pub(crate) struct Directory {
    offsets: Vec<u32>,
    k: u8,
    layout: Layout,
}

impl Directory {
    pub(crate) fn load(
        input: &mut (impl Read + Seek),
        info: &PlotInfo,
        budget: u64,
    ) -> Result<Self> {
        input.seek(SeekFrom::Start(42))?;
        let end = crate::read_u64(input)?;
        let size = info
            .file_bytes
            .checked_sub(end)
            .ok_or_else(|| invalid("bad packed index offset"))?;
        if !(info.chunks..=3 * info.chunks).contains(&size)
            || end > u64::from(u32::MAX)
            || (info.chunks + 1) * 4 + size + 65536 > budget
        {
            return Err(invalid(
                "invalid packed directory or insufficient reader budget",
            ));
        }
        let layout = if info.is_dense() {
            Layout::Dense
        } else {
            Layout::Packed
        };
        let mut bytes = allocate(size as usize)?;
        bytes.resize(size as usize, 0);
        input.seek(SeekFrom::Start(end))?;
        input.read_exact(&mut bytes)?;
        let mut data = bytes.as_slice();
        let mut offsets = allocate(info.chunks as usize + 1)?;
        let mut offset = group::HEADER_BYTES + if info.portable { 112 } else { 128 };
        offsets.push(offset as u32);
        let bias = bias(info.k);
        for _ in 0..info.chunks {
            let len = if layout == Layout::Dense {
                let (pair, rest) = data
                    .split_first_chunk::<2>()
                    .ok_or_else(|| invalid("short dense directory"))?;
                data = rest;
                let len = usize::from(u16::from_le_bytes(*pair));
                if !dense::valid_size(info.k, len) {
                    return Err(invalid("invalid dense region length"));
                }
                len
            } else {
                let (&code, rest) = data
                    .split_first()
                    .ok_or_else(|| invalid("short packed directory"))?;
                data = rest;
                if code == ESCAPE {
                    let (pair, rest) = data
                        .split_first_chunk::<2>()
                        .ok_or_else(|| invalid("short packed length"))?;
                    data = rest;
                    let len = usize::from(u16::from_le_bytes(*pair));
                    if len.wrapping_sub(bias) < usize::from(ESCAPE)
                        || !codec::valid_size(info.k, len)
                    {
                        return Err(invalid("noncanonical packed length"));
                    }
                    len
                } else {
                    bias + usize::from(code)
                }
            };
            offset += len as u64;
            if offset > end {
                return Err(invalid("packed region past directory"));
            }
            offsets.push(offset as u32);
        }
        if !data.is_empty() || offset != end {
            return Err(invalid("packed directory does not cover payload exactly"));
        }
        Ok(Self {
            offsets,
            k: info.k,
            layout,
        })
    }

    pub(crate) fn read(&self, input: &mut (impl Read + Seek), index: usize) -> Result<Vec<u64>> {
        let pair = self
            .offsets
            .get(index..)
            .and_then(|s| s.first_chunk::<2>())
            .ok_or_else(|| invalid("packed region out of range"))?;
        let size = (pair[1] - pair[0]) as usize;
        let mut bytes = allocate(size)?;
        bytes.resize(size, 0);
        input.seek(SeekFrom::Start(u64::from(pair[0])))?;
        input.read_exact(&mut bytes)?;
        let mut fragments = Vec::new();
        let base = (index as u64) << (self.k + self.layout.bits());
        match self.layout {
            Layout::Packed => codec::decode(&bytes, self.k, base, &mut fragments)?,
            Layout::Dense => dense::decode(&bytes, self.k, base, &mut fragments)?,
        }
        Ok(fragments)
    }
}

/// Append a sorted, duplicate-free region of absolute fragments.
pub fn encode_region(values: &[u64], k: u8, base: u64, output: &mut Vec<u8>) -> Result<()> {
    codec::encode(values, k, base, output)
}

/// Encode one dense region using the same stream as the CUDA writer.
pub fn encode_dense_region(values: &[u64], k: u8, base: u64, output: &mut Vec<u8>) -> Result<()> {
    dense::encode(values, k, base, output)
}

/// Encoding transforms and FSE states for the dense CUDA writer.
pub fn dense_encoding_tables() -> Result<group::GroupEncodingTables> {
    group::encoding_tables(&dense::counts(), 43)
}

impl Layout {
    fn directory_capacity(self, chunks: usize) -> usize {
        match self {
            Self::Dense => chunks * 2,
            Self::Packed => chunks,
        }
    }

    /// Write pre-encoded regions from a device, with a sentinel after the last one.
    #[allow(clippy::too_many_arguments)]
    pub fn write_encoded<W: Write + Seek>(
        self,
        output: &mut W,
        params: &ProofParams,
        meta_group: u8,
        memo: &[u8],
        offsets: &[u32],
        cancelled: &AtomicBool,
        payload: impl FnOnce(&mut W) -> Result<()>,
    ) -> Result<()> {
        check_cancelled(cancelled)?;
        let count = 1usize << (params.k() - self.bits());
        if offsets.len() != count + 1 || offsets[0] != 0 || offsets[count] == 0 {
            return Err(invalid("wrong packed region count or first offset"));
        }
        let mut directory = allocate(self.directory_capacity(count))?;
        for (i, pair) in offsets.windows(2).enumerate() {
            if i % 65536 == 0 {
                check_cancelled(cancelled)?;
            }
            let len = pair[1]
                .checked_sub(pair[0])
                .ok_or_else(|| invalid("reversed packed region"))?;
            put_size(self, &mut directory, params.k(), len as usize)?;
        }
        let end = group::HEADER_BYTES + memo.len() as u64 + u64::from(offsets[count]);
        if end > u64::from(u32::MAX) {
            return Err(invalid("packed plot exceeds 32-bit address space"));
        }
        group::write_header(output, self.magic(), params, meta_group, 1, memo, end)?;
        payload(output)?;
        check_cancelled(cancelled)?;
        if output.stream_position()? != end {
            return Err(invalid("packed payload length mismatch"));
        }
        output.write_all(&directory)
    }
}

fn write(
    layout: Layout,
    output: &mut (impl Write + Seek),
    params: &ProofParams,
    meta_group: u8,
    memo: &[u8],
    cancelled: &AtomicBool,
    mut fill: impl FnMut(usize, &mut Vec<u64>) -> Result<()>,
) -> Result<()> {
    check_cancelled(cancelled)?;
    let k = params.k();
    let bits = layout.bits();
    let chunks = 1usize << (k - bits);
    let mut directory = allocate(layout.directory_capacity(chunks))?;
    let mut values = allocate(1 << bits)?;
    let mut bytes = Vec::new();
    group::write_header(output, layout.magic(), params, meta_group, 1, memo, 0)?;
    let mut output = BufWriter::with_capacity(256 << 10, output);
    let mut end = group::HEADER_BYTES + memo.len() as u64;
    for index in 0..chunks {
        check_cancelled(cancelled)?;
        values.clear();
        bytes.clear();
        fill(index, &mut values)?;
        let base = (index as u64) << (k + bits);
        match layout {
            Layout::Packed => codec::encode(&values, k, base, &mut bytes)?,
            Layout::Dense => dense::encode(&values, k, base, &mut bytes)?,
        }
        put_size(layout, &mut directory, k, bytes.len())?;
        output.write_all(&bytes)?;
        end += bytes.len() as u64;
        if end > u64::from(u32::MAX) {
            return Err(invalid("packed plot exceeds 32-bit address space"));
        }
    }
    check_cancelled(cancelled)?;
    if end == group::HEADER_BYTES + memo.len() as u64 {
        return Err(invalid("empty packed payload"));
    }
    output.write_all(&directory)?;
    output.seek(SeekFrom::Start(42))?;
    output.write_all(&end.to_le_bytes())?;
    output.seek(SeekFrom::Start(end + directory.len() as u64))?;
    output.flush()
}

/// Write a single DGXP v1 member using the plotter memory budget.
pub fn write_compact(
    output: &mut (impl Write + Seek),
    plot: CompactPlot,
    meta_group: u8,
    memo: &[u8],
    memory_bytes: u64,
    cancelled: &AtomicBool,
) -> Result<()> {
    let first = plot.params().clone();
    let mut input = Some(plot);
    write_layered_group(output, &first, meta_group, 1, memo, cancelled, |_| {
        let plot = input
            .take()
            .ok_or_else(|| invalid("unexpected second plot member"))?;
        LayeredMember::from_plot(plot, memory_bytes, cancelled)
    })
}

impl Layout {
    pub fn write_compact(
        self,
        output: &mut (impl Write + Seek),
        plot: &CompactPlot,
        meta_group: u8,
        memo: &[u8],
        cancelled: &AtomicBool,
    ) -> Result<()> {
        let mut rest = plot.fragments();
        let shift = plot.params().k() + self.bits();
        write(
            self,
            output,
            plot.params(),
            meta_group,
            memo,
            cancelled,
            |index, values| {
                let count = rest.partition_point(|v| *v >> shift <= index as u64);
                // Bound scratch space even for an unusually long run of duplicates.
                for run in rest[..count].chunks(codec::MAX_FRAGMENTS) {
                    check_cancelled(cancelled)?;
                    values.extend_from_slice(run);
                    values.dedup();
                    if values.len() > codec::MAX_FRAGMENTS {
                        return Err(invalid("too many packed fragments in one region"));
                    }
                }
                rest = &rest[count..];
                Ok(())
            },
        )?;
        if !rest.is_empty() {
            return Err(invalid("fragment outside packed plot"));
        }
        Ok(())
    }
}

pub fn create(
    request: &PlotRequest,
    profile: SignatureProfile,
    path: &Path,
    limits: PlotLimits,
    cancelled: &AtomicBool,
) -> Result<PlotInfo> {
    create_layered_with_engine(
        request,
        profile,
        path,
        1,
        limits,
        cancelled,
        CompactPlot::build,
    )
}

/// Convert a standard group to DGXP v1 or restore a packed group.
/// The source file is always left intact. Plot identities are preserved.
/// Export requires enough fragments in each standard chunk for Chia's FSE codec.
pub fn transcode(source: &Path, target: &Path, cancelled: &AtomicBool) -> Result<PlotInfo> {
    if destination(target) {
        return transcode_layered(source, target, cancelled);
    }
    convert(source, target, Layout::Packed, cancelled)
}

/// Encode the single-member Golomb layout for DGXT comparisons.
pub fn transcode_golomb(source: &Path, target: &Path, cancelled: &AtomicBool) -> Result<PlotInfo> {
    if !destination(target) {
        return Err(invalid("Golomb output requires .dgplot"));
    }
    convert(source, target, Layout::Packed, cancelled)
}

/// Encode a standard or Golomb group using the single-member dense test layout.
pub fn transcode_dense(source: &Path, target: &Path, cancelled: &AtomicBool) -> Result<PlotInfo> {
    convert(source, target, Layout::Dense, cancelled)
}

fn convert(
    source: &Path,
    target: &Path,
    layout: Layout,
    cancelled: &AtomicBool,
) -> Result<PlotInfo> {
    check_cancelled(cancelled)?;
    let metadata = crate::read_metadata(source)?;
    let info = &metadata.info;
    if info.is_ranked() {
        if layout == Layout::Dense {
            return Err(invalid("restore ranked plots to .gplot before repacking"));
        }
        return ranked::restore(source, target, metadata, cancelled);
    }
    if info.is_indexed() {
        if layout == Layout::Dense {
            return Err(invalid("restore indexed plots to .gplot before repacking"));
        }
        return indexed::restore(source, target, metadata, cancelled);
    }
    if info.group_id.is_none() || info.group_size != 1 {
        return Err(invalid("conversion requires a single-member PoS2 group"));
    }
    let mut input = PlotReader::open(source, false, 128 << 20)?;
    if input.info != *info {
        return Err(invalid("source changed before conversion"));
    }
    if info.is_dense() && layout == Layout::Dense {
        return Err(invalid("source already uses dense storage"));
    }
    let unpack = input.is_packed() && layout != Layout::Dense;
    let valid_target = if unpack {
        target
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("gplot"))
    } else {
        destination(target)
    };
    if !valid_target {
        return Err(invalid("convert .gplot to .dgplot or .dgplot to .gplot"));
    }
    let job = PreparedGroup {
        params: input.params().clone(),
        memo: metadata.memo,
    };
    job.publish(target, cancelled, |params, file, memo| {
        if unpack {
            let bits = if info.is_dense() {
                DENSE_BITS
            } else {
                REGION_BITS
            };
            let regions = 1usize << (bits - 6);
            let mut region = Vec::new();
            let mut pos = 0;
            let span = 1u64 << (info.k + 6);
            group::write(
                file,
                &params,
                info.meta_group,
                1,
                memo,
                cancelled,
                |chunk, values| {
                    let chunk = chunk as usize;
                    if chunk.is_multiple_of(regions) {
                        region = input.chunk(chunk / regions, cancelled)?;
                        pos = 0;
                    }
                    let base = chunk as u64 * span;
                    while pos < region.len() && region[pos] < base + span {
                        values.push(region[pos] - base);
                        pos += 1;
                    }
                    Ok(())
                },
            )
        } else {
            let input_bits = if input.is_packed() { REGION_BITS } else { 6 };
            let regions = 1usize << (layout.bits() - input_bits);
            write(
                layout,
                file,
                &params,
                info.meta_group,
                memo,
                cancelled,
                |index, values| {
                    let start = index * regions;
                    for chunk in start..start + regions {
                        values.extend(input.chunk(chunk, cancelled)?);
                    }
                    Ok(())
                },
            )
        }
    })
}
