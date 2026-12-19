//! DGXP v1 and the DGXT ranked and rectangles layouts. Each member has its
//! own lossless dictionary and independently addressable regions. Keeping
//! only the active member in memory bounds the cost of plotting a group.
//! Every fragment is recovered before chaining.
mod codec;
mod convert;
mod directory;
mod layered;
mod rectangles;
mod restore;
#[cfg(test)]
mod tests;

use super::{RANKED_BITS, RANKED_MAGIC, destination};
use crate::{PlotInfo, PlotRequest, PreparedGroup, SignatureProfile, group, invalid};
use codec::{Alphabet, MapBuilder, Region};
pub use convert::{transcode_layered, transcode_ranked, transcode_rectangles};
use dg_xch_pos2::{
    ProofParams,
    compact::CompactPlot,
    compute::{allocate, check_cancelled},
    plotting::PlotLimits,
};
pub use directory::ChallengeBuffers;
pub(crate) use directory::{Directory, valid_index};
pub use directory::{layered_reader_bytes, ranked_reader_bytes, rectangle_reader_bytes};
pub use layered::LayeredGuide;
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
    /// bodies in region order. A DGXT rectangles accelerator can also use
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
    fn device_directory(
        &mut self,
        tokens: &[u32],
        payload: &[u8],
        cancelled: &AtomicBool,
    ) -> Result<()> {
        if tokens.len() != 1usize << (self.k - RANKED_BITS) {
            return Err(invalid("wrong number of ranked device tokens"));
        }
        let mut size = 0u64;
        for (i, &word) in tokens.iter().enumerate() {
            if i.is_multiple_of(4096) {
                check_cancelled(cancelled)?;
            }
            if word == u32::MAX || self.directory.coding.joint() != (word >> 31 != 0) {
                return Err(invalid("inconsistent ranked device token"));
            }
            let (n, len, terminal) = if self.directory.coding.joint() {
                (
                    ((word >> 12) & 2047) as usize,
                    (word & 4095) as usize,
                    Some((word >> 23) as u8),
                )
            } else {
                ((word >> 16) as usize, (word & 65535) as usize, None)
            };
            self.directory.push(self.k, n, len, terminal)?;
            size += len as u64;
        }
        if size != payload.len() as u64 {
            return Err(invalid("ranked payload length mismatch"));
        }

        Ok(())
    }

    fn append(
        &mut self,
        output: &mut impl Write,
        mut values: &[u64],
        amount: usize,
        dict: Option<Alphabet<'_>>,
        intervals: Option<&[[u32; 4]]>,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        let bundled = self.directory.coding.bundled();
        if intervals.is_some_and(|v| !bundled || v.len() != values.len()) {
            return Err(invalid("wrong number of layered intervals"));
        }
        let shift = self.k
            + RANKED_BITS
            + if bundled {
                codec::BUNDLE_BITS
            } else if dict.is_some() {
                0
            } else {
                6
            };
        let window = if bundled {
            BATCH / codec::BUNDLE
        } else {
            BATCH
        };
        // Chunks are consecutive in both the full-value and device-word forms.
        let mut spans = allocate(window)?;
        for start in (0..amount).step_by(window) {
            check_cancelled(cancelled)?;
            let count = (amount - start).min(window);
            spans.clear();
            for i in self.next..self.next + count {
                let n = values.partition_point(|&v| v >> shift <= i as u64);
                let (here, rest) = values.split_at(n);
                let device = intervals.map(|all| {
                    let begin = all.len() - values.len();
                    &all[begin..begin + n]
                });
                spans.push((here, device));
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
                    let (words, device) = spans[i];
                    if let Some(intervals) = device {
                        return region.encode_device_bundle(
                            self.k,
                            (self.next + i) as u64,
                            words,
                            intervals,
                            cancelled,
                        );
                    }
                    region.encode(
                        self.k,
                        (self.next + i) as u64,
                        words,
                        dict,
                        self.directory.coding.joint(),
                        cancelled,
                    )?;
                    if !bundled {
                        region.validate_halves(self.k, dict.is_some_and(Alphabet::layered))?;
                    }
                    Ok::<_, std::io::Error>(())
                })?;
            self.directory.write_batch(output, self.k, batch)?;
            self.next += count;
        }
        if !values.is_empty() {
            return Err(invalid("fragments outside ranked batch"));
        }
        Ok(())
    }
}

