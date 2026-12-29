use crate::{
    PlotInfo, PlotRequest, PreparedGroup, SignatureProfile, create_with_writer_for_profile, format,
};
use dg_xch_pos2::compact::CompactPlot;
use dg_xch_pos2::compute::{GPU_BACKEND, check_cancelled};
use dg_xch_pos2::params::ProofParams;
use dg_xch_pos2::plotting::PlotLimits;
use dg_xch_pos2::vulkan_full::{DevicePlot, GroupBatch, GroupOutput, build_device};
use dg_xch_pos2::vulkan_group::EncodedGroup;
use std::io::{Error, ErrorKind, Seek, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::thread::{self, ScopedJoinHandle};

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
        if let Some(encoded) = self.encode_group(memory_bytes, cancelled)? {
            return write_encoded(output, &encoded, self.params(), meta_group, memo, cancelled);
        }
        self.write_streaming(output, index, meta_group, memo, memory_bytes, cancelled)
    }

    fn params(&self) -> &ProofParams {
        match self {
            Self::Device(plot) => plot.params(),
            Self::Host(plot) => plot.params(),
        }
    }

    fn encode_group(
        &self,
        memory_bytes: u64,
        cancelled: &AtomicBool,
    ) -> Result<Option<EncodedGroup>, Error> {
        let Self::Device(plot) = self else {
            return Ok(None);
        };
        if plot.params().group_id().is_none()
            || std::env::var_os("DGX_VULKAN_GROUP_PACK").is_some_and(|value| value == "0")
        {
            return Ok(None);
        }
        let (transforms, states) = format::group_encoding_tables()?;
        let encoded = plot.encode_group(&transforms, &states, memory_bytes, None, cancelled)?;
        if encoded.is_none() && std::env::var_os("DGX_POS2_PROFILE").is_some() {
            eprintln!("pos2_{GPU_BACKEND}_group fallback=host");
        }
        Ok(encoded)
    }

    fn write_streaming(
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

fn write_encoded(
    output: &mut (impl Write + Seek),
    encoded: &EncodedGroup,
    params: &ProofParams,
    meta_group: u8,
    memo: &[u8],
    cancelled: &AtomicBool,
) -> Result<(), Error> {
    format::write_encoded_group(
        output,
        params,
        meta_group,
        memo,
        &encoded.offsets,
        cancelled,
        |writer| {
            for bytes in encoded.payload.chunks(8 << 20) {
                check_cancelled(cancelled)?;
                writer.write_all(bytes)?;
            }
            Ok(())
        },
    )
}

struct Pending<'scope> {
    bytes: u64,
    writer: ScopedJoinHandle<'scope, Result<EncodedGroup, Error>>,
}

fn finish<T>(
    writer: ScopedJoinHandle<'_, Result<EncodedGroup, Error>>,
    next: Result<T, Error>,
) -> Result<(T, EncodedGroup), Error> {
    let published = writer
        .join()
        .unwrap_or_else(|_| Err(Error::other("GPU plot publisher panicked")));
    match (published, next) {
        (Ok(group), next) => next.map(|value| (value, group)),
        (Err(error), Ok(_)) => Err(error),
        (Err(error), Err(build)) => Err(Error::new(
            error.kind(),
            format!("plot publication failed ({error}), next plot failed ({build})"),
        )),
    }
}

/// Create separate standard k28 strength-2 BLS groups in an existing directory.
/// The callback receives a one-based ordinal after each file is durably published.
/// At most one publisher runs alongside table generation. Lower memory budgets
/// and the streaming encoder use sequential publication.
pub fn create_batch(
    request: &PlotRequest,
    directory: &Path,
    count: u32,
    limits: PlotLimits,
    cancelled: &AtomicBool,
    ordinal: usize,
    on_published: impl Fn(u32, &Path, &PlotInfo) + Sync,
) -> Result<(), Error> {
    check_cancelled(cancelled)?;
    if count == 0
        || request.k != 28
        || request.strength != 2
        || request.index != 0
        || !directory.is_dir()
    {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "GPU batches require an existing directory, positive count, k28, strength 2 and index zero",
        ));
    }
    let group_pack = std::env::var_os("DGX_VULKAN_GROUP_PACK").is_none_or(|value| value != "0");
    let mut batch = GroupBatch::new(ordinal, limits);
    let report = &on_published;
    let meta_group = request.meta_group;
    thread::scope(|scope| {
        let mut pending: Option<Pending<'_>> = None;
        for number in 1..=count {
            // Try the next table build while the previous payload is in flight.
            // A failed build must still observe the previous publisher's result.
            let staged = (|| {
                check_cancelled(cancelled)?;
                let job = PreparedGroup::new(request, SignatureProfile::Bls12381Aug)?;
                let ready = if let Some(previous) = &pending {
                    batch.build(job.params(), previous.bytes, cancelled)?
                } else {
                    false
                };
                Ok((job, ready))
            })();
            // Only retain the previous allocation when the next build
            // already fit beside it. A serial retry needs its full budget.
            let (job, ready, previous) = if let Some(pending) = pending.take() {
                let ((job, ready), group) = finish(pending.writer, staged)?;
                (job, ready, ready.then_some(group))
            } else {
                let (job, ready) = staged?;
                (job, ready, None)
            };
            check_cancelled(cancelled)?;
            let path = directory.join(format!(
                "{}.gplot",
                hex::encode(job.params().plot_id().const_bytes())
            ));
            let stream = |job: PreparedGroup, plot: Plot| -> Result<(), Error> {
                let info = job.publish(&path, cancelled, |_, file, memo| {
                    plot.write_streaming(file, 0, meta_group, memo, limits.memory_bytes, cancelled)
                })?;
                report(number, &path, &info);
                Ok(())
            };
            if !ready && (!group_pack || !batch.build(job.params(), 0, cancelled)?) {
                let plot = Plot::build(job.params().clone(), ordinal, limits, cancelled)?;
                stream(job, plot)?;
                continue;
            }
            let (transforms, states) = format::group_encoding_tables()?;
            let encoded = match batch.encode(&transforms, &states, previous, cancelled)? {
                GroupOutput::Encoded(encoded) => encoded,
                GroupOutput::Fragments(plot) => {
                    stream(job, Plot::Device(plot))?;
                    continue;
                }
            };
            // Account for both allocations and up to 64 MiB for the Rice index.
            let bytes = encoded.payload.capacity() as u64
                + encoded.offsets.capacity() as u64 * size_of::<u32>() as u64
                + (64 << 20);
            let publish = move || {
                let info = job.publish(&path, cancelled, |params, file, memo| {
                    write_encoded(file, &encoded, &params, meta_group, memo, cancelled)
                })?;
                report(number, &path, &info);
                Ok(encoded)
            };
            if number == count {
                return publish().map(drop);
            }
            pending = Some(Pending {
                bytes,
                writer: thread::Builder::new().spawn_scoped(scope, publish)?,
            });
        }
        Ok(())
    })
}

