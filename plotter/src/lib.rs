#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented
    )
)]
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub use dg_xch_core::signatures::SignatureProfile;
pub mod backend;
#[cfg(test)]
mod benchmark;
pub mod c30;
pub mod cpu;
pub mod falcon;
pub mod format;
pub mod gh3;
mod group;
pub mod packed;
pub mod proving;
pub mod reader;
#[cfg(feature = "vulkan")]
pub mod vulkan;

use blst::min_pk::{PublicKey, SecretKey};
use dg_xch_core::blockchain::proof_of_space::{
    calculate_plot_group_id_v2, generate_plot_public_key, generate_plot_public_key_v2,
    plot_id_from_group,
};
use dg_xch_core::blockchain::sized_bytes::{Bytes32, Bytes48};
use dg_xch_keys::master_sk_to_local_sk;
use dg_xch_pos2::{
    params::ProofParams,
    plotting::{NativePlot, PlotLimits},
};
use std::fs::File;
use std::io::{Cursor, Error, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

fn invalid(message: &str) -> Error {
    Error::new(ErrorKind::InvalidData, message)
}

#[derive(Clone, Debug)]
pub enum PoolBinding {
    PublicKey([u8; 48]),
    Contract([u8; 32]),
}

pub struct PlotRequest {
    pub farmer_public_key: [u8; 48],
    pub pool: PoolBinding,
    pub k: u8,
    pub strength: u8,
    pub index: u16,
    pub meta_group: u8,
    pub testnet: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlotInfo {
    pub signature_profile: dg_xch_core::signatures::SignatureProfile,
    pub plot_id: [u8; 32],
    pub group_id: Option<[u8; 32]>,
    pub group_size: u16,
    pub k: u8,
    pub strength: u8,
    pub index: u16,
    pub meta_group: u8,
    pub portable: bool,
    pub chunks: u64,
    pub file_bytes: u64,
}

impl PlotInfo {
    /// DGXP v1 has one directory entry per 512 ranked regions.
    pub fn is_packed(&self) -> bool {
        self.group_id.is_some()
            && self.group_size != 0
            && (18..=28).contains(&self.k)
            && self.chunks == 1u64 << (self.k - packed::LAYERED_BITS)
    }

    pub(crate) fn ranked_regions(&self) -> u64 {
        1u64 << (self.k - packed::RANKED_BITS)
    }
}

pub struct PlotMetadata {
    pub info: PlotInfo,
    pub memo: zeroize::Zeroizing<Vec<u8>>,
}

pub fn read_metadata(path: &Path) -> Result<PlotMetadata, Error> {
    let mut input = File::open(path)?;
    let info = inspect_reader(&mut input)?;
    input.seek(std::io::SeekFrom::Start(if info.group_id.is_some() {
        51
    } else {
        43
    }))?;
    let mut memo = zeroize::Zeroizing::new(vec![0u8; if info.portable { 112 } else { 128 }]);
    input.read_exact(&mut memo)?;
    let id = if info.group_id.is_some() {
        plot_id_from_group(
            group_id_for_profile(&memo, info.strength, info.signature_profile)?,
            info.index,
            info.meta_group,
        )
    } else {
        identity_for_profile(
            &memo,
            info.strength,
            info.index,
            info.meta_group,
            info.signature_profile,
        )?
    };
    if id.as_ref() != info.plot_id {
        return Err(invalid("plot identity changed while reading metadata"));
    }
    Ok(PlotMetadata { info, memo })
}

fn identity_for_profile(
    memo: &[u8],
    strength: u8,
    index: u16,
    meta_group: u8,
    profile: dg_xch_core::signatures::SignatureProfile,
) -> Result<Bytes32, Error> {
    if profile.is_bls() {
        return identity(memo, strength, index, meta_group);
    }
    Ok(plot_id_from_group(
        falcon_group_id(memo, strength)?,
        index,
        meta_group,
    ))
}

fn group_id_for_profile(
    memo: &[u8],
    strength: u8,
    profile: SignatureProfile,
) -> Result<Bytes32, Error> {
    if profile.is_bls() {
        bls_group_id(memo, strength, true)
    } else {
        falcon_group_id(memo, strength)
    }
}

fn falcon_group_id(memo: &[u8], strength: u8) -> Result<Bytes32, Error> {
    if !matches!(memo.len(), 112 | 128)
        || &memo[..8] != b"DGXFAL02"
        || memo[8..32].iter().any(|b| *b != 0)
    {
        return Err(invalid("invalid Falcon plot memo"));
    }
    let (pool, contract, offset) = if memo.len() == 112 {
        (
            None,
            Some(Bytes32::const_new(
                memo[32..64]
                    .try_into()
                    .map_err(|_| invalid("pool contract"))?,
            )),
            64,
        )
    } else {
        (
            Some(Bytes48::const_new(
                memo[32..80]
                    .try_into()
                    .map_err(|_| invalid("pool key commitment"))?,
            )),
            None,
            80,
        )
    };
    let plot = Bytes48::const_new(
        memo[offset..]
            .try_into()
            .map_err(|_| invalid("plot key commitment"))?,
    );
    Ok(calculate_plot_group_id_v2(strength, plot, pool, contract))
}

fn identity(memo: &[u8], strength: u8, index: u16, meta_group: u8) -> Result<Bytes32, Error> {
    Ok(plot_id_from_group(
        bls_group_id(memo, strength, false)?,
        index,
        meta_group,
    ))
}

fn bls_group_id(memo: &[u8], strength: u8, grouped: bool) -> Result<Bytes32, Error> {
    let pool_size = match memo.len() {
        112 => 32,
        128 => 48,
        _ => return Err(invalid("invalid plot memo length")),
    };
    let farmer = PublicKey::key_validate(&memo[pool_size..pool_size + 48])
        .map_err(|_| invalid("invalid farmer public key"))?;
    let master = SecretKey::from_bytes(&memo[pool_size + 48..])
        .map_err(|_| invalid("invalid plot-local master key"))?;
    let local = master_sk_to_local_sk(&master)?;
    let plot_key = if grouped {
        generate_plot_public_key_v2(&local.sk_to_pk(), &farmer)?
    } else {
        generate_plot_public_key(&local.sk_to_pk(), &farmer, pool_size == 32)?
    };
    let (pool_key, contract) = if pool_size == 48 {
        PublicKey::key_validate(&memo[..48]).map_err(|_| invalid("invalid pool public key"))?;
        (
            Some(Bytes48::from(
                <[u8; 48]>::try_from(&memo[..48])
                    .map_err(|_| invalid("invalid pool key length"))?,
            )),
            None,
        )
    } else {
        (
            None,
            Some(Bytes32::from(
                <[u8; 32]>::try_from(&memo[..32])
                    .map_err(|_| invalid("invalid pool contract length"))?,
            )),
        )
    };
    Ok(calculate_plot_group_id_v2(
        strength,
        Bytes48::from(plot_key.to_bytes()),
        pool_key,
        contract,
    ))
}

fn read_u64(file: &mut impl Read) -> Result<u64, Error> {
    let mut bytes = [0; 8];
    file.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

pub fn inspect(path: &Path) -> Result<PlotInfo, Error> {
    let mut file = File::open(path)?;
    inspect_reader(&mut file)
}

pub fn inspect_reader(file: &mut (impl Read + Seek)) -> Result<PlotInfo, Error> {
    let file_bytes = file.seek(SeekFrom::End(0))?;
    file.rewind()?;
    let mut header = [0; 43];
    file.read_exact(&mut header)?;
    if &header[..4] == b"PoS2" || &header[..4] == b"DGXP" {
        return group::inspect(file, file_bytes);
    }
    if &header[..4] != b"pos2" || !matches!(header[4], 1 | 2) {
        return Err(invalid(
            "expected PoS2 fat-plot format 1 (BLS) or 2 (Falcon)",
        ));
    }
    let plot_id: [u8; 32] = header[5..37]
        .try_into()
        .map_err(|_| invalid("invalid plot ID length"))?;
    let k = header[37];
    let strength = header[38];
    ProofParams::new(plot_id.into(), k, strength, false)?;
    let index = u16::from_le_bytes([header[39], header[40]]);
    let meta_group = header[41];
    let memo_len = usize::from(header[42]);
    if ![112, 128].contains(&memo_len) {
        return Err(invalid("invalid plot memo length"));
    }
    let mut memo = zeroize::Zeroizing::new(vec![0; memo_len]);
    file.read_exact(&mut memo)?;
    let signature_profile = if header[4] == 1 {
        dg_xch_core::signatures::SignatureProfile::Bls12381Aug
    } else {
        dg_xch_core::signatures::SignatureProfile::FnDsa512V2
    };
    if identity_for_profile(&memo, strength, index, meta_group, signature_profile)?.as_ref()
        != plot_id
    {
        return Err(invalid("plot ID does not match memo and metadata"));
    }
    let chunks = read_u64(file)?;
    if chunks == 0 || chunks > (1u64 << (k - 16)) {
        return Err(invalid("invalid chunk count"));
    }
    let mut expected_offset = file.stream_position()? + chunks * 8;
    let offsets = (0..chunks)
        .map(|_| read_u64(file))
        .collect::<Result<Vec<_>, _>>()?;
    for offset in offsets {
        if offset != expected_offset || offset.checked_add(20).is_none_or(|end| end > file_bytes) {
            return Err(invalid("invalid chunk offset"));
        }
        file.seek(SeekFrom::Start(offset))?;
        let size = read_u64(file)?;
        if !(12..=64 * 1024 * 1024).contains(&size) {
            return Err(invalid("invalid or unsupported chunk size"));
        }
        expected_offset = offset
            .checked_add(8 + size)
            .ok_or_else(|| invalid("chunk overflow"))?;
        if expected_offset > file_bytes {
            return Err(invalid("truncated chunk"));
        }
        let mut sizes = [0; 12];
        file.read_exact(&mut sizes)?;
        let values = u32::from_le_bytes([sizes[0], sizes[1], sizes[2], sizes[3]]);
        let compressed = u32::from_le_bytes([sizes[4], sizes[5], sizes[6], sizes[7]]);
        let stubs = u32::from_le_bytes([sizes[8], sizes[9], sizes[10], sizes[11]]);
        if values > 1_048_576
            || u64::from(stubs) != (u64::from(values) * u64::from(k - 2)).div_ceil(8)
            || size != 12 + u64::from(compressed) + u64::from(stubs)
        {
            return Err(invalid("invalid or unsupported chunk layout"));
        }
    }
    if expected_offset != file_bytes {
        return Err(invalid("unexpected trailing data"));
    }
    Ok(PlotInfo {
        signature_profile,
        group_id: None,
        group_size: 1,
        plot_id,
        k,
        strength,
        index,
        meta_group,
        portable: memo_len == 112,
        chunks,
        file_bytes,
    })
}

pub fn create(
    request: &PlotRequest,
    destination: &Path,
    limits: PlotLimits,
    cancelled: &AtomicBool,
) -> Result<PlotInfo, Error> {
    create_compact_with_engine(
        request,
        destination,
        limits,
        cancelled,
        dg_xch_pos2::compact::CompactPlot::build,
    )
}

/// Create a Chia beta plot group with contiguous member indexes starting at zero.
pub fn create_group(
    request: &PlotRequest,
    destination: &Path,
    group_size: u16,
    limits: PlotLimits,
    cancelled: &AtomicBool,
) -> Result<PlotInfo, Error> {
    create_group_with_engine(
        request,
        destination,
        group_size,
        limits,
        cancelled,
        dg_xch_pos2::compact::CompactPlot::build,
    )
}

pub fn create_group_with_engine(
    request: &PlotRequest,
    destination: &Path,
    group_size: u16,
    limits: PlotLimits,
    cancelled: &AtomicBool,
    engine: impl FnMut(
        ProofParams,
        PlotLimits,
        &AtomicBool,
    ) -> Result<dg_xch_pos2::compact::CompactPlot, Error>,
) -> Result<PlotInfo, Error> {
    create_group_for_profile_with_engine(
        request,
        SignatureProfile::Bls12381Aug,
        destination,
        group_size,
        limits,
        cancelled,
        engine,
    )
}

pub fn create_group_for_profile_with_engine(
    request: &PlotRequest,
    profile: SignatureProfile,
    destination: &Path,
    group_size: u16,
    limits: PlotLimits,
    cancelled: &AtomicBool,
    engine: impl FnMut(
        ProofParams,
        PlotLimits,
        &AtomicBool,
    ) -> Result<dg_xch_pos2::compact::CompactPlot, Error>,
) -> Result<PlotInfo, Error> {
    if group_size == 0 {
        return Err(invalid("plot group cannot be empty"));
    }
    if packed::destination(destination) {
        return packed::create_layered_with_engine(
            request,
            profile,
            destination,
            group_size,
            limits,
            cancelled,
            engine,
        );
    }
    let (first, memo) = identity_for_request(request, profile, true)?;
    publish_with_writer(first, &memo, destination, cancelled, |first, file, memo| {
        let plots = build_group_plots(
            &first,
            request.meta_group,
            group_size,
            limits,
            cancelled,
            engine,
        )?;
        let span = 1u64 << (request.k + 6);
        let mut positions = vec![0; plots.len()];
        group::write(
            file,
            &first,
            request.meta_group,
            group_size,
            memo,
            cancelled,
            |chunk, values| {
                let start = chunk * span;
                for (member, (position, plot)) in positions.iter_mut().zip(&plots).enumerate() {
                    let fragments = &plot.fragments()[*position..];
                    let count = fragments.partition_point(|f| *f < start + span);
                    if count == 0 {
                        return Err(invalid("plot group region missing member fragments"));
                    }
                    values.extend(
                        fragments[..count]
                            .iter()
                            .map(|&f| f - start + member as u64 * span),
                    );
                    *position += count;
                }
                Ok(())
            },
        )
    })
}

fn build_group_plots(
    first: &ProofParams,
    meta_group: u8,
    group_size: u16,
    mut remaining: PlotLimits,
    cancelled: &AtomicBool,
    mut engine: impl FnMut(
        ProofParams,
        PlotLimits,
        &AtomicBool,
    ) -> Result<dg_xch_pos2::compact::CompactPlot, Error>,
) -> Result<Vec<dg_xch_pos2::compact::CompactPlot>, Error> {
    let group = first
        .group_id()
        .ok_or_else(|| invalid("missing group ID"))?;
    let mut plots = Vec::with_capacity(usize::from(group_size));
    for index in 0..group_size {
        dg_xch_pos2::compute::check_cancelled(cancelled)?;
        let params = ProofParams::for_group(group, index, meta_group, first.k(), first.strength())?;
        let plot = engine(params.clone(), remaining, cancelled)?;
        if plot.params() != &params {
            return Err(invalid("plot engine returned different group parameters"));
        }
        remaining.memory_bytes = remaining
            .memory_bytes
            .checked_sub(plot.fragments().len() as u64 * 8)
            .ok_or_else(|| invalid("group plots exceed memory budget"))?;
        plots.push(plot);
    }
    Ok(plots)
}

pub fn create_with_engine(
    request: &PlotRequest,
    destination: &Path,
    limits: PlotLimits,
    cancelled: &AtomicBool,
    engine: impl FnOnce(ProofParams, PlotLimits, &AtomicBool) -> Result<NativePlot, Error>,
) -> Result<PlotInfo, Error> {
    if packed::destination(destination) {
        return Err(invalid("use the compact engine for .dgplot output"));
    }
    create_with_writer(request, destination, cancelled, |params, output, memo| {
        let plot = engine(params.clone(), limits, cancelled)?;
        if plot.params() != &params {
            return Err(invalid("plot engine returned different parameters"));
        }
        format::write_plot(
            output,
            &plot,
            request.index,
            request.meta_group,
            memo,
            cancelled,
        )
    })
}

pub fn create_compact_with_engine(
    request: &PlotRequest,
    destination: &Path,
    limits: PlotLimits,
    cancelled: &AtomicBool,
    engine: impl FnOnce(
        ProofParams,
        PlotLimits,
        &AtomicBool,
    ) -> Result<dg_xch_pos2::compact::CompactPlot, Error>,
) -> Result<PlotInfo, Error> {
    create_with_writer(request, destination, cancelled, |params, output, memo| {
        let plot = engine(params.clone(), limits, cancelled)?;
        if plot.params() != &params {
            return Err(invalid("plot engine returned different parameters"));
        }
        if packed::destination(destination) {
            return packed::write_compact(
                output,
                plot,
                request.meta_group,
                memo,
                limits.memory_bytes,
                cancelled,
            );
        }
        format::write_compact(
            output,
            &plot,
            request.index,
            request.meta_group,
            memo,
            cancelled,
        )
    })
}

pub fn create_in_memory(
    request: &PlotRequest,
    limits: PlotLimits,
    cancelled: &AtomicBool,
) -> Result<(PlotInfo, Vec<u8>), Error> {
    create_in_memory_with_engine(
        request,
        limits,
        cancelled,
        dg_xch_pos2::compact::CompactPlot::build,
    )
}

pub fn create_in_memory_with_engine(
    request: &PlotRequest,
    limits: PlotLimits,
    cancelled: &AtomicBool,
    engine: impl FnOnce(
        ProofParams,
        PlotLimits,
        &AtomicBool,
    ) -> Result<dg_xch_pos2::compact::CompactPlot, Error>,
) -> Result<(PlotInfo, Vec<u8>), Error> {
    dg_xch_pos2::compute::check_cancelled(cancelled)?;
    let (params, memo) = create_identity(request, false)?;
    let plot = engine(params.clone(), limits, cancelled)?;
    if plot.params() != &params {
        return Err(invalid("plot engine returned different parameters"));
    }
    let available = limits
        .memory_bytes
        .checked_sub(plot.fragments().len() as u64 * 8)
        .and_then(|bytes| bytes.checked_sub(dg_xch_pos2::compute::SCRATCH_BYTES))
        .ok_or_else(|| Error::other("in-memory output budget exceeded"))?;
    let mut output = MemoryOutput {
        inner: Cursor::new(Vec::new()),
        limit: available,
    };
    format::write_compact(
        &mut output,
        &plot,
        request.index,
        request.meta_group,
        &memo,
        cancelled,
    )?;
    dg_xch_pos2::compute::check_cancelled(cancelled)?;
    let info = inspect_reader(&mut output.inner)?;
    Ok((info, output.inner.into_inner()))
}

struct MemoryOutput {
    inner: Cursor<Vec<u8>>,
    limit: u64,
}

impl Write for MemoryOutput {
    fn write(&mut self, bytes: &[u8]) -> Result<usize, Error> {
        let end = self
            .inner
            .position()
            .checked_add(bytes.len() as u64)
            .filter(|end| *end <= self.limit)
            .and_then(|end| usize::try_from(end).ok())
            .ok_or_else(|| Error::other("in-memory output budget exceeded"))?;
        let length = self.inner.get_ref().len();
        if end > self.inner.get_ref().capacity() {
            let capacity = self
                .inner
                .get_ref()
                .capacity()
                .saturating_mul(2)
                .max(end)
                .min(usize::try_from(self.limit).unwrap_or(usize::MAX));
            self.inner
                .get_mut()
                .try_reserve_exact(capacity - length)
                .map_err(Error::other)?;
        }
        self.inner.write(bytes)
    }

    fn flush(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

impl Seek for MemoryOutput {
    fn seek(&mut self, position: SeekFrom) -> Result<u64, Error> {
        self.inner.seek(position)
    }
}

fn create_identity(
    request: &PlotRequest,
    grouped: bool,
) -> Result<(ProofParams, zeroize::Zeroizing<Vec<u8>>), Error> {
    ProofParams::new([0; 32].into(), request.k, request.strength, request.testnet)?;
    let entropy = zeroize::Zeroizing::new(rand::random::<[u8; 32]>());
    let master = SecretKey::key_gen_v3(entropy.as_ref(), &[])
        .map_err(|_| invalid("plot key generation failed"))?;
    let mut memo = zeroize::Zeroizing::new(Vec::with_capacity(128));
    match request.pool {
        PoolBinding::PublicKey(key) => memo.extend_from_slice(&key),
        PoolBinding::Contract(hash) => memo.extend_from_slice(&hash),
    }
    memo.extend_from_slice(&request.farmer_public_key);
    memo.extend_from_slice(&master.to_bytes());
    let params = if grouped {
        if request.index != 0 {
            return Err(invalid("public plot groups start at member index zero"));
        }
        ProofParams::for_group(
            bls_group_id(&memo, request.strength, true)?,
            0,
            request.meta_group,
            request.k,
            request.strength,
        )?
    } else {
        let plot_id = identity(&memo, request.strength, request.index, request.meta_group)?;
        ProofParams::new(plot_id, request.k, request.strength, request.testnet)?
    };
    Ok((params, memo))
}

fn grouped_destination(destination: &Path) -> bool {
    destination
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("gplot"))
        || packed::destination(destination)
}

pub fn create_with_writer(
    request: &PlotRequest,
    destination: &Path,
    cancelled: &AtomicBool,
    writer: impl FnOnce(ProofParams, &mut File, &[u8]) -> Result<(), Error>,
) -> Result<PlotInfo, Error> {
    ProofParams::new([0; 32].into(), request.k, request.strength, request.testnet)?;
    let (params, memo) = create_identity(request, grouped_destination(destination))?;
    publish_with_writer(params, &memo, destination, cancelled, writer)
}

/// Shared plotting path. For Falcon, farmer_public_key carries the plot key ID;
/// for BLS it carries the farmer public key used in local-key aggregation.
pub fn create_with_writer_for_profile(
    request: &PlotRequest,
    profile: SignatureProfile,
    destination: &Path,
    cancelled: &AtomicBool,
    writer: impl FnOnce(ProofParams, &mut File, &[u8]) -> Result<(), Error>,
) -> Result<PlotInfo, Error> {
    let (params, memo) = identity_for_request(request, profile, grouped_destination(destination))?;
    publish_with_writer(params, &memo, destination, cancelled, writer)
}

/// A plot identity awaiting grouped output. Keep the memo private
/// while a device produces the payload, then use the normal atomic publisher.
pub struct PreparedGroup {
    params: ProofParams,
    memo: zeroize::Zeroizing<Vec<u8>>,
}

/// An unpublished partial file. Dropping the reservation removes the file.
pub struct GroupReservation {
    destination: std::path::PathBuf,
    temporary: tempfile::NamedTempFile,
}

impl GroupReservation {
    /// Allow tmpfs to allocate pages during computation. On a disk or when
    /// space is tight, let the normal writer allocate on demand.
    pub fn try_tmpfs(destination: &Path, bytes: u64) -> Option<Self> {
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::{FallocateFlags, fallocate, statfs};
            let parent = destination.parent()?;
            let stats = statfs(parent).ok()?;
            let block = u64::try_from(stats.f_bsize).ok()?;
            // Leave room for a previous plot still draining to the mount.
            let needed = bytes.checked_add(1 << 30)?;
            if bytes == 0
                || stats.f_type as u32 != cpu::TMPFS_MAGIC
                || stats.f_bavail.saturating_mul(block) < needed
            {
                return None;
            }
            let temporary = partial_file(parent).ok()?;
            fallocate(temporary.as_file(), FallocateFlags::KEEP_SIZE, 0, bytes).ok()?;
            Some(Self {
                destination: destination.to_owned(),
                temporary,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (destination, bytes);
            None
        }
    }
}

impl PreparedGroup {
    pub fn new(request: &PlotRequest, profile: SignatureProfile) -> Result<Self, Error> {
        let (params, memo) = identity_for_request(request, profile, true)?;
        Ok(Self { params, memo })
    }

    pub fn params(&self) -> &ProofParams {
        &self.params
    }

    pub fn publish(
        self,
        destination: &Path,
        cancelled: &AtomicBool,
        writer: impl FnOnce(ProofParams, &mut File, &[u8]) -> Result<(), Error>,
    ) -> Result<PlotInfo, Error> {
        self.publish_reserved(destination, None, cancelled, writer)
    }

    /// Use a previously allocated partial only for its original destination.
    pub fn publish_reserved(
        self,
        destination: &Path,
        reservation: Option<GroupReservation>,
        cancelled: &AtomicBool,
        writer: impl FnOnce(ProofParams, &mut File, &[u8]) -> Result<(), Error>,
    ) -> Result<PlotInfo, Error> {
        publish_output(
            self.params,
            &self.memo,
            destination,
            reservation,
            cancelled,
            writer,
        )
    }
}

fn identity_for_request(
    request: &PlotRequest,
    profile: SignatureProfile,
    grouped: bool,
) -> Result<(ProofParams, zeroize::Zeroizing<Vec<u8>>), Error> {
    if profile.is_bls() {
        return create_identity(request, grouped);
    }
    let (params, memo) = falcon::FalconPlotRequest {
        plot_public_key_id: request.farmer_public_key,
        pool: request.pool.clone(),
        k: request.k,
        strength: request.strength,
        index: request.index,
        meta_group: request.meta_group,
        testnet: request.testnet,
    }
    .identity_for_format(grouped)?;
    Ok((params, zeroize::Zeroizing::new(memo)))
}

pub fn create_for_profile(
    request: &PlotRequest,
    profile: SignatureProfile,
    destination: &Path,
    limits: PlotLimits,
    cancelled: &AtomicBool,
) -> Result<PlotInfo, Error> {
    if packed::destination(destination) {
        return packed::create(request, profile, destination, limits, cancelled);
    }
    create_with_writer_for_profile(
        request,
        profile,
        destination,
        cancelled,
        |params, file, memo| {
            let plot = dg_xch_pos2::compact::CompactPlot::build(params, limits, cancelled)?;
            format::write_compact(
                file,
                &plot,
                request.index,
                request.meta_group,
                memo,
                cancelled,
            )
        },
    )
}

fn publish_with_writer(
    params: ProofParams,
    memo: &[u8],
    destination: &Path,
    cancelled: &AtomicBool,
    writer: impl FnOnce(ProofParams, &mut File, &[u8]) -> Result<(), Error>,
) -> Result<PlotInfo, Error> {
    publish_output(params, memo, destination, None, cancelled, writer)
}

fn partial_file(parent: &Path) -> Result<tempfile::NamedTempFile, Error> {
    tempfile::Builder::new()
        .prefix(".pos2-")
        .suffix(".partial")
        .tempfile_in(parent)
}

fn publish_output(
    params: ProofParams,
    memo: &[u8],
    destination: &Path,
    reservation: Option<GroupReservation>,
    cancelled: &AtomicBool,
    writer: impl FnOnce(ProofParams, &mut File, &[u8]) -> Result<(), Error>,
) -> Result<PlotInfo, Error> {
    if destination.exists() {
        return Err(Error::new(
            ErrorKind::AlreadyExists,
            "destination already exists",
        ));
    }
    dg_xch_pos2::compute::check_cancelled(cancelled)?;
    let plot_id = params.plot_id();
    let k = params.k();
    let strength = params.strength();
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut temporary = match reservation {
        Some(output) if output.destination == destination => output.temporary,
        _ => partial_file(parent)?,
    };
    writer(params, temporary.as_file_mut(), memo)?;
    let info = inspect(temporary.path())?;
    if info.is_packed() != packed::destination(destination) {
        return Err(invalid(
            "packed storage requires a matching .dgplot destination",
        ));
    }
    if Bytes32::from(info.plot_id) != plot_id || info.k != k || info.strength != strength {
        return Err(invalid("native writer produced unexpected plot metadata"));
    }
    temporary.as_file().sync_all()?;
    if cancelled.load(Ordering::Relaxed) {
        return Err(Error::new(
            ErrorKind::Interrupted,
            "native plot publication cancelled",
        ));
    }
    temporary
        .persist_noclobber(destination)
        .map_err(|error| error.error)?;
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok(info)
}

#[cfg(test)]
mod reservation_tests {
    use super::*;

    #[test]
    fn a_reserved_output_is_removed_on_cancellation_error_or_collision() -> Result<(), Error> {
        let dir = tempfile::tempdir()?;
        let destination = dir.path().join("plot.gplot");
        let publish = |cancelled: bool| {
            let reserved = GroupReservation {
                destination: destination.clone(),
                temporary: partial_file(dir.path())?,
            };
            let job = PreparedGroup {
                params: ProofParams::new([0; 32].into(), 28, 2, false)?,
                memo: Default::default(),
            };
            job.publish_reserved(
                &destination,
                Some(reserved),
                &AtomicBool::new(cancelled),
                |_, file, _| {
                    assert_eq!(file.metadata()?.len(), 0);
                    Err(Error::other("writer failed"))
                },
            )
        };
        assert_eq!(publish(true).unwrap_err().kind(), ErrorKind::Interrupted);
        assert_eq!(publish(false).unwrap_err().kind(), ErrorKind::Other);
        assert_eq!(dir.path().read_dir()?.count(), 0);
        std::fs::write(&destination, b"existing")?;
        assert_eq!(publish(false).unwrap_err().kind(), ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&destination)?, b"existing");
        assert_eq!(dir.path().read_dir()?.count(), 1);
        Ok(())
    }
}
