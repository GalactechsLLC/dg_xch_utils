//! DGXP v1 counts and exact intervals for sorted, distinct k28 residuals.
use crate::rectangle_kernels::decode;
use cuda_device::atomic::{AtomicOrdering, DeviceAtomicU32};
use cuda_device::{cuda_module, kernel, thread, warp};

pub(super) const OVERSIZED: u32 = 1;
const INVALID: u32 = 2;
const BUNDLE_SHIFT: u32 = 28 + 7 + 3;
const MAX: usize = 2048;
const MID: u32 = 137;
const HIGH: u32 = 342;
const _: () = assert!(HIGH * HIGH * 128 < (1 << 24));

#[inline(always)]
fn value(entry: [u32; 4]) -> u64 {
    u64::from(entry[0]) | (u64::from(entry[1]) << 32)
}

#[inline(always)]
fn class(map: &[u8], label: u32) -> u32 {
    u32::from(map[(label >> 2) as usize] >> ((label & 3) << 1)) & 3
}

// The CPU orders class pairs MM, MH, HH, LM, LH, LL. Within a pair the
// suffixes are in increasing order. The pair order differs from weight order.
#[inline(always)]
fn pair(v: u64, keys: &[[u32; 4]; 4], map: &[u8]) -> (u32, u32) {
    let (left, right) = decode(v, keys);
    let x = class(map, left);
    let y = class(map, right);
    let sum = x + y;
    let index = if x == 0 || y == 0 {
        if sum == 0 { 5 } else { sum + 2 }
    } else {
        sum - 2
    };
    let weight = |c| {
        if c == 0 {
            1
        } else if c == 1 {
            MID
        } else {
            HIGH
        }
    };
    (index, weight(x) * weight(y))
}

#[inline(always)]
fn sum_to_first(mut n: u32) -> u32 {
    for step in [16, 8, 4, 2, 1] {
        n = n.wrapping_add(warp::shuffle_down_sync(u32::MAX, n, step));
    }
    n
}

#[cuda_module]
pub mod kernels {
    use super::*;

    #[kernel]
    pub fn layered_degrees(
        entries: &[[u32; 4]],
        count: u32,
        keys: [[u32; 4]; 4],
        counts: *mut u32,
        status: *mut u32,
    ) {
        let i = thread::index_1d().get();
        if i >= count as usize {
            return;
        }
        let v = value(entries[i]);
        if v >> 56 != 0 || (i > 0 && v <= value(entries[i - 1])) {
            unsafe { DeviceAtomicU32::from_ptr(status) }.fetch_or(INVALID, AtomicOrdering::Relaxed);
            return;
        }
        if i >= MAX && v >> BUNDLE_SHIFT == value(entries[i - MAX]) >> BUNDLE_SHIFT {
            unsafe { DeviceAtomicU32::from_ptr(status) }
                .fetch_or(OVERSIZED, AtomicOrdering::Relaxed);
        }
        let (a, b) = decode(v, &keys);
        for label in [a, b] {
            // The detector caps each role at 64. Even a loop contributes
            // at most 128 combined incidences, so byte lanes never carry.
            let word = unsafe { DeviceAtomicU32::from_ptr(counts.add((label >> 2) as usize)) };
            let shift = (label & 3) * 8;
            let prior = word.fetch_add(1 << shift, AtomicOrdering::Relaxed);
            if (prior >> shift) & 255 >= 128 {
                unsafe { DeviceAtomicU32::from_ptr(status) }
                    .fetch_or(INVALID, AtomicOrdering::Relaxed);
            }
        }
    }

    #[kernel]
    pub fn layered_intervals(
        entries: &[[u32; 4]],
        start: u32,
        count: u32,
        keys: [[u32; 4]; 4],
        map: &[u8],
        values: *mut u64,
        intervals: *mut [u32; 4],
    ) {
        let thread = thread::index_1d().get();
        let i = thread >> 5;
        if i >= count as usize {
            return;
        }
        // One warp per fragment. All lanes select the same band and
        // participate in the same full-mask reductions, including the tail.
        let lane = thread as u32 & 31;
        let v = value(entries[start as usize + i]);
        let selected_band = (v as u32 >> 7) & 3;
        let selected_suffix = v as u32 & 127;
        let (selected_class, _) = pair(v, &keys, map);
        let mut band_start = 0u32;
        let mut band_total = 0u32;
        let mut suffix_start = 0u32;
        let mut suffix_total = 0u32;
        for band in 0..4u32 {
            let prefix = (v & !511) | (u64::from(band) << 7);
            let mut sum = 0u32;
            let mut before = 0u32;
            for j in [0, 32, 64, 96] {
                let suffix = lane | j;
                let (index, weight) = pair(prefix | u64::from(suffix), &keys, map);
                sum += weight;
                if index < selected_class || (index == selected_class && suffix < selected_suffix) {
                    before += weight;
                }
            }
            let total = sum_to_first(sum);
            let width = (total + 3) >> 2;
            band_total += width;
            if band < selected_band {
                band_start += width;
            }
            if band == selected_band {
                suffix_total = total;
                suffix_start = sum_to_first(before);
            }
        }
        if lane == 0 {
            let tag = band_start | selected_class << 24;
            unsafe {
                values.add(i).write(v);
                intervals
                    .add(i)
                    .write([tag, band_total, suffix_start, suffix_total]);
            }
        }
    }
}
