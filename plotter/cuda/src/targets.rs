//! CPU assistance for packed k28 strength-2 matching. The CPU prepares
//! four 24-bit targets per row and the GPU selects the section and slot.
//! DGX_CUDA_MATCH_THREADS overrides the worker count. Zero disables assistance.
use crate::gpu_error;
use cuda_core::{
    CudaContext, CudaStream, DeviceBuffer, PinnedHostBuffer,
    simt::memory::{memcpy_dtoh_async, memcpy_htod_async},
};
use dg_xch_pos2::{aes_hash::AES_MATCHING_TARGET_ROUNDS, device};
use rayon::prelude::*;
use std::{io::Error, sync::Arc, time::Duration};

fn available() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::is_x86_feature_detected!("aes") && std::is_x86_feature_detected!("ssse3")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

fn compute(parameters: &[u32; 32], table: u32, input: &[u64], out: &mut [[u32; 3]]) {
    // T1 ignores the T0 key, T2 ignores the compact T1 key byte, and
    // T3 receives only the metadata gathered from each T2 row.
    let mask = match table {
        1 => u64::from(u32::MAX),
        2 => 0x00ff_ffff_ffff_ffff,
        3 => u64::MAX,
        _ => unreachable!("unknown matching table"),
    };
    assert!(out.len() <= input.len());
    let keys = [
        [parameters[0], parameters[1], parameters[2], parameters[3]],
        [parameters[4], parameters[5], parameters[6], parameters[7]],
    ];
    #[cfg(target_arch = "x86_64")]
    let done = if available() {
        let (pairs, _) = out.as_chunks_mut::<2>();
        // SAFETY: The feature check covers AES-NI and SSSE3. The length check
        // guarantees two input words per output pair.
        unsafe { compute_pairs(keys, table, input, pairs, mask) };
        pairs.len() * 2
    } else {
        0
    };
    #[cfg(not(target_arch = "x86_64"))]
    let done = 0;

    for (src, dst) in input[done..].iter().zip(&mut out[done..]) {
        let meta = *src & mask;
        let [a, b, c, d] = std::array::from_fn(|slot| {
            let words = [table, slot as u32, meta as u32, (meta >> 32) as u32];
            device::hash_with_keys(keys, words, AES_MATCHING_TARGET_ROUNDS, &device::AES_TABLE)[0]
        });
        *dst = [
            (a & 0xffffff) | (b << 24),
            ((b & 0xffffff) >> 8) | (c << 16),
            ((c & 0xffffff) >> 16) | (d << 8),
        ];
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "aes,ssse3")]
unsafe fn compute_pairs(
    keys: [[u32; 4]; 2],
    table: u32,
    input: &[u64],
    out: &mut [[[u32; 3]; 2]],
    mask: u64,
) {
    use std::arch::x86_64::{
        __m128i, _mm_aesenc_si128, _mm_cvtsi64_si128, _mm_loadu_si128, _mm_set_epi32,
        _mm_setr_epi8, _mm_shuffle_epi8, _mm_unpacklo_epi32, _mm_unpacklo_epi64,
    };

    // SAFETY: Each key contains exactly one 128-bit block.
    let [k0, k1] = keys.map(|k| unsafe { _mm_loadu_si128(k.as_ptr().cast()) });
    let slots: [__m128i; 4] = std::array::from_fn(|i| _mm_set_epi32(0, 0, i as i32, table as i32));
    for (src, dst) in input.chunks_exact(2).zip(out) {
        let a = _mm_cvtsi64_si128((src[0] & mask) as i64);
        let b = _mm_cvtsi64_si128((src[1] & mask) as i64);
        // Two rows give eight independent chains. Keep all states in
        // registers and return just the low word of each finished block.
        let mut blocks: [__m128i; 8] =
            std::array::from_fn(|i| _mm_unpacklo_epi64(slots[i % 4], if i < 4 { a } else { b }));
        for _ in 0..AES_MATCHING_TARGET_ROUNDS {
            for state in &mut blocks {
                *state = _mm_aesenc_si128(*state, k0);
            }
            for state in &mut blocks {
                *state = _mm_aesenc_si128(*state, k1);
            }
        }
        for (row, words) in blocks.as_chunks::<4>().0.iter().zip(dst) {
            let low = _mm_unpacklo_epi32(row[0], row[1]);
            let high = _mm_unpacklo_epi32(row[2], row[3]);
            // Pack the low three bytes of each slot directly into the
            // upload buffer. A full SIMD store would overwrite the next row.
            let bits = _mm_shuffle_epi8(
                _mm_unpacklo_epi64(low, high),
                _mm_setr_epi8(0, 1, 2, 4, 5, 6, 8, 9, 10, 12, 13, 14, -1, -1, -1, -1),
            );
            // SAFETY: bits is a local 16-byte vector, and words is one
            // disjoint 12-byte row. Both byte pointers permit any alignment.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    (&bits as *const __m128i).cast::<u8>(),
                    words.as_mut_ptr().cast(),
                    ROW_BYTES,
                );
            }
        }
    }
}

