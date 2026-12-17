//! Experimental DGX storage for single-member PoS2 groups. The plot identity,
//! fragment space, challenge selection and proof format are unchanged.
//!
//! The header follows a grouped plot except for the magic. Each region spans
//! 2^(k+8) fragment addresses and holds a byte-aligned Golomb stream. The tail
//! directory stores one biased byte length per region with a u16 escape.
//! The reader expands lengths to absolute u32 offsets once, at open time.
mod codec;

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

pub const MAGIC: &[u8; 5] = b"DGXP\x01";
pub const REGION_BITS: u8 = 8;
const STANDARD_REGIONS: usize = 1 << (REGION_BITS - 6);
const ESCAPE: u8 = 255;

pub fn destination(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("dgplot"))
}

// A region typically occupies about (k + 1.5) * 2^REGION_BITS bits.
// Center the 255 one-byte lengths around that estimate.
fn bias(k: u8) -> usize {
    ((2 * usize::from(k) + 3) << (REGION_BITS - 4)) - 127
}

fn put_size(directory: &mut Vec<u8>, k: u8, len: usize) -> Result<()> {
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
            let (&code, rest) = data
                .split_first()
                .ok_or_else(|| invalid("short packed directory"))?;
            data = rest;
            let len = if code == ESCAPE {
                let (pair, rest) = data
                    .split_first_chunk::<2>()
                    .ok_or_else(|| invalid("short packed length"))?;
                data = rest;
                let len = usize::from(u16::from_le_bytes(*pair));
                if len.wrapping_sub(bias) < usize::from(ESCAPE) || !codec::valid_size(info.k, len) {
                    return Err(invalid("noncanonical packed length"));
                }
                len
            } else {
                bias + usize::from(code)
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
        Ok(Self { offsets, k: info.k })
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
        codec::decode(
            &bytes,
            self.k,
            (index as u64) << (self.k + REGION_BITS),
            &mut fragments,
        )?;
        Ok(fragments)
    }
}

/// Append a sorted, duplicate-free region of absolute fragments.
pub fn encode_region(values: &[u64], k: u8, base: u64, output: &mut Vec<u8>) -> Result<()> {
    codec::encode(values, k, base, output)
}

/// Write pre-encoded regions from a device, with a sentinel after the last one.
pub fn write_encoded<W: Write + Seek>(
    output: &mut W,
    params: &ProofParams,
    meta_group: u8,
    memo: &[u8],
    offsets: &[u32],
    cancelled: &AtomicBool,
    payload: impl FnOnce(&mut W) -> Result<()>,
) -> Result<()> {
    check_cancelled(cancelled)?;
    let count = 1usize << (params.k() - REGION_BITS);
    if offsets.len() != count + 1 || offsets[0] != 0 || offsets[count] == 0 {
        return Err(invalid("wrong packed region count or first offset"));
    }
    let mut directory = allocate(count)?;
    for (i, pair) in offsets.windows(2).enumerate() {
        if i % 65536 == 0 {
            check_cancelled(cancelled)?;
        }
        let len = pair[1]
            .checked_sub(pair[0])
            .ok_or_else(|| invalid("reversed packed region"))?;
        put_size(&mut directory, params.k(), len as usize)?;
    }
    let end = group::HEADER_BYTES + memo.len() as u64 + u64::from(offsets[count]);
    if end > u64::from(u32::MAX) {
        return Err(invalid("packed plot exceeds 32-bit address space"));
    }
    group::write_header(output, MAGIC, params, meta_group, 1, memo, end)?;
    payload(output)?;
    check_cancelled(cancelled)?;
    if output.stream_position()? != end {
        return Err(invalid("packed payload length mismatch"));
    }
    output.write_all(&directory)
}

fn write(
    output: &mut (impl Write + Seek),
    params: &ProofParams,
    meta_group: u8,
    memo: &[u8],
    cancelled: &AtomicBool,
    mut fill: impl FnMut(usize, &mut Vec<u64>) -> Result<()>,
) -> Result<()> {
    check_cancelled(cancelled)?;
    let k = params.k();
    let chunks = 1usize << (k - REGION_BITS);
    let mut directory = allocate(chunks)?;
    let mut values = allocate(1 << REGION_BITS)?;
    let mut bytes = Vec::new();
    group::write_header(output, MAGIC, params, meta_group, 1, memo, 0)?;
    let mut output = BufWriter::with_capacity(256 << 10, output);
    let mut end = group::HEADER_BYTES + memo.len() as u64;
    for index in 0..chunks {
        check_cancelled(cancelled)?;
        values.clear();
        bytes.clear();
        fill(index, &mut values)?;
        codec::encode(&values, k, (index as u64) << (k + REGION_BITS), &mut bytes)?;
        put_size(&mut directory, k, bytes.len())?;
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

pub fn write_compact(
    output: &mut (impl Write + Seek),
    plot: &CompactPlot,
    meta_group: u8,
    memo: &[u8],
    cancelled: &AtomicBool,
) -> Result<()> {
    let mut rest = plot.fragments();
    let shift = plot.params().k() + REGION_BITS;
    write(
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

pub fn create(
    request: &PlotRequest,
    profile: SignatureProfile,
    path: &Path,
    limits: PlotLimits,
    cancelled: &AtomicBool,
) -> Result<PlotInfo> {
    if !destination(path) {
        return Err(invalid("packed output requires a .dgplot extension"));
    }
    PreparedGroup::new(request, profile)?.publish(path, cancelled, |params, file, memo| {
        let plot = CompactPlot::build(params, limits, cancelled)?;
        write_compact(file, &plot, request.meta_group, memo, cancelled)
    })
}

/// Convert one single-member group in either direction, without generating a
/// new identity or solving any proofs. The source file is always left intact.
/// Export requires enough fragments in each standard chunk for Chia's FSE codec.
pub fn transcode(source: &Path, target: &Path, cancelled: &AtomicBool) -> Result<PlotInfo> {
    check_cancelled(cancelled)?;
    let metadata = crate::read_metadata(source)?;
    let info = &metadata.info;
    if info.group_id.is_none() || info.group_size != 1 {
        return Err(invalid("conversion requires a single-member PoS2 group"));
    }
    let mut input = PlotReader::open(source, false, 128 << 20)?;
    if input.info != *info {
        return Err(invalid("source changed before conversion"));
    }
    let unpack = input.is_packed();
    let valid_target = if unpack {
        target.extension().is_some_and(|ext| ext == "gplot")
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
                    if chunk.is_multiple_of(STANDARD_REGIONS) {
                        region = input.chunk(chunk / STANDARD_REGIONS, cancelled)?;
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
            write(
                file,
                &params,
                info.meta_group,
                memo,
                cancelled,
                |index, values| {
                    let start = index * STANDARD_REGIONS;
                    for chunk in start..start + STANDARD_REGIONS {
                        values.extend(input.chunk(chunk, cancelled)?);
                    }
                    Ok(())
                },
            )
        }
    })
}
