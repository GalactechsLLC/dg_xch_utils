use crate::compute::check_cancelled;
use crate::vulkan_full::Context;
use std::io::{Error, ErrorKind};
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

const ITEMS: usize = 1024;
const BINS: usize = 256;
const PREFIX_ITEMS: usize = 1024;
const SHARDS: usize = 5;
const SHARD_ENTRIES: usize = 1 << 26;
const PASSES: usize = 7;
const CONFIGURATION_BYTES: u64 = 32;

const WIDE_SHADER: &str = concat!(
    include_str!("vulkan_radix_wide.wgsl"),
    "\n",
    include_str!("vulkan_radix.wgsl"),
    "\n",
    include_str!("vulkan_radix_finish.wgsl")
);
const PAIR_SHADER: &str = concat!(
    include_str!("vulkan_radix_pair.wgsl"),
    "\n",
    include_str!("vulkan_radix.wgsl")
);

// wgpu reports a conservative 4..64 range on Metal. The Metal kernels
// validate the actual SIMD width before indexing the eight histograms.
pub(crate) fn supports_subgroups(info: &wgpu::AdapterInfo) -> bool {
    (32..=128).contains(&info.subgroup_max_size)
        && (info.subgroup_min_size >= 32 || info.backend == wgpu::Backend::Metal)
}

fn dimensions(capacity: usize) -> Result<(usize, usize), Error> {
    if capacity > SHARDS * SHARD_ENTRIES {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "Vulkan radix capacity exceeds the five-shard limit",
        ));
    }
    let blocks = capacity.div_ceil(ITEMS);
    Ok((blocks, blocks.div_ceil(PREFIX_ITEMS)))
}

// At k28 a dense row is exactly 1 MiB. Skew successive bins so that
// neighboring lanes do not all hit the same memory partition.
fn histogram_stride(blocks: usize) -> usize {
    if blocks < 256 {
        blocks.max(1)
    } else {
        blocks.next_multiple_of(512) + 257
    }
}

pub(crate) fn scratch_bytes(capacity: usize) -> Result<u64, Error> {
    let (blocks, chunks) = dimensions(capacity)?;
    let words = histogram_stride(blocks)
        .checked_add(chunks.max(1))
        .and_then(|count| count.checked_add(1))
        .and_then(|count| count.checked_mul(BINS))
        .and_then(|count| count.checked_add(1))
        .ok_or_else(|| Error::other("Vulkan radix metadata size overflow"))?;
    u64::try_from(words)
        .ok()
        .and_then(|words| words.checked_mul(4))
        .and_then(|bytes| bytes.checked_add(PASSES as u64 * CONFIGURATION_BYTES))
        .ok_or_else(|| Error::other("Vulkan radix metadata size overflow"))
}

#[derive(Clone, Copy)]
struct SortFormat {
    final_table: bool,
    pairs: bool,
    first_bit: u32,
}

pub(crate) struct Sorter {
    gpu: Arc<Context>,
    layout: wgpu::BindGroupLayout,
    finish_keys: Option<wgpu::ComputePipeline>,
    histogram_pipeline: wgpu::ComputePipeline,
    pair_histogram_pipeline: wgpu::ComputePipeline,
    pair_scatter_pipeline: wgpu::ComputePipeline,
    chunks_pipeline: wgpu::ComputePipeline,
    totals_pipeline: wgpu::ComputePipeline,
    bins_pipeline: wgpu::ComputePipeline,
    scatter_pipeline: wgpu::ComputePipeline,
    configurations: Vec<wgpu::Buffer>,
    histogram: wgpu::Buffer,
    sums: wgpu::Buffer,
    bins: wgpu::Buffer,
    errors: wgpu::Buffer,
    capacity: usize,
}