const ROWS: usize = 4 << 20;
pub(super) const BLOCK_THREADS: u32 = 256;
const QUANTUM: usize = 64 << 10;
const ROW_BYTES: usize = size_of::<[u32; 3]>();
pub(super) const DEVICE_BYTES: u64 = (2 * ROWS * ROW_BYTES) as u64;
pub(super) const MANAGED_BYTES: u64 = DEVICE_BYTES + (ROWS * (size_of::<u64>() + ROW_BYTES)) as u64;

// A four-Mi-row slot can supply up to 80% of a full dispatch.
// The measured share can shrink independently for each table.
const BATCH: usize = 5 << 20;
// A slower helper needs more time between uploads. Keep the slots
// fixed and let the GPU handle a longer suffix in each dispatch.
const LONG_BATCH: usize = 15 << 19;

pub(super) fn workers(value: &str, available: usize) -> Result<usize, Error> {
    if value == "auto" {
        // Start with one worker per pair of logical CPUs. The measured
        // preparation time sets the row count independently of SMT.
        return Ok(available.div_ceil(2));
    }
    value
        .parse::<usize>()
        .map(|n| n.min(available))
        .map_err(|_| {
            Error::new(
                std::io::ErrorKind::InvalidInput,
                "DGX_CUDA_MATCH_THREADS must be auto or a nonnegative integer",
            )
        })
}

pub(super) struct Shares {
    rows: [usize; 3],
    batch: [usize; 3],
}

impl Shares {
    fn new(workers: usize) -> Self {
        let initial = workers.saturating_mul(2 * QUANTUM).clamp(QUANTUM, ROWS);
        Self {
            rows: [initial; 3],
            batch: [if initial == ROWS { BATCH } else { LONG_BATCH }; 3],
        }
    }

    pub(super) fn rows(&self, table: u32) -> usize {
        self.rows[table as usize - 1]
    }

    // The caller snapshots this once per table. Changing step within a
    // table would change the alternating slot selected by start / step.
    pub(super) fn batch(&self, table: u32) -> usize {
        self.batch[table as usize - 1]
    }

    // Preparation and GPU matching start together. Once preparation
    // outlasts the kernel, reduce the CPU share to recover timing headroom.
    pub(super) fn observe(
        &mut self,
        table: u32,
        rows: usize,
        prepare: Duration,
        elapsed: Duration,
    ) {
        let cap = &mut self.rows[table as usize - 1];
        if rows != *cap || prepare.is_zero() {
            return;
        }
        let load = prepare.as_secs_f64() / elapsed.as_secs_f64();
        if load >= 0.98 {
            *cap = (*cap * 7 / 8 / QUANTUM).max(1) * QUANTUM;
        } else if load < 0.85 && *cap < ROWS {
            let goal = (*cap as f64 * (0.90 / load).min(2.0)) as usize;
            *cap = (goal / QUANTUM * QUANTUM).max(*cap + QUANTUM).min(ROWS);
        }
        // Switch to shorter launches only if a full slot finishes with
        // headroom. Keep the previous choice between the thresholds.
        if rows == ROWS && load < 0.8 {
            self.batch[table as usize - 1] = BATCH;
        } else if *cap < BATCH / 2 {
            self.batch[table as usize - 1] = LONG_BATCH;
        }
    }
}

