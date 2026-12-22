//! Encode standard single-member groups in bounded batches. One readback
//! can be compacted on the host while the next batch runs on the GPU.
use crate::compact::resident::TRANSFER_BYTES;
use crate::compute::{GPU_BACKEND, allocate, check_cancelled};
use crate::vulkan_full::{Context, DevicePlot, SHARD_ENTRIES, SHARDS};
use std::io::Error;
use std::sync::{atomic::AtomicBool, mpsc};
use std::time::{Duration, Instant};

const SHADER: &str = include_str!("vulkan_group.wgsl");
const REGIONS: usize = 1 << 22;
const SLOT: usize = 512;
const BATCH: usize = TRANSFER_BYTES as usize / SLOT;
const WORKGROUP: usize = 128;
const PAYLOAD: usize = 1 << 30;
// One device slot buffer and two readbacks. The remaining allowance covers
// the region offsets, FSE tables, parameters and the final Rice directory.
pub(crate) const EXTRA_BYTES: u64 = PAYLOAD as u64 + 3 * TRANSFER_BYTES + (96 << 20);

pub struct EncodedGroup {
    pub offsets: Vec<u32>,
    pub payload: Vec<u8>,
}

impl EncodedGroup {
    fn append(&mut self, bytes: &[u8], cancelled: &AtomicBool) -> Result<bool, Error> {
        let (slots, remainder) = bytes.as_chunks::<SLOT>();
        if !remainder.is_empty() {
            return Err(Error::other("truncated Vulkan group slot"));
        }
        for (i, slot) in slots.iter().enumerate() {
            if i.is_multiple_of(4096) {
                check_cancelled(cancelled)?;
            }
            let length = u32::from_le_bytes([slot[0], slot[1], slot[2], slot[3]]) as usize;
            if length > SLOT - 4 {
                return Err(Error::other("invalid Vulkan group slot length"));
            }
            if length == 0 || self.payload.len() + length > PAYLOAD {
                return Ok(false);
            }
            self.payload.extend_from_slice(&slot[4..4 + length]);
            self.offsets.push(self.payload.len() as u32);
        }
        Ok(true)
    }
}

struct Pending<'a> {
    buffer: &'a wgpu::Buffer,
    submission: wgpu::SubmissionIndex,
    ready: mpsc::Receiver<Result<(), wgpu::BufferAsyncError>>,
}

impl<'a> Pending<'a> {
    fn new(buffer: &'a wgpu::Buffer, submission: wgpu::SubmissionIndex) -> Self {
        let (sender, ready) = mpsc::sync_channel(1);
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = sender.send(result);
            });
        Self {
            buffer,
            submission,
            ready,
        }
    }

    fn collect(
        self,
        gpu: &Context,
        group: &mut EncodedGroup,
        cancelled: &AtomicBool,
        compact_time: &mut Duration,
    ) -> Result<bool, Error> {
        gpu.wait(self.submission.clone(), cancelled)?;
        self.ready
            .recv_timeout(Duration::from_secs(1))
            .map_err(|_| Error::other("Vulkan group readback callback unavailable"))?
            .map_err(|e| Error::other(format!("Vulkan group mapping: {e}")))?;
        let view = self
            .buffer
            .slice(..)
            .get_mapped_range()
            .map_err(|e| Error::other(format!("Vulkan group readback: {e}")))?;
        if view.len() != self.buffer.size() as usize {
            return Err(Error::other("short Vulkan group readback"));
        }
        let start = Instant::now();
        let ok = group.append(&view, cancelled)?;
        *compact_time += start.elapsed();
        Ok(ok)
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.buffer.unmap();
    }
}

impl DevicePlot {
    /// Attempt a bounded k28 group encoding using the caller's canonical FSE
    /// transforms. A region outside the slot limits requests the host writer
    /// before any part of the plot has been published.
    pub fn encode_group(
        &self,
        transforms: &[[u32; 4]],
        states: &[u32],
        memory_bytes: u64,
        previous: Option<EncodedGroup>,
        cancelled: &AtomicBool,
    ) -> Result<Option<EncodedGroup>, Error> {
        self.encode_batches::<BATCH>(
            0..REGIONS,
            transforms,
            states,
            memory_bytes,
            previous,
            cancelled,
        )
    }

