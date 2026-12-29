//! Standard multi-member groups. The device builds one member at a time in
//! a workspace it keeps for the whole group. The host retains each member's
//! sorted fragments, then encodes and writes all regions in parallel.
use crate::{Arguments, CudaHasher, full_resident, gpu_error, packing};
use cuda_core::CudaContext;
use dg_xch_plotter::{
    GroupMember, GroupOutput, PlotRequest, PreparedGroup, SignatureProfile, write_group_members,
};
use dg_xch_pos2::{
    ProofParams, compact::CompactPlot, compute::check_cancelled, plotting::PlotLimits,
};
use std::io::{Error, ErrorKind, Result};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Instant;

/// Rows reserved on the host for each member's sorted fragments.
fn member_rows(k: u8, max_entries: usize) -> usize {
    let initial = 1usize << k;
    (initial + initial / 8 + 65_536).min(max_entries)
}

pub(super) fn create(
    args: &Arguments,
    request: &PlotRequest,
    output: &Path,
    mut limits: PlotLimits,
    cancelled: &AtomicBool,
) -> Result<()> {
    check_cancelled(cancelled)?;
    let profile = if args.falcon {
        SignatureProfile::FnDsa512V2
    } else {
        SignatureProfile::Bls12381Aug
    };
    let started = Instant::now();
    let profiling = std::env::var_os("DGX_POS2_PROFILE").is_some();
    let members = args.group_members;
    let job = PreparedGroup::new(request, profile)?;
    let first = job.params().clone();
    let group = first
        .group_id()
        .ok_or_else(|| Error::other("missing group ID"))?;
    let context = CudaContext::new(args.device()).map_err(gpu_error)?;
    let pack = args.compact_k28() && packing::group_pack_enabled();
    // An explicit budget covers the retained members and the tables. The
    // default table budget grows by the size of the group instead.
    let retained = |limits: PlotLimits| {
        // Packed members, and two landings of 64-bit rows in flight.
        u64::from(members) * GroupMember::expected_bytes(request.k)
            + 2 * member_rows(request.k, limits.max_entries) as u64 * 8
    };
    if args.memory_mib.is_some() {
        let tables = args.device_limits(&context, limits, pack)?;
        limits.memory_bytes = limits
            .memory_bytes
            .checked_sub(retained(tables))
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "--memory-mib must cover {} MiB of retained group fragments plus the plot tables",
                        retained(tables) >> 20
                    ),
                )
            })?;
    }
    let limits = args.device_limits(&context, limits, pack)?;
    let rows = member_rows(request.k, limits.max_entries);
    let mut batch = full_resident::Batch::new(context.clone(), limits, args.match_threads());
    // Stop the helper threads when the device thread fails.
    let stop = AtomicBool::new(false);
    let mut build_members = || {
        std::thread::scope(|scope| {
            // Two registered landings alternate. One receives a member while
            // the other is copied to ordinary memory and validated.
            let (recycle, prepared) = mpsc::channel();
            let (context, stop) = (&context, &stop);
            let landings = recycle.clone();
            scope.spawn(move || {
                for _ in 0..members.min(2) {
                    let landing = full_resident::Landing::new(context, rows);
                    if stop.load(Ordering::Relaxed) || landings.send(landing).is_err() {
                        break;
                    }
                }
            });
            // Each member is checked and packed to half its size while the
            // device builds the next one, then its landing is used again.
            let (finished, validate) =
                mpsc::channel::<(ProofParams, full_resident::Landing, [usize; 4])>();
            let validator = scope.spawn(move || {
                validate
                    .into_iter()
                    .map(|(params, landing, counts)| {
                        let rows = landing.rows();
                        if counts[0] as u64 != 1u64 << params.k() || counts[3] != rows.len() {
                            return Err(Error::new(
                                ErrorKind::InvalidData,
                                "CUDA table counts do not match the downloaded fragments",
                            ));
                        }
                        let member = GroupMember::from_sorted(params, rows, stop)?;
                        let _ = recycle.send(Ok(landing));
                        Ok(member)
                    })
                    .collect::<Result<Vec<_>>>()
            });
            let mut build = || -> Result<()> {
                for index in 0..members {
                    check_cancelled(cancelled)?;
                    let params = ProofParams::for_group(
                        group,
                        index,
                        request.meta_group,
                        request.k,
                        request.strength,
                    )?;
                    let mut landing = prepared
                        .recv()
                        .map_err(|_| Error::other("CUDA group landing thread stopped"))??;
                    let (landing, counts) =
                        match batch.try_build_fragments(&params, pack, &mut landing, cancelled)? {
                            Some(counts) => (landing, counts),
                            None => {
                                drop(landing);
                                let mut engine =
                                    CudaHasher::with_context(&params, context.clone())?;
                                let plot = CompactPlot::build_with_engine(
                                    params.clone(),
                                    limits,
                                    cancelled,
                                    &mut engine,
                                )?;
                                let counts = plot.table_counts;
                                (
                                    full_resident::Landing::from_rows(plot.into_fragments()),
                                    counts,
                                )
                            }
                        };
                    if profiling {
                        eprintln!(
                            "pos2_cuda_group member={index} elapsed_s={:.3}",
                            started.elapsed().as_secs_f64()
                        );
                    }
                    finished
                        .send((params, landing, counts))
                        .map_err(|_| Error::other("CUDA group validation stopped"))?;
                }
                Ok(())
            };
            let built = build();
            if built.is_err() {
                stop.store(true, Ordering::Relaxed);
            }
            drop(prepared);
            drop(finished);
            let plots = validator
                .join()
                .map_err(|_| Error::other("CUDA group validation panicked"))?;
            let plots = plots.and_then(|plots| built.map(|()| plots))?;
            check_cancelled(cancelled)?;
            Ok::<_, Error>(plots)
        })
    };
    let mut built = started.elapsed();
    let info = job.publish(output, cancelled, |first, file, memo| {
        // Reserve the output while the device builds the members.
        let output = GroupOutput::begin(file, first.k(), members)?;
        let plots = build_members()?;
        built = started.elapsed();
        write_group_members(output, &first, request.meta_group, memo, &plots, cancelled)
    })?;
    drop(batch);
    context.check_err().map_err(gpu_error)?;
    if profiling {
        eprintln!(
            "pos2_cuda_group members_s={:.3} publish_s={:.3}",
            built.as_secs_f64(),
            (started.elapsed() - built).as_secs_f64()
        );
    }
    println!("{info:?}");
    Ok(())
}
