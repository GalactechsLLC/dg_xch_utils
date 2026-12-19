//! Lossless DGXP v1 storage for grouped PoS2 plots. Each member stores
//! repeated fragment pairs as rectangles and codes the remaining suffixes
//! with a three-level guide. The plot identity and proofs are unchanged.
mod codec;
mod model;
mod range;
pub(crate) mod ranked;
pub use ranked::{
    LayeredGuide, LayeredMember, RectangleTable, create_layered_with_engine, layered_reader_bytes,
    restore_with_memory, write_layered_group,
};

use crate::{PlotInfo, PlotRequest, SignatureProfile, invalid};
use dg_xch_pos2::{compact::CompactPlot, plotting::PlotLimits};
use std::io::{Result, Seek, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;

/// Each group starts with this tag. An absolute end offset for every member
/// immediately follows the memo.
pub const MAGIC: &[u8; 5] = b"DGXP\x01";
/// One ranked region covers two standard Chia regions.
pub const RANKED_BITS: u8 = 7;
/// One DGXP directory entry covers 512 ranked regions.
pub const LAYERED_BITS: u8 = RANKED_BITS + 9;

pub fn destination(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("dgplot"))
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
        ranked::transcode_layered(source, target, cancelled)
    } else {
        // Enough for five k28 members, their directories and reader workspace.
        restore_with_memory(source, target, 1072 << 20, cancelled)
    }
}
