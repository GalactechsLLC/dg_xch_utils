//! Reuse retired match input on devices that cannot hold two full tables.
use crate::{
    gpu_error,
    resident_kernels::{SECTION_INDEX_WORDS, kernels},
};
use cuda_core::simt::{LaunchConfig, memory::memcpy_dtod_async};
use cuda_core::{CudaStream, DeviceBuffer};
use std::io::Error;
use std::ops::Range;

type Row = [u32; 4];
type Dispatch<'a> = (&'a CudaStream, &'a kernels::LoadedModule);
const STRIDE: usize = size_of::<Row>();
const SPILL_START: usize = (SECTION_INDEX_WORDS * size_of::<u32>()).next_multiple_of(128);
const SPILL_BYTES: usize = size_of::<u64>() + size_of::<u32>() + size_of::<u16>();
const SPILL_ALIGN: usize = 128 / size_of::<u32>();

// Reserve an extra 2^18 rows for uneven section sizes after the partner
// index. Group encoding reuses this space after checking its exact size.
pub(super) fn workspace_bytes(capacity: usize) -> usize {
    let rows = (capacity.div_ceil(4) + (1 << 18)).next_multiple_of(SPILL_ALIGN);
    SPILL_START + rows * SPILL_BYTES
}

fn spill_capacity(bytes: usize) -> usize {
    let rows = bytes.saturating_sub(SPILL_START) / SPILL_BYTES;
    rows - rows % SPILL_ALIGN
}

// The three planes start on separate 128-byte boundaries. Each warp
// accesses consecutive elements even when a batch starts mid-plane.
struct Spill {
    rows: u64,
    low: u64,
    middle: u64,
    high: u64,
    count: u32,
}

impl Spill {
    fn span(
        rows: &DeviceBuffer<Row>,
        start: usize,
        index: &DeviceBuffer<u32>,
        saved: usize,
        len: usize,
    ) -> Result<Self, Error> {
        let capacity = spill_capacity(index.num_bytes());
        if start > rows.len()
            || len > rows.len() - start
            || saved > capacity
            || len > capacity - saved
        {
            return Err(Error::other("CUDA section spill exceeds workspace"));
        }
        let base = index.cu_deviceptr() + SPILL_START as u64;
        let middle = base + (capacity * size_of::<u64>()) as u64;
        let high = middle + (capacity * size_of::<u32>()) as u64;
        Ok(Self {
            rows: rows.cu_deviceptr() + (start * STRIDE) as u64,
            low: base + (saved * size_of::<u64>()) as u64,
            middle: middle + (saved * size_of::<u32>()) as u64,
            high: high + (saved * size_of::<u16>()) as u64,
            count: u32::try_from(len).map_err(|_| Error::other("CUDA section spill too large"))?,
        })
    }
}

fn save(
    (stream, module): Dispatch<'_>,
    rows: &DeviceBuffer<Row>,
    start: usize,
    index: &mut DeviceBuffer<u32>,
    saved: usize,
    len: usize,
) -> Result<(), Error> {
    if len == 0 {
        return Ok(());
    }
    let span = Spill::span(rows, start, index, saved, len)?;
    unsafe {
        module.resident_save_spill(
            stream,
            LaunchConfig::for_num_elems(span.count),
            span.rows as *const Row,
            span.low as *mut u64,
            span.middle as *mut u32,
            span.high as *mut u16,
            span.count,
        )
    }
    .map_err(gpu_error)
}

pub(super) struct Sections {
    bounds: [usize; 5],
    written: [usize; 4],
    saved: usize,
}

// Both buffers are from the same stream's resident workspace. All calls
// transfer between separate allocations, never overlapping device ranges.
fn copy(
    stream: &CudaStream,
    target: (u64, usize),
    dst: usize,
    source: (u64, usize),
    src: usize,
    len: usize,
) -> Result<(), Error> {
    if len == 0 {
        return Ok(());
    }
    if dst > target.1 || len > target.1 - dst || src > source.1 || len > source.1 - src {
        return Err(Error::other("CUDA section transfer exceeds workspace"));
    }
    unsafe {
        memcpy_dtod_async(
            target.0 + (dst * STRIDE) as u64,
            source.0 + (src * STRIDE) as u64,
            len * STRIDE,
            stream.cu_stream(),
        )
    }
    .map_err(gpu_error)
}

impl Sections {
    pub(super) fn partner(&self, section: usize) -> (usize, Range<usize>) {
        let other = [2, 3, 1, 0][section];
        (other, self.bounds[other]..self.bounds[other + 1])
    }

    pub(super) fn new(bounds: [usize; 5]) -> Result<Self, Error> {
        if bounds[0] != 0 || !bounds.is_sorted() {
            return Err(Error::other("invalid CUDA match section bounds"));
        }
        Ok(Self {
            bounds,
            written: [0; 4],
            saved: 0,
        })
    }

