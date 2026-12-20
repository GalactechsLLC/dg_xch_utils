//! Count the actual read requests of a one-shot reader. Model cold files
//! served in discovery order, including the first positioning
//! operation of each file. Seeks without a subsequent read cost nothing.
use std::fs::File;
use std::io::{Read, Result, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, Instant};

const PAGE: u64 = 4096;
// Allow for OS read-ahead and partial pages beyond the logical ranges.
pub const READ_AHEAD_KIB: u64 = 768;
const READ_AHEAD: u64 = READ_AHEAD_KIB << 10;

#[derive(Default)]
pub struct Trace {
    pub bytes: u64,
    pub positions: u64,
    pub io: Duration,
    pub eviction: Duration,
    pub disks: Disks,
}

// Match the farmer's admission rule for single-member DGXP groups.
// Only disk times can overlap. CPU and proof service remain serial.
#[derive(Default)]
pub struct Disks {
    occupied: u16,
    reserved: u64,
    longest: Duration,
    completed: Duration,
    pub batches: u64,
}

impl Disks {
    pub fn submit(&mut self, device: u8, memory: u64, budget: u64, service: Duration) {
        let bit = 1u16 << device;
        if self.occupied & bit != 0 || self.reserved + memory > budget {
            self.completed += self.longest;
            self.longest = Duration::ZERO;
            self.occupied = 0;
            self.reserved = 0;
        }
        if self.occupied == 0 {
            self.batches += 1;
        }
        self.occupied |= bit;
        self.reserved += memory;
        self.longest = self.longest.max(service);
    }

    pub fn total(&self) -> Duration {
        self.completed + self.longest
    }
}

impl Trace {
    fn record(&mut self, last: Option<u64>, pos: u64, bytes: usize) {
        if bytes == 0 {
            return;
        }
        // A header may be reread on the same page during inspection.
        // Count a positioning operation only on a non-contiguous page.
        if !last.is_some_and(|end| end == pos || end.saturating_sub(1) / PAGE == pos / PAGE) {
            self.positions += 1;
        }
        self.bytes += bytes as u64;
    }

    pub fn spindle_time(&self, mib_per_sec: u32, seek_ms: u32) -> Duration {
        // Include a conservative read-ahead allowance per noncontiguous run.
        let bytes = self.bytes + READ_AHEAD * self.positions;
        Duration::from_secs_f64(bytes as f64 / f64::from(mib_per_sec) / 1_048_576.)
            + Duration::from_millis(self.positions * u64::from(seek_ms))
    }
}

pub struct Metered<'a> {
    file: File,
    trace: &'a mut Trace,
    pos: u64,
    last: Option<u64>,
}

impl<'a> Metered<'a> {
    pub fn open(path: &Path, cold: bool, trace: &'a mut Trace) -> Result<Self> {
        let file = File::open(path)?;
        if cold {
            #[cfg(target_os = "linux")]
            {
                let start = Instant::now();
                use rustix::fs::{Advice, fadvise};
                fadvise(&file, 0, None, Advice::DontNeed)?;
                trace.eviction += start.elapsed();
            }
            #[cfg(not(target_os = "linux"))]
            return Err(std::io::Error::other("--cold requires Linux"));
        }
        Ok(Self {
            file,
            trace,
            pos: 0,
            last: None,
        })
    }
}

impl Read for Metered<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> Result<usize> {
        let start = Instant::now();
        let n = self.file.read(bytes)?;
        self.trace.io += start.elapsed();
        if n != 0 {
            self.trace.record(self.last, self.pos, n);
            self.pos += n as u64;
            self.last = Some(self.pos);
        }
        Ok(n)
    }
}

impl Seek for Metered<'_> {
    fn seek(&mut self, to: SeekFrom) -> Result<u64> {
        let start = Instant::now();
        self.pos = self.file.seek(to)?;
        self.trace.io += start.elapsed();
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disk_batches_end_at_repeated_devices_and_the_reader_budget() {
        let mut disks = Disks::default();
        for (i, ms) in [(0, 3), (1, 7), (1, 6), (0, 2), (2, 4)] {
            disks.submit(i, 256, 512, Duration::from_millis(ms));
        }
        assert_eq!(disks.batches, 3);
        assert_eq!(disks.total(), Duration::from_millis(7 + 6 + 4));
        let mut serial = Disks::default();
        for i in 0..3 {
            serial.submit(i, 256, 256, Duration::from_secs(1));
        }
        assert_eq!(serial.total(), Duration::from_secs(3));
    }
    #[test]
    fn seek_cost_tracks_reads_including_a_new_file_and_header_rewind() {
        let mut trace = Trace::default();
        trace.record(None, 0, 43);
        trace.record(Some(43), 0, 51);
        trace.record(Some(51), 51, 4096 - 51);
        trace.record(Some(4096), 4096, 4096);
        trace.record(Some(8192), 0, 0);
        trace.record(Some(8192), 1 << 20, 4096);
        trace.record(None, (1 << 20) + 4096, 4096);
        assert_eq!(trace.positions, 3);
        assert_eq!(trace.bytes, 4 * 4096 + 43);
        let transfer = Duration::from_secs_f64((trace.bytes + 3 * READ_AHEAD) as f64 / 1048576.);
        assert_eq!(
            trace.spindle_time(1, 12),
            transfer + Duration::from_millis(36)
        );
    }
}