fn write_payload(out: &mut impl Write, payload: &[u8], cancelled: &AtomicBool) -> Result<()> {
    for part in payload.chunks(8 << 20) {
        check_cancelled(cancelled)?;
        out.write_all(part)?;
    }
    Ok(())
}

struct Header<'a> {
    first: &'a ProofParams,
    meta_group: u8,
    group_size: u16,
    memo: &'a [u8],
}

fn write_group<W: Write + Seek>(
    output: &mut W,
    magic: &[u8; 5],
    header: Header<'_>,
    cancelled: &AtomicBool,
    mut encode: impl FnMut(&mut BufWriter<&mut W>, u16, ProofParams) -> Result<()>,
) -> Result<()> {
    check_cancelled(cancelled)?;
    let Header {
        first,
        meta_group,
        group_size,
        memo,
    } = header;
    let group_id = first
        .group_id()
        .ok_or_else(|| invalid("missing ranked group ID"))?;
    // Keep the member index on the same disk read as the header. The
    // offset immediately after the memo distinguishes it from a trailer.
    let front = magic == super::LAYERED_MAGIC && first.k() == 28;
    let index = if front {
        group::HEADER_BYTES + memo.len() as u64
    } else {
        0
    };
    group::write_header(output, magic, first, meta_group, group_size, memo, index)?;
    let mut output = BufWriter::with_capacity(256 << 10, output);
    let mut ends = allocate(usize::from(group_size))?;
    if front {
        for _ in 0..group_size {
            output.write_all(&[0; 8])?;
        }
    }
    for i in 0..group_size {
        check_cancelled(cancelled)?;
        let params = ProofParams::for_group(group_id, i, meta_group, first.k(), first.strength())?;
        encode(&mut output, i, params)?;
        ends.push(output.stream_position()?);
    }
    check_cancelled(cancelled)?;
    let payload_end = output.stream_position()?;
    if front {
        output.seek(SeekFrom::Start(index))?;
    }
    for end in ends {
        output.write_all(&end.to_le_bytes())?;
    }
    let end = if front {
        payload_end
    } else {
        let end = output.stream_position()?;
        output.seek(SeekFrom::Start(42))?;
        output.write_all(&payload_end.to_le_bytes())?;
        end
    };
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
    write_group(
        output,
        RANKED_MAGIC,
        Header {
            first,
            meta_group,
            group_size,
            memo,
        },
        cancelled,
        |out, _, params| {
            let member = build(params.clone())?;
            write_member(out, params, member, None, cancelled)
        },
    )
}

fn write_member<W: Write + Seek>(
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
            if actual != params || bitmap.len() != codec::bitmap_len(k) {
                return Err(invalid("incorrect ranked member dimensions"));
            }
            batch.device_directory(&tokens, &payload, cancelled)?;
            write_map(out, &params, &bitmap)?;
            write_payload(out, &payload, cancelled)?;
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
            batch.append(out, &words, count, None, None, cancelled)?;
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
                    bundled: false,
                    codec: &codec,
                    map: &map,
                }),
                None,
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
    write_group(
        output,
        super::RECTANGLE_MAGIC,
        Header {
            first,
            meta_group,
            group_size,
            memo,
        },
        cancelled,
        |out, _, params| {
            let (table, member) = build(params.clone())?;
            write_member(out, params, member, Some(table), cancelled)
        },
    )
}

/// DGXP v1 accepts compact residuals, precomputed intervals or region
/// bodies produced with this member's exact guide. Device region tokens
/// use the same joint terminal layout as DGXT rectangles.
pub enum LayeredMember {
    Compact {
        table: RectangleTable,
        plot: CompactPlot,
    },
    /// A trusted accelerator supplies the strictly increasing residuals
    /// and one interval record per value. The four words are the band
    /// start with the weight index in its high byte, band total, suffix
    /// start and suffix total. Band width is ceil(suffix total / 4).
    Bundled {
        guide: LayeredGuide,
        values: Vec<u64>,
        intervals: Vec<[u32; 4]>,
    },
    Regions {
        guide: LayeredGuide,
        tokens: Vec<u32>,
        payload: Vec<u8>,
    },
}

