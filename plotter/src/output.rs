//! Output for one standard group. On a Linux RAM filesystem the kernel
//! serializes writers to a file and allocates its pages on first use, so the
//! encoders would wait on each other. There, a helper thread allocates the
//! expected pages while the members are still being built, and the encoders
//! later copy into a shared mapping of those pages in parallel. Everything
//! else, including a tail beyond the estimate, uses positioned writes.
use crate::group::PositionedWrite;
use std::fs::File;
use std::io::Error;
#[cfg(target_os = "linux")]
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

#[cfg(target_os = "linux")]
struct Mapping {
    base: *mut u8,
    bytes: usize,
    // Pages below this offset are allocated and safe to store through.
    ready: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

pub struct GroupOutput {
    file: File,
    #[cfg(target_os = "linux")]
    mapping: Option<Mapping>,
}

// SAFETY: the mapping is only written through disjoint ranges chosen by
// the group writer, and is unmapped by its single owner.
unsafe impl Send for GroupOutput {}
unsafe impl Sync for GroupOutput {}

/// A slightly high estimate: each fragment stores k-8 low bits, a stop bit
/// and about nine bits of entropy-coded high byte and region overhead.
fn expected_bytes(k: u8, members: u16) -> u64 {
    (u64::from(members) << k) * (u64::from(k) + 2) / 8
}

impl GroupOutput {
    /// Call before building the members so allocation overlaps that work.
    pub fn begin(file: &File, k: u8, members: u16) -> Result<Self, Error> {
        let file = file.try_clone()?;
        #[cfg(target_os = "linux")]
        let mapping = Mapping::start(&file, expected_bytes(k, members));
        #[cfg(not(target_os = "linux"))]
        let _ = expected_bytes(k, members);
        Ok(Self {
            file,
            #[cfg(target_os = "linux")]
            mapping,
        })
    }

    /// Release the mapping and any pages beyond the written length.
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    pub(crate) fn finish(mut self, bytes: u64) -> Result<(), Error> {
        #[cfg(target_os = "linux")]
        if let Some(mapping) = self.mapping.take() {
            drop(mapping);
            self.file.set_len(bytes)?;
        }
        let _ = bytes;
        Ok(())
    }
}

impl PositionedWrite for GroupOutput {
    fn write_all_at(&self, bytes: &[u8], offset: u64) -> Result<(), Error> {
        #[cfg(target_os = "linux")]
        if let Some(mapping) = &self.mapping
            && offset
                .checked_add(bytes.len() as u64)
                .is_some_and(|end| end <= mapping.ready.load(Ordering::Acquire))
        {
            // SAFETY: the range lies within allocated pages of the mapping,
            // and the group writer gives each caller a separate range.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    bytes.as_ptr(),
                    mapping.base.add(offset as usize),
                    bytes.len(),
                );
            }
            return Ok(());
        }
        self.file.write_all_at(bytes, offset)
    }
}

#[cfg(target_os = "linux")]
impl Mapping {
    fn start(file: &File, bytes: u64) -> Option<Self> {
        use rustix::fs::{FallocateFlags, fallocate, fstatfs};
        use rustix::mm::{MapFlags, ProtFlags, mmap};
        const RAMFS_MAGIC: u32 = 0x8584_58f6;
        const STEP: u64 = 64 << 20;
        if std::env::var_os("DGX_GROUP_MAP").is_some_and(|v| v == "0") {
            return None;
        }
        let stats = fstatfs(file).ok()?;
        let kind = stats.f_type as u32;
        let length = usize::try_from(bytes).ok().filter(|bytes| *bytes > 0)?;
        if (kind != crate::cpu::TMPFS_MAGIC && kind != RAMFS_MAGIC)
            || file.metadata().ok()?.len() != 0
        {
            return None;
        }
        // Stores beyond the end of a file fault, so size it before mapping.
        file.set_len(bytes).ok()?;
        // SAFETY: a new shared mapping of a file this process owns.
        let mapped = unsafe {
            mmap(
                std::ptr::null_mut(),
                length,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::SHARED,
                file,
                0,
            )
        };
        let Ok(base) = mapped else {
            // The plain writer must start from an empty file again. If the
            // length cannot be reset, writing fails and reports it.
            let _ = file.set_len(0);
            return None;
        };
        let base = base.cast::<u8>();
        let ready = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let worker = file.try_clone().ok().and_then(|file| {
            let (ready, stop) = (ready.clone(), stop.clone());
            std::thread::Builder::new()
                .name("group-output".into())
                .spawn(move || {
                    // A full filesystem ends allocation. Later writes report it.
                    let mut offset = 0;
                    while offset < bytes && !stop.load(Ordering::Relaxed) {
                        let step = STEP.min(bytes - offset);
                        if fallocate(&file, FallocateFlags::empty(), offset, step).is_err() {
                            break;
                        }
                        offset += step;
                        ready.store(offset, Ordering::Release);
                    }
                })
                .ok()
        });
        Some(Self {
            base,
            bytes: length,
            ready,
            stop,
            worker,
        })
    }
}

#[cfg(target_os = "linux")]
impl Drop for Mapping {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        // SAFETY: this is the mapping created in `start`, with no users left.
        let _ = unsafe { rustix::mm::munmap(self.base.cast(), self.bytes) };
    }
}
