//! Each DGXP v1 member has its own dictionary and independently addressable
//! regions. Only the active member is needed in memory during plotting.
//! Every fragment is recovered before chaining.
mod codec;
mod convert;
mod directory;
mod layered;
mod rectangles;
mod restore;
#[cfg(test)]
mod tests;

use super::{RANKED_BITS, destination};
use crate::{PlotInfo, PlotRequest, PreparedGroup, SignatureProfile, group, invalid};
use codec::{Alphabet, Region};
pub(super) use convert::transcode_layered;
use dg_xch_pos2::{
    ProofParams,
    compact::CompactPlot,
    compute::{allocate, check_cancelled},
    plotting::PlotLimits,
};
pub use directory::ChallengeBuffers;
pub use directory::layered_reader_bytes;
pub(crate) use directory::{Directory, valid_payload};
pub use layered::LayeredGuide;
use rayon::prelude::*;
pub use rectangles::RectangleTable;
pub use restore::restore_with_memory;
use std::io::{BufWriter, Result, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;

const BATCH: usize = 2048;
const CONVERSION_MEMORY: u64 = 256 << 20;

struct Batch {
    k: u8,
    next: usize,
    regions: Vec<Region>,
    directory: directory::Writer,
}
impl Batch {
    fn new(k: u8, directory: directory::Writer) -> Self {
        Self {
            k,
            next: 0,
            regions: Vec::new(),
            directory,
        }
    }

    fn append(
        &mut self,
        output: &mut impl Write,
        mut values: &[u64],
        amount: usize,
        dict: Alphabet<'_>,
        intervals: Option<&[[u32; 4]]>,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        let bundled = self.directory.coding.bundled();
        if intervals.is_some_and(|v| !bundled || v.len() != values.len()) {
            return Err(invalid("wrong number of layered intervals"));
        }
        let shift = self.k + RANKED_BITS + if bundled { codec::BUNDLE_BITS } else { 0 };
        let window = if bundled {
            BATCH / codec::BUNDLE
        } else {
            BATCH
        };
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
                    region.encode(self.k, (self.next + i) as u64, words, dict, cancelled)
                })?;
            self.directory.write_batch(output, self.k, batch)?;
            self.next += count;
        }
        if !values.is_empty() {
            return Err(invalid("fragments outside DGXP batch"));
        }
        Ok(())
    }
}

struct Header<'a> {
    first: &'a ProofParams,
    meta_group: u8,
    group_size: u16,
    memo: &'a [u8],
}

fn write_group<W: Write + Seek>(
    output: &mut W,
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
        .ok_or_else(|| invalid("missing DGXP group ID"))?;
    // The fixed member index shares the first disk read with the header.
    let index = group::HEADER_BYTES + memo.len() as u64;
    group::write_header(
        output,
        super::MAGIC,
        first,
        meta_group,
        group_size,
        memo,
        index,
    )?;
    let mut output = BufWriter::with_capacity(256 << 10, output);
    let mut ends = allocate(usize::from(group_size))?;
    for _ in 0..group_size {
        output.write_all(&[0; 8])?;
    }
    for i in 0..group_size {
        check_cancelled(cancelled)?;
        let params = ProofParams::for_group(group_id, i, meta_group, first.k(), first.strength())?;
        encode(&mut output, i, params)?;
        ends.push(output.stream_position()?);
    }
    check_cancelled(cancelled)?;
    let end = output.stream_position()?;
    output.seek(SeekFrom::Start(index))?;
    for offset in ends {
        output.write_all(&offset.to_le_bytes())?;
    }
    output.seek(SeekFrom::Start(end))?;
    output.flush()
}

/// DGXP v1 accepts compact residuals or precomputed intervals.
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
}

impl LayeredMember {
    pub fn from_plot(plot: CompactPlot, memory_bytes: u64, cancelled: &AtomicBool) -> Result<Self> {
        let (table, plot) = RectangleTable::split(plot, memory_bytes, cancelled)?;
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
                .zip(values.par_iter().skip(super::model::MAX))
                .any(|(first, last)| first >> shift == last >> shift);
            let mut batch = Batch::new(
                k,
                directory::Writer::start(out, k, params.strength(), bundled)?,
            );
            let fields = codec::Fields::new(params.clone())?;
            let degrees = layered::degrees(&fields, plot.fragments(), cancelled)?;
            let guide = table.into_layered_guide(degrees, cancelled)?;
            guide.table.write_layered(out, &params, &guide.wire)?;
            batch.append(
                out,
                plot.fragments(),
                (1usize << (k - RANKED_BITS)) / if bundled { codec::BUNDLE } else { 1 },
                Alphabet {
                    bundled,
                    codec: &fields,
                    map: &guide.map,
                },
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
            let mut batch = Batch::new(
                k,
                directory::Writer::start(out, k, params.strength(), true)?,
            );
            let fields = codec::Fields::new(params.clone())?;
            guide.table.write_layered(out, &params, &guide.wire)?;
            batch.append(
                out,
                &values,
                1usize << (k - RANKED_BITS - codec::BUNDLE_BITS),
                Alphabet {
                    bundled: true,
                    codec: &fields,
                    map: &guide.map,
                },
                Some(&intervals),
                cancelled,
            )?;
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
