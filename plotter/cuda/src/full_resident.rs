use crate::{
    gpu_error, group_packing, radix,
    resident_kernels::{
        MatchPass, PACK_ENDPOINTS, SECTION_INDEX_WORDS, SECTION_WARP_ROWS, kernels,
    },
    sections::{self, PackedSections, Sections},
    targets,
};
use cuda_core::simt::LaunchConfig;
use cuda_core::{CudaContext, CudaStream, DeviceBuffer, IntoResult, PinnedHostBuffer};
use dg_xch_pos2::compact::resident::{INDEX_BYTES, OUTPUT_ENTRIES};
use dg_xch_pos2::compact::{CompactPlot, Entry};
use dg_xch_pos2::compute::{SCRATCH_BYTES, allocate, check_cancelled};
use dg_xch_pos2::params::ProofParams;
use dg_xch_pos2::plotting::PlotLimits;
use std::io::{Error, ErrorKind};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(30);
const DEVICE_HEADROOM_BYTES: u64 = 64 * 1024 * 1024;
const INITIAL_ENTRIES: usize = 1 << 28;
// Leave the rest of generation to overlap the previous payload download.
const PREFETCH_ROWS: usize = INITIAL_ENTRIES / 4;
// Leave room for variations in match counts. Reserving additional rows
// beyond this point increases memory use without improving throughput.
pub(super) const PREFERRED_ENTRIES: usize = INITIAL_ENTRIES + (1 << 20);
const MIN_AUTO_ENTRIES: usize = INITIAL_ENTRIES + (1 << 19);
const MATCHING_BATCH: usize = crate::resident_kernels::MAX_MATCH_ROWS as usize;
const STAGING_ENTRIES: usize = 1 << 22;
const STAGING_BYTES: u64 = STAGING_ENTRIES as u64 * size_of::<Entry>() as u64;
// Nine full warps fit alongside three other blocks at 56 registers per
// thread on sm_89. Leave enough output slots for ordinary count variation.
const WARP_MATCH_THREADS: u32 = 288;
const SECTION_THREADS: u32 = 512;
const FULL_WARP_THREADS: u32 = 416;
// Full T3 currently needs 93 registers per thread on sm_120. Ten
// warps per block leave room for a second block at 96 registers.
const FULL_T3_THREADS: u32 = 320;
// The full-size endpoint histograms live in the idle index. Middle
// digits need only one partition, and matching borrows this allocation.
const SPLIT_TILE_ROWS: usize = 192 << 20;

fn section_launch(count: u32) -> LaunchConfig {
    carry_launch(count, SECTION_THREADS)
}

fn carry_launch(count: u32, threads: u32) -> LaunchConfig {
    LaunchConfig {
        grid_dim: (count.div_ceil(threads / 32 * SECTION_WARP_ROWS), 1, 1),
        block_dim: (threads, 1, 1),
        shared_mem_bytes: 0,
    }
}

pub(super) fn match_passes(params: &ProofParams, table: u32) -> impl Iterator<Item = MatchPass> {
    let keys = params.num_match_keys(table as usize) as u32;
    let offset = u32::from(params.strength() - 2);
    (0..keys)
        .step_by(4)
        .map(move |first| MatchPass(first | offset))
}

