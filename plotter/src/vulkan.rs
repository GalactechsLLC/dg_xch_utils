use crate::{PlotInfo, PlotRequest, create_with_writer_for_profile, format};
use dg_xch_pos2::compact::CompactPlot;
use dg_xch_pos2::params::ProofParams;
use dg_xch_pos2::plotting::PlotLimits;
use dg_xch_pos2::vulkan_full::{DevicePlot, build_device};
use std::io::{Error, Seek, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;

pub enum Plot {
    Device(DevicePlot),
    Host(CompactPlot),
}

impl Plot {
    pub fn build(
        params: ProofParams,
        ordinal: usize,
        limits: PlotLimits,
        cancelled: &AtomicBool,
    ) -> Result<Self, Error> {
        if let Some(plot) = build_device(&params, ordinal, limits, cancelled)? {
            return Ok(Self::Device(plot));
        }
        let mut engine = dg_xch_pos2::vulkan::Hasher::for_params(&params, ordinal)?;
        CompactPlot::build_with_engine(params, limits, cancelled, &mut engine).map(Self::Host)
    }

    pub fn table_counts(&self) -> [usize; 4] {
        match self {
            Self::Device(plot) => plot.table_counts,
            Self::Host(plot) => plot.table_counts,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn write(
        &self,
        output: &mut (impl Write + Seek),
        index: u16,
        meta_group: u8,
        memo: &[u8],
        memory_bytes: u64,
        cancelled: &AtomicBool,
    ) -> Result<(), Error> {
        match self {
            Self::Device(plot) => {
                let mut packed = plot.packed_chunks(memory_bytes, cancelled)?;
                format::write_packed_chunks(
                    output,
                    plot.params(),
                    packed.chunks(),
                    index,
                    meta_group,
                    memo,
                    cancelled,
                    |chunk| packed.chunk(chunk, cancelled),
                )
            }
            Self::Host(plot) => {
                format::write_compact(output, plot, index, meta_group, memo, cancelled)
            }
        }
    }
}

/// Create a DGXP v1 group one member at a time. The resident pipeline
/// downloads only sorted fragments and frees the GPU tables before the
/// shared host encoder builds the guide and residuals.
pub fn create_layered(
    request: &PlotRequest,
    profile: crate::SignatureProfile,
    destination: &Path,
    group_size: u16,
    limits: PlotLimits,
    cancelled: &AtomicBool,
    ordinal: usize,
) -> Result<PlotInfo, Error> {
    crate::packed::create_layered_with_engine(
        request,
        profile,
        destination,
        group_size,
        limits,
        cancelled,
        |params, limits, cancelled| match Plot::build(params, ordinal, limits, cancelled)? {
            Plot::Device(plot) => plot.download(cancelled),
            Plot::Host(plot) => Ok(plot),
        },
    )
}

pub fn create(
    request: &PlotRequest,
    destination: &Path,
    limits: PlotLimits,
    cancelled: &AtomicBool,
    ordinal: usize,
) -> Result<PlotInfo, Error> {
    create_for_profile(
        request,
        crate::SignatureProfile::Bls12381Aug,
        destination,
        limits,
        cancelled,
        ordinal,
    )
}

pub fn create_for_profile(
    request: &PlotRequest,
    profile: crate::SignatureProfile,
    destination: &Path,
    limits: PlotLimits,
    cancelled: &AtomicBool,
    ordinal: usize,
) -> Result<PlotInfo, Error> {
    if crate::packed::destination(destination) {
        return create_layered(request, profile, destination, 1, limits, cancelled, ordinal);
    }
    create_with_writer_for_profile(
        request,
        profile,
        destination,
        cancelled,
        |params, output, memo| {
            Plot::build(params, ordinal, limits, cancelled)?.write(
                output,
                request.index,
                request.meta_group,
                memo,
                limits.memory_bytes,
                cancelled,
            )
        },
    )
}