    // The k28 partner cycle is 3 -> 0 -> 2 -> 1 -> 3. Hold all of section
    // 3's output until the end. Each subsequent left section has already
    // served as a right partner, so its consumed prefix is now reusable.
    pub(super) fn ranges(&self) -> [(usize, Range<usize>); 4] {
        [3, 0, 2, 1].map(|i| (i, self.bounds[i]..self.bounds[i + 1]))
    }

    fn reserve(&mut self, section: usize, end: usize, rows: usize) -> Result<Range<usize>, Error> {
        let dst = self.bounds[section] + self.written[section];
        if end < dst || end > self.bounds[section + 1] {
            return Err(Error::other("invalid CUDA section retirement"));
        }
        let keep = if section == 3 { 0 } else { rows.min(end - dst) };
        self.written[section] += keep;
        self.saved += rows - keep;
        Ok(dst..dst + keep)
    }

    pub(super) fn append(
        &mut self,
        section: usize,
        (end, rows): (usize, usize),
        input: &mut DeviceBuffer<Row>,
        index: &mut DeviceBuffer<u32>,
        tile: &DeviceBuffer<Row>,
        dispatch: Dispatch<'_>,
    ) -> Result<(), Error> {
        let saved = self.saved;
        let kept = self.reserve(section, end, rows)?;
        let from = (tile.cu_deviceptr(), tile.len());
        copy(
            dispatch.0,
            (input.cu_deviceptr(), input.len()),
            kept.start,
            from,
            0,
            kept.len(),
        )?;
        save(dispatch, tile, kept.len(), index, saved, rows - kept.len())
    }

