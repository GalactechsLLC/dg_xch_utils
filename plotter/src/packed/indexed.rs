//! Opt-in DGXP v3. A logical stripe spans 16 ordinary regions. The stripe
//! contains as many physical pages as there are members. Each page holds
//! 16 lists in (region, member) order, so a group scan reads adjacent pages.
//! Each list retains all its sorted fragments and can be decoded on its own.
pub(super) mod accelerator;
mod directory;
pub(super) mod model;
mod page;
pub(super) mod range;
#[cfg(test)]
mod tests;
mod tree;

use super::{INDEXED_MAGIC, destination};
use crate::{
    PlotInfo, PlotMetadata, PreparedGroup, group, invalid,
    reader::{GroupDirectory, PlotReader},
};
use crate::{PlotRequest, SignatureProfile};
use dg_xch_pos2::{compact::CompactPlot, plotting::PlotLimits};
use dg_xch_pos2::{
    compute::{allocate, check_cancelled},
    params::ProofParams,
};
pub(crate) use directory::{Directory, valid_index};
use model::LISTS;
use page::{PageEncoder, Token};
use rayon::prelude::*;
use std::io::{BufWriter, Error, Result, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;

const CONVERSION_MEMORY: u64 = 256 << 20;

/// Pack all members of a standard PoS2 group into an indexed DGXP v3 file.
/// Restoring the original grouped layout uses [super::transcode]. Conversion
/// preserves the farming memo, group and member identities and every fragment.
pub fn transcode_indexed(source: &Path, target: &Path, cancelled: &AtomicBool) -> Result<PlotInfo> {
    check_cancelled(cancelled)?;
    let metadata = crate::read_metadata(source)?;
    if metadata.info.group_id.is_none() || metadata.info.is_packed() || !destination(target) {
        return Err(invalid(
            "indexed conversion requires a standard group and a .dgplot target",
        ));
    }
    convert(source, target, metadata, cancelled)
}

pub(super) fn restore(
    source: &Path,
    target: &Path,
    metadata: PlotMetadata,
    cancelled: &AtomicBool,
) -> Result<PlotInfo> {
    if !target
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("gplot"))
    {
        return Err(invalid("restore indexed storage to a .gplot target"));
    }
    convert(source, target, metadata, cancelled)
}

fn convert(
    source: &Path,
    target: &Path,
    metadata: PlotMetadata,
    cancelled: &AtomicBool,
) -> Result<PlotInfo> {
    let info = metadata.info;
    let input = PlotReader::open(source, false, CONVERSION_MEMORY)?;
    if input.info != info {
        return Err(invalid("source changed before indexed conversion"));
    }
    let prepared = PreparedGroup {
        params: input.params().clone(),
        memo: metadata.memo,
    };
    let (mut input, dir) = input.into_group()?;
    prepared.publish(target, cancelled, |params, file, memo| match dir {
        GroupDirectory::Indexed(mut dir) => {
            let mut batch = Vec::new();
            let mut next = 0u64;
            let mut page = 0;
            let mut slot = 0;
            let max_fragments = group::max_chunk_fragments(info.k, info.group_size);
            group::write(
                file,
                &params,
                info.meta_group,
                info.group_size,
                memo,
                cancelled,
                |_, values| {
                    let mut remaining = usize::from(info.group_size);
                    let mut room = max_fragments;
                    while remaining > 0 {
                        if page == batch.len() {
                            batch = dir.restore_pages(&mut input, &info, next, cancelled)?;
                            next += batch.len() as u64;
                            page = 0;
                        }
                        let current = &batch[page];
                        let n = remaining.min(LISTS - slot);
                        let slice = &current.values[current.bounds[slot]..current.bounds[slot + n]];
                        append_restored(values, slice, &mut room)?;
                        remaining -= n;
                        slot += n;
                        if slot == LISTS {
                            page += 1;
                            slot = 0;
                        }
                    }
                    Ok(())
                },
            )
        }
        GroupDirectory::Standard(dir) => {
            let mut writer = GroupWriter::new(
                file,
                &params,
                info.meta_group,
                info.group_size,
                memo,
                cancelled,
            )?;
            let mut region = 0;
            while region < info.chunks as usize {
                let chunks =
                    dir.read_batch(&mut input, &info, region, CONVERSION_MEMORY, cancelled)?;
                region += chunks.len();
                for chunk in chunks {
                    for member in 0..info.group_size {
                        writer.push(chunk.member(member)?)?;
                    }
                }
            }
            writer.finish()
        }
        GroupDirectory::Packed(_) | GroupDirectory::Ranked(_) => {
            Err(invalid("expected a standard or indexed input"))
        }
    })
}

