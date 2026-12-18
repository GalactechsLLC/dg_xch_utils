//! Opt-in DGXP v4 and v5. Each member has its own lossless dictionary and independently
//! addressable regions. Retaining only the active member during plotting keeps
//! multi-member output bounded. Every fragment is recovered before chaining.
mod codec;
mod convert;
mod directory;
mod rectangles;
mod restore;
#[cfg(test)]
mod tests;

use super::{RANKED_BITS, RANKED_MAGIC, destination};
use crate::{PlotInfo, PlotRequest, PreparedGroup, SignatureProfile, group, invalid};
use codec::{Alphabet, MapBuilder, Region};
pub use convert::{transcode_ranked, transcode_rectangles};
use dg_xch_pos2::{
    ProofParams,
    compact::CompactPlot,
    compute::{allocate, check_cancelled},
    plotting::PlotLimits,
};
pub(crate) use directory::{Directory, valid_index};
pub use directory::{ranked_reader_bytes, rectangle_reader_bytes};
use rayon::prelude::*;
pub use rectangles::RectangleTable;
pub(super) use restore::restore;
pub use restore::restore_ranked;
use std::io::{BufWriter, Result, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;

const BATCH: usize = 2048;
const CONVERSION_MEMORY: u64 = 256 << 20;

/// Input for a complete ranked member. With an accelerator, each word has
/// the fragment's high bits, then a six-bit alphabet size minus one and a
/// six-bit rank. The accelerator is trusted to compute the map and ranks
/// from the original values. Region bodies from a device are trusted.
/// The writer checks member identity, descriptor bounds and coverage.
pub enum RankedMember {
    Compact(CompactPlot),
    Encoded {
        params: ProofParams,
        bitmap: Vec<u8>,
        words: Vec<u64>,
    },
    /// One (count << 16) | length token per region, then concatenated
    /// bodies in region order. A V5 accelerator can alternatively use
    /// 0x80000000 | terminal << 23 | count << 12 | stored_length for
    /// every region. The aligned final byte is then carried in the token
    /// and excluded from the payload and its 12-bit stored length. The
    /// all-ones error sentinel is reserved in both formats.
    Regions {
        params: ProofParams,
        bitmap: Vec<u8>,
        tokens: Vec<u32>,
        payload: Vec<u8>,
    },
}

struct Batch {
    k: u8,
    next: usize,
    regions: Vec<Region>,
    directory: directory::Writer,
}
impl Batch {
    fn new(k: u8, joint: bool) -> Self {
        Self {
            k,
            next: 0,
            regions: Vec::new(),
            directory: directory::Writer::new(joint),
        }
    }
    fn append(
        &mut self,
        output: &mut impl Write,
        mut values: &[u64],
        amount: usize,
        dict: Option<Alphabet<'_>>,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        let shift = self.k + RANKED_BITS + if dict.is_some() { 0 } else { 6 };
        // Chunks are consecutive in both the full-value and device-word forms.
        let mut spans = allocate(BATCH)?;
        for start in (0..amount).step_by(BATCH) {
            check_cancelled(cancelled)?;
            let count = (amount - start).min(BATCH);
            spans.clear();
            for i in self.next..self.next + count {
                let n = values.partition_point(|&v| v >> shift <= i as u64);
                let (here, rest) = values.split_at(n);
                spans.push(here);
                values = rest;
            }
            if self.regions.len() < count {
                self.regions.resize_with(count, Region::default);
            }
            let batch = &mut self.regions[..count];
            batch
                .par_iter_mut()
                .enumerate()
                .try_for_each(|(i, region)| {
                    region.encode(
                        self.k,
                        (self.next + i) as u64,
                        spans[i],
                        dict,
                        self.directory.joint,
                        cancelled,
                    )?;
                    region.validate_halves(self.k)
                })?;
            for region in batch {
                let (body, terminal) =
                    if self.directory.joint && region.count <= super::indexed::model::MAX {
                        let (&end, body) = region
                            .bytes
                            .split_last()
                            .ok_or_else(|| invalid("missing ranked terminal"))?;
                        (body, Some(end))
                    } else {
                        (&region.bytes[..], None)
                    };
                self.directory
                    .push(self.k, region.count, body.len(), terminal)?;
                output.write_all(body)?;
                if region.count > 512 {
                    *region = Region::default();
                }
            }
            self.next += count;
        }
        if !values.is_empty() {
            return Err(invalid("fragments outside ranked batch"));
        }
        Ok(())
    }
}

fn write_group<const RECTANGLES: bool, W: Write + Seek>(
    output: &mut W,
    first: &ProofParams,
    meta_group: u8,
    group_size: u16,
    memo: &[u8],
    cancelled: &AtomicBool,
    mut encode: impl FnMut(&mut BufWriter<&mut W>, u16, ProofParams) -> Result<()>,
) -> Result<()> {
    check_cancelled(cancelled)?;
    let group_id = first
        .group_id()
        .ok_or_else(|| invalid("missing ranked group ID"))?;
    let magic = if RECTANGLES {
        super::RECTANGLE_MAGIC
    } else {
        RANKED_MAGIC
    };
    group::write_header(output, magic, first, meta_group, group_size, memo, 0)?;
    let mut output = BufWriter::with_capacity(256 << 10, output);
    let mut ends = allocate(usize::from(group_size))?;
    for i in 0..group_size {
        check_cancelled(cancelled)?;
        let params = ProofParams::for_group(group_id, i, meta_group, first.k(), first.strength())?;
        encode(&mut output, i, params)?;
        ends.push(output.stream_position()?);
    }
    check_cancelled(cancelled)?;
    let trailer = output.stream_position()?;
    for end in ends {
        output.write_all(&end.to_le_bytes())?;
    }
    let end = output.stream_position()?;
    output.seek(SeekFrom::Start(42))?;
    output.write_all(&trailer.to_le_bytes())?;
    output.seek(SeekFrom::Start(end))?;
    output.flush()
}

/// Write a complete ranked group from an engine that supplies one member at
/// a time. Publication of the finished file is the caller's responsibility.
pub fn write_ranked_group(
    output: &mut (impl Write + Seek),
    first: &ProofParams,
    meta_group: u8,
    group_size: u16,
    memo: &[u8],
    cancelled: &AtomicBool,
    mut build: impl FnMut(ProofParams) -> Result<RankedMember>,
) -> Result<()> {
    write_group::<false, _>(
        output,
        first,
        meta_group,
        group_size,
        memo,
        cancelled,
        |out, _, params| {
            let member = build(params.clone())?;
            write_member(out, params, member, None, cancelled)
        },
    )
}

fn write_member<W: Write>(
    out: &mut W,
    params: ProofParams,
    member: RankedMember,
    table: Option<RectangleTable>,
    cancelled: &AtomicBool,
) -> Result<()> {
    let joint = table.is_some()
        && match &member {
            RankedMember::Regions { tokens, .. } => {
                tokens.first().is_some_and(|word| word >> 31 != 0)
            }
            _ => true,
        };
    let write_map = move |out: &mut W, params: &ProofParams, map: &[u8]| {
        if let Some(table) = table {
            table.write(out, params, map, cancelled)
        } else {
            out.write_all(map)
        }
    };
    let k = params.k();
    let mut batch = Batch::new(k, joint);
    let count = 1usize << (k - RANKED_BITS);
    match member {
        RankedMember::Regions {
            params: actual,
            bitmap,
            tokens,
            payload,
        } => {
            if actual != params || bitmap.len() != codec::bitmap_len(k) || tokens.len() != count {
                return Err(invalid("incorrect ranked member dimensions"));
            }
            let mut size = 0u64;
            for (i, &word) in tokens.iter().enumerate() {
                if i.is_multiple_of(4096) {
                    check_cancelled(cancelled)?;
                }
                if word == u32::MAX || joint != (word >> 31 != 0) {
                    return Err(invalid("inconsistent ranked device token"));
                }
                let (n, len, terminal) = if joint {
                    (
                        ((word >> 12) & 2047) as usize,
                        (word & 4095) as usize,
                        Some((word >> 23) as u8),
                    )
                } else {
                    ((word >> 16) as usize, (word & 65535) as usize, None)
                };
                batch.directory.push(k, n, len, terminal)?;
                size += len as u64;
            }
            if size != payload.len() as u64 {
                return Err(invalid("ranked payload length mismatch"));
            }
            write_map(out, &params, &bitmap)?;
            for part in payload.chunks(8 << 20) {
                check_cancelled(cancelled)?;
                out.write_all(part)?;
            }
            batch.directory.finish(out, k, &bitmap, cancelled)
        }
        RankedMember::Encoded {
            params: actual,
            bitmap,
            words,
        } => {
            if params != actual || bitmap.len() != codec::bitmap_len(k) {
                return Err(invalid("incorrect ranked member or bitmap size"));
            }
            check_cancelled(cancelled)?;
            write_map(out, &params, &bitmap)?;
            batch.append(out, &words, count, None, cancelled)?;
            batch.directory.finish(out, k, &bitmap, cancelled)
        }
        RankedMember::Compact(plot) => {
            if plot.params() != &params {
                return Err(invalid("incorrect ranked plot member"));
            }
            let codec = codec::Fields::new(params)?;
            let builder = MapBuilder::new(k)?;
            builder.mark(&codec, plot.fragments(), cancelled)?;
            let map = builder.finish(cancelled)?;
            write_map(out, plot.params(), &map)?;
            batch.append(
                out,
                plot.fragments(),
                count,
                Some(Alphabet {
                    codec: &codec,
                    map: &map,
                }),
                cancelled,
            )?;
            batch.directory.finish(out, k, &map, cancelled)
        }
    }
}

/// Write the inline endpoint tables followed by the ranked residual data.
/// The producer must remove exactly the covered values from each residual.
pub fn write_rectangle_group(
    output: &mut (impl Write + Seek),
    first: &ProofParams,
    meta_group: u8,
    group_size: u16,
    memo: &[u8],
    cancelled: &AtomicBool,
    mut build: impl FnMut(ProofParams) -> Result<(RectangleTable, RankedMember)>,
) -> Result<()> {
    write_group::<true, _>(
        output,
        first,
        meta_group,
        group_size,
        memo,
        cancelled,
        |out, _, params| {
            let (table, member) = build(params.clone())?;
            write_member(out, params, member, Some(table), cancelled)
        },
    )
}

/// Build a complete group with endpoint tables and ranked residual regions.
/// CPU detection keeps at most one member's two adjacency tables at a time.
pub fn create_rectangles_with_engine(
    request: &PlotRequest,
    profile: SignatureProfile,
    target: &Path,
    group_size: u16,
    limits: PlotLimits,
    cancelled: &AtomicBool,
    mut engine: impl FnMut(ProofParams, PlotLimits, &AtomicBool) -> Result<CompactPlot>,
) -> Result<PlotInfo> {
    check_cancelled(cancelled)?;
    if !destination(target) || group_size == 0 || request.index != 0 {
        return Err(invalid(
            "rectangular output requires .dgplot, member zero and a nonempty group",
        ));
    }
    PreparedGroup::new(request, profile)?.publish(target, cancelled, |first, file, memo| {
        write_rectangle_group(
            file,
            &first,
            request.meta_group,
            group_size,
            memo,
            cancelled,
            |params| {
                let plot = engine(params, limits, cancelled)?;
                RectangleTable::separate(plot, limits.memory_bytes, cancelled)
            },
        )
    })
}

/// Plot ranked members sequentially. A completed member is released before
/// the next invocation, so the engine can reuse its full workspace.
pub fn create_ranked_with_engine(
    request: &PlotRequest,
    profile: SignatureProfile,
    target: &Path,
    group_size: u16,
    limits: PlotLimits,
    cancelled: &AtomicBool,
    mut engine: impl FnMut(ProofParams, PlotLimits, &AtomicBool) -> Result<CompactPlot>,
) -> Result<PlotInfo> {
    check_cancelled(cancelled)?;
    if !destination(target) || group_size == 0 || request.index != 0 {
        return Err(invalid(
            "ranked output requires .dgplot, member zero and a nonempty group",
        ));
    }
    PreparedGroup::new(request, profile)?.publish(target, cancelled, |params, file, memo| {
        write_ranked_group(
            file,
            &params,
            request.meta_group,
            group_size,
            memo,
            cancelled,
            |params| {
                let plot = engine(params, limits, cancelled)?;
                let overhead = 2 * codec::bitmap_len(plot.params().k()) as u64 + (32 << 20);
                if (size_of_val(plot.fragments()) as u64).saturating_add(overhead)
                    > limits.memory_bytes
                {
                    return Err(invalid(
                        "insufficient memory for ranked map and encoding buffers",
                    ));
                }
                Ok(RankedMember::Compact(plot))
            },
        )
    })
}