pub(super) struct Stage {
    input: PinnedHostBuffer<u64>,
    output: PinnedHostBuffer<[u32; 3]>,
    words: DeviceBuffer<[u32; 3]>,
    transfer: Arc<CudaStream>,
    upload: Arc<CudaStream>,
    pool: rayon::ThreadPool,
    pub(super) shares: Shares,
}

impl Drop for Stage {
    fn drop(&mut self) {
        // A worker panic can leave copies in flight. Drain both streams
        // before releasing either pinned buffer or the device slots.
        let _ = self.transfer.synchronize();
        let _ = self.upload.synchronize();
    }
}

// A prefix is valid for just one dispatch. Keep it local to the table
// attempt so a retry or a new plot always starts with an empty prefix.
#[derive(Default)]
pub(super) struct Prefix {
    pub(super) ptr: *const [u32; 3],
    pub(super) rows: u32,
}

impl Stage {
    pub(super) fn new(context: &Arc<CudaContext>, threads: usize) -> Result<Option<Self>, Error> {
        if !available() || threads == 0 {
            return Ok(None);
        }
        // The optional stage must not displace table storage or encoding.
        let buffers = (|| {
            let transfer = context.new_stream()?;
            let upload = context.new_stream()?;
            let input = PinnedHostBuffer::zeroed(context, ROWS)?;
            let output = PinnedHostBuffer::zeroed(context, ROWS)?;
            let words = DeviceBuffer::zeroed(&transfer, ROWS * 2)?;
            Ok::<_, cuda_core::DriverError>((transfer, upload, input, output, words))
        })();
        let (transfer, upload, input, output, words) = match buffers {
            Ok(buffers) => buffers,
            Err(e) if e.0 == cuda_core::sys::cudaError_enum_CUDA_ERROR_OUT_OF_MEMORY => {
                return Ok(None);
            }
            Err(e) => return Err(gpu_error(e)),
        };
        let pool = match rayon::ThreadPoolBuilder::new().num_threads(threads).build() {
            Ok(pool) => pool,
            Err(error) => {
                eprintln!("CPU matching pool unavailable ({error}). Using GPU matching.");
                return Ok(None);
            }
        };
        Ok(Some(Self {
            input,
            output,
            words,
            transfer,
            upload,
            pool,
            shares: Shares::new(threads),
        }))
    }

    pub(super) fn threads(&self) -> usize {
        self.pool.current_num_threads()
    }

    fn slot(&self, start: usize, step: usize) -> u64 {
        self.words.cu_deviceptr() + (((start / step) % 2) * ROWS * ROW_BYTES) as u64
    }

    // T3 needs only the first eight bytes of each sixteen-byte T2 row.
    // Reuse the upcoming target slot for this compact copy. The previous
    // dispatch has finished and the current dispatch reads the other slot.
    pub(super) fn gather(
        &self,
        module: &crate::resident_kernels::kernels::LoadedModule,
        src: &DeviceBuffer<[u32; 4]>,
        start: usize,
        rows: usize,
        step: usize,
    ) -> Result<(), Error> {
        if rows == 0 || rows > ROWS || rows > step || start + rows > src.len() {
            return Err(Error::other("invalid CUDA matching metadata window"));
        }
        // SAFETY: the sorted input is read-only and each slot has room
        // for ROWS packed target rows. Order the copy before the match launch.
        unsafe {
            module.resident_stage_meta(
                &self.transfer,
                cuda_core::simt::LaunchConfig::for_num_elems(rows as u32),
                src,
                start as u32,
                rows as u32,
                self.slot(start, step) as *mut u64,
            )
        }
        .map_err(gpu_error)?;
        self.transfer.synchronize().map_err(gpu_error)
    }