fn matching_launch(count: u32, warp_match: bool) -> LaunchConfig {
    if !warp_match {
        return LaunchConfig::for_num_elems(count);
    }
    // Round up to whole blocks. Tail lanes contribute zero pairs but still
    // participate in the full-mask shuffles and process redistributed work.
    LaunchConfig {
        grid_dim: (count.div_ceil(WARP_MATCH_THREADS), 1, 1),
        block_dim: (WARP_MATCH_THREADS, 1, 1),
        shared_mem_bytes: 0,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Full,
    // One full table and one half-size table. Only T2 needs sections.
    Packed,
    Split,
    Host,
}

fn report_cub_sort(table: u32) {
    if std::env::var_os("DGX_POS2_PROFILE").is_some() {
        eprintln!("pos2_cuda_resident cub_sort={table}");
    }
    if std::env::var_os("DGX_POS2_BENCHMARK_BATCH").is_some() {
        println!("benchmark_cub_sort table={table}");
    }
}

impl Mode {
    fn split_sort(self) -> bool {
        matches!(self, Self::Packed | Self::Split)
    }

    fn scratch_rows(self, capacity: usize) -> usize {
        match self {
            Self::Full => capacity,
            Self::Packed => capacity.div_ceil(2),
            Self::Split => 0,
            Self::Host => STAGING_ENTRIES / 2,
        }
    }

    fn index_bytes(self, capacity: usize) -> u64 {
        match self {
            Self::Split => sections::workspace_bytes(capacity) as u64,
            // Sorts borrow the index as complete 16-byte rows.
            Self::Packed => INDEX_BYTES
                .max(sections::workspace_bytes(capacity) as u64)
                .next_multiple_of(size_of::<Entry>() as u64),
            Self::Full | Self::Host => INDEX_BYTES,
        }
    }
}

struct MemoryPlan {
    capacity: usize,
    device_bytes: u64,
    managed_bytes: u64,
    staged_savings: u64,
    split_savings: u64,
}

fn memory_plan(max_entries: usize) -> Result<MemoryPlan, Error> {
    let tables = CompactPlot::memory_required(28, max_entries)?
        .checked_sub(SCRATCH_BYTES)
        .ok_or_else(|| Error::other("CUDA full-resident table memory overflow"))?;
    let capacity = usize::try_from(tables / (2 * size_of::<Entry>() as u64))
        .map_err(|_| Error::other("CUDA full-resident capacity exceeds address space"))?;
    let sort_bytes = radix::scratch_bytes(capacity)?;
    let device_bytes = tables
        .checked_add(INDEX_BYTES)
        .and_then(|bytes| bytes.checked_add(size_of::<[u32; 4]>() as u64))
        .and_then(|bytes| bytes.checked_add(sort_bytes))
        .ok_or_else(|| Error::other("CUDA full-resident device memory overflow"))?;
    let managed_bytes = device_bytes
        .checked_add(SCRATCH_BYTES)
        .ok_or_else(|| Error::other("CUDA full-resident managed memory overflow"))?;
    Ok(MemoryPlan {
        capacity,
        device_bytes,
        managed_bytes,
        split_savings: ((radix::histogram_words(capacity, capacity)?
            - radix::histogram_words(capacity, SPLIT_TILE_ROWS)?)
            * size_of::<u32>()) as u64,
        staged_savings: ((radix::histogram_words(capacity, capacity)?
            - radix::histogram_words(capacity, INDEX_BYTES as usize / size_of::<Entry>())?)
            * size_of::<u32>()) as u64,
    })
}

impl MemoryPlan {
    fn host_device_bytes(&self) -> u64 {
        self.device_bytes - self.staged_savings - self.capacity as u64 * size_of::<Entry>() as u64
            + STAGING_BYTES
    }

    fn device_for(&self, mode: Mode) -> u64 {
        match mode {
            Mode::Full => self.device_bytes,
            Mode::Host => self.host_device_bytes(),
            Mode::Packed | Mode::Split => {
                let saved_rows = self.capacity - mode.scratch_rows(self.capacity);
                self.device_bytes - INDEX_BYTES - saved_rows as u64 * size_of::<Entry>() as u64
                    + mode.index_bytes(self.capacity)
                    - self.split_savings
            }
        }
    }

    fn managed_for(&self, mode: Mode) -> u64 {
        match mode {
            Mode::Host => self.managed_bytes - self.staged_savings + STAGING_BYTES,
            Mode::Full | Mode::Packed | Mode::Split => self.device_for(mode) + SCRATCH_BYTES,
        }
    }

    fn can_allocate(&self, mode: Mode, limits: PlotLimits, free: u64) -> bool {
        self.managed_for(mode) <= limits.memory_bytes
            && self.device_for(mode) + DEVICE_HEADROOM_BYTES <= free
    }

    fn select(
        &self,
        limits: PlotLimits,
        free: u64,
        strength: u8,
        host: &str,
        coalesced: bool,
    ) -> Option<Mode> {
        if host != "1" {
            if self.can_allocate(Mode::Full, limits, free) {
                return Some(Mode::Full);
            }
            // The split schedule retires each section after one match pass.
            if strength == 2 && coalesced && self.can_allocate(Mode::Split, limits, free) {
                return Some(Mode::Split);
            }
        }
        (host != "0" && self.can_allocate(Mode::Host, limits, free)).then_some(Mode::Host)
    }
}

struct Execution {
    host: String,
    match_index: bool,
    replicated_aes: bool,
    warp_match: bool,
    coalesced: bool,
}

impl Execution {
    fn from_env() -> Self {
        let enabled = |name| std::env::var_os(name).is_none_or(|v| v != "0");
        let replicated_aes = enabled("DGX_CUDA_REPLICATED_AES");
        Self {
            host: std::env::var("DGX_CUDA_HOST_SCRATCH").unwrap_or_default(),
            match_index: enabled("DGX_CUDA_MATCH_INDEX"),
            replicated_aes,
            warp_match: replicated_aes && enabled("DGX_CUDA_WARP_MATCH"),
            coalesced: enabled("DGX_CUDA_RADIX_COALESCED"),
        }
    }

    // Prefer a layout that keeps the encoder resident. If necessary, the
    // writer can release the table workspace before attempting encoding.
    fn layout(
        &self,
        plan: &MemoryPlan,
        limits: PlotLimits,
        free: u64,
        strength: u8,
        pack: bool,
    ) -> Option<(Mode, PlotLimits, u64)> {
        let select = |reserve| {
            let budget = PlotLimits {
                memory_bytes: limits.memory_bytes.saturating_sub(reserve),
                ..limits
            };
            let available = free.saturating_sub(reserve);
            let mode = plan.select(
                budget,
                available,
                strength,
                &self.host,
                self.warp_match && self.coalesced,
            )?;
            let mode = if mode == Mode::Split
                && self.match_index
                && plan.can_allocate(Mode::Packed, budget, available)
            {
                Mode::Packed
            } else {
                mode
            };
            Some((mode, budget, available))
        };
        if pack && let Some(layout) = select(group_packing::METADATA_BYTES) {
            return Some(layout);
        }
        select(0)
    }
}

fn fit_entries(
    limits: PlotLimits,
    free: u64,
    pack: bool,
    execution: &Execution,
) -> Result<usize, Error> {
    let minimum = memory_plan(MIN_AUTO_ENTRIES)?;
    let Some((mode, budget, available)) = execution.layout(&minimum, limits, free, 2, pack) else {
        // Leave the single-plot fallback available under tight budgets.
        return Ok(MIN_AUTO_ENTRIES);
    };
    // Search only the slack above the initial table, in 64K-row steps.
    // Never offer a table with no room for growth.
    let mut rows = PREFERRED_ENTRIES;
    while rows > MIN_AUTO_ENTRIES {
        if memory_plan(rows)?.can_allocate(mode, budget, available) {
            return Ok(rows);
        }
        rows -= 1 << 16;
    }
    Ok(MIN_AUTO_ENTRIES)
}

pub(super) fn automatic_entries(
    context: &CudaContext,
    limits: PlotLimits,
    pack: bool,
) -> Result<usize, Error> {
    let free = crate::free_device_bytes(context)?;
    let rows = fit_entries(limits, free, pack, &Execution::from_env())?;
    if std::env::var_os("DGX_POS2_PROFILE").is_some() {
        eprintln!("pos2_cuda_resident auto_max_entries={rows} free_device_bytes={free}");
    }
    Ok(rows)
}

fn wait(context: &CudaContext, stream: &CudaStream, cancelled: &AtomicBool) -> Result<(), Error> {
    let started = Instant::now();
    let result = (|| {
        loop {
            check_cancelled(cancelled)?;
            if stream.query().map_err(gpu_error)? {
                return context.check_err().map_err(gpu_error);
            }
            if started.elapsed() >= TIMEOUT {
                return Err(Error::new(
                    ErrorKind::TimedOut,
                    "CUDA full-resident operation timed out",
                ));
            }
            std::thread::sleep(Duration::from_micros(10));
        }
    })();
    if result.is_err() {
        stream.synchronize().map_err(gpu_error)?;
    }
    result
}

fn device_offset(
    buffer: &DeviceBuffer<[u32; 4]>,
    offset: usize,
    pairs: bool,
) -> Result<u64, Error> {
    let stride = if pairs {
        size_of::<u64>()
    } else {
        size_of::<Entry>()
    };
    if offset > buffer.num_bytes() / stride {
        return Err(Error::other("CUDA output offset exceeds scratch buffer"));
    }
    buffer
        .cu_deviceptr()
        .checked_add((offset * stride) as u64)
        .ok_or_else(|| Error::other("CUDA output address overflow"))
}

struct HostStaging {
    rows: PinnedHostBuffer<[u32; 4]>,
    transfer: Arc<CudaStream>,
    ready: DeviceBuffer<[u32; 4]>,
    pending: Option<std::ops::Range<usize>>,
}

impl HostStaging {
    fn drain(&mut self, fragments: bool) -> Result<(), Error> {
        if let Some(window) = self.pending.take() {
            radix::download_window(
                &self.transfer,
                &self.ready,
                &mut self.rows,
                window,
                fragments,
            )?;
        }
        Ok(())
    }
}

fn charge(remaining: &mut u64, amount: u64, cancelled: &AtomicBool) -> Result<(), Error> {
    check_cancelled(cancelled)?;
    *remaining = remaining
        .checked_sub(amount)
        .ok_or_else(|| Error::other("CUDA full-resident plotting work budget exceeded"))?;
    Ok(())
}

struct Resident {
    context: Arc<CudaContext>,
    stream: Arc<CudaStream>,
    module: kernels::LoadedModule,
    input: DeviceBuffer<[u32; 4]>,
    scratch: DeviceBuffer<[u32; 4]>,
    mode: Mode,
    host: Option<HostStaging>,
    packed_fragments: bool,
    // Identifies a completed T0 prefix in scratch by its full configuration.
    prefetched: Option<[u32; 32]>,
    index: DeviceBuffer<u32>,
    // When present, the primary allocation is free for sorting, spilling
    // and publishing while this one holds all four sections' boundaries.
    match_index: Option<DeviceBuffer<u32>>,
    returning: Option<mpsc::Receiver<DeviceBuffer<u32>>>,
    counters: DeviceBuffer<u32>,
    sorter: radix::Sorter,
    targets: Option<targets::Stage>,
    parameters: [u32; 32],
}

impl Resident {
    fn new(
        context: Arc<CudaContext>,
        params: &ProofParams,
        capacity: usize,
        mode: Mode,
    ) -> Result<Self, Error> {
        context.bind_to_thread().map_err(gpu_error)?;
        context.check_err().map_err(gpu_error)?;
        let stream = context.default_stream();
        let module = kernels::load(&context).map_err(gpu_error)?;
        let input = DeviceBuffer::zeroed(&stream, capacity).map_err(gpu_error)?;
        let scratch =
            DeviceBuffer::zeroed(&stream, mode.scratch_rows(capacity)).map_err(gpu_error)?;
        let host = if mode == Mode::Host {
            Some(HostStaging {
                rows: PinnedHostBuffer::zeroed(&context, capacity).map_err(gpu_error)?,
                transfer: context.new_stream().map_err(gpu_error)?,
                ready: DeviceBuffer::zeroed(&stream, STAGING_ENTRIES / 2).map_err(gpu_error)?,
                pending: None,
            })
        } else {
            None
        };
        let index = DeviceBuffer::<u32>::zeroed(&stream, (mode.index_bytes(capacity) / 4) as usize)
            .map_err(gpu_error)?;
        let counters = DeviceBuffer::zeroed(&stream, 4).map_err(gpu_error)?;
        let sorter = if mode.split_sort() {
            radix::Sorter::with_tile(context.clone(), stream.clone(), capacity, SPLIT_TILE_ROWS)?
        } else if mode == Mode::Host {
            radix::Sorter::with_tile(
                context.clone(),
                stream.clone(),
                capacity,
                index.num_bytes() / size_of::<Entry>(),
            )?
        } else {
            radix::Sorter::new(context.clone(), stream.clone(), capacity)?
        };
        Ok(Self {
            context,
            stream,
            module,
            input,
            scratch,
            mode,
            host,
            packed_fragments: false,
            prefetched: None,
            index,
            match_index: None,
            returning: None,
            counters,
            sorter,
            targets: None,
            parameters: Self::parameters(params),
        })
    }

    fn boundaries(&self) -> &DeviceBuffer<u32> {
        self.match_index.as_ref().unwrap_or(&self.index)
    }

    fn reclaim_index(&mut self) -> Result<(), Error> {
        if let Some(receiver) = self.returning.take() {
            let index = receiver
                .recv()
                .map_err(|_| Error::other("CUDA publisher failed to return the match index"))?;
            if !Arc::ptr_eq(index.context(), &self.context)
                || index.num_bytes() as u64 != self.mode.index_bytes(self.input.len())
            {
                return Err(Error::other("invalid returned CUDA match index"));
            }
            self.index = index;
        }
        Ok(())
    }

    // Prepare the next dispatch while this one runs. Always collect the
    // kernel status before propagating a transfer error or swapping buffers.
    fn finish_match(
        &mut self,
        next: usize,
        step: usize,
        prefix: &mut targets::Prefix,
        cancelled: &AtomicBool,
    ) -> Result<[u32; 4], Error> {
        let Some(stage) = self.targets.as_mut().filter(|_| next > 0) else {
            *prefix = targets::Prefix::default();
            return self.status(cancelled);
        };
        let start = self.parameters[26] as usize + self.parameters[27] as usize;
        let began = Instant::now();
        let prepared = stage.prepare(&self.parameters, &self.input, start, next, step);
        let elapsed = began.elapsed();
        let status = self.status(cancelled)?;
        if prefix.rows > 0
            && let Some(stage) = &mut self.targets
        {
            stage
                .shares
                .observe(self.parameters[24], next, elapsed, began.elapsed());
        }
        *prefix = prepared?;
        Ok(status)
    }

    fn target_bytes(&self) -> u64 {
        if self.targets.is_some() {
            targets::MANAGED_BYTES
        } else {
            0
        }
    }

    // Both packed inputs use one strength-2 pass with unit cost. A failed
    // attempt leaves input and index intact, and still counts against the
    // work budget. Success returns the row count and whether the next
    // match can use the large dispatch size.
    fn bucket_match(
        &mut self,
        table: u32,
        input: usize,
        mut batch: usize,
        remaining: &mut u64,
        cancelled: &AtomicBool,
        linear: bool,
    ) -> Result<Option<(usize, bool)>, Error> {
        let profile = std::env::var_os("DGX_POS2_PROFILE").is_some();
        let started = Instant::now();
        let capacity = self.scratch.len();
        if capacity < INITIAL_ENTRIES {
            return Ok(None);
        }
        let wide = self.mode == Mode::Full && table == 2 && !linear;
        if wide && (self.match_index.is_none() || self.index.len() < INITIAL_ENTRIES) {
            return Ok(None);
        }
        if table == 2 {
            if self.boundaries().len() <= INITIAL_ENTRIES {
                return Err(Error::other("missing CUDA T1 index sentinel"));
            }
            self.counters.zero_async(&self.stream).map_err(gpu_error)?;
            // SAFETY: T1 expansion wrote both sentinels. The starts array
            // occupies the second part of the histogram, separate from the
            // T2 bucket heads. Both indexes survive a linear retry.
            unsafe {
                self.module.resident_check_t1(
                    &self.stream,
                    LaunchConfig::for_num_elems(INITIAL_ENTRIES as u32),
                    self.boundaries(),
                    self.sorter.bucket_starts(),
                    input as u32,
                    self.counters.cu_deviceptr() as *mut u32,
                )
            }
            .map_err(gpu_error)?;
            // The existing validation pass also checks the maximum run.
            // Preserve explicit small batches and the shorter CPU-assisted
            // batches below. The next configure call clears the flag.
            if self.status(cancelled)?[3] == 0 && batch == MATCHING_BATCH {
                batch = crate::resident_kernels::LARGE_DISPATCH as usize;
            }
        }
        let buckets = if linear {
            core::ptr::null_mut()
        } else {
            self.sorter.begin_buckets()?
        };
        let assist = !wide && self.targets.is_some();
        let threads = if assist {
            targets::BLOCK_THREADS
        } else if self.mode == Mode::Full && table == 2 {
            FULL_WARP_THREADS
        } else {
            SECTION_THREADS
        };
        let batch = self
            .targets
            .as_ref()
            .filter(|_| assist)
            .map_or(batch, |stage| batch.min(stage.shares.batch(table)));
        let mut prefix = targets::Prefix::default();
        let mut count = 0;
        self.parameters[31] = 0;
        for start in (0..input).step_by(batch) {
            let end = (start + batch).min(input);
            let limit = self
                .targets
                .as_ref()
                .filter(|_| assist)
                .map(|stage| stage.shares.rows(table).min(batch));
            let (work, next) = prefix.plan(start..end, input, limit);
            charge(remaining, work, cancelled)?;
            self.configure(
                table,
                start..end,
                input,
                capacity - count,
                *remaining,
                cancelled,
            )?;
            // SAFETY: all buckets fit in the full allocation. The histogram
            // is disjoint from input and index and persists until expansion.
            unsafe {
                if table == 1 {
                    self.module.resident_match_initial_bins(
                        &self.stream,
                        carry_launch((end - start) as u32, threads),
                        self.parameters,
                        &self.input,
                        self.boundaries(),
                        self.scratch.cu_deviceptr() as *mut [u32; 4],
                        self.counters.cu_deviceptr() as *mut u32,
                        buckets,
                        capacity as u32,
                        prefix.ptr,
                        prefix.rows,
                    )
                } else if wide {
                    self.module.resident_match_wide_bins(
                        &self.stream,
                        carry_launch((end - start) as u32, threads),
                        self.parameters,
                        &self.input,
                        self.boundaries(),
                        self.scratch.cu_deviceptr() as *mut [u32; 4],
                        self.counters.cu_deviceptr() as *mut u32,
                        buckets,
                        capacity as u32,
                        self.index.cu_deviceptr() as *mut u32,
                    )
                } else {
                    self.module.resident_match_middle_bins(
                        &self.stream,
                        carry_launch((end - start) as u32, threads),
                        self.parameters,
                        &self.input,
                        self.boundaries(),
                        device_offset(&self.scratch, if linear { count } else { 0 }, false)?
                            as *mut [u32; 4],
                        self.counters.cu_deviceptr() as *mut u32,
                        buckets,
                        capacity as u32,
                        prefix.ptr,
                        prefix.rows,
                    )
                }
            }
            .map_err(gpu_error)?;
            let status = self.finish_match(next, batch, &mut prefix, cancelled)?;
            charge(remaining, u64::from(status[1]), cancelled)?;
            if status[0] as usize > capacity - count {
                return Err(Error::other("CUDA bucket match output exceeds capacity"));
            }
            if status[3] != 0 {
                return Ok(None);
            }
            count += status[0] as usize;
        }
        let matched = started.elapsed();
        let short = if linear {
            false
        } else {
            let (index, spill) = match &mut self.match_index {
                Some(matching) => (matching, wide.then_some(&self.index)),
                None => (&mut self.index, None),
            };
            let Some(short) = self.sorter.expand_buckets(
                table,
                &mut self.scratch,
                &mut self.input,
                // During full-table downloads the publisher still owns
                // the primary index. Reuse the index from matching.
                index,
                spill,
                count,
                cancelled,
            )?
            else {
                return Ok(None);
            };
            short
        };
        if profile {
            eprintln!(
                "pos2_cuda_resident matching_{table} seconds={:.3} entries={count}",
                matched.as_secs_f64()
            );
            if !linear {
                eprintln!(
                    "pos2_cuda_resident sort_{table} seconds={:.3} t{table}_buckets=true",
                    (started.elapsed() - matched).as_secs_f64()
                );
            }
        }
        if !linear && std::env::var_os("DGX_POS2_BENCHMARK_BATCH").is_some() {
            println!("benchmark_t{table}_buckets table={table}");
        }
        Ok(Some((count, short)))
    }

    fn sort(&mut self, count: usize, table: u32, cancelled: &AtomicBool) -> Result<(), Error> {
        // At T0 the previous plot may still be downloading from the index.
        // After matching it is free until the next index build or packing.
        #[cfg(feature = "cub")]
        if table != 0
            && self.mode == Mode::Full
            && self.packed_fragments
            && std::env::var("DGX_CUDA_CUB").map_or(true, |value| value != "0")
            && self.sorter.try_cub::<true>(
                &mut self.input,
                &mut self.scratch,
                count,
                table == 3,
                &mut self.index,
                cancelled,
            )?
        {
            report_cub_sort(table);
            return Ok(());
        }
        if self.mode.split_sort() {
            let use_cub = cfg!(feature = "cub")
                && std::env::var("DGX_CUDA_CUB").map_or(true, |value| value != "0")
                && (table != 0 || std::env::var("DGX_CUDA_CUB_T0").as_deref() != Ok("0"));
            if table == 0 || table == 3 {
                if self.sorter.sort_split_endpoint(
                    &mut self.input,
                    (self.mode == Mode::Packed).then_some(&mut self.scratch),
                    &mut self.index,
                    count,
                    table == 3,
                    use_cub,
                    cancelled,
                )? {
                    report_cub_sort(table);
                }
                return Ok(());
            }
            // The partner index and saved rows are idle for this sort.
            let empty = DeviceBuffer::zeroed(&self.stream, 0).map_err(gpu_error)?;
            let mut tile = std::mem::replace(&mut self.index, empty)
                .cast_chunks::<[u32; 4]>()
                .map_err(|_| Error::other("unaligned CUDA section workspace"))?;
            let sorted = self.sorter.sort_split(
                &mut self.input,
                &mut tile,
                (self.mode == Mode::Packed).then_some(&mut self.scratch),
                count,
                use_cub,
                cancelled,
            );
            self.index = tile
                .cast_chunks::<u32>()
                .map_err(|_| Error::other("invalid CUDA section workspace"))?;
            if sorted? {
                report_cub_sort(table);
            }
            return Ok(());
        }
        if let Some(staging) = &self.host {
            let host = &staging.rows;
            if table == 0 || table == 3 {
                return self.sorter.sort_packed(
                    &mut self.input,
                    &mut self.index,
                    (table == 3).then_some(host),
                    count,
                    cancelled,
                );
            }
            // SAFETY: T1 and T2 rows are staged in order from this sorter.
            // Nothing modifies the pinned table before this scatter.
            return unsafe {
                self.sorter
                    .sort_from_host(host, &mut self.input, &mut self.index, count, cancelled)
            };
        }
        match table {
            0 => self
                .sorter
                .sort_initial(&mut self.input, &mut self.scratch, count, cancelled),
            3 if self.packed_fragments => self.sorter.sort_fragment_pairs(
                &mut self.input,
                &mut self.scratch,
                &self.index,
                count,
                cancelled,
            ),
            3 => self
                .sorter
                .sort_fragments(&mut self.input, &mut self.scratch, count, cancelled),
            _ => self
                .sorter
                .sort(&mut self.input, &mut self.scratch, count, false, cancelled),
        }
    }

    fn encode_group(
        &mut self,
        count: usize,
        budget: u64,
        directory_stream: Option<&CudaStream>,
        next: Option<(Arc<CudaStream>, ProofParams)>,
        cancelled: &AtomicBool,
    ) -> Result<Option<group_packing::Encoded>, Error> {
        let empty = DeviceBuffer::zeroed(&self.stream, 0).map_err(gpu_error)?;
        let index = std::mem::replace(&mut self.index, empty);
        // By T2 the publisher has returned the previous index. Its
        // stream stays idle until this plot's payload is ready.
        let mut prefix = None;
        let mut prepare = |scratch: &mut DeviceBuffer<[u32; 4]>| {
            let Some((stream, params)) = &next else {
                return Ok(());
            };
            let mut args = Resident::parameters(params);
            args[25] |= PACK_ENDPOINTS;
            if !Arc::ptr_eq(stream.context(), &self.context)
                || scratch.len() < PREFETCH_ROWS.div_ceil(2)
            {
                return Err(Error::other("invalid CUDA T0 prefetch workspace"));
            }
            prefix = Some(args);
            args[27] = PREFETCH_ROWS as u32;
            args[29] = PREFETCH_ROWS as u32;
            let launch = LaunchConfig {
                grid_dim: (
                    self.context.multiprocessor_count().map_err(gpu_error)?,
                    1,
                    1,
                ),
                block_dim: (256, 1, 1),
                shared_mem_bytes: 0,
            };
            self.counters.zero_async(stream).map_err(gpu_error)?;
            // SAFETY: Packed encoding stores slots after the input
            // fragments and never uses scratch or the match counters.
            unsafe {
                self.module.resident_generate_ahead(
                    stream,
                    launch,
                    args,
                    scratch.cu_deviceptr() as *mut [u32; 4],
                    self.counters.cu_deviceptr() as *mut u32,
                )
            }
            .map_err(gpu_error)
        };
        let encoded = group_packing::encode(
            &self.context,
            &self.stream,
            &self.input,
            count,
            budget,
            cancelled,
            Some(group_packing::Workspace {
                module: &self.module,
                directory_stream: directory_stream.filter(|_| self.mode == Mode::Full),
                packed: self.packed_fragments,
                prepare: &mut prepare,
                slots: &mut self.scratch,
                offsets: self.sorter.packing_offsets(),
                index,
            }),
        );
        // Drain the other stream even on cancellation, encoder errors
        // or host fallback before releasing any resident allocations.
        if let Some((stream, _)) = next
            && prefix.is_some()
        {
            wait(&self.context, &stream, cancelled)?;
            if encoded.is_ok() {
                self.status(cancelled)?;
                self.prefetched = prefix;
            }
        }
        encoded
    }

    fn parameters(params: &ProofParams) -> [u32; 32] {
        let configuration = dg_xch_pos2::compute::config(params);
        let mut parameters = [0; 32];
        for (destination, bytes) in parameters[..8]
            .iter_mut()
            .zip(configuration.plot_id.as_chunks::<4>().0)
        {
            *destination = u32::from_le_bytes(*bytes);
        }
        for (destination, keys) in parameters[8..24]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(configuration.fragment_keys)
        {
            *destination = keys;
        }
        parameters[25] = u32::from(params.is_testnet());
        parameters
    }

    fn configure(
        &mut self,
        table: u32,
        range: std::ops::Range<usize>,
        input_count: usize,
        output_capacity: usize,
        pair_budget: u64,
        cancelled: &AtomicBool,
    ) -> Result<(), Error> {
        check_cancelled(cancelled)?;
        self.parameters[24] = table;
        self.parameters[26] = u32::try_from(range.start)
            .map_err(|_| Error::other("CUDA full-resident start index overflow"))?;
        self.parameters[27] = u32::try_from(range.len())
            .map_err(|_| Error::other("CUDA full-resident batch count overflow"))?;
        self.parameters[28] = u32::try_from(input_count)
            .map_err(|_| Error::other("CUDA full-resident input count overflow"))?;
        self.parameters[29] = u32::try_from(output_capacity)
            .map_err(|_| Error::other("CUDA full-resident output capacity overflow"))?;
        self.parameters[30] = pair_budget.min(u64::from(u32::MAX)) as u32;
        self.counters.zero_async(&self.stream).map_err(gpu_error)
    }

    fn status(&self, cancelled: &AtomicBool) -> Result<[u32; 4], Error> {
        wait(&self.context, &self.stream, cancelled)?;
        let mut status = [0; 4];
        self.counters
            .copy_to_host(&self.stream, &mut status)
            .map_err(gpu_error)?;
        if status[2] != 0 {
            return Err(Error::other(format!(
                "CUDA full-resident table rejected: flags={:#x}, outputs={}, pairs={}",
                status[2], status[0], status[1],
            )));
        }
        check_cancelled(cancelled)?;
        Ok(status)
    }
}

struct HostPin {
    context: Arc<CudaContext>,
    base: *mut std::ffi::c_void,
}

// SAFETY: the pointer only names a registered range for unregistration.
unsafe impl Send for HostPin {}

impl Drop for HostPin {
    fn drop(&mut self) {
        // SAFETY: this is the base of the single range registered in `Landing::new`.
        let result = self
            .context
            .bind_to_thread()
            .and_then(|_| unsafe { cuda_core::sys::cuMemHostUnregister(self.base).result() });
        self.context.record_err(result);
    }
}

/// Host rows for one member's sorted fragments. Whole pages of the
/// allocation are touched and registered with CUDA ahead of the download,
/// away from the thread that drives the device.
pub(super) struct Landing {
    // Unregister before the rows can be released.
    pin: Option<HostPin>,
    pinned: std::ops::Range<usize>,
    rows: Vec<u64>,
}

impl Landing {
    pub(super) fn new(context: &Arc<CudaContext>, capacity: usize) -> Result<Self, Error> {
        const PAGE: usize = 4096;
        let mut rows: Vec<u64> = allocate(capacity)?;
        let base = rows.as_mut_ptr();
        let first = base.cast::<u8>().align_offset(PAGE) / size_of::<u64>();
        let whole =
            capacity.saturating_sub(first) / (PAGE / size_of::<u64>()) * (PAGE / size_of::<u64>());
        let mut landing = Self {
            pin: None,
            pinned: 0..0,
            rows,
        };
        if whole == 0 || std::env::var_os("DGX_CUDA_GROUP_PIN").is_some_and(|v| v == "0") {
            return Ok(landing);
        }
        // SAFETY: `first + whole` rows lie within the reserved allocation.
        let start = unsafe { base.add(first) }.cast::<u8>();
        let bytes = whole * size_of::<u64>();
        #[cfg(target_os = "linux")]
        // SAFETY: an optional hint for whole pages owned by this allocation.
        unsafe {
            libc::madvise(start.cast(), bytes, libc::MADV_HUGEPAGE);
        }
        // First touch on a few threads. Registration then only pins.
        let address = start as usize;
        std::thread::scope(|scope| {
            const WORKERS: usize = 8;
            let pages = bytes / PAGE;
            for worker in 0..WORKERS {
                scope.spawn(move || {
                    for page in (pages * worker / WORKERS)..(pages * (worker + 1) / WORKERS) {
                        // SAFETY: each thread writes its own pages of the reservation.
                        unsafe { ((address + page * PAGE) as *mut u8).write_volatile(0) };
                    }
                });
            }
        });
        context.bind_to_thread().map_err(gpu_error)?;
        // SAFETY: the allocation keeps its address until `pin` is dropped.
        if unsafe { cuda_core::sys::cuMemHostRegister_v2(start.cast(), bytes, 0) }
            .result()
            .is_ok()
        {
            landing.pin = Some(HostPin {
                context: context.clone(),
                base: start.cast(),
            });
            landing.pinned = first..first + whole;
        }
        Ok(landing)
    }

    pub(super) fn from_rows(rows: Vec<u64>) -> Self {
        Self {
            pin: None,
            pinned: 0..0,
            rows,
        }
    }

    pub(super) fn rows(&self) -> &[u64] {
        &self.rows
    }
}

impl Resident {
    /// Copy the final sorted fragments to the host and keep every device
    /// allocation for the next plot. Packed fragments are already contiguous.
    /// Wider rows are narrowed through the idle scratch table.
    fn download_fragments(
        &mut self,
        count: usize,
        landing: &mut Landing,
        cancelled: &AtomicBool,
    ) -> Result<(), Error> {
        check_cancelled(cancelled)?;
        if count > self.input.len() || count > u32::MAX as usize {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "CUDA fragment count exceeds its device allocation",
            ));
        }
        self.context.bind_to_thread().map_err(gpu_error)?;
        self.context.check_err().map_err(gpu_error)?;
        let started = Instant::now();
        if landing.rows.capacity() < count {
            *landing = Landing {
                pin: None,
                pinned: 0..0,
                rows: allocate(count)?,
            };
        }
        landing.rows.clear();
        let pinned = landing.pinned.clone();
        let output = &mut landing.rows;
        let copy = |output: &mut Vec<u64>, source: u64, length: usize| {
            // Keep each transfer entirely inside or outside the registered pages.
            let mut done = 0;
            while done < length {
                let at = output.len();
                let end = at + length - done;
                let stop = [pinned.start, pinned.end]
                    .into_iter()
                    .find(|&edge| edge > at && edge < end)
                    .unwrap_or(end);
                // SAFETY: the caller reserved `count` rows and each tile ends
                // within them. The device range was validated above.
                unsafe {
                    cuda_core::sys::cuMemcpyDtoH_v2(
                        output.as_mut_ptr().add(at).cast(),
                        source + (done * size_of::<u64>()) as u64,
                        (stop - at) * size_of::<u64>(),
                    )
                }
                .result()
                .map_err(gpu_error)?;
                // SAFETY: the driver initialized these rows.
                unsafe { output.set_len(stop) };
                done += stop - at;
            }
            Ok::<_, Error>(())
        };
        if self.packed_fragments {
            wait(&self.context, &self.stream, cancelled)?;
            copy(output, self.input.cu_deviceptr(), count)?;
        } else if count > 0 {
            let spare = self.scratch.num_bytes() / size_of::<u64>();
            let owned = if spare < count.min(OUTPUT_ENTRIES) {
                Some(
                    DeviceBuffer::<u64>::zeroed(&self.stream, count.min(OUTPUT_ENTRIES))
                        .map_err(gpu_error)?,
                )
            } else {
                None
            };
            let (tile, rows) = match &owned {
                Some(buffer) => (buffer.cu_deviceptr(), buffer.len()),
                None => (self.scratch.cu_deviceptr(), spare.min(count)),
            };
            self.counters.zero_async(&self.stream).map_err(gpu_error)?;
            for start in (0..count).step_by(rows) {
                check_cancelled(cancelled)?;
                let length = rows.min(count - start);
                unsafe {
                    self.module.resident_extract_fragments(
                        &self.stream,
                        LaunchConfig::for_num_elems(length as u32),
                        &self.input,
                        start as u32,
                        length as u32,
                        tile as *mut u64,
                        self.counters.cu_deviceptr() as *mut u32,
                    )
                }
                .map_err(gpu_error)?;
                wait(&self.context, &self.stream, cancelled)?;
                copy(output, tile, length)?;
            }
            let mut status = [0; 4];
            self.counters
                .copy_to_host(&self.stream, &mut status)
                .map_err(gpu_error)?;
            if status[2] != 0 {
                return Err(Error::other("CUDA final fragment extraction rejected"));
            }
        }
        self.context.check_err().map_err(gpu_error)?;
        if std::env::var_os("DGX_POS2_PROFILE").is_some() {
            eprintln!(
                "pos2_cuda_resident download seconds={:.3} bytes={} packed={} pinned_rows={}",
                started.elapsed().as_secs_f64(),
                count as u64 * size_of::<u64>() as u64,
                self.packed_fragments,
                pinned.len(),
            );
        }
        Ok(())
    }
}

