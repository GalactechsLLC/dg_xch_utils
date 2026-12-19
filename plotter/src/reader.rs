pub use crate::packed::ranked::ChallengeBuffers;
use crate::{PlotInfo, group::GroupChunk, inspect_reader, invalid, read_u64};
use dg_xch_core::blockchain::sized_bytes::Bytes32;
use dg_xch_pos_common::finite_state_entropy::{
    decompress::{build_dtable, decompress_using_dtable},
    read_ncount,
};
use dg_xch_pos2::{
    ProofCore,
    chainer::{Chain, Chainer, SearchLimits},
    compute::{HashEngine, allocate, check_cancelled},
    constants::{CHAIN_SET_BITS, NUM_CHALLENGE_SETS},
    params::{ProofParams, Range},
    plotting::PlotLimits,
    solver,
};
use std::fs::File;
use std::io::{Error, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::{Arc, atomic::AtomicBool};

pub(crate) enum GroupDirectory {
    Standard(crate::group::Directory),
    Packed(crate::packed::Directory),
    Indexed(crate::packed::indexed::Directory),
    Ranked(crate::packed::ranked::Directory),
}

struct GroupChallenge {
    challenge: Bytes32,
    next_member: u16,
    chunks: [GroupChunk; NUM_CHALLENGE_SETS],
}

pub struct PlotReader<R = File> {
    pub info: PlotInfo,
    input: R,
    offsets: Vec<u64>,
    group: Option<GroupDirectory>,
    prepared: Option<Box<GroupChallenge>>,
    params: ProofParams,
    memory_bytes: u64,
}

impl PlotReader<File> {
    pub fn open(path: &Path, testnet: bool, memory_bytes: u64) -> Result<Self, Error> {
        Self::open_file(path, testnet, memory_bytes, None)
    }

    /// Open a short-lived farming reader. For indexed files only the run
    /// table is loaded up front. Each requested run is validated on demand.
    /// Ranked readers load one member's map and any rectangle endpoints on
    /// demand. Use [Self::open] to amortize setup over many challenges.
    pub fn open_for_challenge(
        path: &Path,
        testnet: bool,
        memory_bytes: u64,
    ) -> Result<Self, Error> {
        Self::open_for_challenge_with_buffers(
            path,
            testnet,
            memory_bytes,
            ChallengeBuffers::default(),
        )
    }

    /// As [Self::open_for_challenge], with the previous reader's allocations
    /// available for reuse. No file, directory entries or decoded results carry over.
    pub fn open_for_challenge_with_buffers(
        path: &Path,
        testnet: bool,
        memory_bytes: u64,
        buffers: ChallengeBuffers,
    ) -> Result<Self, Error> {
        Self::open_file(path, testnet, memory_bytes, Some(buffers))
    }

    fn open_file(
        path: &Path,
        testnet: bool,
        memory_bytes: u64,
        buffers: Option<ChallengeBuffers>,
    ) -> Result<Self, Error> {
        let reader = Self::open_reader(File::open(path)?, testnet, memory_bytes, buffers)?;
        #[cfg(unix)]
        let reader = {
            let mut reader = reader;
            if let Some(GroupDirectory::Ranked(dir)) = &mut reader.group {
                dir.use_file(&reader.input);
            }
            reader
        };
        Ok(reader)
    }
}

impl<R: Read + Seek> PlotReader<R> {
    /// One-shot reader over an existing source, e.g. a metered file. Only
    /// scratch allocations can be reused between independent plot groups.
    pub fn from_reader_for_challenge(
        input: R,
        testnet: bool,
        memory_bytes: u64,
        buffers: ChallengeBuffers,
    ) -> Result<Self, Error> {
        Self::open_reader(input, testnet, memory_bytes, Some(buffers))
    }

    /// Close this reader and retain at most one DGXP member's scratch space.
    pub fn into_challenge_buffers(self) -> ChallengeBuffers {
        match self.group {
            Some(GroupDirectory::Ranked(dir)) => dir.into_challenge_buffers(),
            _ => ChallengeBuffers::default(),
        }
    }

    pub fn from_reader(input: R, testnet: bool, memory_bytes: u64) -> Result<Self, Error> {
        Self::open_reader(input, testnet, memory_bytes, None)
    }

    fn open_reader(
        mut input: R,
        testnet: bool,
        memory_bytes: u64,
        buffers: Option<ChallengeBuffers>,
    ) -> Result<Self, Error> {
        if memory_bytes < 1024 * 1024 {
            return Err(invalid("plot reader needs at least 1 MiB"));
        }
        let info = inspect_reader(&mut input)?;
        let single_challenge = buffers.is_some();
        let buffers = buffers.filter(|_| info.is_layered());
        if let Some(id) = info.group_id {
            let params =
                ProofParams::for_group(id.into(), 0, info.meta_group, info.k, info.strength)?;
            let group = if info.is_ranked() {
                let mut dir = crate::packed::ranked::Directory::load(
                    &mut input,
                    &info,
                    memory_bytes,
                    single_challenge,
                )?;
                if let Some(spare) = buffers {
                    dir.reuse(spare);
                }
                GroupDirectory::Ranked(dir)
            } else if info.is_indexed() {
                GroupDirectory::Indexed(crate::packed::indexed::Directory::load(
                    &mut input,
                    &info,
                    memory_bytes,
                    single_challenge,
                )?)
            } else if info.is_packed() {
                GroupDirectory::Packed(crate::packed::Directory::load(
                    &mut input,
                    &info,
                    memory_bytes,
                )?)
            } else {
                GroupDirectory::Standard(crate::group::Directory::load(
                    &mut input,
                    &info,
                    memory_bytes,
                )?)
            };
            return Ok(Self {
                info,
                input,
                group: Some(group),
                prepared: None,
                offsets: Vec::new(),
                params,
                memory_bytes,
            });
        }
        let params = ProofParams::new(info.plot_id.into(), info.k, info.strength, testnet)?;
        input.seek(SeekFrom::Start(
            43 + if info.portable { 112 } else { 128 } + 8,
        ))?;
        let mut offsets = allocate(info.chunks as usize)?;
        for _ in 0..info.chunks {
            offsets.push(read_u64(&mut input)?);
        }
        Ok(Self {
            info,
            input,
            offsets,
            group: None,
            prepared: None,
            params,
            memory_bytes,
        })
    }

    pub fn select_group_member(&mut self, index: u16) -> Result<(), Error> {
        let prepared = self.prepared.take();
        if let Some(id) = self.info.group_id {
            if index >= self.info.group_size {
                return Err(invalid("plot group index out of range"));
            }
            self.params = ProofParams::for_group(
                id.into(),
                index,
                self.info.meta_group,
                self.info.k,
                self.info.strength,
            )?;
            self.info.plot_id = self.params.plot_id().const_bytes();
            self.info.index = index;
        } else if index != self.info.index {
            return Err(invalid("plot index mismatch"));
        }
        self.prepared = prepared.filter(|snapshot| snapshot.next_member == index);
        Ok(())
    }

    fn span_bits(&self) -> u32 {
        u32::from(self.info.k)
            + match self.group {
                Some(GroupDirectory::Packed(_)) if self.info.is_dense() => {
                    u32::from(crate::packed::DENSE_BITS)
                }
                Some(GroupDirectory::Packed(_)) => u32::from(crate::packed::REGION_BITS),
                Some(GroupDirectory::Ranked(_)) => u32::from(crate::packed::RANKED_BITS),
                Some(GroupDirectory::Standard(_) | GroupDirectory::Indexed(_)) => 6,
                None => 16,
            }
    }

    /// Number of logical reads consumed by `chunk`. One physical directory
    /// entry can describe several independently readable lists.
    pub(crate) fn region_count(&self) -> u64 {
        match self.group {
            Some(GroupDirectory::Ranked(_)) => self.info.ranked_regions(),
            Some(GroupDirectory::Indexed(_)) => self.info.chunks * 16,
            _ => self.info.chunks,
        }
    }

    pub fn is_packed(&self) -> bool {
        matches!(
            self.group,
            Some(
                GroupDirectory::Packed(_) | GroupDirectory::Indexed(_) | GroupDirectory::Ranked(_)
            )
        )
    }

    pub fn params(&self) -> &ProofParams {
        &self.params
    }

    pub(crate) fn into_group(self) -> Result<(R, GroupDirectory), Error> {
        Ok((
            self.input,
            self.group
                .ok_or_else(|| invalid("expected a grouped plot"))?,
        ))
    }

    pub(crate) fn group_chunk(
        &mut self,
        index: usize,
        remaining_bytes: u64,
        cancelled: &AtomicBool,
    ) -> Result<Option<GroupChunk>, Error> {
        self.prepared = None;
        check_cancelled(cancelled)?;
        let budget = remaining_bytes.min(self.memory_bytes);
        let chunk = match &mut self.group {
            Some(GroupDirectory::Standard(dir)) => {
                dir.read_chunk(&mut self.input, &self.info, index, None, budget)?
            }
            Some(GroupDirectory::Indexed(dir)) => {
                dir.read_chunk(&mut self.input, &self.info, index, None, budget)?
            }
            _ => return Err(invalid("expected a standard or indexed plot group")),
        };
        check_cancelled(cancelled)?;
        Ok(chunk)
    }

    pub(crate) fn chunk(
        &mut self,
        index: usize,
        cancelled: &AtomicBool,
    ) -> Result<Vec<u64>, Error> {
        self.prepared = None;
        check_cancelled(cancelled)?;
        if let Some(group) = &mut self.group {
            return match group {
                GroupDirectory::Standard(dir) => {
                    dir.read(&mut self.input, &self.info, index, self.memory_bytes)
                }
                GroupDirectory::Packed(dir) => dir.read(&mut self.input, index),
                GroupDirectory::Ranked(dir) => {
                    dir.read(&mut self.input, &self.info, index, cancelled)
                }
                GroupDirectory::Indexed(dir) => dir
                    .read_chunk(
                        &mut self.input,
                        &self.info,
                        index,
                        Some(self.info.index),
                        self.memory_bytes,
                    )?
                    .map(|chunk| chunk.fragments)
                    .ok_or_else(|| invalid("indexed chunk exceeds memory budget")),
            };
        }
        let Some(offset) = self.offsets.get(index).copied() else {
            return Ok(Vec::new());
        };
        self.input.seek(SeekFrom::Start(offset))?;
        let size = read_u64(&mut self.input)?;
        let end = self
            .offsets
            .get(index + 1)
            .copied()
            .unwrap_or(self.info.file_bytes);
        if !(12..=64 * 1024 * 1024).contains(&size)
            || offset
                .checked_add(8)
                .and_then(|offset| offset.checked_add(size))
                != Some(end)
        {
            return Err(invalid("invalid chunk size"));
        }
        let mut header = [0u8; 12];
        self.input.read_exact(&mut header)?;
        let count = u32::from_le_bytes([header[0], header[1], header[2], header[3]]) as usize;
        let compressed_size =
            u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
        let stub_size = u32::from_le_bytes([header[8], header[9], header[10], header[11]]) as usize;
        let stub_bits = usize::from(self.info.k - 2);
        if count > 1_048_576
            || stub_size != (count * stub_bits).div_ceil(8)
            || size != 12 + compressed_size as u64 + stub_size as u64
            || size + count as u64 * 9 + self.offsets.len() as u64 * 8 + 1024 * 1024
                > self.memory_bytes
        {
            return Err(invalid(
                "invalid chunk layout or reader memory budget exceeded",
            ));
        }
        if count == 0 {
            if compressed_size != 0 || stub_size != 0 {
                return Err(invalid("invalid empty chunk"));
            }
            return Ok(Vec::new());
        }
        if count < 3 || compressed_size < 2 {
            return Err(invalid("invalid FSE chunk payload"));
        }
        let mut compressed = allocate(compressed_size.max(512))?;
        compressed.resize(compressed_size.max(512), 0);
        self.input.read_exact(&mut compressed[..compressed_size])?;
        let mut normalized = [0i16; 256];
        let mut maximum = 255;
        let mut log = 0;
        let consumed = read_ncount(&mut normalized, &mut maximum, &mut log, &compressed)?;
        if consumed >= compressed_size
            || !(5..=14).contains(&log)
            || normalized
                .iter()
                .map(|count| i32::from(*count).unsigned_abs())
                .sum::<u32>()
                != 1u32 << log
        {
            return Err(invalid("invalid FSE probability table"));
        }
        let table = Arc::new(build_dtable(&normalized, maximum, log)?);
        let mut deltas = allocate(count)?;
        deltas.resize(count, 0u8);
        if decompress_using_dtable(
            &mut deltas,
            count,
            &compressed[consumed..compressed_size],
            compressed_size - consumed,
            table,
        )? != count
        {
            return Err(invalid("FSE chunk length mismatch"));
        }
        drop(compressed);
        let mut stubs = allocate(stub_size)?;
        stubs.resize(stub_size, 0u8);
        self.input.read_exact(&mut stubs)?;
        let mut fragments = allocate(count)?;
        let span_bits = self.span_bits();
        let mut previous = (index as u64) << span_bits;
        let mut buffer = 0u64;
        let mut pending = 0usize;
        let mut position = 0usize;
        for delta in deltas {
            while pending < stub_bits {
                let byte = stubs
                    .get(position)
                    .ok_or_else(|| invalid("truncated chunk stubs"))?;
                buffer |= u64::from(*byte) << pending;
                pending += 8;
                position += 1;
            }
            let stub = buffer & ((1u64 << stub_bits) - 1);
            buffer >>= stub_bits;
            pending -= stub_bits;
            previous = previous
                .checked_add((u64::from(delta) << stub_bits) | stub)
                .ok_or_else(|| invalid("fragment delta overflow"))?;
            if previous >> span_bits != index as u64 {
                return Err(invalid("fragment outside chunk range"));
            }
            fragments.push(previous);
        }
        if buffer != 0 {
            return Err(invalid("nonzero stub padding"));
        }
        check_cancelled(cancelled)?;
        Ok(fragments)
    }

    pub fn fragments_in_range(
        &mut self,
        range: Range,
        cancelled: &AtomicBool,
    ) -> Result<Vec<u64>, Error> {
        self.prepared = None;
        if range.start > range.end {
            return Err(invalid("invalid fragment range"));
        }
        let span_bits = self.span_bits();
        let first = range.start >> span_bits;
        let regions = self.region_count();
        let last = (range.end >> span_bits).min(regions.saturating_sub(1));
        let mut selected = Vec::new();
        let mut index = first;
        while index <= last {
            let chunk = match &mut self.group {
                Some(GroupDirectory::Indexed(dir)) if self.info.group_size == 1 && index < last => {
                    check_cancelled(cancelled)?;
                    let end = last.min(index | 15);
                    let chunk = dir.read_regions(
                        &mut self.input,
                        &self.info,
                        index,
                        end,
                        self.memory_bytes,
                    )?;
                    index = end + 1;
                    chunk
                }
                _ => {
                    let chunk = self.chunk(index as usize, cancelled)?;
                    index += 1;
                    chunk
                }
            };
            if index > last
                && selected.is_empty()
                && self.info.is_indexed()
                && chunk.len() <= 4096
                && chunk.first().is_some_and(|&v| v >= range.start)
                && chunk.last().is_some_and(|&v| v <= range.end)
            {
                return Ok(chunk);
            }
            let start = chunk.partition_point(|fragment| *fragment < range.start);
            let end = chunk.partition_point(|fragment| *fragment <= range.end);
            if selected.len() + end - start > 4096 {
                return Err(invalid("challenge set exceeds search bound"));
            }
            selected
                .try_reserve_exact(end - start)
                .map_err(Error::other)?;
            selected.extend_from_slice(&chunk[start..end]);
        }
        selected.dedup();
        Ok(selected)
    }

    /// Snapshot the four shared regions for one sequential scan of members
    /// starting at zero. Call again for a new scan, including after a source change.
    /// Other reads, failed lookups or out-of-order selections discard the snapshot.
    /// Single-member groups and tight memory budgets use the existing read path.
    pub fn prepare_group_challenge(
        &mut self,
        challenge: Bytes32,
        cancelled: &AtomicBool,
    ) -> Result<(), Error> {
        self.prepared = None;
        check_cancelled(cancelled)?;
        if self.info.group_size <= 1
            || !matches!(
                self.group,
                Some(GroupDirectory::Standard(_) | GroupDirectory::Indexed(_))
            )
        {
            return Ok(());
        }
        // One Chia group chunk spans exactly one challenge set. The group ID
        // selects the sets, while each member still has its own chaining keys.
        const { assert!(CHAIN_SET_BITS == 6) };
        let core = ProofCore::new(self.params.clone())?;
        let indexes = core.select_challenge_sets(challenge).indexes;
        let mut chunks = std::array::from_fn(|_| GroupChunk::default());
        let mut remaining = self.memory_bytes;
        for (chunk, index) in chunks.iter_mut().zip(indexes) {
            let Some(decoded) = self.group_chunk(index as usize, remaining, cancelled)? else {
                return Ok(());
            };
            remaining = remaining.saturating_sub(decoded.memory_bytes());
            *chunk = decoded;
        }
        self.prepared = Some(Box::new(GroupChallenge {
            challenge,
            next_member: 0,
            chunks,
        }));
        Ok(())
    }

    pub fn qualities(
        &mut self,
        challenge: Bytes32,
        limits: SearchLimits,
        cancelled: &AtomicBool,
    ) -> Result<Vec<Chain>, Error> {
        let member = self.info.index;
        let prepared = self
            .prepared
            .take()
            .filter(|snapshot| snapshot.challenge == challenge && snapshot.next_member == member);
        check_cancelled(cancelled)?;
        let core = ProofCore::new(self.params.clone())?;
        let search = |sets: [&[u64]; NUM_CHALLENGE_SETS]| {
            Chainer::new(&core, challenge)
                .search(sets, limits, cancelled)
                .map_err(|error| Error::other(format!("quality search failed: {error:?}")))
        };
        if let Some(mut snapshot) = prepared {
            let mut sets: [&[u64]; NUM_CHALLENGE_SETS] = [&[]; NUM_CHALLENGE_SETS];
            for (set, chunk) in sets.iter_mut().zip(&snapshot.chunks) {
                *set = chunk.member(member)?;
            }
            let chains = search(sets)?;
            snapshot.next_member += 1;
            if snapshot.next_member < self.info.group_size {
                self.prepared = Some(snapshot);
            }
            return Ok(chains);
        }
        let selected = core.select_challenge_sets(challenge);
        if let Some(GroupDirectory::Ranked(dir)) = &mut self.group {
            let sets =
                dir.challenge_sets(&mut self.input, &self.info, selected.indexes, cancelled)?;
            return search(sets.each_ref().map(Vec::as_slice));
        }
        let ranges = selected.ranges;
        let mut sets = std::array::from_fn(|_| Vec::new());
        for (set, range) in sets.iter_mut().zip(ranges) {
            *set = self.fragments_in_range(range, cancelled)?;
        }
        search(sets.each_ref().map(Vec::as_slice))
    }

    /// Release member-local ranked data in a short-lived challenge reader
    /// before an external solver uses the memory budget. The next read
    /// reloads the member. Long-lived readers retain their configured cache.
    pub fn release_challenge_buffers(&mut self) {
        if let Some(GroupDirectory::Ranked(dir)) = &mut self.group {
            dir.release_challenge_buffers();
        }
    }

    pub fn prove(
        &mut self,
        chain: &Chain,
        challenge: Bytes32,
        limits: PlotLimits,
        cancelled: &AtomicBool,
    ) -> Result<Vec<u8>, Error> {
        let mut engine = dg_xch_pos2::compute::CpuHasher::new(&self.params);
        self.prove_with_engine(chain, challenge, limits, cancelled, &mut engine)
    }

    pub fn prove_with_engine(
        &mut self,
        chain: &Chain,
        challenge: Bytes32,
        limits: PlotLimits,
        cancelled: &AtomicBool,
        engine: &mut impl HashEngine,
    ) -> Result<Vec<u8>, Error> {
        self.prepared = None;
        // Chain links often share a chunk. Validate them in chunk order so a
        // proof reads and decompresses each required chunk only once.
        let mut fragments = chain.fragments;
        fragments.sort_unstable();
        let mut remaining = fragments.as_slice();
        let span_bits = self.span_bits();
        while let Some(fragment) = remaining.first().copied() {
            check_cancelled(cancelled)?;
            let index = fragment >> span_bits;
            let end = remaining.partition_point(|fragment| *fragment >> span_bits == index);
            let chunk = self.chunk(
                usize::try_from(index)
                    .map_err(|_| invalid("fragment chunk exceeds address space"))?,
                cancelled,
            )?;
            for fragment in &remaining[..end] {
                if chunk.binary_search(fragment).is_err() {
                    return Err(invalid("proof fragment absent from plot"));
                }
            }
            remaining = &remaining[end..];
        }
        self.release_challenge_buffers();
        solver::solve_with_engine(&self.params, chain, challenge, limits, cancelled, engine)
    }
}