    pub(super) fn prepare(
        &mut self,
        params: &[u32; 32],
        src: &DeviceBuffer<[u32; 4]>,
        start: usize,
        rows: usize,
        step: usize,
    ) -> Result<Prefix, Error> {
        let table = params[24];
        let bytes = rows * size_of::<u64>();
        let offset = start * size_of::<u64>();
        if step == 0 || rows == 0 || rows > ROWS || rows > step || offset + bytes > src.num_bytes()
        {
            return Err(Error::other("invalid CUDA matching target window"));
        }
        let dst = self.slot(start, step);
        let source = if table == 3 {
            dst
        } else {
            src.cu_deviceptr() + offset as u64
        };
        // Walk backwards so the two transfer streams can overlap even on
        // T3, which gathers metadata into the output slot. Once the slice
        // starting at row i has arrived, unread input ends at byte 8*i.
        // Its results start at byte 12*i, beyond all future downloads.
        let chunk = rows.div_ceil(4).next_multiple_of(8192);
        let mut inputs = self.input.as_mut_slice()[..rows].rchunks_mut(chunk);
        let outputs = self.output.as_mut_slice()[..rows].rchunks_mut(chunk);
        let download = &self.transfer;
        let upload = &self.upload;
        let receive = |row: usize, data: &mut [u64]| {
            // SAFETY: this slice lies within the compact input or gathered
            // metadata. Workers read it only after the stream finishes.
            unsafe {
                memcpy_dtoh_async(
                    data.as_mut_ptr(),
                    source + (row * size_of::<u64>()) as u64,
                    size_of_val(data),
                    download.cu_stream(),
                )
            }
            .map_err(gpu_error)
        };
        let send = |row: usize, data: &[[u32; 3]]| {
            // SAFETY: this slot holds ROWS packed target rows. The
            // completed slice stays pinned and untouched until synchronization.
            unsafe {
                memcpy_htod_async(
                    dst + (row * ROW_BYTES) as u64,
                    data.as_ptr(),
                    size_of_val(data),
                    upload.cu_stream(),
                )
            }
            .map_err(gpu_error)
        };

        let prepared = (|| -> Result<(), Error> {
            let mut row = rows;
            let mut input = inputs.next().unwrap();
            receive(row - input.len(), input)?;
            for output in outputs {
                row -= output.len();
                download.synchronize().map_err(gpu_error)?;
                let mut next = inputs.next();
                if let Some(data) = &mut next {
                    receive(row - data.len(), data)?;
                }
                self.pool.install(|| {
                    output
                        .par_chunks_mut(8192)
                        .zip(input.par_chunks(8192))
                        .for_each(|(out, values)| compute(params, table, values, out));
                });
                send(row, output)?;
                let Some(data) = next else { break };
                input = data;
            }
            Ok(())
        })();
        if let Err(error) = prepared {
            // A failed upload may leave a download pending, or vice versa.
            let _ = download.synchronize();
            let _ = upload.synchronize();
            return Err(error);
        }
        upload.synchronize().map_err(gpu_error)?;
        Ok(Prefix {
            ptr: dst as *const [u32; 3],
            rows: rows as u32,
        })
    }
}

impl Prefix {
    // Charge all four targets when they run, including speculative rows
    // that a bucket overflow may discard. Only the unprepared suffix of
    // this dispatch needs a charge. An absent limit disables lookahead.
    pub(super) fn plan(
        &self,
        current: std::ops::Range<usize>,
        total: usize,
        limit: Option<usize>,
    ) -> (u64, usize) {
        let next = limit.map_or(0, |cap| (total - current.end).min(cap).min(ROWS));
        let rows = current.len() - self.rows as usize + next;
        (rows as u64 * 4, next)
    }
}

#[test]
fn target_charge_includes_lookahead_and_partial_tail() {
    for total in [1, 7, 8, 10, 17, BATCH + 1, BATCH * 3 + ROWS] {
        let step = if total <= 17 { 4 } else { BATCH };
        let mut charged = 0;
        let mut prefix = Prefix::default();
        for start in (0..total).step_by(step) {
            let end = (start + step).min(total);
            let (units, next) = prefix.plan(start..end, total, Some(step));
            charged += units;
            assert_eq!(charged, 4 * (end + next) as u64);
            prefix.rows = next as u32;
        }
        assert_eq!(charged, 4 * total as u64);
        assert_eq!(prefix.plan(0..1, total, None), (4, 0));
    }
}

