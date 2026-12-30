//! Native Gigahorse 3.0 C29–C33 plotting, with separately compiled CUDA kernels.
pub use crate::c30::Request;
use dg_xch_pos1::gigahorse::{Gh3Memo, Gh3Reader, challenge_for};
use dg_xch_pos1::gigahorse_cpu::{
    C30Table5Entry, c30_quality_candidate, c30_quality_entries_in_buckets,
    reconstruct_gh3_table5_checked,
};
use std::collections::HashMap;
use std::fs::File;
use std::{
    io::{Error, ErrorKind},
    path::Path,
};
use zeroize::Zeroizing;
mod c29 {
    use super::Request;
    const LEVEL: u8 = 29;
    #[cfg(feature = "cuda")]
    const EMBEDDED_HELPER: &[u8] = include_bytes!(env!("DGX_C29_EMBEDDED_HELPER"));
    include!("gh3_impl.rs");
    #[cfg(test)]
    include!("gh3_tests.rs");
}
mod c31 {
    use super::Request;
    const LEVEL: u8 = 31;
    #[cfg(feature = "cuda")]
    const EMBEDDED_HELPER: &[u8] = include_bytes!(env!("DGX_C31_EMBEDDED_HELPER"));
    include!("gh3_impl.rs");
    #[cfg(test)]
    include!("gh3_tests.rs");
}
mod c32 {
    use super::Request;
    const LEVEL: u8 = 32;
    #[cfg(feature = "cuda")]
    const EMBEDDED_HELPER: &[u8] = include_bytes!(env!("DGX_C32_EMBEDDED_HELPER"));
    include!("gh3_impl.rs");
    #[cfg(test)]
    include!("gh3_tests.rs");
}
mod c33 {
    use super::Request;
    const LEVEL: u8 = 33;
    #[cfg(feature = "cuda")]
    const EMBEDDED_HELPER: &[u8] = include_bytes!(env!("DGX_C33_EMBEDDED_HELPER"));
    include!("gh3_impl.rs");
    #[cfg(test)]
    include!("gh3_tests.rs");
}
pub fn create(level: u8, request: &Request) -> Result<[u8; 32], Error> {
    match level {
        29 => c29::create(request),
        30 => crate::c30::create(request),
        31 => c31::create(request),
        32 => c32::create(request),
        33 => c33::create(request),
        _ => Err(Error::new(
            ErrorKind::InvalidInput,
            "compression must be C29 through C33",
        )),
    }
}
pub(crate) fn memo_identity(pool: &[u8], farmer: &[u8], master: &[u8]) -> Result<[u8; 32], Error> {
    use blst::min_pk::{PublicKey, SecretKey};
    use dg_xch_core::blockchain::proof_of_space::generate_plot_public_key;
    use dg_xch_core::utils::hash_256;
    use dg_xch_keys::master_sk_to_local_sk;
    let master = SecretKey::from_bytes(master).map_err(|_| crate::invalid("invalid local key"))?;
    let farmer =
        PublicKey::key_validate(farmer).map_err(|_| crate::invalid("invalid farmer key"))?;
    if pool.len() == 48 {
        PublicKey::key_validate(pool).map_err(|_| crate::invalid("invalid pool key"))?;
    }
    let local = master_sk_to_local_sk(&master)?;
    let plot_key = generate_plot_public_key(&local.sk_to_pk(), &farmer, pool.len() == 32)?;
    Ok(hash_256([pool, &plot_key.to_bytes()].concat()))
}

pub(crate) fn publish(
    temporary: tempfile::NamedTempFile,
    destination: &Path,
    expected_id: &[u8; 32],
    level: u8,
    device: usize,
) -> Result<(), Error> {
    if let Err(error) = check_level(temporary.path(), Some(level), Some(expected_id), device, 16) {
        let (_, path) = temporary.keep().map_err(|error| error.error)?;
        return Err(Error::other(format!(
            "plot proof verification failed: {error}; unpublished diagnostic file retained at {}",
            path.display()
        )));
    }
    temporary
        .persist_noclobber(destination)
        .map_err(|error| error.error)?;
    Ok(())
}

pub fn check(path: &Path, device: usize, challenges: u64) -> Result<usize, Error> {
    check_level(path, None, None, device, challenges)
}