/// Create a standard group. The device keeps one table workspace for every
/// member, and the host retains each member's sorted fragments until all of
/// them are encoded and written together.
pub fn create_group(
    request: &PlotRequest,
    profile: crate::SignatureProfile,
    destination: &Path,
    group_size: u16,
    limits: PlotLimits,
    cancelled: &AtomicBool,
    ordinal: usize,
) -> Result<PlotInfo, Error> {
    if group_size == 0 {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "plot group cannot be empty",
        ));
    }
    let job = PreparedGroup::new(request, profile)?;
    job.publish(destination, cancelled, |first, file, memo| {
        let group = first
            .group_id()
            .ok_or_else(|| Error::other("missing group ID"))?;
        let output = crate::GroupOutput::begin(file, first.k(), group_size)?;
        // The budget also covers the members already held on the host.
        let tables = PlotLimits {
            memory_bytes: limits
                .memory_bytes
                .saturating_sub(crate::cpu::retained_bytes(first.k(), group_size)),
            ..limits
        };
        let mut batch = GroupBatch::new(ordinal, tables);
        let mut plots = Vec::with_capacity(usize::from(group_size));
        for index in 0..group_size {
            check_cancelled(cancelled)?;
            let params = ProofParams::for_group(
                group,
                index,
                request.meta_group,
                first.k(),
                first.strength(),
            )?;
            let plot = match batch.build_fragments(&params, cancelled)? {
                Some(plot) => plot,
                None => match Plot::build(params, ordinal, tables, cancelled)? {
                    Plot::Device(plot) => plot.download(cancelled)?,
                    Plot::Host(plot) => plot,
                },
            };
            plots.push(crate::GroupMember::from_plot(plot, cancelled)?);
        }
        drop(batch);
        crate::write_group_members(output, &first, request.meta_group, memo, &plots, cancelled)
    })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_checks_shape_and_cancellation_before_opening_a_device() {
        let directory = tempfile::tempdir().unwrap();
        let mut request = PlotRequest {
            farmer_public_key: [0; 48],
            pool: crate::PoolBinding::Contract([0; 32]),
            k: 28,
            strength: 2,
            index: 0,
            meta_group: 0,
            testnet: false,
        };
        let check = |request: &PlotRequest, count, cancelled| {
            create_batch(
                request,
                directory.path(),
                count,
                PlotLimits::default(),
                &AtomicBool::new(cancelled),
                usize::MAX,
                |_, _, _| panic!("unexpected publication"),
            )
            .unwrap_err()
            .kind()
        };
        assert_eq!(check(&request, 0, false), ErrorKind::InvalidInput);
        assert_eq!(check(&request, 2, true), ErrorKind::Interrupted);
        request.strength = 3;
        assert_eq!(check(&request, 2, false), ErrorKind::InvalidInput);
        assert!(directory.path().read_dir().unwrap().next().is_none());
    }

    #[test]
    fn batch_joins_the_writer_and_preserves_both_errors() {
        thread::scope(|scope| {
            let writer =
                scope.spawn(|| Err(Error::new(ErrorKind::AlreadyExists, "existing output")));
            let error = finish::<()>(writer, Err(Error::other("build error")))
                .map(|_| ())
                .unwrap_err();
            assert_eq!(error.kind(), ErrorKind::AlreadyExists);
            assert!(error.to_string().contains("existing output"));
            assert!(error.to_string().contains("build error"));
            let group = EncodedGroup {
                offsets: vec![0, 1],
                payload: vec![42],
            };
            let (number, previous) = finish(scope.spawn(|| Ok(group)), Ok(4)).unwrap();
            assert_eq!(number, 4);
            assert_eq!(previous.payload, [42]);
        });
    }
}