impl LayeredMember {
    pub fn from_plot(plot: CompactPlot, memory_bytes: u64, cancelled: &AtomicBool) -> Result<Self> {
        let (table, plot) = RectangleTable::split(plot, memory_bytes, true, cancelled)?;
        Ok(Self::Compact { table, plot })
    }
}

fn write_layered_member(
    out: &mut (impl Write + Seek),
    params: ProofParams,
    member: LayeredMember,
    cancelled: &AtomicBool,
) -> Result<()> {
    check_cancelled(cancelled)?;
    let k = params.k();
    let mut batch = Batch::new(k, true);
    batch.directory.coding = directory::Coding::Layered;
    match member {
        LayeredMember::Compact { table, plot } => {
            if plot.params() != &params {
                return Err(invalid("incorrect layered plot member"));
            }
            // A dense or unusual member may need individual raw regions.
            // Check before writing any bundle and keep the marker uniform
            // across all rows of this member.
            let shift = k + RANKED_BITS + codec::BUNDLE_BITS;
            let values = plot.fragments();
            let bundled = !values
                .par_iter()
                .zip(values.par_iter().skip(super::indexed::model::MAX))
                .any(|(first, last)| first >> shift == last >> shift);
            if bundled {
                batch.directory.start_bundled(out, k, params.strength())?;
            }
            let fields = codec::Fields::new(params.clone())?;
            let degrees = layered::degrees(&fields, plot.fragments(), cancelled)?;
            let guide = table.into_layered_guide(degrees, cancelled)?;
            guide.table.write_layered(out, &params, &guide.wire)?;
            batch.append(
                out,
                plot.fragments(),
                (1usize << (k - RANKED_BITS)) / if bundled { codec::BUNDLE } else { 1 },
                Some(Alphabet {
                    bundled,
                    codec: &fields,
                    map: &guide.map,
                }),
                None,
                cancelled,
            )?;
            batch.directory.finish(out, k, &guide.wire, cancelled)
        }
        LayeredMember::Bundled {
            guide,
            values,
            intervals,
        } => {
            batch.directory.start_bundled(out, k, params.strength())?;
            guide.table.write_layered(out, &params, &guide.wire)?;
            batch.append(
                out,
                &values,
                1usize << (k - RANKED_BITS - codec::BUNDLE_BITS),
                None,
                Some(&intervals),
                cancelled,
            )?;
            batch.directory.finish(out, k, &guide.wire, cancelled)
        }
        LayeredMember::Regions {
            guide,
            tokens,
            payload,
        } => {
            batch.device_directory(&tokens, &payload, cancelled)?;
            guide.table.write_layered(out, &params, &guide.wire)?;
            write_payload(out, &payload, cancelled)?;
            batch.directory.finish(out, k, &guide.wire, cancelled)
        }
    }
}

/// Write a DGXP v1 group using exact endpoints and weighted residual codes.
/// An accelerator must supply the verified residual partition.
pub fn write_layered_group(
    output: &mut (impl Write + Seek),
    first: &ProofParams,
    meta_group: u8,
    group_size: u16,
    memo: &[u8],
    cancelled: &AtomicBool,
    mut build: impl FnMut(ProofParams) -> Result<LayeredMember>,
) -> Result<()> {
    write_group(
        output,
        super::LAYERED_MAGIC,
        Header {
            first,
            meta_group,
            group_size,
            memo,
        },
        cancelled,
        |out, _, params| {
            let member = build(params.clone())?;
            write_layered_member(out, params, member, cancelled)
        },
    )
}

/// Build a DGXP v1 group sequentially. Only one member's degree array, guide,
/// and compact residual need to be resident at a time.
pub fn create_layered_with_engine(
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
            "layered output requires .dgplot, member zero and a nonempty group",
        ));
    }
    PreparedGroup::new(request, profile)?.publish(target, cancelled, |first, file, memo| {
        write_layered_group(
            file,
            &first,
            request.meta_group,
            group_size,
            memo,
            cancelled,
            |params| {
                let plot = engine(params, limits, cancelled)?;
                LayeredMember::from_plot(plot, limits.memory_bytes, cancelled)
            },
        )
    })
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
