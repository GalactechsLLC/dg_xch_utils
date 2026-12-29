//! Apple Silicon can prepare the next batch of k28 strength-2 targets with
//! ARM AES instructions while Metal evaluates pairs from the current batch.
use super::{AES_BYTES, Context, Entry, Resident, SHARD_ENTRIES, TRANSFER_BYTES};
use crate::AesHash;
use crate::aes_hash::AES_MATCHING_TARGET_ROUNDS;
use crate::compute::{allocate, check_cancelled};
use crate::params::ProofParams;
use rayon::prelude::*;
use std::io::Error;
use std::sync::atomic::AtomicBool;

const STRIDE: usize = size_of::<Entry>();
pub(super) const BYTES: u64 = TRANSFER_BYTES / 2;
pub(super) const BATCH: usize = BYTES as usize / STRIDE;
const _: () = assert!(SHARD_ENTRIES.is_multiple_of(BATCH));
// Staging, CPU results, queue upload and device storage.
pub(super) const MEMORY: u64 = 4 * BYTES;

pub(super) struct Targets {
    hash: AesHash,
    staging: wgpu::Buffer,
    output: Vec<[u32; 4]>,
}

impl Targets {
    pub(super) fn new(gpu: &Context, params: &ProofParams) -> Result<Self, Error> {
        let staging = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("PoS2 left rows"),
            size: BYTES,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut output = allocate(BATCH)?;
        output.resize(BATCH, [0; 4]);
        gpu.check()?;
        Ok(Self {
            hash: AesHash::new(&params.plot_id(), params.k()),
            staging,
            output,
        })
    }

    pub(super) fn read_left(
        &self,
        resident: &Resident,
        start: usize,
        count: usize,
        cancelled: &AtomicBool,
    ) -> Result<wgpu::BufferView, Error> {
        // Production batches start at multiples of BATCH and never span shards.
        check_cancelled(cancelled)?;
        let len = (count - start).min(BATCH);
        debug_assert!(start % SHARD_ENTRIES + len <= SHARD_ENTRIES);
        resident.gpu.map_copy(
            &resident.inputs[start / SHARD_ENTRIES],
            (start % SHARD_ENTRIES * STRIDE) as u64,
            &self.staging,
            (len * STRIDE) as u64,
            cancelled,
        )
    }

    pub(super) fn prepare(
        &mut self,
        resident: &Resident,
        table: u32,
        mapped: wgpu::BufferView,
        cancelled: &AtomicBool,
    ) -> Result<(), Error> {
        let rows: &[[u32; 4]] = bytemuck::try_cast_slice(&mapped)
            .map_err(|_| Error::other("unaligned target batch"))?;
        let output = &mut self.output[..rows.len()];
        compute(&self.hash, table, rows, output, cancelled)?;
        drop(mapped);
        self.staging.unmap();
        // The upload follows the current dispatch on the same queue, so one
        // device target buffer serves both batches without an extra fence.
        resident.gpu.queue.write_buffer(
            &resident.match_data,
            AES_BYTES,
            bytemuck::cast_slice(output),
        );
        resident.gpu.check()
    }
}

fn compute(
    hash: &AesHash,
    table: u32,
    rows: &[[u32; 4]],
    output: &mut [[u32; 4]],
    cancelled: &AtomicBool,
) -> Result<(), Error> {
    debug_assert_eq!(rows.len(), output.len());
    rows.par_chunks(4096)
        .zip(output.par_chunks_mut(4096))
        .try_for_each(|(chunk, out)| {
            check_cancelled(cancelled)?;
            let mut inputs = [[0u32; 4]; 256];
            let mut outputs = [[0u32; 4]; 256];
            for (batch, dest) in chunk.chunks(64).zip(out.chunks_mut(64)) {
                let n = batch.len() * 4;
                for (row, targets) in batch.iter().zip(inputs.as_chunks_mut::<4>().0) {
                    for (key, target) in targets.iter_mut().enumerate() {
                        *target = [table, key as u32, row[0], row[1]];
                    }
                }
                hash.hash_words_batch(&inputs[..n], AES_MATCHING_TARGET_ROUNDS, &mut outputs[..n]);
                for (row, targets) in dest.iter_mut().zip(outputs.as_chunks::<4>().0) {
                    *row = targets.map(|value| value[0]);
                }
            }
            Ok(())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{compute::config, device};
    use std::io::ErrorKind;

    #[test]
    fn target_batches_match_device_for_all_tables_and_a_partial_chunk() {
        let params = ProofParams::for_group([37; 32].into(), 0, 3, 28, 2).unwrap();
        let hash = AesHash::new(&params.plot_id(), 28);
        let configuration = config(&params);
        let rows: Vec<_> = (0..4131u32)
            .map(|x| [x * 33, x * 7, (x % 4) << 26, x])
            .collect();
        let mut output = vec![[0; 4]; rows.len()];
        for table in 1..=3 {
            compute(&hash, table, &rows, &mut output, &AtomicBool::new(false)).unwrap();
            for (row, values) in rows.iter().zip(&output) {
                let record = device::Record {
                    meta: u64::from(row[0]) | (u64::from(row[1]) << 32),
                    info: row[2],
                    ..Default::default()
                };
                for (key, value) in (0..4).zip(values) {
                    assert_eq!(
                        device::target_from_hash(configuration, table, record, key, *value),
                        device::target(configuration, table, record, key)
                    );
                }
            }
        }
        assert_eq!(
            compute(&hash, 1, &rows, &mut output, &AtomicBool::new(true))
                .unwrap_err()
                .kind(),
            ErrorKind::Interrupted
        );
    }
}