// A single region may span many batches of raw pages. Reject impossible
// standard chunks before growing the output vector beyond the format limit.
fn append_restored(values: &mut Vec<u64>, slice: &[u64], room: &mut usize) -> Result<()> {
    *room = room
        .checked_sub(slice.len())
        .ok_or_else(|| invalid("indexed region exceeds standard group size limit"))?;
    values.try_reserve(slice.len()).map_err(Error::other)?;
    values.extend_from_slice(slice);
    Ok(())
}

#[derive(Default)]
struct Encoded {
    token: Token,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct Batch {
    values: Vec<u64>,
    bounds: Vec<usize>,
    encoded: Vec<Encoded>,
}

impl Batch {
    fn append(&mut self, values: &[u64]) -> Result<()> {
        self.values
            .try_reserve(values.len())
            .map_err(Error::other)?;
        self.values.extend_from_slice(values);
        self.bounds.push(self.values.len());
        Ok(())
    }

    fn flush(
        &mut self,
        k: u8,
        output: &mut impl Write,
        index: &mut directory::Writer,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        let count = self.bounds.len() - 1;
        if !count.is_multiple_of(LISTS) {
            return Err(invalid("incomplete indexed page"));
        }
        let pages = count / LISTS;
        if self.encoded.len() < pages {
            self.encoded.resize_with(pages, Encoded::default);
        }
        self.encoded[..pages]
            .par_iter_mut()
            .enumerate()
            .try_for_each_init(PageEncoder::default, |encoder, (i, dst)| -> Result<()> {
                check_cancelled(cancelled)?;
                let bounds = &self.bounds[i * LISTS..];
                let lists = std::array::from_fn(|j| &self.values[bounds[j]..bounds[j + 1]]);
                dst.token = encoder.encode(k, lists, &mut dst.bytes)?;
                Ok(())
            })?;
        for page in &mut self.encoded[..pages] {
            output.write_all(&page.bytes)?;
            index.push(k, page.token)?;
            // An occasional raw escape must not permanently grow every slot.
            if page.token.count > model::MAX {
                page.bytes = Vec::new();
            }
        }
        self.values.clear();
        self.bounds.truncate(1);
        Ok(())
    }
}

const PAGES: usize = 512;

struct GroupWriter<'a, W: Write + Seek> {
    output: BufWriter<&'a mut W>,
    k: u8,
    batch: Batch,
    index: directory::Writer,
    cancelled: &'a AtomicBool,
}

impl<'a, W: Write + Seek> GroupWriter<'a, W> {
    fn new(
        output: &'a mut W,
        params: &ProofParams,
        meta_group: u8,
        members: u16,
        memo: &[u8],
        cancelled: &'a AtomicBool,
    ) -> Result<Self> {
        check_cancelled(cancelled)?;
        group::write_header(output, INDEXED_MAGIC, params, meta_group, members, memo, 0)?;
        let mut batch = Batch {
            bounds: allocate(PAGES * LISTS + 1)?,
            ..Batch::default()
        };
        batch.bounds.push(0);
        Ok(Self {
            output: BufWriter::with_capacity(256 << 10, output),
            k: params.k(),
            batch,
            index: directory::Writer::default(),
            cancelled,
        })
    }