pub(super) struct DevicePlot {
    pub context: Arc<CudaContext>,
    pub stream: Arc<CudaStream>,
    pub entries: DeviceBuffer<[u32; 4]>,
    pub count: usize,
    pub params: ProofParams,
    pub table_counts: [usize; 4],
}

fn check_download_budget(input_bytes: u64, count: usize, memory_bytes: u64) -> Result<(), Error> {
    // The host vector and the extraction tile coexist with the input table.
    let extra = (count as u64 + count.min(OUTPUT_ENTRIES) as u64) * size_of::<u64>() as u64
        + size_of::<[u32; 4]>() as u64;
    if memory_bytes.saturating_sub(input_bytes) < extra {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "insufficient managed memory for CUDA fragment download",
        ));
    }
    Ok(())
}

impl DevicePlot {
    pub fn download(self, memory_bytes: u64, cancelled: &AtomicBool) -> Result<CompactPlot, Error> {
        check_cancelled(cancelled)?;
        if self.count > self.entries.len() || self.count > u32::MAX as usize {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "CUDA fragment count exceeds its device allocation",
            ));
        }
        if self.count == 0 {
            return CompactPlot::from_sorted_fragments(
                self.params,
                Vec::new(),
                self.table_counts,
                cancelled,
            );
        }
        check_download_budget(self.entries.num_bytes() as u64, self.count, memory_bytes)?;
        let Self {
            context,
            stream,
            entries,
            count,
            params,
            table_counts,
        } = self;
        context.bind_to_thread().map_err(gpu_error)?;
        context.check_err().map_err(gpu_error)?;
        let started = Instant::now();
        let module = kernels::load(&context).map_err(gpu_error)?;
        // Host-staged builds may have room for the index but not a second
        // full table of fragments. Reuse one extraction tile for readback.
        let mut output = allocate(count)?;
        let fragments =
            DeviceBuffer::<u64>::zeroed(&stream, count.min(OUTPUT_ENTRIES)).map_err(gpu_error)?;
        let counters = DeviceBuffer::<u32>::zeroed(&stream, 4).map_err(gpu_error)?;
        for start in (0..count).step_by(OUTPUT_ENTRIES) {
            check_cancelled(cancelled)?;
            let length = OUTPUT_ENTRIES.min(count - start);
            unsafe {
                module.resident_extract_fragments(
                    &stream,
                    LaunchConfig::for_num_elems(length as u32),
                    &entries,
                    start as u32,
                    length as u32,
                    fragments.cu_deviceptr() as *mut u64,
                    counters.cu_deviceptr() as *mut u32,
                )
            }
            .map_err(gpu_error)?;
            output.resize(start + length, 0u64);
            wait(&context, &stream, cancelled)?;
            unsafe {
                cuda_core::sys::cuMemcpyDtoH_v2(
                    output[start..].as_mut_ptr().cast(),
                    fragments.cu_deviceptr(),
                    length * size_of::<u64>(),
                )
            }
            .result()
            .map_err(gpu_error)?;
        }
        let mut status = [0; 4];
        counters
            .copy_to_host(&stream, &mut status)
            .map_err(gpu_error)?;
        if status[2] != 0 {
            return Err(Error::other("CUDA final fragment extraction rejected"));
        }
        drop(entries);
        drop(counters);
        drop(fragments);
        context.check_err().map_err(gpu_error)?;
        if std::env::var_os("DGX_POS2_PROFILE").is_some() {
            eprintln!(
                "pos2_cuda_resident download seconds={:.3} bytes={}",
                started.elapsed().as_secs_f64(),
                count as u64 * size_of::<u64>() as u64,
            );
        }
        CompactPlot::from_sorted_fragments(params, output, table_counts, cancelled)
    }
}

