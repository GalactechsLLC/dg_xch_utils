use crate::{
    gpu_error, group_packing, radix,
    resident_kernels::{
        MatchPass, PACK_ENDPOINTS, SECTION_INDEX_WORDS, SECTION_WARP_ROWS, kernels,
    },
    sections::{self, PackedSections, Sections},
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
const FULL_WARP_THREADS: u32 = 320;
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
    fn index_bytes(self, capacity: usize) -> u64 {
        match self {
            Self::Split => sections::workspace_bytes(capacity) as u64,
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
            Mode::Split => {
                self.device_bytes - INDEX_BYTES - self.capacity as u64 * size_of::<Entry>() as u64
                    + mode.index_bytes(self.capacity)
                    - self.split_savings
            }
        }
    }

    fn managed_for(&self, mode: Mode) -> u64 {
        match mode {
            Mode::Host => self.managed_bytes - self.staged_savings + STAGING_BYTES,
            Mode::Full | Mode::Split => self.device_for(mode) + SCRATCH_BYTES,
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
            std::thread::sleep(Duration::from_micros(100));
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
    if offset > buffer.len() {
        return Err(Error::other("CUDA output offset exceeds scratch buffer"));
    }
    let stride = if pairs {
        size_of::<u64>()
    } else {
        size_of::<Entry>()
    };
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
    index: DeviceBuffer<u32>,
    returning: Option<mpsc::Receiver<DeviceBuffer<u32>>>,
    counters: DeviceBuffer<u32>,
    sorter: radix::Sorter,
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
        let scratch = DeviceBuffer::zeroed(
            &stream,
            match mode {
                Mode::Full => capacity,
                Mode::Split => 0,
                Mode::Host => STAGING_ENTRIES / 2,
            },
        )
        .map_err(gpu_error)?;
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
        let sorter = if mode == Mode::Split {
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
            index,
            returning: None,
            counters,
            sorter,
            parameters: Self::parameters(params),
        })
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

    fn sort(&mut self, count: usize, table: u32, cancelled: &AtomicBool) -> Result<(), Error> {
        // At T0 the previous plot may still be downloading from the index.
        // After matching it is free until the next index build or packing.
        #[cfg(feature = "cub")]
        if table != 0
            && self.mode == Mode::Full
            && self.packed_fragments
            && std::env::var("DGX_CUDA_CUB").map_or(true, |value| value != "0")
            && self.sorter.try_cub(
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
        if self.mode == Mode::Split {
            let use_cub = cfg!(feature = "cub")
                && std::env::var("DGX_CUDA_CUB").map_or(true, |value| value != "0")
                && (table != 0 || std::env::var("DGX_CUDA_CUB_T0").as_deref() != Ok("0"));
            if table == 0 || table == 3 {
                if self.sorter.sort_split_endpoint(
                    &mut self.input,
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
            let sorted =
                self.sorter
                    .sort_split(&mut self.input, &mut tile, count, use_cub, cancelled);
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

fn build_tables(
    context: Arc<CudaContext>,
    params: &ProofParams,
    limits: PlotLimits,
    cancelled: &AtomicBool,
    previous: Option<Resident>,
    pack: bool,
    workspace_ready: impl FnOnce(),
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
        gpu.mode != Mode::Split || (params.strength() == 2 && warp_match && coalesced)
    });
    let mut gpu = if let Some(mut gpu) = previous {
        // Generation replaces every live row before sorting.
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
    // In host mode the mandatory pinned staging rows must be allocated
    // before the publisher tries to reserve its optional transfer slot.
    workspace_ready();
    let host = gpu.mode == Mode::Host;
    let split = gpu.mode == Mode::Split;
    // The full path writes T3 pairs directly to scratch. Split mode packs
    // each tile into the retired input and the partner index's spill area.
    let emit_pairs = pack && gpu.mode == Mode::Full && params.strength() == 2 && coalesced;
    gpu.packed_fragments = split || emit_pairs;
    let packed_initial = cfg!(feature = "cub")
        && emit_pairs
        && std::env::var("DGX_CUDA_CUB_T0").as_deref() == Ok("1")
        && std::env::var("DGX_CUDA_CUB").map_or(true, |value| value != "0");
    if host || split || packed_initial {
        gpu.parameters[25] |= PACK_ENDPOINTS;
    }
    if profile {
        eprintln!(
            "pos2_cuda_resident selected capacity={} managed_bytes={} device_bytes={} host_scratch={host} split={split}",
            plan.capacity,
            plan.managed_for(gpu.mode),
            plan.device_for(gpu.mode),
        );
    }
    let mut remaining_work = limits.max_work;
    let started = Instant::now();
    charge(&mut remaining_work, INITIAL_ENTRIES as u64, cancelled)?;
    gpu.configure(0, 0..INITIAL_ENTRIES, 0, plan.capacity, 0, cancelled)?;
    let generate = if split {
        kernels::LoadedModule::resident_generate_sections
    } else {
        kernels::LoadedModule::resident_generate
    };
    unsafe {
        generate(
            &gpu.module,
            &gpu.stream,
            LaunchConfig::for_num_elems(INITIAL_ENTRIES as u32),
            gpu.parameters,
            gpu.input.cu_deviceptr() as *mut [u32; 4],
            gpu.counters.cu_deviceptr() as *mut u32,
        )
    }
    .map_err(gpu_error)?;
    gpu.status(cancelled)?;
    if profile {
        eprintln!(
            "pos2_cuda_resident generation seconds={:.3}",
            started.elapsed().as_secs_f64(),
        );
    }
    if emit_pairs {
        gpu.parameters[25] |= PACK_ENDPOINTS;
    }
    // Both smaller workspaces use the index during the initial sort.
    if host || split {
        gpu.reclaim_index()?;
    }
    let mut count = INITIAL_ENTRIES;
    let mut table_counts = [count, 0, 0, 0];
    let carry = split || (warp_match && emit_pairs);
    if std::env::var_os("DGX_POS2_BENCHMARK_BATCH").is_some() {
        println!("benchmark_layout mode={:?} carry={carry}", gpu.mode);
    }
    let launch_match = if split {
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
    for table in 1..=3u32 {
        let started = Instant::now();
        #[cfg(feature = "cub")]
        let sorted = table == 1
            && packed_initial
            && gpu
                .sorter
                .try_cub_initial(&mut gpu.input, &mut gpu.scratch, count, cancelled)?;
        #[cfg(not(feature = "cub"))]
        let sorted = false;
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
        let started = Instant::now();
        if table == 1 && gpu.mode == Mode::Full {
            gpu.reclaim_index()?;
        }
        if count != 0 && !split {
            gpu.configure(table, 0..count, count, 0, 0, cancelled)?;
            unsafe {
                gpu.module.resident_build_index(
                    &gpu.stream,
                    LaunchConfig::for_num_elems(count as u32),
                    gpu.parameters,
                    &gpu.input,
                    gpu.index.cu_deviceptr() as *mut u32,
                    gpu.counters.cu_deviceptr() as *mut u32,
                )
            }
            .map_err(gpu_error)?;
            gpu.status(cancelled)?;
        }
        // Split indexing is done one partner at a time during matching.
        if profile && !split {
            eprintln!(
                "pos2_cuda_resident index_{table} seconds={:.3}",
                started.elapsed().as_secs_f64(),
            );
        }
        let started = Instant::now();
        let mut output_count = 0usize;
        let mut sections = if split {
            Some(Sections::new(
                gpu.sorter.section_bounds(&gpu.input, count, cancelled)?,
            )?)
        } else {
            None
        };
        let mut indexed = None;
        let mut packed = sections
            .as_ref()
            .filter(|_| table == 3)
            .map(PackedSections::new);
        if split {
            gpu.sorter.exchange_tile(&mut gpu.scratch)?;
        }
        let tile_rows = if packed.is_some() {
            gpu.scratch.num_bytes() / size_of::<u64>()
        } else {
            gpu.scratch.len()
        };
        // Keep four ranges per lane at every strength. Later tables may
        // need two or four disjoint key passes over the same sorted input.
        for pass in match_passes(params, table) {
            let units = u64::from(pass.units(table));
            gpu.parameters[31] = pass.0;
            let step = match gpu.mode {
                Mode::Full => MATCHING_BATCH,
                Mode::Host => gpu.scratch.len() / 2,
                Mode::Split => (tile_rows * 7 / 8).min(MATCHING_BATCH),
            };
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
                charge(&mut remaining_work, length as u64 * 4 * units, cancelled)?;
                let output_start = if gpu.mode == Mode::Full {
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
                unsafe {
                    launch_match(
                        &gpu.module,
                        &gpu.stream,
                        if split {
                            section_launch(length as u32)
                        } else if carry {
                            carry_launch(length as u32, FULL_WARP_THREADS)
                        } else {
                            matching_launch(length as u32, warp_match)
                        },
                        gpu.parameters,
                        &gpu.input,
                        &gpu.index,
                        device_offset(
                            &gpu.scratch,
                            output_start,
                            gpu.packed_fragments && table == 3,
                        )? as *mut [u32; 4],
                        gpu.counters.cu_deviceptr() as *mut u32,
                    )
                }
                .map_err(gpu_error)?;
                // Copy the previous batch on a separate stream while matching
                // the next one. Both streams finish before we exchange buffers.
                let copy = gpu.host.as_mut().map(|host| host.drain(table == 3));
                let status = gpu.status(cancelled)?;
                copy.transpose()?;
                let pair_work = u64::from(status[1]) * units;
                if status[0] as usize > capacity || pair_work > remaining_work {
                    return Err(Error::other(
                        "CUDA full-resident counters exceed the dispatch budget",
                    ));
                }
                charge(&mut remaining_work, pair_work, cancelled)?;
                if let Some(pairs) = &mut packed {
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
            if let Some(pairs) = packed {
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
        } else if !host {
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
        || {},
    )?
    .map(|(gpu, counts)| gpu.into_plot(params, counts, cancelled))
    .transpose()?;
    context.check_err().map_err(gpu_error)?;
    Ok(plot)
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
    workspace: Option<Resident>,
}

impl Batch {
    pub(super) fn new(context: Arc<CudaContext>, limits: PlotLimits) -> Self {
        Self {
            context,
            limits,
            workspace: None,
        }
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
        self.try_build_with_publisher(params, pack, cancelled, || {})
    }

    pub(super) fn try_build_with_publisher(
        &mut self,
        params: &ProofParams,
        pack: bool,
        cancelled: &AtomicBool,
        workspace_ready: impl FnOnce(),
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
            workspace_ready,
        )?
        else {
            return Ok(None);
        };
        if pack {
            let plan = memory_plan(self.limits.max_entries)?;
            // The final sort is complete. Its scratch table and the match
            // index are both idle, so packing only needs fresh metadata.
            if keep_workspace(
                &plan,
                self.limits.memory_bytes,
                crate::free_device_bytes(&self.context)?,
                gpu.mode,
            ) {
                let scratch = plan.managed_for(gpu.mode) - gpu.input.num_bytes() as u64;
                let empty = DeviceBuffer::zeroed(&gpu.stream, 0).map_err(gpu_error)?;
                let index = std::mem::replace(&mut gpu.index, empty);
                let encoded = group_packing::encode(
                    &self.context,
                    &gpu.stream,
                    &gpu.input,
                    counts[3],
                    self.limits.memory_bytes - scratch,
                    cancelled,
                    Some(group_packing::Workspace {
                        packed: gpu.packed_fragments,
                        slots: &mut gpu.scratch,
                        offsets: gpu.sorter.packing_offsets(),
                        index,
                    }),
                )?;
                if let Some(encoded) = encoded {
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
        ] {
            let launch = matching_launch(count, true);
            let threads = launch.block_dim.0;
            assert_eq!(threads % 32, 0);
            let launched = launch.grid_dim.0 * threads;
            assert!(launched >= count && launched - count < threads);
            for launch in [
                section_launch(count),
                carry_launch(count, FULL_WARP_THREADS),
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
        // Only these lanes target the populated partner section. The final
        // block has one active lane and must redistribute its pairs to 31 others.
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
            for budget in [pairs - 1, pairs] {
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
                unsafe {
                    kernel(
                        &gpu.module,
                        &gpu.stream,
                        launch,
                        arguments,
                        &gpu.input,
                        &gpu.index,
                        gpu.scratch.cu_deviceptr() as *mut [u32; 4],
                        gpu.counters.cu_deviceptr() as *mut u32,
                    )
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
            (8, Mode::Split),
            (9, Mode::Split),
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
        for mode in [Mode::Full, Mode::Split] {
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
        // Full tables alone would fit, but the split layout leaves space for packing.
        let free = plan.device_bytes + DEVICE_HEADROOM_BYTES;
        assert_eq!(
            execution.layout(&plan, limits, free, 2, true).unwrap().0,
            Mode::Split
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
    fn workspace_reuse_needs_both_managed_memory_and_free_vram() {
        let plan = memory_plan(310_000_000).unwrap();
        for mode in [Mode::Full, Mode::Host, Mode::Split] {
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