    fn push(&mut self, list: &[u64]) -> Result<()> {
        if !(1..=page::LIST_LIMIT).contains(&list.len()) {
            return Err(invalid("indexed list length out of bounds"));
        }
        self.batch.append(list)?;
        let count = self.batch.bounds.len() - 1;
        if count == PAGES * LISTS
            || (self.batch.values.len() >= 1 << 20 && count.is_multiple_of(LISTS))
        {
            self.batch
                .flush(self.k, &mut self.output, &mut self.index, self.cancelled)?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        if self.batch.bounds.len() > 1 {
            self.batch
                .flush(self.k, &mut self.output, &mut self.index, self.cancelled)?;
        }
        check_cancelled(self.cancelled)?;
        let offset = self.output.stream_position()?;
        self.index.finish(&mut self.output, self.cancelled)?;
        let end = self.output.stream_position()?;
        self.output.seek(SeekFrom::Start(42))?;
        self.output.write_all(&offset.to_le_bytes())?;
        self.output.seek(SeekFrom::Start(end))?;
        self.output.flush()
    }
}

/// Encode all members directly from their final sorted sets. As in a standard
/// group, repeated identical values within a member are stored once. The order
/// and identities of the compact plots must match the group header.
pub fn write_indexed_compact(
    output: &mut (impl Write + Seek),
    plots: &[CompactPlot],
    meta_group: u8,
    memo: &[u8],
    cancelled: &AtomicBool,
) -> Result<()> {
    check_cancelled(cancelled)?;
    let first = plots
        .first()
        .ok_or_else(|| invalid("empty indexed plot group"))?
        .params();
    let id = first
        .group_id()
        .ok_or_else(|| invalid("missing group ID"))?;
    let count = u16::try_from(plots.len()).map_err(|_| invalid("too many indexed members"))?;
    let mut remaining = allocate(plots.len())?;
    for (i, plot) in plots.iter().enumerate() {
        let params = ProofParams::for_group(id, i as u16, meta_group, first.k(), first.strength())?;
        if plot.params() != &params {
            return Err(invalid("indexed group member identity mismatch"));
        }
        remaining.push(plot.fragments());
    }
    let mut writer = GroupWriter::new(output, first, meta_group, count, memo, cancelled)?;
    let mut unique = Vec::new();
    let shift = first.k() + 6;
    for region in 0..1u64 << (first.k() - 6) {
        check_cancelled(cancelled)?;
        for rest in &mut remaining {
            let n = rest.partition_point(|x| *x >> shift <= region);
            let (values, next) = rest.split_at(n);
            if values.windows(2).any(|w| w[0] == w[1]) {
                // Bound scratch memory even if an engine emitted a long duplicate run.
                unique.clear();
                for part in values.chunks(page::LIST_LIMIT) {
                    check_cancelled(cancelled)?;
                    unique.extend_from_slice(part);
                    unique.dedup();
                    if unique.len() > page::LIST_LIMIT {
                        return Err(invalid("too many distinct indexed fragments"));
                    }
                }
                writer.push(&unique)?;
            } else {
                writer.push(values)?;
            }
            *rest = next;
        }
    }
    if remaining.iter().any(|r| !r.is_empty()) {
        return Err(invalid("fragment outside indexed plot"));
    }
    writer.finish()
}

/// Create one opt-in DGXP v3 group without an intermediate .gplot.
/// The engine receives each member's own parameters and the remaining budget.
pub fn create_indexed_with_engine(
    request: &PlotRequest,
    profile: SignatureProfile,
    target: &Path,
    group_size: u16,
    limits: PlotLimits,
    cancelled: &AtomicBool,
    engine: impl FnMut(ProofParams, PlotLimits, &AtomicBool) -> Result<CompactPlot>,
) -> Result<PlotInfo> {
    check_cancelled(cancelled)?;
    if !destination(target) || group_size == 0 || request.index != 0 {
        return Err(invalid(
            "indexed output requires .dgplot, member zero and a nonempty group",
        ));
    }
    PreparedGroup::new(request, profile)?.publish(target, cancelled, |params, file, memo| {
        let plots = crate::build_group_plots(
            &params,
            request.meta_group,
            group_size,
            limits,
            cancelled,
            engine,
        )?;
        write_indexed_compact(file, &plots, request.meta_group, memo, cancelled)
    })
}