#[allow(clippy::too_many_arguments)]
fn build_tables(
    context: Arc<CudaContext>,
    params: &ProofParams,
    limits: PlotLimits,
    cancelled: &AtomicBool,
    previous: Option<Resident>,
    pack: bool,
    match_threads: &str,
    workspace_ready: impl FnOnce(bool),
) -> Result<Option<(Resident, [usize; 4])>, Error> {
    check_cancelled(cancelled)?;
    if params.k() != 28 || !(2..=4).contains(&params.strength()) || !cfg!(target_endian = "little")
    {
        return Ok(None);
    }
    let plan = memory_plan(limits.max_entries)?;
    if limits.max_work < CompactPlot::minimum_work(params) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "insufficient CUDA full-resident plotting work budget",
        ));
    }
    context.bind_to_thread().map_err(gpu_error)?;
    context.check_err().map_err(gpu_error)?;
    let profile = std::env::var_os("DGX_POS2_PROFILE").is_some();
    let execution = Execution::from_env();
    let Execution {
        replicated_aes,
        warp_match,
        coalesced,
        ..
    } = execution;
    let previous = previous.filter(|gpu| {
        !gpu.mode.split_sort() || (params.strength() == 2 && warp_match && coalesced)
    });
    let fresh = previous.is_none();
    let mut gpu = if let Some(mut gpu) = previous {
        // Only a verified prefix for these parameters can survive reuse.
        gpu.parameters = Resident::parameters(params);
        gpu
    } else {
        let available = crate::free_device_bytes(&context)?;
        let Some((mode, ..)) = execution.layout(&plan, limits, available, params.strength(), pack)
        else {
            if profile {
                eprintln!(
                    "pos2_cuda_resident unavailable managed_required={} managed_budget={} device_required={} device_available={available}",
                    plan.managed_bytes,
                    limits.memory_bytes,
                    plan.device_bytes + DEVICE_HEADROOM_BYTES,
                );
            }
            return Ok(None);
        };
        check_cancelled(cancelled)?;
        Resident::new(context, params, plan.capacity, mode)?
    };
    // CPU assistance uses the packed layout's compact inputs. Reserve
    // space for group encoding and the same device headroom as the sorter.
    if fresh && gpu.mode == Mode::Packed && pack && match_threads != "0" {
        let threads = targets::workers(
            match_threads,
            std::thread::available_parallelism().map_or(1, usize::from),
        )?;
        if limits
            .memory_bytes
            .saturating_sub(plan.managed_for(gpu.mode))
            >= group_packing::METADATA_BYTES + targets::MANAGED_BYTES
            && crate::free_device_bytes(&gpu.context)?
                >= DEVICE_HEADROOM_BYTES + group_packing::METADATA_BYTES + targets::DEVICE_BYTES
        {
            gpu.targets = targets::Stage::new(&gpu.context, threads)?;
        }
    }
    // A split table can use a single full index instead of rebuilding the
    // compact index per section. A full packed batch also needs this index
    // for wide T2 buckets, including the first plot before any downloads.
    if ((gpu.mode == Mode::Split && fresh)
        || (gpu.mode == Mode::Full && (gpu.returning.is_some() || (fresh && pack))))
        && gpu.match_index.is_none()
        && execution.match_index
        && can_add_index(
            &plan,
            limits.memory_bytes,
            crate::free_device_bytes(&gpu.context)?,
            gpu.mode,
            pack,
        )
    {
        gpu.match_index = match DeviceBuffer::zeroed(&gpu.stream, (INDEX_BYTES / 4) as usize) {
            Ok(index) => Some(index),
            Err(e) if e.0 == cuda_core::sys::cudaError_enum_CUDA_ERROR_OUT_OF_MEMORY => None,
            Err(e) => return Err(gpu_error(e)),
        };
    }
    // In host mode the mandatory pinned staging rows must be allocated
    // before the publisher tries to reserve its optional transfer slot.
    workspace_ready(gpu.mode == Mode::Full);
    let host = gpu.mode == Mode::Host;
    let separate = gpu.mode == Mode::Packed;
    let split = gpu.mode.split_sort();
    let section_index = gpu.mode == Mode::Split && gpu.match_index.is_none();
    // Full and packed tables can write T3 directly into scratch. Smaller
    // split tables retire input sections and spill excess rows to the index.
    let emit_pairs = pack && gpu.mode == Mode::Full && params.strength() == 2 && coalesced;
    gpu.packed_fragments = split || emit_pairs;
    let packed_initial = cfg!(feature = "cub")
        && emit_pairs
        && std::env::var("DGX_CUDA_CUB_T0").as_deref() != Ok("0")
        && std::env::var("DGX_CUDA_CUB").map_or(true, |value| value != "0");
    if host || split || packed_initial {
        gpu.parameters[25] |= PACK_ENDPOINTS;
    }
    if let Some(stage) = &gpu.targets {
        if profile {
            eprintln!(
                "pos2_cuda_resident match_threads={} target_rows={},{},{}",
                stage.threads(),
                stage.shares.rows(1),
                stage.shares.rows(2),
                stage.shares.rows(3)
            );
        }
        if std::env::var_os("DGX_POS2_BENCHMARK_BATCH").is_some() {
            println!("benchmark_match_threads count={}", stage.threads());
        }
    }
    if profile {
        let extra = u64::from(gpu.match_index.is_some()) * INDEX_BYTES;
        eprintln!(
            "pos2_cuda_resident selected capacity={} managed_bytes={} device_bytes={} host_scratch={host} split={split} match_index={} packed_tables={separate}",
            plan.capacity,
            plan.managed_for(gpu.mode) + extra + gpu.target_bytes(),
            plan.device_for(gpu.mode)
                + extra
                + if gpu.targets.is_some() {
                    targets::DEVICE_BYTES
                } else {
                    0
                },
            gpu.match_index.is_some() || separate,
        );
    }
    let mut remaining_work = limits.max_work;
    let started = Instant::now();
    charge(&mut remaining_work, INITIAL_ENTRIES as u64, cancelled)?;
    let prefetched = gpu.prefetched.take() == Some(gpu.parameters) && separate;
    let first = if prefetched { PREFETCH_ROWS } else { 0 };
    gpu.configure(
        0,
        first..INITIAL_ENTRIES,
        0,
        plan.capacity - first,
        0,
        cancelled,
    )?;
    // Reserve one extra generation pass in addition to the match retry
    // allowance. A bucket overflow leaves the verified prefix intact.
    let try_initial_bins = (separate || (packed_initial && warp_match))
        && replicated_aes
        && cfg!(feature = "cub")
        && limits.max_work >= 35 * INITIAL_ENTRIES as u64
        && std::env::var_os("DGX_CUDA_CUB").is_none_or(|v| v != "0")
        && std::env::var_os("DGX_CUDA_CUB_T0").is_none_or(|v| v != "0")
        && std::env::var_os("DGX_CUDA_BUCKET_T0").is_none_or(|v| v != "0");
    let mut binned_initial = false;
    if try_initial_bins {
        if gpu.input.len() < INITIAL_ENTRIES
            || gpu.scratch.len() < INITIAL_ENTRIES / 2
            || first > INITIAL_ENTRIES / 2
        {
            return Err(Error::other("invalid CUDA initial bucket workspace"));
        }
        let bins = gpu.sorter.begin_buckets()?;
        // Reuse the shared lookup table over eight grid strides. The
        // kernel also strides over the independent prefetched prefix.
        let threads = 512;
        let grid = ((INITIAL_ENTRIES - first) as u32).div_ceil(threads * 8);
        let launch = LaunchConfig {
            grid_dim: (grid, 1, 1),
            block_dim: (threads, 1, 1),
            shared_mem_bytes: 0,
        };
        // SAFETY: the full input table holds all T0 buckets and scratch
        // contains one packed pair per prefetched position.
        unsafe {
            gpu.module.resident_generate_bins(
                &gpu.stream,
                launch,
                gpu.parameters,
                gpu.input.cu_deviceptr() as *mut [u32; 4],
                gpu.counters.cu_deviceptr() as *mut u32,
                bins,
                gpu.scratch.cu_deviceptr() as *const u64,
            )
        }
        .map_err(gpu_error)?;
        binned_initial = gpu.status(cancelled)?[3] == 0;
        if !binned_initial {
            charge(
                &mut remaining_work,
                (INITIAL_ENTRIES - first) as u64,
                cancelled,
            )?;
            gpu.counters.zero_async(&gpu.stream).map_err(gpu_error)?;
        }
    }
    let defer_generation_status =
        !binned_initial && gpu.mode == Mode::Full && gpu.returning.is_some();
    if !binned_initial {
        let output = if separate { &gpu.scratch } else { &gpu.input };
        let generate = if replicated_aes {
            kernels::LoadedModule::resident_generate_replicated
        } else {
            kernels::LoadedModule::resident_generate
        };
        unsafe {
            generate(
                &gpu.module,
                &gpu.stream,
                LaunchConfig::for_num_elems((INITIAL_ENTRIES - first) as u32),
                gpu.parameters,
                device_offset(output, first, separate)? as *mut [u32; 4],
                gpu.counters.cu_deviceptr() as *mut u32,
            )
        }
        .map_err(gpu_error)?;
        // A status copy can queue behind the previous plot's payload download.
        // The full T0 sort has its own error buffer and needs neither the match
        // index nor the generation counters. Check those before indexing instead.
        if defer_generation_status {
            wait(&gpu.context, &gpu.stream, cancelled)?;
        } else {
            gpu.status(cancelled)?;
        }
    }
    if profile {
        eprintln!(
            "pos2_cuda_resident generation seconds={:.3} prefetched={first}",
            started.elapsed().as_secs_f64(),
        );
    }
    if emit_pairs {
        gpu.parameters[25] |= PACK_ENDPOINTS;
    }
    // Bucket expansion builds the index even for full tables.
    if host || split || (binned_initial && gpu.match_index.is_none()) {
        gpu.reclaim_index()?;
    }
    let mut count = INITIAL_ENTRIES;
    let mut table_counts = [count, 0, 0, 0];
    let carry = split || (warp_match && emit_pairs);
    if std::env::var_os("DGX_POS2_BENCHMARK_BATCH").is_some() {
        println!("benchmark_layout mode={:?} carry={carry}", gpu.mode);
    }
    let launch_match = if section_index {
        kernels::LoadedModule::resident_match_sections
    } else if carry {
        kernels::LoadedModule::resident_match_full_warps
    } else if warp_match {
        kernels::LoadedModule::resident_match_table_warp
    } else if replicated_aes {
        kernels::LoadedModule::resident_match_table_replicated
    } else {
        kernels::LoadedModule::resident_match_table
    };
    if profile {
        eprintln!("pos2_cuda_resident replicated_aes={replicated_aes} warp_match={warp_match}");
    }
    // A typical strength-2 plot costs 25 units per initial row. Allow
    // another pass (8 units) and count variation before enabling retries.
    let use_buckets = (separate || packed_initial)
        && cfg!(feature = "cub")
        && limits.max_work >= 34 * INITIAL_ENTRIES as u64
        && std::env::var_os("DGX_CUDA_CUB").is_none_or(|v| v != "0")
        && std::env::var_os("DGX_CUDA_DIRECT_T2").is_none_or(|v| v != "0")
        && std::env::var_os("DGX_CUDA_MATCH_BUCKETS").is_none_or(|v| v != "0");
    let mut indexed_batch = None;
    if binned_initial {
        let started = Instant::now();
        let short = gpu
            .sorter
            .expand_buckets(
                0,
                &mut gpu.input,
                &mut gpu.scratch,
                gpu.match_index.as_mut().unwrap_or(&mut gpu.index),
                None,
                count,
                cancelled,
            )?
            .ok_or_else(|| Error::other("CUDA initial bucket expansion failed"))?;
        indexed_batch = Some(if short {
            crate::resident_kernels::LARGE_DISPATCH as usize
        } else {
            MATCHING_BATCH
        });
        if profile {
            eprintln!(
                "pos2_cuda_resident sort_0 seconds={:.3} t0_buckets=true",
                started.elapsed().as_secs_f64()
            );
        }
        if std::env::var_os("DGX_POS2_BENCHMARK_BATCH").is_some() {
            println!("benchmark_t0_buckets table=0");
        }
    }
    for table in 1..=3u32 {
        // A dedicated index lets the first match run during the previous
        // download. T1's sort is the first user of the returned allocation.
        if table == 2 {
            gpu.reclaim_index()?;
        }
        let started = Instant::now();
        #[cfg(feature = "cub")]
        let sorted = table == 1
            && !binned_initial
            && packed_initial
            && gpu.sorter.try_cub_initial(
                &mut gpu.input,
                &mut gpu.scratch,
                count,
                carry,
                cancelled,
            )?;
        #[cfg(not(feature = "cub"))]
        let sorted = false;
        let pair_input = (separate || binned_initial) && table == 1;
        let packed_t0 = (sorted && carry) || pair_input;
        let launch_match = if packed_t0 {
            kernels::LoadedModule::resident_match_initial
        } else {
            launch_match
        };
        let prepared = indexed_batch.is_some();
        if !prepared {
            if !sorted {
                gpu.sort(count, table - 1, cancelled)?;
            } else {
                report_cub_sort(0);
            }
            if profile {
                eprintln!(
                    "pos2_cuda_resident sort_{} seconds={:.3}",
                    table - 1,
                    started.elapsed().as_secs_f64(),
                );
            }
        }
        let started = Instant::now();
        if table == 1 && gpu.mode == Mode::Full && !binned_initial {
            if defer_generation_status {
                gpu.status(cancelled)?;
            }
            if gpu.match_index.is_none() {
                gpu.reclaim_index()?;
            }
        }
        // Both bucketed and packed paths put sorted T0 in scratch.
        if pair_input {
            std::mem::swap(&mut gpu.input, &mut gpu.scratch);
        }
        let mut full_batch = indexed_batch.take().unwrap_or(MATCHING_BATCH);
        // Linear T1 leaves a full table. Borrow T0 for the T2 index in
        // that case. Bucketed T1 fits in the previous T0 allocation
        // and leaves a full allocation free for T2 in either layout.
        let compact_t1 = table == 2 && prepared;
        let retire = gpu.mode == Mode::Split || (separate && table == 2 && !compact_t1);
        if separate && table == 2 && !compact_t1 {
            let empty = DeviceBuffer::zeroed(&gpu.stream, 0).map_err(gpu_error)?;
            gpu.match_index = Some(
                std::mem::replace(&mut gpu.scratch, empty)
                    .cast_chunks::<u32>()
                    .map_err(|_| Error::other("invalid CUDA packed table"))?,
            );
        }
        if count != 0 && !section_index && !prepared {
            gpu.configure(table, 0..count, count, 0, 0, cancelled)?;
            let mut parameters = gpu.parameters;
            if packed_t0 {
                parameters[25] |= crate::resident_kernels::PACKED_INDEX_INPUT;
            }
            unsafe {
                gpu.module.resident_build_index(
                    &gpu.stream,
                    LaunchConfig::for_num_elems(count as u32),
                    parameters,
                    &gpu.input,
                    gpu.boundaries().cu_deviceptr() as *mut u32,
                    gpu.counters.cu_deviceptr() as *mut u32,
                )
            }
            .map_err(gpu_error)?;
            let status = gpu.status(cancelled)?;
            if carry && !retire && status[3] == 0 {
                full_batch = crate::resident_kernels::LARGE_DISPATCH as usize;
            }
        }
        if profile && !section_index {
            eprintln!(
                "pos2_cuda_resident index_{table} seconds={:.3}",
                started.elapsed().as_secs_f64(),
            );
        }
        if (packed_t0 && use_buckets) || compact_t1 {
            // The wide T2 layout uses the returned primary index for
            // overflow while the dedicated index still serves T1.
            let result = if compact_t1
                && gpu.mode == Mode::Full
                && std::env::var_os("DGX_CUDA_WIDE_T2").is_some_and(|v| v == "0")
            {
                None
            } else {
                gpu.bucket_match(
                    table,
                    count,
                    full_batch,
                    &mut remaining_work,
                    cancelled,
                    false,
                )?
            };
            if let Some((rows, short)) = result {
                indexed_batch = Some(if short {
                    crate::resident_kernels::LARGE_DISPATCH as usize
                } else {
                    MATCHING_BATCH
                });
                // Packed T2 expands in place in scratch. Full T2 writes
                // into the retired compact T1 allocation instead.
                if compact_t1 && gpu.mode != Mode::Full {
                    std::mem::swap(&mut gpu.input, &mut gpu.scratch);
                }
                count = rows;
                table_counts[table as usize] = rows;
                continue;
            }
            if compact_t1 {
                // Full mode and packed retries both consume compact T1.
                // Emit ordinary rows for the existing sorter and index.
                let (rows, _) = gpu
                    .bucket_match(2, count, full_batch, &mut remaining_work, cancelled, true)?
                    .ok_or_else(|| Error::other("CUDA compact-input T2 matching failed"))?;
                std::mem::swap(&mut gpu.input, &mut gpu.scratch);
                count = rows;
                table_counts[2] = rows;
                continue;
            }
            // T1 can retry directly through the standard matcher below.
        }
        let started = Instant::now();
        let mut output_count = 0usize;
        let mut sections = if retire {
            Some(Sections::new(
                gpu.sorter.section_bounds(&gpu.input, count, cancelled)?,
            )?)
        } else {
            None
        };
        let mut direct = (separate
            && table == 2
            && std::env::var_os("DGX_CUDA_DIRECT_T2").is_none_or(|v| v != "0"))
        .then(sections::DirectSections::default);
        let mut indexed = None;
        let mut packed = sections
            .as_ref()
            .filter(|_| table == 3)
            .map(PackedSections::new);
        if retire {
            gpu.sorter.exchange_tile(&mut gpu.scratch)?;
        }
        let tile_rows = if gpu.packed_fragments && table == 3 {
            gpu.scratch.num_bytes() / size_of::<u64>()
        } else {
            gpu.scratch.len()
        };
        // Keep four ranges per lane at every strength. Later tables may
        // need two or four disjoint key passes over the same sorted input.
        for pass in match_passes(params, table) {
            let units = u64::from(pass.units(table));
            gpu.parameters[31] = pass.0;
            let step = if retire {
                (tile_rows * 7 / 8).min(MATCHING_BATCH)
            } else if host {
                gpu.scratch.len() / 2
            } else {
                full_batch
            };
            let assist = table == 3 && separate && gpu.targets.is_some();
            let step = gpu
                .targets
                .as_ref()
                .filter(|_| assist)
                .map_or(step, |stage| step.min(stage.shares.batch(table)));
            let mut prefix = targets::Prefix::default();
            let ranges = sections.as_ref().map(Sections::ranges).unwrap_or([
                (0, 0..count),
                (0, 0..0),
                (0, 0..0),
                (0, 0..0),
            ]);
            for (section, start, length) in ranges.into_iter().flat_map(|(section, range)| {
                let end = range.end;
                range
                    .step_by(step)
                    .map(move |start| (section, start, step.min(end - start)))
            }) {
                if let Some(plan) = &sections
                    && section_index
                    && indexed != Some(section)
                {
                    let (partner, range) = plan.partner(section);
                    if gpu.index.len() < SECTION_INDEX_WORDS {
                        return Err(Error::other("CUDA section index exceeds workspace"));
                    }
                    let rows = if range.is_empty() {
                        SECTION_INDEX_WORDS
                    } else {
                        range.len()
                    };
                    gpu.configure(table, range, count, partner, 0, cancelled)?;
                    unsafe {
                        gpu.module.resident_build_section(
                            &gpu.stream,
                            LaunchConfig::for_num_elems(rows as u32),
                            gpu.parameters,
                            &gpu.input,
                            gpu.index.cu_deviceptr() as *mut u32,
                            gpu.counters.cu_deviceptr() as *mut u32,
                        )
                    }
                    .map_err(gpu_error)?;
                    gpu.status(cancelled)?;
                    indexed = Some(section);
                }
                let limit = gpu
                    .targets
                    .as_ref()
                    .filter(|_| assist)
                    .map(|stage| stage.shares.rows(table).min(step));
                let (work, next) = prefix.plan(start..start + length, count, limit);
                charge(&mut remaining_work, work * units, cancelled)?;
                let output_start = if !host && !retire {
                    output_count
                } else if split || table == 3 {
                    0
                } else {
                    radix::carry_rows(output_count)
                };
                let capacity = (plan.capacity - output_count).min(tile_rows - output_start);
                gpu.configure(
                    table,
                    start..start + length,
                    count,
                    capacity,
                    remaining_work / units,
                    cancelled,
                )?;
                if next > 0
                    && let Some(stage) = &gpu.targets
                {
                    stage.gather(&gpu.module, &gpu.input, start + length, next, step)?;
                }
                let direct_cursor = if let (Some(dst), Some(plan)) = (&mut direct, &sections) {
                    let (target, cursor) = dst.destination(
                        plan,
                        (section, start, capacity),
                        &gpu.input,
                        &gpu.index,
                        gpu.boundaries(),
                    )?;
                    let (_, partner) = plan.partner(section);
                    // SAFETY: section_bounds partitions count validated input rows.
                    // Match only this left window and its live partner. The output
                    // is disjoint from both ranges and the active index prefix.
                    unsafe {
                        gpu.module.resident_match_window(
                            &gpu.stream,
                            section_launch(length as u32),
                            gpu.parameters,
                            gpu.input.cu_deviceptr() as *const [u32; 4],
                            [partner.start as u32, partner.len() as u32],
                            gpu.boundaries().cu_deviceptr() as *const u32,
                            target as *mut [u32; 4],
                            gpu.counters.cu_deviceptr() as *mut u32,
                        )
                    }
                    .map_err(gpu_error)?;
                    Some(cursor)
                } else if assist {
                    // SAFETY: packed T3 reads full T2 rows and writes packed
                    // fragments. The stage keeps this prefix alive and writes
                    // the next one to a different slot until status returns.
                    unsafe {
                        gpu.module.resident_match_prepared(
                            &gpu.stream,
                            carry_launch(length as u32, targets::BLOCK_THREADS),
                            gpu.parameters,
                            &gpu.input,
                            gpu.boundaries(),
                            device_offset(&gpu.scratch, output_start, true)? as *mut [u32; 4],
                            gpu.counters.cu_deviceptr() as *mut u32,
                            prefix.ptr,
                            prefix.rows,
                        )
                    }
                    .map_err(gpu_error)?;
                    None
                } else {
                    unsafe {
                        launch_match(
                            &gpu.module,
                            &gpu.stream,
                            if split {
                                section_launch(length as u32)
                            } else if carry {
                                carry_launch(
                                    length as u32,
                                    if table == 3 {
                                        FULL_T3_THREADS
                                    } else {
                                        FULL_WARP_THREADS
                                    },
                                )
                            } else {
                                matching_launch(length as u32, warp_match)
                            },
                            gpu.parameters,
                            &gpu.input,
                            gpu.boundaries(),
                            device_offset(
                                &gpu.scratch,
                                output_start,
                                gpu.packed_fragments && table == 3,
                            )? as *mut [u32; 4],
                            gpu.counters.cu_deviceptr() as *mut u32,
                        )
                    }
                    .map_err(gpu_error)?;
                    None
                };
                // Copy the previous batch on a separate stream while matching
                // the next one. Both streams finish before the buffer swap.
                let copy = gpu.host.as_mut().map(|host| host.drain(table == 3));
                let status = gpu.finish_match(next, step, &mut prefix, cancelled)?;
                copy.transpose()?;
                let pair_work = u64::from(status[1]) * units;
                if status[0] as usize > capacity || pair_work > remaining_work {
                    return Err(Error::other(
                        "CUDA full-resident counters exceed the dispatch budget",
                    ));
                }
                charge(&mut remaining_work, pair_work, cancelled)?;
                if let Some(cursor) = direct_cursor {
                    *cursor += status[0] as usize;
                } else if let Some(pairs) = &mut packed {
                    pairs.append(
                        section,
                        (start..start + length, status[0] as usize),
                        &mut gpu.input,
                        &mut gpu.index,
                        &gpu.scratch,
                        &gpu.stream,
                    )?;
                } else if let Some(plan) = &mut sections {
                    plan.append(
                        section,
                        (start + length, status[0] as usize),
                        &mut gpu.input,
                        &mut gpu.index,
                        &gpu.scratch,
                        (&gpu.stream, &gpu.module),
                    )?;
                }
                if let Some(staging) = &mut gpu.host
                    && status[0] != 0
                {
                    let rows = status[0] as usize;
                    let window = if table == 3 {
                        output_count..output_count + rows
                    } else {
                        gpu.sorter.prepare_info_rows(
                            &gpu.scratch,
                            &mut staging.ready,
                            output_count,
                            rows,
                        )?
                    };
                    std::mem::swap(&mut gpu.scratch, &mut staging.ready);
                    staging.pending = Some(window);
                }
                output_count += status[0] as usize;
            }
        }
        if let Some(staging) = &mut gpu.host {
            staging.drain(table == 3)?;
        }
        count = output_count;
        table_counts[table as usize] = count;
        if let Some(plan) = sections {
            if let Some(dst) = direct {
                let boundaries = gpu
                    .match_index
                    .as_ref()
                    .ok_or_else(|| Error::other("missing CUDA packed index"))?;
                dst.finish(
                    &plan,
                    count,
                    &mut gpu.input,
                    &gpu.index,
                    boundaries,
                    &gpu.stream,
                )?;
            } else if let Some(pairs) = packed {
                pairs.finish(count, &mut gpu.input, &gpu.index, &gpu.stream)?;
            } else {
                plan.finish(
                    count,
                    &mut gpu.input,
                    &mut gpu.index,
                    (&gpu.stream, &gpu.module),
                )?;
            }
            wait(&gpu.context, &gpu.stream, cancelled)?;
            gpu.sorter.exchange_tile(&mut gpu.scratch)?;
            if separate {
                gpu.scratch = gpu
                    .match_index
                    .take()
                    .ok_or_else(|| Error::other("missing CUDA packed table"))?
                    .cast_chunks::<[u32; 4]>()
                    .map_err(|_| Error::other("unaligned CUDA packed table"))?;
            }
        } else if gpu.mode == Mode::Full || pair_input {
            std::mem::swap(&mut gpu.input, &mut gpu.scratch);
        }
        if profile {
            eprintln!(
                "pos2_cuda_resident matching_{table} seconds={:.3} entries={count}",
                started.elapsed().as_secs_f64(),
            );
        }
    }
    let started = Instant::now();
    gpu.sort(count, 3, cancelled)?;
    if profile {
        eprintln!(
            "pos2_cuda_resident sort_3 seconds={:.3} work={}",
            started.elapsed().as_secs_f64(),
            limits.max_work - remaining_work,
        );
    }
    check_cancelled(cancelled)?;
    Ok(Some((gpu, table_counts)))
}