    fn encode_batches<const LANES: usize>(
        &self,
        regions: std::ops::Range<usize>,
        transforms: &[[u32; 4]],
        states: &[u32],
        memory_bytes: u64,
        previous: Option<EncodedGroup>,
        cancelled: &AtomicBool,
    ) -> Result<Option<EncodedGroup>, Error> {
        const { assert!(LANES > 0 && LANES <= BATCH && LANES.is_multiple_of(WORKGROUP)) }
        check_cancelled(cancelled)?;
        if regions.is_empty() || regions.end > REGIONS || !regions.len().is_multiple_of(LANES) {
            return Err(Error::other("invalid Vulkan group region range"));
        }
        let slot_bytes = (LANES * SLOT) as u64;
        let start = Instant::now();
        if self.params.group_id().is_none()
            || self.params.k() != 28
            || self.params.strength() != 2
            || !cfg!(target_endian = "little")
        {
            return Ok(None);
        }
        if self.count == 0
            || self.count > self.capacity
            || self.capacity > SHARDS * SHARD_ENTRIES
            || self.entries.len() != SHARDS
        {
            return Err(Error::other("invalid Vulkan group fragment layout"));
        }
        if transforms.len() != 178
            || states.len() != 2048
            || transforms.iter().any(|t| !(2048..4096).contains(&t[2]))
            || states.iter().any(|s| !(2048..4096).contains(s))
        {
            return Err(Error::other("invalid Vulkan group encoding tables"));
        }
        let mut required = EXTRA_BYTES;
        for (i, shard) in self.entries.iter().enumerate() {
            let count = self
                .count
                .saturating_sub(i * SHARD_ENTRIES)
                .min(SHARD_ENTRIES);
            if shard.size() < count.max(1) as u64 * 16 {
                return Err(Error::other("Vulkan group fragment shard too small"));
            }
            required = required
                .checked_add(shard.size())
                .ok_or_else(|| Error::other("Vulkan group memory budget overflow"))?;
        }
        if required > memory_bytes {
            return Ok(None);
        }
        let capacity = PAYLOAD.min(regions.len() * SLOT);
        let mut result = if let Some(mut group) = previous.filter(|g| {
            g.offsets.capacity() == regions.len() + 1 && g.payload.capacity() == capacity
        }) {
            group.offsets.clear();
            group.payload.clear();
            group
        } else {
            let (Ok(offsets), Ok(payload)) = (allocate(regions.len() + 1), allocate(capacity))
            else {
                return Ok(None);
            };
            EncodedGroup { offsets, payload }
        };
        let gpu = &self.gpu;
        gpu.check()?;
        let scope = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let shader = gpu
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("PoS2 group encoder"),
                source: wgpu::ShaderSource::Wgsl(SHADER.into()),
            });
        let pipeline = gpu
            .device
            .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("PoS2 group encoder"),
                layout: None,
                module: &shader,
                entry_point: Some("encode_group"),
                compilation_options: Default::default(),
                cache: None,
            });
        if let Some(error) = pollster::block_on(scope.pop()) {
            return Err(Error::other(format!("Vulkan group shader: {error}")));
        }
        let buffer = |label, size, usage| {
            gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        use wgpu::BufferUsages as U;
        let config = buffer("PoS2 group parameters", 16, U::UNIFORM | U::COPY_DST);
        let symbols = buffer(
            "PoS2 group transforms",
            std::mem::size_of_val(transforms) as u64,
            U::STORAGE | U::COPY_DST,
        );
        let transitions = buffer(
            "PoS2 group transitions",
            std::mem::size_of_val(states) as u64,
            U::STORAGE | U::COPY_DST,
        );
        let slots = buffer("PoS2 group slots", slot_bytes, U::STORAGE | U::COPY_SRC);
        let readbacks =
            [0, 1].map(|_| buffer("PoS2 group readback", slot_bytes, U::COPY_DST | U::MAP_READ));
        gpu.check()?;
        gpu.queue
            .write_buffer(&symbols, 0, bytemuck::cast_slice(transforms));
        gpu.queue
            .write_buffer(&transitions, 0, bytemuck::cast_slice(states));
        let bindings: Vec<_> = std::iter::once(&config)
            .chain(&self.entries)
            .chain([&symbols, &transitions, &slots])
            .enumerate()
            .map(|(index, buffer)| wgpu::BindGroupEntry {
                binding: index as u32,
                resource: buffer.as_entire_binding(),
            })
            .collect();
        let group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("PoS2 group bindings"),
            layout: &pipeline.get_bind_group_layout(0),
            entries: &bindings,
        });
        gpu.check()?;
        result.offsets.push(0);
        let mut compact_time = Duration::ZERO;
        let mut pending: Option<Pending<'_>> = None;
        for (batch, first) in regions.step_by(LANES).enumerate() {
            check_cancelled(cancelled)?;
            let readback = &readbacks[batch % 2];
            gpu.queue.write_buffer(
                &config,
                0,
                bytemuck::cast_slice(&[self.count as u32, first as u32, 0, 0]),
            );
            let mut encoder = gpu.encoder("PoS2 group batch");
            {
                let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor::default());
                pass.set_pipeline(&pipeline);
                pass.set_bind_group(0, &group, &[]);
                pass.dispatch_workgroups((LANES / WORKGROUP) as u32, 1, 1);
            }
            encoder.copy_buffer_to_buffer(&slots, 0, readback, 0, slot_bytes);
            let submission = gpu.queue.submit([encoder.finish()]);
            let current = Pending::new(readback, submission);
            if let Some(previous) = pending.take()
                && !previous.collect(gpu, &mut result, cancelled, &mut compact_time)?
            {
                gpu.wait(current.submission.clone(), cancelled)?;
                return Ok(None);
            }
            pending = Some(current);
        }
        if let Some(last) = pending
            && !last.collect(gpu, &mut result, cancelled, &mut compact_time)?
        {
            return Ok(None);
        }
        check_cancelled(cancelled)?;
        gpu.check()?;
        if std::env::var_os("DGX_POS2_PROFILE").is_some() {
            eprintln!(
                "pos2_{GPU_BACKEND}_group seconds={:.3} host_compact_seconds={:.3} bytes={}",
                start.elapsed().as_secs_f64(),
                compact_time.as_secs_f64(),
                result.payload.len()
            );
        }
        Ok(Some(result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_shader_validates_without_gpu() {
        let module = naga::front::wgsl::parse_str(SHADER)
            .unwrap_or_else(|error| panic!("{}", error.emit_to_string(SHADER)));
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .expect("group encoder must use portable WGSL");
    }

    #[test]
    fn group_compaction_preserves_lengths_order_and_fallback() {
        let mut group = EncodedGroup {
            offsets: vec![0],
            payload: Vec::new(),
        };
        let mut slots = [0u8; SLOT * 2];
        slots[..4].copy_from_slice(&3u32.to_le_bytes());
        slots[4..7].copy_from_slice(&[2, 4, 6]);
        slots[SLOT..SLOT + 4].copy_from_slice(&2u32.to_le_bytes());
        slots[SLOT + 4..SLOT + 6].copy_from_slice(&[8, 10]);
        let cancelled = AtomicBool::new(false);
        assert!(group.append(&slots, &cancelled).unwrap());
        assert_eq!(group.offsets, [0, 3, 5]);
        assert_eq!(group.payload, [2, 4, 6, 8, 10]);
        assert!(!group.append(&[0; SLOT], &cancelled).unwrap());
        assert!(group.append(&[0; SLOT - 1], &cancelled).is_err());
        assert!(group.append(&[255; SLOT], &cancelled).is_err());
        assert!(group.append(&slots, &AtomicBool::new(true)).is_err());
    }

    // Canonical group::Encoder outputs for alternating ANS state parity, duplicates,
    // 32-bit borrows, and unary quotients 11, 12, 31, 32 and 63.
    #[cfg(target_endian = "little")]
    const CASES: [(&[u64], &[u8]); 3] = [
        (
            &[0, 0, 2239758335, 2239758335, 2239758336, 4666163199],
            &[
                5, 247, 128, 123, 0, 32, 0, 0, 224, 255, 255, 255, 47, 0, 0, 252, 255, 255, 255, 3,
            ],
        ),
        (
            &[
                0,
                0,
                5972688895,
                5972688895,
                5972688896,
                12132024319,
                12318670846,
            ],
            &[
                6, 247, 123, 204, 61, 0, 16, 0, 0, 224, 255, 255, 255, 255, 255, 255, 2, 0, 192,
                255, 255, 255, 255, 255, 255, 251, 255, 127,
            ],
        ),
        (
            &[0, 0, 11945377791, 11945377791, 11945377792],
            &[
                4, 128, 123, 0, 32, 0, 0, 224, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 2,
                0, 0,
            ],
        ),
    ];

    #[test]
    #[cfg(target_endian = "little")]
    #[ignore = "requires DGX_VULKAN_TEST_DEVICE and full-resident Vulkan support"]
    fn k28_group_regions_match_cpu_and_reject_out_of_range_tail() {
        let ordinal = std::env::var("DGX_VULKAN_TEST_DEVICE")
            .unwrap()
            .parse()
            .unwrap();
        let gpu = Context::new(ordinal).unwrap().unwrap();
        // Three batches reuse both mapping slots and finish at the final k28 region.
        let regions = REGIONS - 3 * WORKGROUP..REGIONS;
        let mut words = Vec::new();
        for (i, region) in regions.clone().enumerate() {
            for &local in CASES[i % CASES.len()].0 {
                let value = ((region as u64) << 34) + local;
                words.push([value as u32, (value >> 32) as u32, 0, 0]);
            }
        }
        let entries =
            crate::vulkan_full::allocate_entries(&gpu, words.len(), "group fixture").unwrap();
        gpu.queue
            .write_buffer(&entries[0], 0, bytemuck::cast_slice(&words));
        let plot = DevicePlot {
            gpu,
            entries,
            count: words.len(),
            capacity: words.len(),
            params: crate::ProofParams::for_group([42; 32].into(), 0, 0, 28, 2).unwrap(),
            table_counts: [1 << 28, 0, 0, words.len()],
        };
        // Only two symbols and three transitions of group_encoding_tables are used.
        let mut transforms = [[0, 0, 4095, 0]; 178];
        transforms[0] = [520192, (-16i32) as u32, 2048, 0];
        transforms[177] = [585728, 2032, 2295, 0];
        let mut states = [4095; 2048];
        states[0] = 2048;
        states[1] = 2072;
        states[2040] = 2295;
        let encode = |previous| {
            plot.encode_batches::<WORKGROUP>(
                regions.clone(),
                &transforms,
                &states,
                12 << 30,
                previous,
                &AtomicBool::new(false),
            )
            .unwrap()
        };
        let encoded = encode(None).unwrap();
        let address = encoded.payload.as_ptr();
        let encoded = encode(Some(encoded)).unwrap();
        assert_eq!(encoded.payload.as_ptr(), address);
        assert_eq!(encoded.offsets.len(), regions.len() + 1);
        for (i, pair) in encoded.offsets.windows(2).enumerate() {
            assert_eq!(
                &encoded.payload[pair[0] as usize..pair[1] as usize],
                CASES[i % CASES.len()].1,
                "region {i}"
            );
        }

        // A fragment at 2^56 cannot belong to the final region.
        plot.gpu.queue.write_buffer(
            &plot.entries[0],
            (plot.count as u64 - 1) * 16,
            bytemuck::cast_slice(&[0u32, 1 << 24, 0, 0]),
        );
        assert!(encode(Some(encoded)).is_none());
    }
}