pub(crate) fn check_level(
    path: &Path,
    level: Option<u8>,
    expected_id: Option<&[u8; 32]>,
    device: usize,
    challenges: u64,
) -> Result<usize, Error> {
    let mut reader = Gh3Reader::new(File::open(path)?)?;
    let header = reader.header();
    let layout = header.compression()?;
    let compression = layout.level();
    if level.is_some_and(|expected| expected != compression) {
        return Err(crate::invalid(
            "plot compression does not match requested level",
        ));
    }
    let id = header.plot_id;
    if expected_id.is_some_and(|expected| id != *expected) {
        return Err(crate::invalid("written plot identity mismatch"));
    }
    let identity = match header.decrypt_memo()? {
        Gh3Memo::Og(memo) => memo_identity(
            &memo.pool_public_key,
            &memo.farmer_public_key,
            Zeroizing::new(memo.local_master_secret_key).as_ref(),
        )?,
        Gh3Memo::Portable(memo) => memo_identity(
            &memo.pool_contract_puzzle_hash,
            &memo.farmer_public_key,
            Zeroizing::new(memo.local_master_secret_key).as_ref(),
        )?,
    };
    if identity != id {
        return Err(crate::invalid("plot memo does not match identity"));
    }
    #[cfg(feature = "cuda-verify")]
    let mut engine = None;
    #[cfg(not(feature = "cuda-verify"))]
    let _ = device;
    let mut verified = 0;
    for counter in 0..challenges {
        let challenge = challenge_for(counter);
        for index in reader.matching_f7_indices(&challenge)? {
            #[cfg(feature = "cuda-verify")]
            let engine = match &mut engine {
                Some(engine) => engine,
                slot => slot.insert(
                    std::panic::catch_unwind(|| dg_xch_pos1::gigahorse_gpu::Engine::cuda(device))
                        .map_err(|_| {
                            Error::other("CUDA verification driver or compiler unavailable")
                        })??,
                ),
            };
            let mut cache = HashMap::new();
            for bucket in reader.bucket_indices(index)? {
                let bitmap = reader.bitmap(bucket)?;
                #[cfg(feature = "cuda-verify")]
                let mut entries = match engine.reconstruct(&id, &bitmap, 12 << 30, &|| Ok(())) {
                    Ok(entries) => entries,
                    Err(error)
                        if compression != 30 && {
                            let message = error.to_string().to_ascii_lowercase();
                            message.contains("memory")
                                || message.contains("budget")
                                || message.contains("live buffer bytes")
                                || message.contains("kernel addressability")
                        } =>
                    {
                        cpu_entries(&id, &bitmap)?
                    }
                    Err(error) => return Err(error),
                };
                #[cfg(not(feature = "cuda-verify"))]
                let mut entries = cpu_entries(&id, &bitmap)?;
                dg_xch_pos1::gigahorse_cpu::retain_bucket_entries(&mut entries, layout, bucket)?;
                cache.insert(bucket, entries);
            }
            let qualities = reader.quality_bucket_indices(index, &challenge)?;
            let candidates = c30_quality_entries_in_buckets(
                qualities.iter().map(|bucket| cache[bucket].as_slice()),
                &challenge,
                &|| Ok(()),
            )?
            .into_iter()
            .map(|entry| c30_quality_candidate(entry, &challenge))
            .collect::<Vec<_>>();
            let recovered = cache.into_values().flatten().collect();
            #[cfg(feature = "cuda-verify")]
            let proofs = engine.finish_gh3(recovered, &challenge, 12 << 30, &|| Ok(()))?;
            #[cfg(not(feature = "cuda-verify"))]
            let proofs = dg_xch_pos1::gigahorse_cpu::finish_c30_proofs_checked(
                recovered,
                &challenge,
                &|| Ok(()),
            )?;
            if proofs.is_empty() {
                return Err(crate::invalid("F7 match did not recover a proof"));
            }
            for proof in proofs {
                let quality = dg_xch_pos1::verifier::validate_proof(&id, 32, &proof, &challenge)?;
                let quality: &[u8] = quality.as_ref();
                if quality.iter().all(|byte| *byte == 0) {
                    return Err(crate::invalid("recovered proof has incorrect F7"));
                }
                if !candidates
                    .iter()
                    .any(|candidate| candidate.as_slice() == quality)
                {
                    return Err(crate::invalid(
                        "GH3 quality lookup does not match verified proof",
                    ));
                }
                verified += 1;
            }
        }
        eprintln!(
            "C{compression} check challenge {}/{challenges}: {verified} verified proofs",
            counter + 1
        );
    }
    if verified == 0 {
        return Err(crate::invalid("no proofs found; increase challenge count"));
    }
    Ok(verified)
}

fn cpu_entries(plot_id: &[u8; 32], bitmap: &[u64]) -> Result<Vec<C30Table5Entry>, Error> {
    #[cfg(any(target_os = "linux", windows))]
    let budget = available_memory_mib()?.saturating_sub(4096).min(40960) << 20;
    #[cfg(not(any(target_os = "linux", windows)))]
    let budget = 12 << 30;
    reconstruct_gh3_table5_checked(plot_id, bitmap, budget, &|| Ok(()))
}

pub fn finish_from_scratch(
    level: u8,
    scratch: &Path,
    output: &Path,
    device: usize,
) -> Result<(), Error> {
    match level {
        29 => c29::finish_from_scratch(scratch, output, device),
        30 => crate::c30::finish_from_scratch(scratch, output, device),
        31 => c31::finish_from_scratch(scratch, output, device),
        32 => c32::finish_from_scratch(scratch, output, device),
        33 => c33::finish_from_scratch(scratch, output, device),
        _ => Err(Error::new(
            ErrorKind::InvalidInput,
            "compression must be C29 through C33",
        )),
    }
}

/// Keep six GiB available for CUDA staging, encoding, and transient host buffers.
/// The measured 38 GiB cache remains the ceiling; callers may explicitly choose
/// a different budget (or zero for the legacy resumable disk pipeline).
pub fn default_memory_mib() -> Result<u64, Error> {
    let available = available_memory_mib()?;
    let cache = (available.saturating_sub(6144) / 1024 * 1024).min(38912);
    if cache < 1024 {
        return Err(Error::other(
            "insufficient available RAM for compact plotting",
        ));
    }
    Ok(cache)
}

#[cfg(windows)]
fn available_memory_mib() -> Result<u64, Error> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: MEMORYSTATUSEX is plain data, and the call writes only into the struct whose
    // size dwLength states.
    let status = unsafe {
        let mut status: MEMORYSTATUSEX = std::mem::zeroed();
        status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut status) == 0 {
            return Err(Error::last_os_error());
        }
        status
    };
    Ok(status.ullAvailPhys >> 20)
}

#[cfg(not(windows))]
fn available_memory_mib() -> Result<u64, Error> {
    let info = std::fs::read_to_string("/proc/meminfo")?;
    let available = info
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))
        .and_then(|line| line.split_whitespace().next())
        .and_then(|value| value.parse::<u64>().ok())
        .ok_or_else(|| Error::other("cannot determine available plotting RAM"))?
        / 1024;
    Ok(available)
}