impl Resident {
    fn into_plot(
        mut self,
        params: &ProofParams,
        table_counts: [usize; 4],
        cancelled: &AtomicBool,
    ) -> Result<DevicePlot, Error> {
        if self.packed_fragments {
            self.sorter
                .expand_fragments(&mut self.input, table_counts[3], cancelled)?;
        }
        Ok(DevicePlot {
            context: self.context,
            stream: self.stream,
            entries: self.input,
            count: table_counts[3],
            params: params.clone(),
            table_counts,
        })
    }
}

pub(super) fn build_device(
    context: Arc<CudaContext>,
    params: &ProofParams,
    limits: PlotLimits,
    cancelled: &AtomicBool,
) -> Result<Option<DevicePlot>, Error> {
    let plot = build_tables(
        context.clone(),
        params,
        limits,
        cancelled,
        None,
        false,
        "0",
        |_| {},
    )?
    .map(|(gpu, counts)| gpu.into_plot(params, counts, cancelled))
    .transpose()?;
    context.check_err().map_err(gpu_error)?;
    Ok(plot)
}

fn can_add_index(plan: &MemoryPlan, budget: u64, free: u64, mode: Mode, pack: bool) -> bool {
    let extra = INDEX_BYTES
        + if pack {
            group_packing::METADATA_BYTES
        } else {
            0
        };
    budget.saturating_sub(plan.managed_for(mode)) >= extra
        && free.saturating_sub(DEVICE_HEADROOM_BYTES) >= extra
}

fn keep_workspace(plan: &MemoryPlan, budget: u64, free: u64, mode: Mode) -> bool {
    let encoder = group_packing::METADATA_BYTES;
    let reserved = plan.managed_for(mode);
    budget.saturating_sub(reserved) >= encoder
        && free.saturating_sub(DEVICE_HEADROOM_BYTES) >= encoder
}

pub(super) enum BatchPlot {
    Packed(group_packing::Encoded),
    Fragments(DevicePlot),
}

pub(super) struct Batch {
    context: Arc<CudaContext>,
    limits: PlotLimits,
    match_threads: String,
    workspace: Option<Resident>,
}

impl Batch {
    pub(super) fn new(
        context: Arc<CudaContext>,
        limits: PlotLimits,
        match_threads: String,
    ) -> Self {
        Self {
            context,
            limits,
            match_threads,
            workspace: None,
        }
    }

    // A dedicated match index lets the next plot start T1 while
    // the previous file is still consuming the tail of the host pool.
    pub(super) fn can_overlap_publication(&self) -> bool {
        self.workspace
            .as_ref()
            .is_some_and(|gpu| gpu.mode == Mode::Full && gpu.match_index.is_some())
    }

    pub(super) fn recycle_index(&mut self) -> Option<mpsc::Sender<DeviceBuffer<u32>>> {
        let gpu = self.workspace.as_mut()?;
        let (sender, receiver) = mpsc::channel();
        gpu.returning = Some(receiver);
        Some(sender)
    }

    pub(super) fn try_build(
        &mut self,
        params: &ProofParams,
        pack: bool,
        cancelled: &AtomicBool,
    ) -> Result<Option<BatchPlot>, Error> {
        self.try_build_with_publisher(params, pack, cancelled, None, || Ok(None), |_| {})
    }

    /// Build one plot and copy its sorted fragments to `landing`. The
    /// device workspace stays allocated, so the members of a group reuse
    /// the same tables, indexes and sort buffers as a batch does.
    pub(super) fn try_build_fragments(
        &mut self,
        params: &ProofParams,
        pack: bool,
        landing: &mut Landing,
        cancelled: &AtomicBool,
    ) -> Result<Option<[usize; 4]>, Error> {
        check_cancelled(cancelled)?;
        let started = Instant::now();
        let Some((mut gpu, counts)) = build_tables(
            self.context.clone(),
            params,
            self.limits,
            cancelled,
            self.workspace.take(),
            pack,
            &self.match_threads,
            |_| {},
        )?
        else {
            return Ok(None);
        };
        let built = started.elapsed();
        gpu.download_fragments(counts[3], landing, cancelled)?;
        self.workspace = Some(gpu);
        if std::env::var_os("DGX_POS2_PROFILE").is_some() {
            eprintln!(
                "pos2_cuda_group member tables_s={:.3} total_s={:.3}",
                built.as_secs_f64(),
                started.elapsed().as_secs_f64()
            );
        }
        Ok(Some(counts))
    }

    pub(super) fn try_build_with_publisher(
        &mut self,
        params: &ProofParams,
        pack: bool,
        cancelled: &AtomicBool,
        transfer: Option<&CudaStream>,
        prepare_next: impl FnOnce() -> Result<Option<(Arc<CudaStream>, ProofParams)>, Error>,
        workspace_ready: impl FnOnce(bool),
    ) -> Result<Option<BatchPlot>, Error> {
        check_cancelled(cancelled)?;
        if let Some(gpu) = &mut self.workspace
            && gpu.returning.is_none()
        {
            // A streamed payload could not use the pinned publisher slot.
            let bytes = gpu.mode.index_bytes(gpu.input.len());
            if crate::free_device_bytes(&self.context)? >= bytes + DEVICE_HEADROOM_BYTES {
                gpu.index =
                    DeviceBuffer::zeroed(&gpu.stream, (bytes / 4) as usize).map_err(gpu_error)?;
            } else {
                self.workspace = None;
            }
        }
        let Some((mut gpu, counts)) = build_tables(
            self.context.clone(),
            params,
            self.limits,
            cancelled,
            self.workspace.take(),
            pack,
            &self.match_threads,
            workspace_ready,
        )?
        else {
            return Ok(None);
        };
        if pack {
            let plan = memory_plan(self.limits.max_entries)?;
            let budget = self.limits.memory_bytes
                - u64::from(gpu.match_index.is_some()) * INDEX_BYTES
                - gpu.target_bytes();
            // The final sort is complete. Its scratch table and the match
            // index are both idle, so packing only needs fresh metadata.
            if keep_workspace(
                &plan,
                budget,
                crate::free_device_bytes(&self.context)?,
                gpu.mode,
            ) {
                let scratch = plan.managed_for(gpu.mode) - gpu.input.num_bytes() as u64;
                let next = if gpu.mode == Mode::Packed
                    && std::env::var_os("DGX_CUDA_PREFETCH_T0").is_none_or(|v| v != "0")
                {
                    prepare_next()?
                } else {
                    None
                };
                if let Some(encoded) =
                    gpu.encode_group(counts[3], budget - scratch, transfer, next, cancelled)?
                {
                    self.workspace = Some(gpu);
                    return Ok(Some(BatchPlot::Packed(encoded)));
                }
                return Ok(Some(BatchPlot::Fragments(
                    gpu.into_plot(params, counts, cancelled)?,
                )));
            }
        }
        let plot = gpu.into_plot(params, counts, cancelled)?;
        self.context.check_err().map_err(gpu_error)?;
        if pack
            && let Some(encoded) = group_packing::encode(
                &self.context,
                &plot.stream,
                &plot.entries,
                plot.count,
                self.limits.memory_bytes,
                cancelled,
                None,
            )?
        {
            return Ok(Some(BatchPlot::Packed(encoded)));
        }
        Ok(Some(BatchPlot::Fragments(plot)))
    }
}

