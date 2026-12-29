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
const MATCH_ORDER: [usize; 4] = [3, 0, 2, 1];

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
// transfer between disjoint device ranges.
fn copy<T>(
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
    let stride = size_of::<T>();
    unsafe {
        memcpy_dtod_async(
            target.0 + (dst * stride) as u64,
            source.0 + (src * stride) as u64,
            len * stride,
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
        MATCH_ORDER.map(|i| (i, self.bounds[i]..self.bounds[i + 1]))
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
        copy::<Row>(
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

// In the packed layout the full index occupies only the first 1 GiB
// plus its sentinel. During T2 both the rest of that allocation and the
// primary index can hold complete rows. Keep the active T2 index immutable.
const INDEX_PREFIX: usize =
    (dg_xch_pos2::compact::resident::INDEX_BYTES as usize).next_multiple_of(128);

#[derive(Default)]
pub(super) struct DirectSections {
    kept: [usize; 4],
    saved: [usize; 2],
}

impl DirectSections {
    fn storage(index: &DeviceBuffer<u32>, boundaries: &DeviceBuffer<u32>) -> [(u64, usize); 2] {
        [
            (index.cu_deviceptr(), index.num_bytes() / STRIDE),
            (
                boundaries.cu_deviceptr() + INDEX_PREFIX as u64,
                boundaries.num_bytes().saturating_sub(INDEX_PREFIX) / STRIDE,
            ),
        ]
    }

    // The dispatch must fit before its first unread left row. Section 3
    // remains a live right partner until all four sections have finished.
    // Return the cursor to advance by the actual row count after validation.
    pub(super) fn destination(
        &mut self,
        plan: &Sections,
        (section, start, limit): (usize, usize, usize),
        input: &DeviceBuffer<Row>,
        index: &DeviceBuffer<u32>,
        boundaries: &DeviceBuffer<u32>,
    ) -> Result<(u64, &mut usize), Error> {
        let dst = plan.bounds[section] + self.kept[section];
        if start > input.len() || start > plan.bounds[section + 1] || start < dst {
            return Err(Error::other("invalid CUDA direct section retirement"));
        }
        if section != 3 && limit <= start - dst {
            return Ok((
                input.cu_deviceptr() + (dst * STRIDE) as u64,
                &mut self.kept[section],
            ));
        }
        for ((base, rows), used) in Self::storage(index, boundaries)
            .into_iter()
            .zip(&mut self.saved)
        {
            if limit <= rows.saturating_sub(*used) {
                return Ok((base + (*used * STRIDE) as u64, used));
            }
        }
        Err(Error::other("CUDA direct section spill exceeds workspace"))
    }

    pub(super) fn finish(
        self,
        plan: &Sections,
        count: usize,
        input: &mut DeviceBuffer<Row>,
        index: &DeviceBuffer<u32>,
        boundaries: &DeviceBuffer<u32>,
        stream: &CudaStream,
    ) -> Result<(), Error> {
        if count > input.len()
            || self.saved.iter().sum::<usize>() + self.kept.iter().sum::<usize>() != count
        {
            return Err(Error::other("CUDA direct section counts do not match"));
        }
        let rows = (input.cu_deviceptr(), input.len());
        let mut sources = Self::storage(index, boundaries)
            .into_iter()
            .zip(self.saved)
            .map(|((base, _), len)| (base, len))
            .chain((0..4).map(|i| {
                // If the table shrank, retained rows beyond the final end
                // can move directly below it. These ranges never overlap.
                let start = plan.bounds[i].max(count);
                let end = plan.bounds[i] + self.kept[i];
                (rows.0 + (start * STRIDE) as u64, end.saturating_sub(start))
            }))
            .filter(|&(_, len)| len != 0);
        let mut source = (0, 0);
        let mut used = 0;
        for i in 0..4 {
            let mut dst = (plan.bounds[i] + self.kept[i]).min(count);
            let end = if i == 3 {
                count
            } else {
                plan.bounds[i + 1].min(count)
            };
            while dst < end {
                if used == source.1 {
                    source = sources
                        .next()
                        .ok_or_else(|| Error::other("missing CUDA direct section output"))?;
                    used = 0;
                }
                let n = (end - dst).min(source.1 - used);
                copy::<Row>(stream, rows, dst, source, used, n)?;
                dst += n;
                used += n;
            }
        }
        Ok(())
    }
}

// T3 needs only the fragment. Each retired input row holds two fragments,
// and the unused part of the partner index holds the rest until the final
// partner has been read. Fragment order before the numeric sort is immaterial.
pub(super) struct PackedSections {
    pending: [Range<usize>; 4],
    prefix: usize,
    saved: usize,
}

impl PackedSections {
    pub(super) fn new(sections: &Sections) -> Self {
        Self {
            pending: std::array::from_fn(|i| sections.bounds[i]..sections.bounds[i + 1]),
            prefix: 0,
            saved: 0,
        }
    }

    fn reserve(
        &mut self,
        section: usize,
        range: Range<usize>,
        rows: usize,
        capacity: usize,
        spill: usize,
    ) -> Result<usize, Error> {
        let Some(next) = MATCH_ORDER
            .into_iter()
            .find(|&i| !self.pending[i].is_empty())
        else {
            return Err(Error::other("unexpected CUDA packed section"));
        };
        let remaining = &self.pending[next];
        if section != next
            || range.start != remaining.start
            || range.is_empty()
            || range.end > remaining.end
            || self.pending[3].end > capacity
        {
            return Err(Error::other("invalid CUDA packed section retirement"));
        }
        // In order 3 -> 0 -> 2 -> 1, section 3 must survive as 1's partner.
        // While reading 2, section 1 is still live, so only section 0 is
        // available. While reading 0 or 1, retire through the completed tile.
        let retired = match section {
            3 => 0,
            0 | 1 => range.end,
            2 => self.pending[0].end,
            _ => return Err(Error::other("invalid CUDA packed section")),
        };
        let limit = retired.saturating_mul(2).min(capacity);
        if self.prefix > limit
            || self.saved > capacity - self.prefix
            || rows > capacity - self.prefix - self.saved
        {
            return Err(Error::other("CUDA packed output exceeds row capacity"));
        }
        let keep = rows.min(limit - self.prefix);
        if self.saved > spill || rows - keep > spill - self.saved {
            return Err(Error::other("CUDA packed output exceeds section spill"));
        }
        self.pending[next].start = range.end;
        self.prefix += keep;
        self.saved += rows - keep;
        Ok(keep)
    }

    fn spill(index: &DeviceBuffer<u32>) -> Result<(u64, usize), Error> {
        let bytes = index
            .num_bytes()
            .checked_sub(SPILL_START)
            .ok_or_else(|| Error::other("CUDA packed index is too small"))?;
        Ok((
            index.cu_deviceptr() + SPILL_START as u64,
            bytes / size_of::<u64>(),
        ))
    }

    pub(super) fn append(
        &mut self,
        section: usize,
        (range, rows): (Range<usize>, usize),
        input: &mut DeviceBuffer<Row>,
        index: &mut DeviceBuffer<u32>,
        tile: &DeviceBuffer<Row>,
        stream: &CudaStream,
    ) -> Result<(), Error> {
        let source = (tile.cu_deviceptr(), tile.num_bytes() / size_of::<u64>());
        if rows > source.1 {
            return Err(Error::other("CUDA packed tile is too small"));
        }
        let spill = Self::spill(index)?;
        let (prefix, saved) = (self.prefix, self.saved);
        let keep = self.reserve(section, range, rows, input.len(), spill.1)?;
        copy::<u64>(
            stream,
            (input.cu_deviceptr(), input.len()),
            prefix,
            source,
            0,
            keep,
        )?;
        copy::<u64>(stream, spill, saved, source, keep, rows - keep)
    }

    pub(super) fn finish(
        self,
        count: usize,
        input: &mut DeviceBuffer<Row>,
        index: &DeviceBuffer<u32>,
        stream: &CudaStream,
    ) -> Result<(), Error> {
        if self.pending.iter().any(|range| !range.is_empty())
            || count > input.len()
            || self.prefix + self.saved != count
        {
            return Err(Error::other("incomplete CUDA packed section output"));
        }
        copy::<u64>(
            stream,
            (input.cu_deviceptr(), input.len()),
            self.prefix,
            Self::spill(index)?,
            0,
            self.saved,
        )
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
    fn packed_retirement_checks_order_live_partners_and_capacity() -> Result<(), Error> {
        let sections = Sections::new([0, 3, 8, 12, 17])?;
        let mut packed = PackedSections::new(&sections);
        // Out of order, skipped rows, insufficient input or insufficient spill.
        assert!(packed.reserve(0, 0..3, 3, 17, 6).is_err());
        assert!(packed.reserve(3, 13..17, 4, 17, 6).is_err());
        assert!(packed.reserve(3, 12..17, 4, 16, 6).is_err());
        assert!(packed.reserve(3, 12..17, 4, 17, 3).is_err());
        assert_eq!(packed.reserve(3, 12..17, 4, 17, 6)?, 0);
        // Only one row of section 0 has retired, so the third pair spills.
        assert_eq!(packed.reserve(0, 0..1, 3, 17, 6)?, 2);
        assert!(packed.reserve(0, 0..2, 1, 17, 6).is_err());
        assert_eq!(packed.reserve(0, 1..3, 2, 17, 6)?, 2);
        // Section 1 must survive as the right partner while 2 is read.
        assert_eq!(packed.reserve(2, 8..12, 3, 17, 6)?, 2);
        assert_eq!((packed.prefix, packed.saved), (6, 6));
        assert_eq!(packed.reserve(1, 3..5, 4, 17, 6)?, 4);
        assert!(packed.reserve(1, 5..8, 2, 17, 6).is_err());
        assert_eq!(packed.reserve(1, 5..8, 1, 17, 6)?, 1);
        assert_eq!((packed.prefix, packed.saved), (11, 6));
        assert!(packed.reserve(1, 5..8, 0, 17, 6).is_err());

        // Empty sections do not dispatch kernels or require a spill.
        let mut sparse = PackedSections::new(&Sections::new([0, 0, 2, 2, 2])?);
        assert_eq!(sparse.reserve(1, 0..2, 2, 2, 0)?, 2);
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
        // Use two packed fragments per tile row, splitting two dispatches
        // between retired space and spill. Leave the unused high half intact.
        let sections = Sections::new(bounds)?;
        let mut packed = PackedSections::new(&sections);
        let mut pair_input =
            DeviceBuffer::from_host(&stream, &[[u32::MAX; 4]; 17]).map_err(gpu_error)?;
        let mut expected = Vec::new();
        for (section, range, rows) in [
            (3, 12..17, 4),
            (0, 0..1, 3),
            (0, 1..3, 2),
            (2, 8..12, 3),
            (1, 3..5, 4),
            (1, 5..8, 1),
        ] {
            let mut values = [[0u32; 4]; 2];
            for pair in bytemuck::cast_slice_mut::<_, [u32; 2]>(&mut values)
                .iter_mut()
                .take(rows)
            {
                *pair = [expected.len() as u32, 0x00fe_dcba];
                expected.push(*pair);
            }
            let tile = DeviceBuffer::from_host(&stream, &values).map_err(gpu_error)?;
            packed.append(
                section,
                (range, rows),
                &mut pair_input,
                &mut index,
                &tile,
                &stream,
            )?;
        }
        packed.finish(expected.len(), &mut pair_input, &index, &stream)?;
        let actual = pair_input.to_host_vec(&stream).map_err(gpu_error)?;
        let (output, unused) =
            bytemuck::cast_slice::<_, [u32; 2]>(&actual).split_at(expected.len());
        let mut output = output.to_vec();
        output.sort_unstable();
        assert_eq!(output, expected);
        assert!(unused.iter().all(|pair| *pair == [u32::MAX; 2]));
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

    #[test]
    #[ignore = "requires an explicitly selected CUDA device"]
    fn cuda_direct_spans_preserve_live_rows_and_fill_disjoint_gaps() -> Result<(), Error> {
        let ordinal = std::env::var("DGX_CUDA_TEST_DEVICE")
            .map_err(Error::other)?
            .parse::<usize>()
            .map_err(Error::other)?;
        let context = CudaContext::new(ordinal).map_err(gpu_error)?;
        let stream = context.default_stream();
        // Provide two tiny spill ranges in their actual allocations, with a
        // guard at the end of the active boundary prefix.
        let index = DeviceBuffer::<u32>::zeroed(&stream, 4 * 4).map_err(gpu_error)?;
        let boundaries =
            DeviceBuffer::<u32>::zeroed(&stream, INDEX_PREFIX / 4 + 4 * 4).map_err(gpu_error)?;
        let sentinel = boundaries.cu_deviceptr() + INDEX_PREFIX as u64 - 4;
        let plan = Sections::new([0, 8, 16, 24, 32])?;
        for n in [1, 3, 4] {
            let mut input =
                DeviceBuffer::from_host(&stream, &[[u32::MAX; 4]; 32]).map_err(gpu_error)?;
            let mut outputs = DirectSections::default();
            let mut expected = Vec::new();
            stream.synchronize().map_err(gpu_error)?;
            unsafe { memcpy_htod_sync(sentinel, &37u32, size_of::<u32>()) }.map_err(gpu_error)?;
            // Two dispatches fill the primary spill and two fill its alternate.
            // Subsequent writes fit into previously consumed left windows.
            for (section, start, rows, in_place) in [
                (3, 24, 2, false),
                (3, 28, 2, false),
                (0, 0, 2, false),
                (0, 4, n, true),
                (2, 16, 2, false),
                (2, 20, n, true),
                (1, 12, n, true),
            ] {
                let (address, cursor) = outputs.destination(
                    &plan,
                    (section, start, rows),
                    &input,
                    &index,
                    &boundaries,
                )?;
                if in_place {
                    assert_eq!(
                        address,
                        input.cu_deviceptr() + (plan.bounds[section] * STRIDE) as u64
                    );
                } else {
                    assert!(
                        address < input.cu_deviceptr()
                            || address >= input.cu_deviceptr() + input.num_bytes() as u64
                    );
                }
                let batch: Vec<Row> = (0..rows)
                    .map(|i| [(expected.len() + i) as u32; 4])
                    .collect();
                unsafe { memcpy_htod_sync(address, batch.as_ptr(), rows * STRIDE) }
                    .map_err(gpu_error)?;
                *cursor += rows;
                expected.extend(batch);
            }
            assert!(
                outputs
                    .destination(&plan, (3, 31, 1), &input, &index, &boundaries)
                    .is_err()
            );
            outputs.finish(
                &plan,
                expected.len(),
                &mut input,
                &index,
                &boundaries,
                &stream,
            )?;
            let mut actual = input.to_host_vec(&stream).map_err(gpu_error)?;
            actual.truncate(expected.len());
            actual.sort_unstable();
            assert_eq!(actual, expected);
            use cuda_core::IntoResult;
            let mut guard = 0u32;
            unsafe { cuda_core::sys::cuMemcpyDtoH_v2((&raw mut guard).cast(), sentinel, 4) }
                .result()
                .map_err(gpu_error)?;
            assert_eq!(guard, 37);
        }
        Ok(())
    }
}