    pub(super) fn finish(
        self,
        count: usize,
        input: &mut DeviceBuffer<Row>,
        index: &mut DeviceBuffer<u32>,
        dispatch: Dispatch<'_>,
    ) -> Result<(), Error> {
        if count > input.len() || self.saved + self.written.iter().sum::<usize>() != count {
            return Err(Error::other("CUDA section counts do not match"));
        }
        let mut available = self.saved;
        // A shrinking output can leave retained rows above the new end.
        // Save those before filling the gaps between retained prefixes.
        for i in 0..3 {
            let start = self.bounds[i];
            let end = start + self.written[i];
            let extra = end.saturating_sub(start.max(count));
            save(dispatch, input, start.max(count), index, available, extra)?;
            available += extra;
        }
        let mut used = 0;
        for i in 0..4 {
            let start = (self.bounds[i] + self.written[i]).min(count);
            let end = if i == 3 {
                count
            } else {
                self.bounds[i + 1].min(count)
            };
            let len = end - start;
            if len > available - used {
                return Err(Error::other("CUDA section output is incomplete"));
            }
            if len == 0 {
                continue;
            }
            let span = Spill::span(input, start, index, used, len)?;
            let (stream, module) = dispatch;
            unsafe {
                module.resident_restore_spill(
                    stream,
                    LaunchConfig::for_num_elems(span.count),
                    span.rows as *mut Row,
                    span.low as *const u64,
                    span.middle as *const u32,
                    span.high as *const u16,
                    span.count,
                )
            }
            .map_err(gpu_error)?;
            used += len;
        }
        if used != available {
            return Err(Error::other("unconsumed CUDA section output"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cuda_core::{CudaContext, simt::memory::memcpy_htod_sync};
    use dg_xch_pos2::{ProofCore, ProofParams};

    #[test]
    fn k28_order_retires_each_partner_after_its_last_read() -> Result<(), Error> {
        let core = ProofCore::new(ProofParams::new([17; 32].into(), 28, 2, false)?)?;
        let sections = Sections::new([0, 3, 3, 8, 11])?;
        let ranges = sections.ranges();
        assert_eq!(ranges, [(3, 8..11), (0, 0..3), (2, 3..8), (1, 3..3)]);
        for (i, (section, _)) in ranges.iter().enumerate() {
            let next = ranges[(i + 1) % ranges.len()].0;
            assert_eq!(core.matching_section(*section as u32) as usize, next);
            assert_eq!(sections.partner(*section), ranges[(i + 1) % ranges.len()]);
        }
        Ok(())
    }

    #[test]
    fn retirement_keeps_only_consumed_rows_and_saves_the_rest() -> Result<(), Error> {
        assert!(Sections::new([1, 2, 3, 4, 5]).is_err());
        assert!(Sections::new([0, 2, 5, 4, 6]).is_err());
        let empty = Sections::new([0; 5])?;
        assert!(empty.ranges().iter().all(|(_, range)| range.is_empty()));

        let mut sections = Sections::new([0, 5, 5, 8, 11])?;
        assert_eq!(sections.reserve(3, 11, 3)?, 8..8);
        assert_eq!(sections.reserve(0, 2, 4)?, 0..2);
        assert!(sections.reserve(0, 1, 1).is_err());
        assert!(sections.reserve(0, 6, 1).is_err());
        assert_eq!(sections.reserve(0, 4, 0)?, 2..2);
        assert_eq!(sections.reserve(0, 5, 3)?, 2..5);
        assert_eq!(sections.reserve(2, 8, 1)?, 5..6);
        assert_eq!(sections.reserve(1, 5, 0)?, 5..5);
        assert_eq!(sections.written, [5, 0, 1, 0]);
        assert_eq!(sections.saved, 5);
        Ok(())
    }

    #[test]
    fn workspace_has_room_for_the_index_sentinel_and_an_uneven_partition() {
        assert!(workspace_bytes((1 << 28) + (1 << 20)) < 1 << 30);
        for capacity in [1 << 28, (1 << 28) + 1, (1 << 28) + (1 << 20), 310_000_000] {
            let bytes = workspace_bytes(capacity);
            let rows = spill_capacity(bytes);
            assert!(bytes.is_multiple_of(STRIDE));
            assert!(rows >= capacity.div_ceil(4) + (1 << 18));
            assert!(SPILL_START + rows * SPILL_BYTES <= bytes);
            for stride in [0, 8, 12] {
                assert!((SPILL_START + rows * stride).is_multiple_of(128));
            }
            assert!(bytes < capacity * STRIDE / 3);
        }
    }

    #[test]
    #[ignore = "requires an explicitly selected CUDA device"]
    fn cuda_sections_fill_holes_preserve_rows_and_reject_overflow() -> Result<(), Error> {
        let ordinal = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(|_| Error::other("set DGX_CUDA_TEST_DEVICE explicitly for CUDA"))?
            .parse::<usize>()
            .map_err(|_| Error::other("invalid CUDA device ordinal"))?;
        let context = CudaContext::new(ordinal).map_err(gpu_error)?;
        let stream = context.default_stream();
        let module = kernels::load(&context).map_err(gpu_error)?;
        let dispatch: Dispatch<'_> = (&stream, &module);
        const TAIL: usize = 64;
        let mut index =
            DeviceBuffer::<u32>::zeroed(&stream, (SPILL_START + TAIL * SPILL_BYTES) / 4)
                .map_err(gpu_error)?;
        let bounds = [0, 3, 8, 12, 17];
        let sentinel = index.cu_deviceptr() + (SECTION_INDEX_WORDS - 1) as u64 * 4;
        unsafe { memcpy_htod_sync(sentinel, &17u32, size_of::<u32>()) }.map_err(gpu_error)?;
        let mut input = DeviceBuffer::<Row>::zeroed(&stream, TAIL + 16).map_err(gpu_error)?;
        for counts in [
            [0; 4],
            [1, 0, 3, 0], // All retained rows from section 2 move below the cutoff.
            [2, 2, 4, 1], // The cutoff splits a retained prefix.
            [1, 3, 2, 4], // Uneven holes across sections.
            [3, 5, 4, 5],
            [5, 5, 6, 4],
            [5, 5, 6, 60], // Growing output uses the entire spill area.
        ] {
            let mut sections = Sections::new(bounds)?;
            assert_eq!(sections.bounds, bounds);
            let mut expected = Vec::new();
            for (i, range) in sections.ranges() {
                let rows: Vec<Row> = (0..counts[i])
                    .map(|j: u32| {
                        [
                            u32::MAX - i as u32,
                            0x00ff_ffff - j,
                            0x0fff_ffff - j,
                            0x0fed_beef ^ (j << 20),
                        ]
                    })
                    .collect();
                let tile = DeviceBuffer::from_host(&stream, &rows).map_err(gpu_error)?;
                sections.append(
                    i,
                    (range.end, rows.len()),
                    &mut input,
                    &mut index,
                    &tile,
                    dispatch,
                )?;
                expected.extend(rows);
            }
            sections.finish(expected.len(), &mut input, &mut index, dispatch)?;
            let mut actual = input.to_host_vec(&stream).map_err(gpu_error)?;
            actual.truncate(expected.len());
            actual.sort_unstable();
            expected.sort_unstable();
            assert_eq!(actual, expected, "outputs per section {counts:?}");
        }
        use cuda_core::IntoResult;
        let mut value = 0u32;
        unsafe {
            cuda_core::sys::cuMemcpyDtoH_v2((&raw mut value).cast(), sentinel, size_of::<u32>())
        }
        .result()
        .map_err(gpu_error)?;
        assert_eq!(value as usize, bounds[4]);

        let tile = DeviceBuffer::<Row>::zeroed(&stream, TAIL + 1).map_err(gpu_error)?;
        let mut sections = Sections::new(bounds)?;
        assert!(
            sections
                .append(3, (17, TAIL + 1), &mut input, &mut index, &tile, dispatch)
                .is_err()
        );
        let mut sections = Sections::new([0, 5, TAIL + 1, TAIL + 2, TAIL + 3])?;
        sections.append(3, (TAIL + 3, TAIL), &mut input, &mut index, &tile, dispatch)?;
        sections.append(2, (TAIL + 2, 1), &mut input, &mut index, &tile, dispatch)?;
        // The retained row above the cutoff would need one more spill slot.
        assert!(
            sections
                .finish(TAIL + 1, &mut input, &mut index, dispatch)
                .is_err()
        );
        stream.synchronize().map_err(gpu_error)
    }
}