pub(super) fn build(
    context: Arc<CudaContext>,
    params: &ProofParams,
    limits: PlotLimits,
    cancelled: &AtomicBool,
) -> Result<Option<CompactPlot>, Error> {
    build_device(context, params, limits, cancelled)?
        .map(|plot| plot.download(limits.memory_bytes, cancelled))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_matching_always_launches_whole_warps() {
        for count in [
            1,
            31,
            32,
            33,
            WARP_MATCH_THREADS - 1,
            WARP_MATCH_THREADS,
            WARP_MATCH_THREADS + 1,
            MATCHING_BATCH as u32,
            crate::resident_kernels::LARGE_DISPATCH,
        ] {
            let launch = matching_launch(count, true);
            let threads = launch.block_dim.0;
            assert_eq!(threads % 32, 0);
            let launched = launch.grid_dim.0 * threads;
            assert!(launched >= count && launched - count < threads);
            for launch in [
                section_launch(count),
                carry_launch(count, FULL_WARP_THREADS),
                carry_launch(count, FULL_T3_THREADS),
            ] {
                assert_eq!(launch.block_dim.0 % 32, 0);
                let rows = launch.block_dim.0 / 32 * SECTION_WARP_ROWS;
                let covered = launch.grid_dim.0 * rows;
                assert!(covered >= count && covered - count < rows);
            }
        }
    }

    #[test]
    #[ignore = "requires an explicitly selected CUDA device"]
    fn packed_index_checks_widths_and_flags_long_runs() -> Result<(), Error> {
        let ordinal = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(Error::other)?
            .parse::<usize>()
            .map_err(Error::other)?;
        let context = CudaContext::new(ordinal).map_err(gpu_error)?;
        let stream = context.default_stream();
        let module = kernels::load(&context).map_err(gpu_error)?;
        let index = DeviceBuffer::<u32>::zeroed(&stream, 3).map_err(gpu_error)?;
        for (run, x, info, flags) in [
            (16, 0, 1, [0, 0]),
            (17, 0, 1, [0, 1]),
            (16, 1 << 28, 1, [4, 0]),
            (16, 0, 1 << 28, [4, 0]),
        ] {
            // Request a prefix ending before the final row so the kernel
            // writes only the first two boundaries, leaving a guard word.
            let mut rows = vec![[0u32; 4]; (run + 2usize).div_ceil(2)];
            let pairs = bytemuck::cast_slice_mut::<_, [u32; 2]>(&mut rows);
            pairs[run] = [x, info];
            let input = DeviceBuffer::from_host(&stream, &rows).map_err(gpu_error)?;
            let counters = DeviceBuffer::<u32>::zeroed(&stream, 4).map_err(gpu_error)?;
            let mut args = [0; 32];
            args[25] = crate::resident_kernels::PACKED_INDEX_INPUT;
            args[27] = run as u32 + 1;
            args[28] = run as u32 + 2;
            unsafe {
                module.resident_build_index(
                    &stream,
                    LaunchConfig::for_num_elems(args[27]),
                    args,
                    &input,
                    index.cu_deviceptr() as *mut u32,
                    counters.cu_deviceptr() as *mut u32,
                )
            }
            .map_err(gpu_error)?;
            stream.synchronize().map_err(gpu_error)?;
            assert_eq!(
                counters.to_host_vec(&stream).map_err(gpu_error)?[2..],
                flags
            );
            if flags[0] == 0 {
                assert_eq!(
                    index.to_host_vec(&stream).map_err(gpu_error)?,
                    [0, run as u32, 0]
                );
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires an explicitly selected CUDA device"]
    fn initial_bucket_checks_last_slot_and_preserves_prefetched_pair() -> Result<(), Error> {
        use crate::radix_kernels::T0_SLOTS;

        let ordinal = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(Error::other)?
            .parse::<usize>()
            .map_err(Error::other)?;
        let context = CudaContext::new(ordinal).map_err(gpu_error)?;
        let stream = context.default_stream();
        let module = kernels::load(&context).map_err(gpu_error)?;
        // Supply only one prefetched pair. The largest ten-bit key in
        // bucket zero targets the last physical slot followed by a guard.
        let raw = 1023u64 << 32;
        let prefix = DeviceBuffer::from_host(&stream, &[raw]).map_err(gpu_error)?;
        let mut args = [0; 32];
        args[26] = 1;
        for occupied in [T0_SLOTS - 1, T0_SLOTS] {
            let mut rows = vec![u64::MAX; T0_SLOTS + 1];
            let output = DeviceBuffer::from_host(&stream, &rows).map_err(gpu_error)?;
            let bins = DeviceBuffer::from_host(&stream, &[occupied as u32]).map_err(gpu_error)?;
            let counters = DeviceBuffer::<u32>::zeroed(&stream, 4).map_err(gpu_error)?;
            unsafe {
                module.resident_generate_bins(
                    &stream,
                    LaunchConfig::for_num_elems(1),
                    args,
                    output.cu_deviceptr() as *mut [u32; 4],
                    counters.cu_deviceptr() as *mut u32,
                    bins.cu_deviceptr() as *mut u32,
                    prefix.cu_deviceptr() as *const u64,
                )
            }
            .map_err(gpu_error)?;
            if occupied < T0_SLOTS {
                rows[occupied] = 1023u64 << 54;
            }
            assert_eq!(output.to_host_vec(&stream).map_err(gpu_error)?, rows);
            assert_eq!(prefix.to_host_vec(&stream).map_err(gpu_error)?, [raw]);
            assert_eq!(
                counters.to_host_vec(&stream).map_err(gpu_error)?,
                [0, 0, 0, u32::from(occupied == T0_SLOTS)]
            );
        }
        // A smaller grid must visit every prefetched row exactly once,
        // including the partially occupied last stride. All keys map to bin 0.
        let rows: Vec<_> = (0..129u64).map(|x| x | (x << 32)).collect();
        let prefix = DeviceBuffer::from_host(&stream, &rows).map_err(gpu_error)?;
        let bins = DeviceBuffer::<u32>::zeroed(&stream, 1).map_err(gpu_error)?;
        let output = DeviceBuffer::<u64>::zeroed(&stream, T0_SLOTS).map_err(gpu_error)?;
        let counters = DeviceBuffer::<u32>::zeroed(&stream, 4).map_err(gpu_error)?;
        args[26] = rows.len() as u32;
        unsafe {
            module.resident_generate_bins(
                &stream,
                LaunchConfig {
                    grid_dim: (1, 1, 1),
                    block_dim: (64, 1, 1),
                    shared_mem_bytes: 0,
                },
                args,
                output.cu_deviceptr() as *mut [u32; 4],
                counters.cu_deviceptr() as *mut u32,
                bins.cu_deviceptr() as *mut u32,
                prefix.cu_deviceptr() as *const u64,
            )
        }
        .map_err(gpu_error)?;
        assert_eq!(bins.to_host_vec(&stream).map_err(gpu_error)?, [129]);
        assert_eq!(counters.to_host_vec(&stream).map_err(gpu_error)?, [0; 4]);
        let mut actual = output.to_host_vec(&stream).map_err(gpu_error)?;
        actual.truncate(rows.len());
        actual.sort_unstable();
        for (i, value) in actual.into_iter().enumerate() {
            assert_eq!(value, i as u64 | ((i as u64) << 54));
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires an explicitly selected CUDA device"]
    fn replicated_generation_matches_cpu_for_full_and_packed_rows() -> Result<(), Error> {
        use dg_xch_pos2::{compute, device};

        let ordinal = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(Error::other)?
            .parse::<usize>()
            .map_err(Error::other)?;
        let context = CudaContext::new(ordinal).map_err(gpu_error)?;
        let stream = context.default_stream();
        let module = kernels::load(&context).map_err(gpu_error)?;
        let count = 257;
        let start = INITIAL_ENTRIES - count;
        for testnet in [false, true] {
            let params = ProofParams::new([37; 32].into(), 28, 2, testnet)?;
            let config = compute::config(&params);
            for packed in [false, true] {
                let mut args = Resident::parameters(&params);
                if packed {
                    args[25] |= PACK_ENDPOINTS;
                }
                args[26] = start as u32;
                args[27] = count as u32;
                args[29] = count as u32;
                // Leave a guard row after the live output for the partial block.
                let mut expected = vec![u32::MAX; (count + 1) * 4];
                let output = DeviceBuffer::from_host(&stream, &expected).map_err(gpu_error)?;
                let counters = DeviceBuffer::<u32>::zeroed(&stream, 4).map_err(gpu_error)?;
                unsafe {
                    module.resident_generate_replicated(
                        &stream,
                        LaunchConfig::for_num_elems(count as u32),
                        args,
                        output.cu_deviceptr() as *mut [u32; 4],
                        counters.cu_deviceptr() as *mut u32,
                    )
                }
                .map_err(gpu_error)?;
                stream.synchronize().map_err(gpu_error)?;
                assert_eq!(counters.to_host_vec(&stream).map_err(gpu_error)?, [0; 4]);
                for i in 0..count {
                    let x = (start + i) as u32;
                    let row = device::generate(config, x);
                    if packed {
                        expected[2 * i..2 * i + 2].copy_from_slice(&[x, row.info]);
                    } else {
                        expected[4 * i..4 * i + 4].copy_from_slice(&[x, 0, row.info, 0]);
                    }
                }
                assert_eq!(output.to_host_vec(&stream).map_err(gpu_error)?, expected);
                if packed {
                    // Use fewer threads than rows to force multiple grid strides.
                    let split = DeviceBuffer::from_host(&stream, &vec![u32::MAX; expected.len()])
                        .map_err(gpu_error)?;
                    let prefix = 194;
                    args[27] = prefix;
                    args[29] = prefix;
                    unsafe {
                        module.resident_generate_ahead(
                            &stream,
                            LaunchConfig {
                                grid_dim: (1, 1, 1),
                                block_dim: (64, 1, 1),
                                shared_mem_bytes: 0,
                            },
                            args,
                            split.cu_deviceptr() as *mut [u32; 4],
                            counters.cu_deviceptr() as *mut u32,
                        )
                    }
                    .map_err(gpu_error)?;
                    args[26] += prefix;
                    args[27] = count as u32 - prefix;
                    args[29] = args[27];
                    unsafe {
                        module.resident_generate_replicated(
                            &stream,
                            LaunchConfig::for_num_elems(args[27]),
                            args,
                            (split.cu_deviceptr() + u64::from(prefix) * 8) as *mut [u32; 4],
                            counters.cu_deviceptr() as *mut u32,
                        )
                    }
                    .map_err(gpu_error)?;
                    assert_eq!(split.to_host_vec(&stream).map_err(gpu_error)?, expected);
                    assert_eq!(counters.to_host_vec(&stream).map_err(gpu_error)?, [0; 4]);
                }
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires an explicitly selected CUDA device and AES-NI plus SSSE3"]
    fn cuda_t3_target_slots_preserve_metadata_and_partial_tails() -> Result<(), Error> {
        let ordinal = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(Error::other)?
            .parse::<usize>()
            .map_err(Error::other)?;
        let context = CudaContext::new(ordinal).map_err(gpu_error)?;
        let module = kernels::load(&context).map_err(gpu_error)?;
        let mut stage = targets::Stage::new(&context, 2)?
            .ok_or_else(|| Error::other("CPU matching unavailable"))?;
        let params = ProofParams::new([37; 32].into(), 28, 2, false)?;
        let hash = dg_xch_pos2::AesHash::new(&params.plot_id(), 28);
        let mut config = Resident::parameters(&params);
        config[24] = 3;
        // Exercise all four transfer slices with a short final slice,
        // then a single-slice tail in the other slot.
        let step = 3 * 8192 + 17;
        let rows: Vec<_> = (0..(step * 2 + 15) as u32)
            .map(|i| [i, i * 7919, !i, 13])
            .collect();
        let stream = context.default_stream();
        let mut input = DeviceBuffer::zeroed(&stream, rows.len()).map_err(gpu_error)?;
        input.copy_from_host(&stream, &rows).map_err(gpu_error)?;
        stream.synchronize().map_err(gpu_error)?;
        let mut prefixes = Vec::new();
        for (start, n) in [(step, step), (2 * step, 15)] {
            stage.gather(&module, &input, start, n, step)?;
            let prefix = stage.prepare(&config, &input, start, n, step)?;
            prefixes.push((start, prefix));
        }
        // Verify both uploads after preparing the tail so aliasing slots fail.
        for (start, prefix) in prefixes {
            let mut actual = vec![[0u32; 3]; prefix.rows as usize];
            // SAFETY: prepare returned a synchronized device slot with this
            // many rows, and the stage remains live through the copy.
            unsafe {
                cuda_core::sys::cuMemcpyDtoH_v2(
                    actual.as_mut_ptr().cast(),
                    prefix.ptr as u64,
                    size_of_val(actual.as_slice()),
                )
            }
            .result()
            .map_err(gpu_error)?;
            for (words, row) in actual.iter().zip(&rows[start..]) {
                let meta = u64::from(row[0]) | (u64::from(row[1]) << 32);
                assert_eq!(
                    crate::resident_kernels::target_words(*words),
                    std::array::from_fn(
                        |key| hash.matching_target(3, key as u32, meta, 0) & 0x00ff_ffff
                    )
                );
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires an explicitly selected CUDA device with at least 6.2 GiB free"]
    fn wide_t2_spills_and_retries_with_original_input() -> Result<(), Error> {
        use crate::radix_kernels::{T1_BUCKETS, T2_SLOTS};
        use dg_xch_pos2::device::{self, Record};

        let ordinal = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(Error::other)?
            .parse::<usize>()
            .map_err(Error::other)?;
        let context = CudaContext::new(ordinal).map_err(gpu_error)?;
        let params = ProofParams::new([37; 32].into(), 28, 2, false)?;
        let config = dg_xch_pos2::compute::config(&params);
        let cancelled = AtomicBool::new(false);
        // Identical T1 left rows each find the same single right partner.
        // All outputs collide in a single T2 bucket, including the spill.
        let left = Record {
            meta: 0x007a_bcde_f012_3456,
            valid: 1,
            ..Record::default()
        };
        let info = device::target(config, 2, left, 1);
        let (right, pair) = (0..256u64)
            .find_map(|i| {
                let right = Record {
                    meta: 0x0056_789a_bcde_f000 + i,
                    info,
                    valid: 1,
                    ..Record::default()
                };
                let pair = device::pair(config, 2, left, right);
                (pair.valid != 0).then_some((right, pair))
            })
            .expect("an accepted partner");
        let expected = [
            pair.meta as u32,
            (pair.meta >> 32) as u32,
            pair.info,
            pair.x_bits,
        ];
        // Only the buckets and indexes require full capacity. Keep the
        // compact input and its eventual T2 result small for 8 GiB devices.
        let mut gpu = Resident::new(context.clone(), &params, T2_SLOTS + 2, Mode::Full)?;
        gpu.scratch = DeviceBuffer::zeroed(&gpu.stream, INITIAL_ENTRIES).map_err(gpu_error)?;
        gpu.sorter = radix::Sorter::with_tile(
            context,
            gpu.stream.clone(),
            INITIAL_ENTRIES,
            INITIAL_ENTRIES / 8,
        )?;
        // The first plot may still be using its sole index to read T1.
        // Declining the wide pass must leave that index and budget intact.
        let mut budget = 0;
        assert_eq!(
            gpu.bucket_match(2, 1, 1, &mut budget, &cancelled, false)?,
            None
        );
        gpu.match_index =
            Some(DeviceBuffer::zeroed(&gpu.stream, INITIAL_ENTRIES + 1).map_err(gpu_error)?);
        for n in [16, 17, T2_SLOTS + 1, T2_SLOTS] {
            let mut rows = vec![[0u32; 4]; gpu.input.len()];
            let compact = bytemuck::cast_slice_mut::<_, [u32; 2]>(&mut rows);
            compact[..n].fill([left.meta as u32, (left.meta >> 32) as u32]);
            compact[n] = [right.meta as u32, (right.meta >> 32) as u32 | (info << 24)];
            gpu.input
                .copy_from_host(&gpu.stream, &rows)
                .map_err(gpu_error)?;
            // Valid sorted T1 boundaries for key zero and the single
            // nonzero key, including the exclusive sentinel in both arrays.
            for (ptr, key, keys) in [
                (
                    gpu.boundaries().cu_deviceptr(),
                    info as usize,
                    INITIAL_ENTRIES,
                ),
                (
                    gpu.sorter.bucket_starts() as u64,
                    (info >> 8) as usize,
                    T1_BUCKETS,
                ),
            ] {
                for (start, value, len) in [(0, 0, 1), (1, n, key), (1 + key, n + 1, keys - key)] {
                    unsafe {
                        cuda_core::sys::cuMemsetD32Async(
                            ptr + (start * 4) as u64,
                            value as u32,
                            len,
                            gpu.stream.cu_stream(),
                        )
                    }
                    .result()
                    .map_err(gpu_error)?;
                }
            }
            if n <= 17 {
                // The exact boundary still permits a large dispatch. A
                // single additional row must select the smaller grid.
                gpu.counters.zero_async(&gpu.stream).map_err(gpu_error)?;
                unsafe {
                    gpu.module.resident_check_t1(
                        &gpu.stream,
                        LaunchConfig::for_num_elems(INITIAL_ENTRIES as u32),
                        gpu.boundaries(),
                        gpu.sorter.bucket_starts(),
                        (n + 1) as u32,
                        gpu.counters.cu_deviceptr() as *mut u32,
                    )
                }
                .map_err(gpu_error)?;
                assert_eq!(gpu.status(&cancelled)?[3], u32::from(n == 17));
                continue;
            }
            let cost = (4 * (n + 1) + n) as u64;
            if n == T2_SLOTS {
                let index = gpu.boundaries().cu_deviceptr();
                let starts = gpu.sorter.bucket_starts() as u64;
                let end = index + 4 * INITIAL_ENTRIES as u64;
                let sentinel = starts + 4 * T1_BUCKETS as u64;
                // The first nonzero key is in a different section. Break an
                // interior run, a bucket start, and each endpoint in isolation.
                // Change both copies of an endpoint to keep them consistent.
                let cases: &[(&[u64], usize, usize)] = &[
                    (&[index + 8], n, n + 1),
                    (&[starts + 4], n, n - 1),
                    (&[sentinel], n + 1, n),
                    (&[index, starts], 0, 1),
                    (&[end, sentinel], n + 1, n + 2),
                ];
                let stream = gpu.stream.cu_stream();
                for &(addresses, good, bad) in cases {
                    let write = |value: usize| {
                        addresses.iter().try_for_each(|&ptr| {
                            // SAFETY: each address names one allocated boundary word.
                            unsafe {
                                cuda_core::sys::cuMemsetD32Async(ptr, value as u32, 1, stream)
                            }
                            .result()
                            .map_err(gpu_error)
                        })
                    };
                    write(bad)?;
                    let mut budget = cost;
                    let result = gpu.bucket_match(2, n + 1, 257, &mut budget, &cancelled, false);
                    write(good)?;
                    let err = result.expect_err("corrupt compact T1 index accepted");
                    assert!(err.to_string().contains("flags=0x4,"), "{err}");
                    assert_eq!(budget, cost, "validation must precede matching");
                }
            }
            let mut remaining = if n > T2_SLOTS { cost * 2 } else { cost };
            // Force multiple launches, so bucket heads and output counts
            // must survive dispatch boundaries as well as warp boundaries.
            let result = gpu.bucket_match(2, n + 1, 257, &mut remaining, &cancelled, false)?;
            let source = if n > T2_SLOTS {
                assert_eq!(result, None);
                assert_eq!(remaining, cost);
                assert_eq!(gpu.input.to_host_vec(&gpu.stream).map_err(gpu_error)?, rows);
                // The linear retry starts from row zero and prepares two
                // nonzero offsets, including a partial last dispatch.
                gpu.targets = targets::Stage::new(&gpu.context, 2)?;
                let retried = gpu.bucket_match(2, n + 1, 257, &mut remaining, &cancelled, true)?;
                gpu.targets = None;
                assert_eq!(retried, Some((n, false)));
                gpu.scratch.cu_deviceptr()
            } else {
                // A 680-row equal-key run also forces the smaller T3 launch.
                assert_eq!(result, Some((n, false)));
                let mut bounds = [0u32; 2];
                unsafe {
                    cuda_core::sys::cuMemcpyDtoH_v2(
                        bounds.as_mut_ptr().cast(),
                        gpu.boundaries().cu_deviceptr() + u64::from(pair.info) * 4,
                        size_of_val(&bounds),
                    )
                }
                .result()
                .map_err(gpu_error)?;
                assert_eq!(bounds, [0, n as u32]);
                gpu.input.cu_deviceptr()
            };
            assert_eq!(remaining, 0);
            let mut actual = vec![[0u32; 4]; n];
            unsafe {
                cuda_core::sys::cuMemcpyDtoH_v2(
                    actual.as_mut_ptr().cast(),
                    source,
                    size_of_val(actual.as_slice()),
                )
            }
            .result()
            .map_err(gpu_error)?;
            assert_eq!(actual, vec![expected; n]);
        }
        gpu.context.check_err().map_err(gpu_error)
    }

    #[test]
    #[ignore = "requires an explicitly selected CUDA device"]
    fn warp_matching_handles_sparse_lanes_partial_blocks_and_pair_budget() -> Result<(), Error> {
        let ordinal = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(|_| Error::other("set DGX_CUDA_TEST_DEVICE explicitly for CUDA"))?
            .parse::<usize>()
            .map_err(|_| Error::other("invalid CUDA device ordinal"))?;
        let context = CudaContext::new(ordinal).map_err(gpu_error)?;
        for strength in 2..=4 {
            let params = ProofParams::new([37; 32].into(), 28, strength, false)?;
            for number in 1..=3 {
                for pass in match_passes(&params, number) {
                    check_matching(context.clone(), &params, number, pass)?;
                }
            }
        }
        Ok(())
    }

    fn check_matching(
        context: Arc<CudaContext>,
        params: &ProofParams,
        number: u32,
        pass: MatchPass,
    ) -> Result<(), Error> {
        use cuda_core::simt::memory;
        use dg_xch_pos2::device::{self, Record};

        let config = dg_xch_pos2::compute::config(params);
        let cancelled = AtomicBool::new(false);
        let left = Record {
            meta: 0x007a_bcde_f012_3456 & ((1 << params.num_meta_bits(number as usize)) - 1),
            valid: 1,
            ..Record::default()
        };
        // Only these lanes target the populated partner section. The last
        // group has one active lane and must distribute its pairs to 31 others.
        let length = (SECTION_THREADS / 32 * SECTION_WARP_ROWS) as usize + 1;
        let active = [0, 31, 32, 95, 255, 256, length - 2, length - 1];
        let mut entries = vec![[0, 0, 1 << 26, 0]; length];
        for lane in active {
            entries[lane] = [left.meta as u32, (left.meta >> 32) as u32, 0, lane as u32];
        }
        let mut expected = Vec::new();
        let mut bounds = Vec::new();
        for (slot, width) in [64, 0, 16, 15].into_iter().enumerate() {
            let key = pass.0 & !3 | slot as u32;
            let info = device::target(config, number, left, key);
            let first = entries.len() as u32;
            for offset in 0..width {
                let meta = first + offset;
                let right = Record {
                    meta: u64::from(meta),
                    info,
                    x_bits: meta,
                    valid: 1,
                    ..Record::default()
                };
                entries.push([meta, 0, info, meta]);
                for lane in active {
                    let source = Record {
                        x_bits: lane as u32,
                        ..left
                    };
                    let pair = device::pair(config, number, source, right);
                    if pair.valid != 0 {
                        let meta = if number == 3 {
                            pair.fragment
                        } else {
                            pair.meta
                        };
                        expected.push([meta as u32, (meta >> 32) as u32, pair.info, pair.x_bits]);
                    }
                }
            }
            bounds.push((info, [first, entries.len() as u32]));
        }
        assert!(!expected.is_empty());
        let pairs = ((entries.len() - length) * active.len()) as u32;
        let partner = 2usize;
        if params.strength() == 2 {
            // Give the section builder a sorted right side with bounded
            // gaps. Filler keys must miss every active and inactive target.
            let empty = Record {
                valid: 1,
                ..Record::default()
            };
            let misses: Vec<_> = (0..4)
                .map(|slot| device::target(config, number, empty, slot))
                .collect();
            for i in (0..1u32 << 26).step_by(2048) {
                let mut info = (partner as u32) << 26 | i;
                while bounds.iter().any(|(key, _)| *key == info) || misses.contains(&info) {
                    info += 1;
                }
                entries.push([0, 0, info, 0]);
            }
            entries[length..].sort_by_key(|row| row[2]);
            for (info, range) in &mut bounds {
                let first = length + entries[length..].partition_point(|entry| entry[2] < *info);
                let end = length + entries[length..].partition_point(|entry| entry[2] <= *info);
                *range = [first as u32, end as u32];
            }
        }
        let mut gpu = Resident::new(context, params, entries.len(), Mode::Full)?;
        gpu.parameters[31] = pass.0;
        gpu.input
            .copy_from_host(&gpu.stream, &entries)
            .map_err(gpu_error)?;
        for (info, range) in bounds {
            let offset = u64::from(info) * size_of::<u32>() as u64;
            let bytes = size_of_val(&range);
            assert!(offset + bytes as u64 <= gpu.index.num_bytes() as u64);
            let destination = gpu.index.cu_deviceptr().checked_add(offset).unwrap();
            unsafe { memory::memcpy_htod_sync(destination, range.as_ptr(), bytes) }
                .map_err(gpu_error)?;
        }
        for (split, carry) in [(false, false), (false, true), (true, false)] {
            if (split || carry) && params.strength() != 2 {
                continue;
            }
            if split {
                for entry in &mut entries[..length] {
                    entry[2] = 0;
                }
                gpu.input
                    .copy_from_host(&gpu.stream, &entries)
                    .map_err(gpu_error)?;
                if number == 2 {
                    // The windowed matcher requires all left rows to select the same
                    // partner section. Give inactive lanes empty ranges inside it.
                    let empty = Record {
                        valid: 1,
                        ..Record::default()
                    };
                    for slot in 0..4 {
                        let key = device::target(config, number, empty, slot);
                        let offset = u64::from(key) * 4;
                        let first = length + entries[length..].partition_point(|row| row[2] < key);
                        let miss = [first as u32; 2];
                        unsafe {
                            memory::memcpy_htod_sync(
                                gpu.index.cu_deviceptr() + offset,
                                miss.as_ptr(),
                                size_of_val(&miss),
                            )
                        }
                        .map_err(gpu_error)?;
                    }
                    // The correct partner reproduces all CPU outputs. A truncated
                    // partner must raise an index error before dereferencing its end.
                    for n in [entries.len() - length, 0] {
                        gpu.configure(
                            number,
                            0..length,
                            entries.len(),
                            entries.len(),
                            u64::from(pairs),
                            &cancelled,
                        )?;
                        unsafe {
                            gpu.module.resident_match_window(
                                &gpu.stream,
                                section_launch(length as u32),
                                gpu.parameters,
                                gpu.input.cu_deviceptr() as *const [u32; 4],
                                [length as u32, n as u32],
                                gpu.index.cu_deviceptr() as *const u32,
                                gpu.scratch.cu_deviceptr() as *mut [u32; 4],
                                gpu.counters.cu_deviceptr() as *mut u32,
                            )
                        }
                        .map_err(gpu_error)?;
                        let status = gpu.status(&cancelled);
                        if n == 0 {
                            assert!(status.is_err());
                            assert_eq!(
                                gpu.counters.to_host_vec(&gpu.stream).map_err(gpu_error)?[2],
                                4
                            );
                        } else {
                            assert_eq!(status?, [expected.len() as u32, pairs, 0, 0]);
                            let mut actual =
                                gpu.scratch.to_host_vec(&gpu.stream).map_err(gpu_error)?;
                            actual.truncate(expected.len());
                            actual.sort_unstable();
                            expected.sort_unstable();
                            assert_eq!(actual, expected);
                        }
                    }
                }
                let actual = gpu
                    .sorter
                    .section_bounds(&gpu.input, entries.len(), &cancelled)?;
                assert_eq!(actual, [0, length, length, entries.len(), entries.len()]);
                gpu.configure(
                    number,
                    length..entries.len(),
                    entries.len(),
                    partner,
                    0,
                    &cancelled,
                )?;
                unsafe {
                    gpu.module.resident_build_section(
                        &gpu.stream,
                        LaunchConfig::for_num_elems((entries.len() - length) as u32),
                        gpu.parameters,
                        &gpu.input,
                        gpu.index.cu_deviceptr() as *mut u32,
                        gpu.counters.cu_deviceptr() as *mut u32,
                    )
                }
                .map_err(gpu_error)?;
                gpu.status(&cancelled)?;
            }
            // The packed T1 kernel reads two [x, info] pairs per row.
            // Run the same sparse-lane fixture through both input layouts.
            let initial = if carry && number == 1 {
                let mut rows = vec![[0u32; 4]; entries.len().div_ceil(2)];
                for (pair, row) in bytemuck::cast_slice_mut::<_, [u32; 2]>(&mut rows)
                    .iter_mut()
                    .zip(&entries)
                {
                    assert_eq!(row[1], 0);
                    *pair = [row[0], row[2]];
                }
                Some(DeviceBuffer::from_host(&gpu.stream, &rows).map_err(gpu_error)?)
            } else {
                None
            };
            let kernel = if split {
                kernels::LoadedModule::resident_match_sections
            } else if carry {
                kernels::LoadedModule::resident_match_full_warps
            } else {
                kernels::LoadedModule::resident_match_table_warp
            };
            let launch = if split {
                section_launch(length as u32)
            } else if carry {
                carry_launch(length as u32, FULL_WARP_THREADS)
            } else {
                matching_launch(length as u32, true)
            };
            // End a prepared T3 prefix one lane into a warp. Build the wire
            // bytes from the reference so the device must handle both sources
            // of targets within that warp and still produce the same fragments.
            let prepared = if carry && number == 3 {
                let hash = dg_xch_pos2::AesHash::new(&params.plot_id(), 28);
                let mut rows = [[0u32; 3]; 33];
                for (dst, row) in rows.iter_mut().zip(&entries) {
                    let meta = u64::from(row[0]) | (u64::from(row[1]) << 32);
                    for (slot, bytes) in bytemuck::bytes_of_mut(dst).chunks_exact_mut(3).enumerate()
                    {
                        let value = hash.matching_target(3, slot as u32, meta, 0);
                        bytes.copy_from_slice(&value.to_le_bytes()[..3]);
                    }
                }
                Some(DeviceBuffer::from_host(&gpu.stream, &rows).map_err(gpu_error)?)
            } else {
                None
            };
            // Exercise strict rejection, exact reservations and deferred
            // accounting with enough budget for every possible candidate.
            for (budget, initial, prefix) in [
                (pairs - 1, None, None),
                (pairs, None, None),
                (u32::MAX, None, None),
            ]
            .into_iter()
            .chain(initial.as_ref().map(|input| (u32::MAX, Some(input), None)))
            .chain(prepared.as_ref().map(|words| (u32::MAX, None, Some(words))))
            {
                gpu.configure(
                    number,
                    0..length,
                    entries.len(),
                    entries.len(),
                    u64::from(budget),
                    &cancelled,
                )?;
                let packed = (split || carry) && number == 3;
                let mut arguments = gpu.parameters;
                if packed {
                    arguments[25] |= PACK_ENDPOINTS;
                }
                let (kernel, input) = if let Some(input) = initial {
                    (kernels::LoadedModule::resident_match_initial as _, input)
                } else {
                    (kernel, &gpu.input)
                };
                unsafe {
                    if let Some(words) = prefix {
                        gpu.module.resident_match_prepared(
                            &gpu.stream,
                            launch,
                            arguments,
                            input,
                            &gpu.index,
                            gpu.scratch.cu_deviceptr() as *mut [u32; 4],
                            gpu.counters.cu_deviceptr() as *mut u32,
                            words.cu_deviceptr() as *const [u32; 3],
                            words.len() as u32,
                        )
                    } else {
                        kernel(
                            &gpu.module,
                            &gpu.stream,
                            launch,
                            arguments,
                            input,
                            &gpu.index,
                            gpu.scratch.cu_deviceptr() as *mut [u32; 4],
                            gpu.counters.cu_deviceptr() as *mut u32,
                        )
                    }
                }
                .map_err(gpu_error)?;
                let status = gpu.status(&cancelled);
                if budget < pairs {
                    assert!(status.is_err());
                    let mut counters = [0; 4];
                    gpu.counters
                        .copy_to_host(&gpu.stream, &mut counters)
                        .map_err(gpu_error)?;
                    assert_eq!(counters[2], 2);
                    assert!(counters[1] <= budget);
                } else {
                    assert_eq!(status?, [expected.len() as u32, pairs, 0, 0]);
                    let mut actual = vec![[0; 4]; entries.len()];
                    gpu.scratch
                        .copy_to_host(&gpu.stream, &mut actual)
                        .map_err(gpu_error)?;
                    if packed {
                        let pairs = bytemuck::cast_slice::<_, [u32; 2]>(&actual);
                        let mut values = pairs[..expected.len()].to_vec();
                        let mut fragments =
                            expected.iter().map(|v| [v[0], v[1]]).collect::<Vec<_>>();
                        values.sort_unstable();
                        fragments.sort_unstable();
                        assert_eq!(values, fragments);
                    } else {
                        actual.truncate(expected.len());
                        actual.sort_unstable();
                        expected.sort_unstable();
                        assert_eq!(actual, expected);
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn auto_entries_fit_live_vram_and_the_managed_budget() -> Result<(), Error> {
        let execution = Execution {
            host: String::new(),
            match_index: true,
            replicated_aes: true,
            warp_match: true,
            coalesced: true,
        };
        let limits = PlotLimits {
            memory_bytes: 12 << 30,
            max_entries: PREFERRED_ENTRIES,
            max_work: 10_000_000_000,
        };
        // These are free GiB after other users of the card, not its nominal size.
        for (gib, mode) in [
            (6, Mode::Split),
            (7, Mode::Split),
            (8, Mode::Packed),
            (9, Mode::Packed),
            (10, Mode::Full),
            (12, Mode::Full),
            (16, Mode::Full),
            (24, Mode::Full),
            (32, Mode::Full),
        ] {
            let free = gib << 30;
            let rows = fit_entries(limits, free, true, &execution)?;
            assert_eq!(rows, PREFERRED_ENTRIES);
            assert_eq!(
                execution
                    .layout(&memory_plan(rows)?, limits, free, 2, true)
                    .unwrap()
                    .0,
                mode
            );
        }
        let reserve = group_packing::METADATA_BYTES;
        let rows = PREFERRED_ENTRIES - (1 << 16);
        let plan = memory_plan(rows)?;
        for mode in [Mode::Full, Mode::Packed, Mode::Split] {
            let free = plan.device_for(mode) + DEVICE_HEADROOM_BYTES + reserve;
            assert_eq!(fit_entries(limits, free, true, &execution)?, rows);
            assert_eq!(
                fit_entries(limits, free - 1, true, &execution)?,
                rows - (1 << 16)
            );
            assert_eq!(
                fit_entries(limits, free, false, &execution)?,
                PREFERRED_ENTRIES
            );
            let budget = PlotLimits {
                memory_bytes: plan.managed_for(mode) + reserve,
                ..limits
            };
            assert_eq!(fit_entries(budget, 32 << 30, true, &execution)?, rows);
        }
        // The half-size table leaves room for the encoder when full tables alone fit.
        let free = plan.device_bytes + DEVICE_HEADROOM_BYTES;
        assert_eq!(
            execution.layout(&plan, limits, free, 2, true).unwrap().0,
            Mode::Packed
        );
        assert_eq!(
            execution.layout(&plan, limits, free, 2, false).unwrap().0,
            Mode::Full
        );
        let minimum = memory_plan(MIN_AUTO_ENTRIES)?;
        let free = minimum.device_for(Mode::Split) + DEVICE_HEADROOM_BYTES;
        assert_eq!(
            fit_entries(limits, free, true, &execution)?,
            MIN_AUTO_ENTRIES
        );
        assert_eq!(fit_entries(limits, 0, true, &execution)?, MIN_AUTO_ENTRIES);
        assert!(execution.layout(&minimum, limits, 0, 2, true).is_none());
        Ok(())
    }

    #[test]
    fn packed_layout_requires_both_budgets_and_falls_back_to_split() {
        let execution = Execution {
            host: String::new(),
            replicated_aes: true,
            warp_match: true,
            coalesced: true,
            match_index: true,
        };
        for capacity in [PREFERRED_ENTRIES, PREFERRED_ENTRIES + 1, 310_000_000] {
            let plan = memory_plan(capacity).unwrap();
            let reserve = group_packing::METADATA_BYTES;
            let free = plan.device_for(Mode::Packed) + DEVICE_HEADROOM_BYTES + reserve;
            let budget = plan.managed_for(Mode::Packed) + reserve;
            let index = Mode::Packed.index_bytes(plan.capacity);
            assert!(index >= INDEX_BYTES);
            assert!(index >= sections::workspace_bytes(plan.capacity) as u64);
            assert!(index.is_multiple_of(size_of::<Entry>() as u64));
            let select = |device, memory_bytes, exec: &Execution| {
                let limits = PlotLimits {
                    memory_bytes,
                    max_entries: capacity,
                    max_work: u64::MAX,
                };
                exec.layout(&plan, limits, device, 2, true).unwrap().0
            };
            assert_eq!(select(free, budget, &execution), Mode::Packed);
            assert_eq!(select(free - 1, budget, &execution), Mode::Split);
            assert_eq!(select(free, budget - 1, &execution), Mode::Split);
            assert_eq!(
                select(
                    free,
                    budget,
                    &Execution {
                        host: String::new(),
                        match_index: false,
                        ..execution
                    }
                ),
                Mode::Split
            );
        }
    }

    #[test]
    fn split_is_selected_only_for_single_pass_tables_that_fit() {
        let max_entries = INITIAL_ENTRIES + (1 << 20);
        let plan = memory_plan(max_entries).unwrap();
        let limits = PlotLimits {
            memory_bytes: 11 << 30,
            max_entries,
            max_work: u64::MAX,
        };
        let needed = plan.device_for(Mode::Split) + DEVICE_HEADROOM_BYTES;
        let select =
            |free, strength, host, coalesced| plan.select(limits, free, strength, host, coalesced);
        assert!(needed < 5300 << 20);
        let larger = memory_plan(310_000_000).unwrap();
        assert!(
            larger.device_for(Mode::Split) + DEVICE_HEADROOM_BYTES + group_packing::METADATA_BYTES
                < 7500 << 20
        );
        assert_eq!(select(needed, 2, "", true), Some(Mode::Split));
        let host = plan.device_for(Mode::Host) + DEVICE_HEADROOM_BYTES;
        let either = needed.max(host);
        assert_eq!(select(needed - 1, 2, "0", true), None);
        assert_eq!(select(either, 2, "1", true), Some(Mode::Host));
        assert_eq!(select(either, 3, "", true), Some(Mode::Host));
        assert_eq!(select(either, 4, "0", true), None);
        assert_eq!(select(either, 2, "", false), Some(Mode::Host));
        assert_eq!(select(24 << 30, 2, "", true), Some(Mode::Full));
        assert_eq!(
            plan.select(
                PlotLimits {
                    memory_bytes: plan.managed_for(Mode::Split) - 1,
                    ..limits
                },
                needed,
                2,
                "",
                true
            ),
            None
        );
    }

    #[test]
    fn full_resident_memory_preflight_accounts_for_all_device_storage() {
        assert!(memory_plan(INITIAL_ENTRIES - 1).is_err());
        for max_entries in [INITIAL_ENTRIES, 310_000_000, usize::MAX] {
            let plan = memory_plan(max_entries).unwrap();
            let limits = PlotLimits {
                memory_bytes: plan.managed_bytes,
                max_entries,
                max_work: u64::MAX,
            };
            let required = plan.device_bytes + DEVICE_HEADROOM_BYTES;
            assert!(plan.can_allocate(Mode::Full, limits, required));
            assert!(!plan.can_allocate(Mode::Full, limits, required - 1));
            assert!(!plan.can_allocate(
                Mode::Full,
                PlotLimits {
                    memory_bytes: limits.memory_bytes - 1,
                    ..limits
                },
                required
            ));
            let limits = PlotLimits {
                memory_bytes: plan.managed_for(Mode::Host),
                ..limits
            };
            let minimum = plan.host_device_bytes() + DEVICE_HEADROOM_BYTES;
            assert!(plan.can_allocate(Mode::Host, limits, minimum));
            assert!(!plan.can_allocate(Mode::Host, limits, minimum - 1));
            assert_eq!(
                plan.managed_for(Mode::Host),
                plan.host_device_bytes()
                    + plan.capacity as u64 * size_of::<Entry>() as u64
                    + SCRATCH_BYTES
            );
            assert!(!plan.can_allocate(
                Mode::Host,
                PlotLimits {
                    memory_bytes: plan.managed_for(Mode::Host) - 1,
                    ..limits
                },
                minimum
            ));
            assert!(plan.host_device_bytes() < 6 << 30);
            assert!(plan.managed_bytes < 12 << 30);
            assert!(plan.device_bytes > plan.capacity as u64 * 32 + INDEX_BYTES);
            assert!(plan.capacity >= INITIAL_ENTRIES);
            assert!(plan.capacity <= max_entries);
            let download_device_peak = (plan.capacity * size_of::<Entry>()
                + OUTPUT_ENTRIES * size_of::<u64>()
                + size_of::<[u32; 4]>()) as u64;
            let download_peak = download_device_peak + (plan.capacity * size_of::<u64>()) as u64;
            let input_bytes = (plan.capacity * size_of::<Entry>()) as u64;
            assert!(check_download_budget(input_bytes, plan.capacity, download_peak).is_ok());
            assert!(check_download_budget(input_bytes, plan.capacity, download_peak - 1).is_err());
            assert!(
                check_download_budget(input_bytes, plan.capacity, plan.managed_for(Mode::Split))
                    .is_err()
            );
            assert!(download_device_peak <= plan.host_device_bytes());
            assert!(download_peak <= plan.managed_for(Mode::Host));
            assert!(download_peak <= plan.managed_bytes);
        }
    }

    #[test]
    fn dedicated_index_keeps_encoder_and_device_reserves() {
        let plan = memory_plan(PREFERRED_ENTRIES).unwrap();
        for mode in [Mode::Full, Mode::Packed, Mode::Split] {
            let extra = INDEX_BYTES + group_packing::METADATA_BYTES;
            let budget = plan.managed_for(mode) + extra;
            let free = DEVICE_HEADROOM_BYTES + extra;
            assert!(can_add_index(&plan, budget, free, mode, true));
            assert!(!can_add_index(&plan, budget - 1, free, mode, true));
            assert!(!can_add_index(&plan, budget, free - 1, mode, true));
            assert!(can_add_index(&plan, budget - 1, free - 1, mode, false));
        }
    }

    #[test]
    fn workspace_reuse_needs_both_managed_memory_and_free_vram() {
        let plan = memory_plan(310_000_000).unwrap();
        for mode in [Mode::Full, Mode::Packed, Mode::Host, Mode::Split] {
            let encoder = group_packing::METADATA_BYTES;
            let budget = plan.managed_for(mode) + encoder;
            let free = DEVICE_HEADROOM_BYTES + encoder;
            // A 12 GiB batch has already set aside 1 GiB + 64 MiB on the host.
            assert!(keep_workspace(&plan, (11 << 30) - (64 << 20), free, mode));
            assert!(keep_workspace(&plan, budget, free, mode));
            assert!(!keep_workspace(&plan, budget - 1, free, mode));
            assert!(!keep_workspace(&plan, budget, free - 1, mode));
        }
    }

    #[test]
    fn full_resident_work_charge_is_bounded_and_cancellable() {
        let mut remaining = 17;
        charge(&mut remaining, 17, &AtomicBool::new(false)).unwrap();
        assert_eq!(remaining, 0);
        assert!(charge(&mut remaining, 1, &AtomicBool::new(false)).is_err());
        assert_eq!(remaining, 0);
        let error = charge(&mut remaining, 0, &AtomicBool::new(true)).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Interrupted);
    }

    #[test]
    #[ignore = "requires an explicitly selected CUDA device"]
    fn full_resident_fragment_download_matches_sorted_gpu_records() -> Result<(), Error> {
        let ordinal = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(|_| Error::other("set DGX_CUDA_TEST_DEVICE explicitly for CUDA"))?
            .parse::<usize>()
            .map_err(|_| Error::other("invalid CUDA device ordinal"))?;
        let context = CudaContext::new(ordinal).map_err(gpu_error)?;
        let stream = context.default_stream();
        let count = OUTPUT_ENTRIES + 1;
        let expected: Vec<_> = (0..count).map(|position| (position as u64) << 32).collect();
        let entries: Vec<_> = expected
            .iter()
            .map(|fragment| [*fragment as u32, (*fragment >> 32) as u32, 19, 23])
            .collect();
        let entries = DeviceBuffer::from_host(&stream, &entries).map_err(gpu_error)?;
        let params = ProofParams::new([29; 32].into(), 28, 2, false)?;
        let device = DevicePlot {
            context,
            stream,
            entries,
            count,
            params,
            table_counts: [INITIAL_ENTRIES, count, count, count],
        };
        let actual = device.download(256 << 20, &AtomicBool::new(false))?;
        assert_eq!(actual.fragments(), expected);
        Ok(())
    }
}