impl Sorter {
    pub(crate) fn new(gpu: Arc<Context>, capacity: usize) -> Result<Self, Error> {
        scratch_bytes(capacity)?;
        let limits = gpu.device.limits();
        if !gpu.device.features().contains(wgpu::Features::SUBGROUP)
            || limits.max_compute_workgroup_storage_size < 32 * 1024
            || limits.max_compute_invocations_per_workgroup < 256
            || limits.max_compute_workgroup_size_x < 256
            || limits.max_storage_buffers_per_shader_stage < 14
        {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "Vulkan radix requires subgroups, 32 KiB shared memory, 256 threads and 14 storage bindings",
            ));
        }
        gpu.check()?;
        let (blocks, chunks) = dimensions(capacity)?;
        let histogram_bytes = (histogram_stride(blocks) * BINS * size_of::<u32>()) as u64;
        if histogram_bytes > limits.max_storage_buffer_binding_size
            || histogram_bytes > limits.max_buffer_size
        {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "Vulkan radix histogram exceeds device limits",
            ));
        }
        let scope = gpu.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let entries: Vec<_> = (0..=14)
            .map(|binding| wgpu::BindGroupLayoutEntry {
                binding,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: if binding == 0 {
                        wgpu::BufferBindingType::Uniform
                    } else {
                        wgpu::BufferBindingType::Storage {
                            read_only: binding <= SHARDS as u32,
                        }
                    },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            })
            .collect();
        let layout = gpu
            .device
            .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("PoS2 full-resident radix bindings"),
                entries: &entries,
            });
        let pipeline_layout = gpu
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("PoS2 full-resident radix layout"),
                bind_group_layouts: &[Some(&layout)],
                immediate_size: 0,
            });
        let module = |source: &'static str| {
            gpu.device
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("PoS2 subgroup radix shader"),
                    source: wgpu::ShaderSource::Wgsl(source.into()),
                })
        };
        let shader = module(WIDE_SHADER);
        let pairs = module(PAIR_SHADER);
        let metal = gpu.device.adapter_info().backend == wgpu::Backend::Metal;
        let pipeline = |module: &wgpu::ShaderModule, entry_point| {
            gpu.device
                .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                    label: Some(entry_point),
                    layout: Some(&pipeline_layout),
                    module,
                    entry_point: Some(entry_point),
                    compilation_options: wgpu::PipelineCompilationOptions {
                        constants: if metal { &[("metal", 1.0)] } else { &[] },
                        // Metal's implicit clear runs on a single lane. These
                        // kernels initialize the shape flag and fill every
                        // live histogram, scan and scatter slot cooperatively.
                        zero_initialize_workgroup_memory: !metal,
                    },
                    cache: None,
                })
        };
        let finish_keys = metal.then(|| pipeline(&shader, "finish_keys"));
        let histogram_pipeline = pipeline(&shader, "radix_histogram");
        let chunks_pipeline = pipeline(&shader, "radix_prefix_chunks");
        let totals_pipeline = pipeline(&shader, "radix_prefix_totals");
        let bins_pipeline = pipeline(&shader, "radix_prefix_bins");
        let scatter = if metal {
            "radix_scatter_direct"
        } else {
            "radix_scatter"
        };
        let scatter_pipeline = pipeline(&shader, scatter);
        let pair_histogram_pipeline = pipeline(&pairs, "radix_histogram");
        let pair_scatter_pipeline = pipeline(&pairs, scatter);
        if let Some(error) = pollster::block_on(scope.pop()) {
            return Err(Error::other(format!("Vulkan radix shader: {error}")));
        }
        let buffer = |label, size, usage| {
            gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        };
        let configurations = (0..PASSES)
            .map(|_| {
                buffer(
                    "PoS2 radix pass configuration",
                    CONFIGURATION_BYTES,
                    wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                )
            })
            .collect();
        let histogram = buffer(
            "PoS2 radix block histogram",
            histogram_bytes,
            wgpu::BufferUsages::STORAGE,
        );
        let sums = buffer(
            "PoS2 radix prefix chunks",
            (chunks.max(1) * BINS * 4) as u64,
            wgpu::BufferUsages::STORAGE,
        );
        let bins = buffer(
            "PoS2 radix bucket prefixes",
            (BINS * 4) as u64,
            wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        );
        let errors = buffer(
            "PoS2 radix errors",
            4,
            wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
        );
        gpu.check()?;
        Ok(Self {
            gpu,
            layout,
            finish_keys,
            histogram_pipeline,
            pair_histogram_pipeline,
            pair_scatter_pipeline,
            chunks_pipeline,
            totals_pipeline,
            bins_pipeline,
            scatter_pipeline,
            configurations,
            histogram,
            sums,
            bins,
            errors,
            capacity,
        })
    }

    fn validate_shards(&self, shards: &[wgpu::Buffer], count: usize) -> Result<(), Error> {
        if shards.len() != SHARDS {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Vulkan radix requires five entry shards",
            ));
        }
        for (index, buffer) in shards.iter().enumerate() {
            let entries = count
                .saturating_sub(index * SHARD_ENTRIES)
                .min(SHARD_ENTRIES);
            if buffer.size() < (entries.max(1) * size_of::<[u32; 4]>()) as u64
                || !buffer.usage().contains(wgpu::BufferUsages::STORAGE)
            {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "Vulkan radix entry shard is too small or not a storage buffer",
                ));
            }
        }
        Ok(())
    }

    fn bindings(
        &self,
        configuration: &wgpu::Buffer,
        input: &[wgpu::Buffer],
        output: &[wgpu::Buffer],
        histogram: &wgpu::Buffer,
    ) -> wgpu::BindGroup {
        let entries: Vec<_> = std::iter::once(configuration)
            .chain(input)
            .chain(output)
            .chain([histogram, &self.sums, &self.bins, &self.errors])
            .enumerate()
            .map(|(binding, buffer)| wgpu::BindGroupEntry {
                binding: binding as u32,
                resource: buffer.as_entire_binding(),
            })
            .collect();
        self.gpu
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("PoS2 radix pass bindings"),
                layout: &self.layout,
                entries: &entries,
            })
    }

    fn dispatch(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        pipeline: &wgpu::ComputePipeline,
        bindings: &wgpu::BindGroup,
        width: u32,
        height: u32,
    ) {
        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("PoS2 full-resident radix pass"),
            timestamp_writes: None,
        });
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, bindings, &[]);
        pass.dispatch_workgroups(width, height, 1);
    }

    pub(crate) fn sort(
        &mut self,
        input: &mut Vec<wgpu::Buffer>,
        scratch: &mut Vec<wgpu::Buffer>,
        count: usize,
        table: u32,
        tile: Option<&wgpu::Buffer>,
        cancelled: &AtomicBool,
    ) -> Result<(), Error> {
        check_cancelled(cancelled)?;
        if count > self.capacity {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Vulkan radix input exceeds capacity",
            ));
        }
        self.validate_shards(input, count)?;
        self.validate_shards(scratch, count)?;
        if count == 0 {
            return Ok(());
        }
        let final_table = table == 3;
        // Only generation and final fragments fit in two words. Partitioned
        // sorts also need a full stride for tile copies and nonzero offsets.
        let format = SortFormat {
            final_table,
            pairs: tile.is_none() && matches!(table, 0 | 3),
            first_bit: 0,
        };
        let passes = if final_table { 7 } else { 4 };
        let Some(tile) = tile else {
            return self.passes(input, scratch, 0..count, format, 0..passes, cancelled);
        };

        // Distribute the host-visible table by the most significant digit.
        // The match index is idle during sorting, so reuse its storage for
        // one device-local partition at a time.
        self.passes(
            input,
            scratch,
            0..count,
            format,
            passes - 1..passes,
            cancelled,
        )?;
        let bytes = self.gpu.read(&self.bins, 0, (BINS * 4) as u64, cancelled)?;
        const PARTITIONS: usize = 16;
        let mut starts = [0usize; PARTITIONS + 1];
        starts[PARTITIONS] = count;
        // Keys are 28 or 56 bits wide. For the latter, merge adjacent bins
        // by their high nibble and include the low nibble in the local sort.
        let step = if final_table { BINS / PARTITIONS } else { 1 };
        let (prefixes, _) = bytes.as_chunks::<4>();
        for (i, start) in starts[..PARTITIONS].iter_mut().enumerate() {
            *start = u32::from_le_bytes(prefixes[i * step]) as usize;
        }
        if starts[0] != 0 || !starts.is_sorted() {
            return Err(Error::new(
                ErrorKind::InvalidData,
                "Vulkan radix partition bounds are invalid",
            ));
        }
        let capacity = SHARD_ENTRIES.min((tile.size() / 16) as usize);
        if starts.windows(2).any(|w| w[1] - w[0] > capacity) {
            // A skewed table still fits the two original allocations.
            return self.passes(input, scratch, 0..count, format, 0..passes, cancelled);
        }
        let mut temporary = scratch.clone();
        temporary[0] = tile.clone();
        for bounds in starts.windows(2) {
            let [mut start, end] = [bounds[0], bounds[1]];
            if start == end {
                continue;
            }
            let digits = if final_table { 7 } else { 3 };
            self.passes(
                input,
                &mut temporary,
                start..end,
                format,
                0..digits,
                cancelled,
            )?;
            // Both local sorts finish in the index buffer after an odd
            // number of passes. A partition can straddle two input shards.
            std::mem::swap(input, &mut temporary);
            let mut encoder = self.gpu.encoder("PoS2 restore sorted partition");
            while start < end {
                let offset = start % SHARD_ENTRIES;
                let len = (end - start).min(SHARD_ENTRIES - offset);
                encoder.copy_buffer_to_buffer(
                    tile,
                    ((start - bounds[0]) * 16) as u64,
                    &input[start / SHARD_ENTRIES],
                    (offset * 16) as u64,
                    (len * 16) as u64,
                );
                start += len;
            }
            self.gpu.queue.submit([encoder.finish()]);
        }
        self.gpu.check()
    }

    /// Group the three intermediate k28 tables by their full 28-bit match
    /// keys. Equal keys may be permuted since matching visits every hit.
    /// A false result leaves all rows in input for the regular stable sort.
    pub(crate) fn try_sort_and_index(
        &self,
        input: &mut Vec<wgpu::Buffer>,
        scratch: &mut Vec<wgpu::Buffer>,
        count: usize,
        table: u32,
        index: &wgpu::Buffer,
        cancelled: &AtomicBool,
    ) -> Result<bool, Error> {
        let Some(finish) = &self.finish_keys else {
            return Ok(false);
        };
        if count == 0
            || table >= 3
            || self
                .gpu
                .device
                .features()
                .contains(wgpu::Features::MAPPABLE_PRIMARY_BUFFERS)
        {
            return Ok(false);
        }
        check_cancelled(cancelled)?;
        if count > self.capacity
            || index.size() < crate::compact::resident::INDEX_BYTES
            || !index.usage().contains(wgpu::BufferUsages::STORAGE)
        {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Metal match table exceeds allocation",
            ));
        }
        self.validate_shards(input, count)?;
        self.validate_shards(scratch, count)?;

        // Two stable passes on bits 12..28 put all rows for each local
        // histogram together. The second pass restores the full row stride.
        let format = SortFormat {
            final_table: false,
            pairs: table == 0,
            first_bit: 12,
        };
        self.passes(input, scratch, 0..count, format, 0..2, cancelled)?;
        // The second pass has the right count and zero source/destination
        // offsets. The finishing kernel doesn't use its digit shift.
        let bindings = self.bindings(&self.configurations[1], input, scratch, index);
        let mut encoder = self.gpu.encoder("PoS2 local counting sort and match index");
        self.dispatch(&mut encoder, finish, &bindings, 256, 256);
        let flags = self.submit_sort(encoder, cancelled)?;
        if flags == 16 {
            // A very skewed partition exceeded the bounded per-group work.
            // Scratch and the partial index are discarded by the fallback.
            return Ok(false);
        }
        Self::check_flags(flags)?;
        std::mem::swap(input, scratch);
        Ok(true)
    }

    fn passes(
        &self,
        input: &mut Vec<wgpu::Buffer>,
        scratch: &mut Vec<wgpu::Buffer>,
        range: Range<usize>,
        format: SortFormat,
        digits: Range<usize>,
        cancelled: &AtomicBool,
    ) -> Result<(), Error> {
        let (histogram, scatter) = if format.pairs {
            (&self.pair_histogram_pipeline, &self.pair_scatter_pipeline)
        } else {
            (&self.histogram_pipeline, &self.scatter_pipeline)
        };
        let count = range.len();
        self.gpu.check()?;
        self.gpu.queue.write_buffer(&self.errors, 0, &[0; 4]);
        let (blocks, chunks) = dimensions(count)?;
        let height = (blocks as u32).div_ceil(65_535).max(1);
        let width = (blocks as u32).div_ceil(height);
        let mut encoder = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("PoS2 GPU-only radix sort"),
            });
        let mut source_start = range.start as u32;
        let mut target_start = 0;
        for pass in digits {
            check_cancelled(cancelled)?;
            let configuration = self
                .configurations
                .get(pass)
                .ok_or_else(|| Error::other("Vulkan radix pass configuration is missing"))?;
            let values = [
                count as u32,
                blocks as u32,
                chunks as u32,
                format.first_bit + pass as u32 * 8,
                u32::from(format.final_table),
                source_start,
                target_start,
                histogram_stride(blocks) as u32,
            ];
            self.gpu
                .queue
                .write_buffer(configuration, 0, bytemuck::cast_slice(&values));
            let bindings = self.bindings(configuration, input, scratch, &self.histogram);
            self.dispatch(&mut encoder, histogram, &bindings, width, height);
            self.dispatch(
                &mut encoder,
                &self.chunks_pipeline,
                &bindings,
                chunks as u32,
                BINS as u32,
            );
            self.dispatch(
                &mut encoder,
                &self.totals_pipeline,
                &bindings,
                BINS as u32,
                1,
            );
            self.dispatch(&mut encoder, &self.bins_pipeline, &bindings, 1, 1);
            self.dispatch(&mut encoder, scatter, &bindings, width, height);
            std::mem::swap(input, scratch);
            std::mem::swap(&mut source_start, &mut target_start);
        }
        Self::check_flags(self.submit_sort(encoder, cancelled)?)
    }

    fn submit_sort(
        &self,
        encoder: wgpu::CommandEncoder,
        cancelled: &AtomicBool,
    ) -> Result<u32, Error> {
        let submission = self.gpu.queue.submit([encoder.finish()]);
        self.gpu.wait(submission, cancelled)?;
        let bytes = self.gpu.read(&self.errors, 0, 4, cancelled)?;
        let flags = bytes
            .get(..4)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u32::from_le_bytes)
            .ok_or_else(|| Error::other("Vulkan radix status is truncated"))?;
        check_cancelled(cancelled)?;
        Ok(flags)
    }

    fn check_flags(flags: u32) -> Result<(), Error> {
        if flags & 8 != 0 {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "GPU radix sort requires complete subgroups of 32, 64 or 128 lanes",
            ));
        }
        if flags != 0 {
            return Err(Error::new(
                ErrorKind::InvalidData,
                format!("Vulkan radix rejected data: flags={flags:#x}"),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vulkan_full::allocate_entries;
    use std::sync::atomic::Ordering;

    #[test]
    fn only_metal_defers_the_minimum_subgroup_width_to_the_kernel() {
        let mut info =
            wgpu::AdapterInfo::new(wgpu::DeviceType::IntegratedGpu, wgpu::Backend::Metal);
        info.subgroup_min_size = 4;
        info.subgroup_max_size = 16;
        assert!(!supports_subgroups(&info));
        info.subgroup_max_size = 64;
        assert!(supports_subgroups(&info));
        info.backend = wgpu::Backend::Vulkan;
        assert!(!supports_subgroups(&info));
        info.subgroup_min_size = 32;
        assert!(supports_subgroups(&info));
        info.subgroup_max_size = 256;
        assert!(!supports_subgroups(&info));
    }

    #[test]
    fn vulkan_radix_metadata_budget_is_bounded() {
        let k28_blocks = (1 << 28) / ITEMS;
        assert_eq!(histogram_stride(k28_blocks), k28_blocks + 257);
        for blocks in [255, 256, 512, 513, k28_blocks, k28_blocks + 1] {
            assert!(histogram_stride(blocks) >= blocks);
            assert!(histogram_stride(blocks) <= histogram_stride(blocks + 1));
        }
        assert_eq!(scratch_bytes(0).unwrap(), 3300);
        assert_eq!(scratch_bytes(1).unwrap(), scratch_bytes(1024).unwrap());
        assert_eq!(scratch_bytes(1025).unwrap(), 4324);
        assert!(scratch_bytes(310_000_000).unwrap() < 304 * 1024 * 1024);
        assert!(scratch_bytes(SHARDS * SHARD_ENTRIES + 1).is_err());
        assert!(scratch_bytes(usize::MAX).is_err());
    }

    #[test]
    #[ignore = "requires an explicit DGX_VULKAN_TEST_DEVICE with subgroup plotting support"]
    fn vulkan_radix_prefix_carry_crosses_256_chunks_without_large_tables() {
        let ordinal = std::env::var("DGX_VULKAN_TEST_DEVICE")
            .expect("set DGX_VULKAN_TEST_DEVICE to the selected hardware Vulkan adapter")
            .parse::<usize>()
            .expect("DGX_VULKAN_TEST_DEVICE must be an adapter ordinal");
        let gpu = Context::new(ordinal)
            .unwrap()
            .expect("selected adapter must support subgroup plotting");
        let mut sorter = Sorter::new(gpu.clone(), 1).unwrap();
        let cancelled = AtomicBool::new(false);
        let input = allocate_entries(&gpu, 1, "radix metadata test input").unwrap();
        let scratch = allocate_entries(&gpu, 1, "radix metadata test scratch").unwrap();
        sorter.bins = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("radix metadata test bucket prefixes"),
            size: (BINS * size_of::<u32>()) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        for chunks in [256, 257, 289] {
            let values: Vec<u32> = (0..BINS)
                .flat_map(|bucket| {
                    (0..chunks).map(move |chunk| {
                        if bucket == 17 || (bucket + chunk) % 31 == 0 {
                            0
                        } else {
                            ((bucket * 37 + chunk * 101) % 8192) as u32
                        }
                    })
                })
                .collect();
            let mut expected_sums = vec![0u32; values.len()];
            let mut expected_bins = [0u32; BINS];
            let mut total = 0u32;
            for (bucket, expected_bin) in expected_bins.iter_mut().enumerate() {
                *expected_bin = total;
                let mut prefix = 0u32;
                for chunk in 0..chunks {
                    let position = bucket * chunks + chunk;
                    expected_sums[position] = prefix;
                    prefix += values[position];
                }
                total += prefix;
            }
            let bytes = (values.len() * size_of::<u32>()) as u64;
            sorter.sums = gpu.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("radix bounded metadata test chunk counts"),
                size: bytes,
                usage: wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_DST
                    | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            });
            gpu.queue
                .write_buffer(&sorter.sums, 0, bytemuck::cast_slice(&values));
            let configuration = &sorter.configurations[0];
            gpu.queue.write_buffer(
                configuration,
                0,
                bytemuck::cast_slice(&[
                    total,
                    (chunks * PREFIX_ITEMS) as u32,
                    chunks as u32,
                    0,
                    0,
                    0,
                    0,
                    0,
                ]),
            );
            let bindings = sorter.bindings(configuration, &input, &scratch, &sorter.histogram);
            let mut encoder = gpu.encoder("radix bounded metadata carry test");
            sorter.dispatch(
                &mut encoder,
                &sorter.totals_pipeline,
                &bindings,
                BINS as u32,
                1,
            );
            sorter.dispatch(&mut encoder, &sorter.bins_pipeline, &bindings, 1, 1);
            gpu.wait(gpu.queue.submit([encoder.finish()]), &cancelled)
                .unwrap();
            let actual_sums = gpu.read(&sorter.sums, 0, bytes, &cancelled).unwrap();
            assert_eq!(
                bytemuck::cast_slice::<u8, u32>(&actual_sums),
                expected_sums.as_slice(),
                "chunks={chunks}"
            );
            let actual_bins = gpu
                .read(&sorter.bins, 0, (BINS * 4) as u64, &cancelled)
                .unwrap();
            assert_eq!(
                bytemuck::cast_slice::<u8, u32>(&actual_bins),
                expected_bins.as_slice(),
                "chunks={chunks}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires DGX_VULKAN_TEST_DEVICE on Metal and a 1 GiB match index"]
    fn vulkan_radix_metal_groups_and_indexes_duplicate_keys() {
        let ordinal = std::env::var("DGX_VULKAN_TEST_DEVICE")
            .unwrap()
            .parse()
            .unwrap();
        let gpu = Context::new(ordinal).unwrap().unwrap();
        let cancelled = AtomicBool::new(false);
        let index = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Metal test index"),
            size: crate::compact::resident::INDEX_BYTES,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let capacity = 16_385;
        let mut sorter = Sorter::new(gpu.clone(), capacity).unwrap();
        let mut input = allocate_entries(&gpu, capacity, "grouping input").unwrap();
        let mut scratch = allocate_entries(&gpu, capacity, "grouping scratch").unwrap();
        let last = (1u32 << 28) - 1;
        for table in [0, 1, 2] {
            let keys = [last, 4096, 0, 4095, 3 << 22, 4096, last - 1, last, 0];
            let mut rows: Vec<[u32; 4]> = keys
                .iter()
                .enumerate()
                .map(|(i, &key)| [i as u32, table * 13, key, if table == 2 { 17 } else { 0 }])
                .collect();
            gpu.queue
                .write_buffer(&input[0], 0, bytemuck::cast_slice(&rows));
            assert!(
                sorter
                    .try_sort_and_index(
                        &mut input,
                        &mut scratch,
                        rows.len(),
                        table,
                        &index,
                        &cancelled
                    )
                    .unwrap()
            );
            let bytes = gpu
                .read(&input[0], 0, (rows.len() * 16) as u64, &cancelled)
                .unwrap();
            let mut actual = bytemuck::cast_slice::<_, [u32; 4]>(&bytes).to_vec();
            assert!(actual.is_sorted_by_key(|r| r[2]));
            rows.sort_unstable();
            actual.sort_unstable();
            assert_eq!(actual, rows);
            // Check empty intervals, both ends of each run and the sentinel.
            for key in keys.into_iter().chain([1 << 20, last - 10]) {
                let bytes = gpu.read(&index, u64::from(key) * 4, 8, &cancelled).unwrap();
                let expected = [
                    keys.iter().filter(|&&k| k < key).count() as u32,
                    keys.iter().filter(|&&k| k <= key).count() as u32,
                ];
                assert_eq!(bytemuck::cast_slice::<_, u32>(&bytes), expected);
            }
        }
        // The skew guard must leave the source usable by the standard path.
        let mut skewed: Vec<_> = (0..capacity as u32).map(|i| [i, 0, i % 97, 0]).collect();
        gpu.queue
            .write_buffer(&input[0], 0, bytemuck::cast_slice(&skewed));
        assert!(
            !sorter
                .try_sort_and_index(&mut input, &mut scratch, capacity, 1, &index, &cancelled)
                .unwrap()
        );
        sorter
            .sort(&mut input, &mut scratch, capacity, 1, None, &cancelled)
            .unwrap();
        skewed.sort_by_key(|row| row[2]);
        let bytes = gpu
            .read(&input[0], 0, (capacity * 16) as u64, &cancelled)
            .unwrap();
        assert_eq!(bytemuck::cast_slice::<_, [u32; 4]>(&bytes), skewed);
    }

    #[test]
    #[ignore = "requires an explicit DGX_VULKAN_TEST_DEVICE with subgroup plotting support"]
    fn vulkan_radix_matches_stable_cpu_sort_and_validates_inputs() {
        let ordinal = std::env::var("DGX_VULKAN_TEST_DEVICE")
            .expect("set DGX_VULKAN_TEST_DEVICE to the selected hardware Vulkan adapter")
            .parse::<usize>()
            .expect("DGX_VULKAN_TEST_DEVICE must be an adapter ordinal");
        let gpu = Context::new(ordinal)
            .unwrap()
            .expect("selected adapter must support subgroup plotting");
        let maximum = 1_048_593;
        let mut sorter = Sorter::new(gpu.clone(), maximum).unwrap();
        let cancelled = AtomicBool::new(false);
        let tile = allocate_entries(&gpu, maximum, "radix partition scratch").unwrap();
        let small_tile = allocate_entries(&gpu, 1, "radix skew fallback").unwrap();
        for count in [
            0, 1, 31, 33, 63, 65, 127, 129, 257, 1023, 1024, 1025, 65_537, maximum,
        ] {
            for table in [0, 1, 3] {
                let final_table = table == 3;
                let values: Vec<[u32; 4]> = (0..count)
                    .map(|index| {
                        let state = (index as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                        let key = if index % 17 == 0 {
                            0
                        } else if index % 19 == 0 {
                            (1u64 << 56) - 1
                        } else {
                            (state ^ (state >> 31)) & ((1u64 << 56) - 1)
                        };
                        if final_table {
                            [key as u32, (key >> 32) as u32, index as u32, 0]
                        } else {
                            [index as u32, 0, (key as u32) & ((1 << 28) - 1), 0]
                        }
                    })
                    .collect();
                let mut expected = values.clone();
                if final_table {
                    expected.sort_by_key(|entry| u64::from(entry[0]) | (u64::from(entry[1]) << 32));
                } else {
                    expected.sort_by_key(|entry| entry[2]);
                }
                for scratch_tile in [Some(&tile[0]), Some(&small_tile[0]), None] {
                    if scratch_tile.is_none() && final_table {
                        // Only the fragment survives compact final sorting.
                        for row in &mut expected {
                            row[2] = 0;
                        }
                    }
                    let mut input = allocate_entries(&gpu, count, "radix test input").unwrap();
                    let mut scratch = allocate_entries(&gpu, count, "radix test scratch").unwrap();
                    if count != 0 {
                        gpu.queue
                            .write_buffer(&input[0], 0, bytemuck::cast_slice(&values));
                    }
                    sorter
                        .sort(
                            &mut input,
                            &mut scratch,
                            count,
                            table,
                            scratch_tile,
                            &cancelled,
                        )
                        .unwrap();
                    if count != 0 {
                        let bytes = gpu
                            .read(&input[0], 0, (count * 16) as u64, &cancelled)
                            .unwrap();
                        let actual: Vec<[u32; 4]> =
                            bytemuck::cast_slice::<u8, [u32; 4]>(&bytes).to_vec();
                        assert_eq!(actual, expected, "count={count}, table={table}");
                    }
                }
            }
        }
        let mut input = allocate_entries(&gpu, 2, "radix invalid input").unwrap();
        let mut scratch = allocate_entries(&gpu, 2, "radix invalid scratch").unwrap();
        assert_eq!(
            sorter
                .sort(&mut input, &mut scratch, 3, 1, None, &cancelled)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        let mut small = Sorter::new(gpu.clone(), 1).unwrap();
        assert_eq!(
            small
                .sort(&mut input, &mut scratch, 2, 1, None, &cancelled)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        cancelled.store(true, Ordering::Relaxed);
        assert_eq!(
            sorter
                .sort(&mut input, &mut scratch, 2, 1, None, &cancelled)
                .unwrap_err()
                .kind(),
            ErrorKind::Interrupted
        );
        cancelled.store(false, Ordering::Relaxed);
        for (invalid, table) in [
            ([0u32, 0, 1 << 28, 0], 0),
            ([0u32, 0, 1 << 28, 0], 1),
            ([0, 1 << 24, 0, 0], 3),
        ] {
            gpu.queue
                .write_buffer(&input[0], 0, bytemuck::cast_slice(&[invalid; 2]));
            assert_eq!(
                sorter
                    .sort(&mut input, &mut scratch, 2, table, None, &cancelled)
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidData
            );
        }
    }
}