#[test]
fn changing_the_prefix_charges_only_new_work() {
    let mut prefix = Prefix::default();
    let mut work = 0;
    for (start, cap) in [(0, 5), (8, 2), (16, 7), (24, 1)] {
        let end = (start + 8).min(27);
        let (units, next) = prefix.plan(start..end, 27, Some(cap));
        work += units;
        assert_eq!(work, 4 * (end + next) as u64);
        prefix.rows = next as u32;
    }
    assert_eq!(work, 4 * 27);
}

#[test]
fn host_targets_match_cpu_for_all_tables() {
    let id: [u8; 32] = std::array::from_fn(|i| (i as u8).wrapping_mul(71));
    let hash = dg_xch_pos2::AesHash::new(&id.into(), 28);
    let mut parameters = [0; 32];
    for (word, bytes) in parameters[..8].iter_mut().zip(id.as_chunks::<4>().0) {
        *word = u32::from_le_bytes(*bytes);
    }
    for table in 1..=3 {
        let mut input = Vec::new();
        let mut expected: Vec<[u32; 4]> = Vec::new();
        for i in 0..35u64 {
            let v = i.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let meta = match table {
                1 => v & 0x0fff_ffff,
                2 => v & 0x00ff_ffff_ffff_ffff,
                _ => v,
            };
            match table {
                1 => input.push(meta | (0x0fff_ffff << 32)),
                2 => input.push(meta | (0xff << 56)),
                _ => input.push(meta),
            }
            expected.push(std::array::from_fn(|key| {
                hash.matching_target(table, key as u32, meta, 0) & 0x00ff_ffff
            }));
        }
        for n in [0, 1, 2, 3, 16, 31, 32, 35] {
            let mut words = vec![[0; 3]; n];
            compute(&parameters, table, &input, &mut words);
            let decoded: Vec<_> = words
                .into_iter()
                .map(crate::resident_kernels::target_words)
                .collect();
            assert_eq!(decoded, expected[..n], "table={table} rows={n}");
        }
    }
}

#[test]
fn cpu_budget_scales_with_visible_threads() {
    assert_eq!(workers("auto", 12).unwrap(), 6);
    assert_eq!(workers("auto", 64).unwrap(), 32);
    assert_eq!(workers("auto", 1).unwrap(), 1);
    assert_eq!(workers("0", 12).unwrap(), 0);
    assert_eq!(workers("24", 12).unwrap(), 12);
    assert!(workers("-1", 12).is_err());
}

#[test]
fn adjusts_each_table_and_ignores_a_short_tail() {
    let mut shares = Shares::new(6);
    let start = shares.rows(1);
    let ms = Duration::from_millis;
    shares.observe(1, start, ms(5), ms(20));
    assert_eq!(shares.rows(1), 2 * start);
    shares.observe(2, start, ms(20), ms(20));
    assert!(shares.rows(2) < start);
    shares.observe(3, start - 1, ms(1), ms(20));
    assert_eq!(shares.rows(3), start);
    for _ in 0..100 {
        shares.observe(1, shares.rows(1), ms(1), ms(20));
        shares.observe(2, shares.rows(2), ms(20), ms(20));
    }
    assert_eq!(shares.rows(1), ROWS);
    assert_eq!(shares.rows(2), QUANTUM);
    shares.observe(3, start, ms(18), ms(20));
    assert_eq!(shares.rows(3), start);
}

#[test]
fn dispatch_length_tracks_preparation_speed_per_table() {
    let mut shares = Shares::new(6);
    assert_eq!(shares.batch(1), LONG_BATCH);
    let ms = Duration::from_millis;
    for _ in 0..10 {
        shares.observe(1, shares.rows(1), ms(4), ms(12));
    }
    assert_eq!(shares.batch(1), BATCH);
    assert_eq!(shares.batch(2), LONG_BATCH);
    shares.observe(1, ROWS, ms(10), ms(10));
    assert_eq!(shares.batch(1), BATCH);
    for _ in 0..8 {
        shares.observe(1, shares.rows(1), ms(12), ms(12));
    }
    assert_eq!(shares.batch(1), LONG_BATCH);
}
