//! First-touch the host pages before asking CUDA to pin them, so other GPU
//! operations can proceed during allocation.
use cuda_core::{CudaContext, IntoResult, sys};
use std::sync::Arc;

pub(super) struct Pages {
    pub(super) context: Arc<CudaContext>,
    bytes: Vec<u8>,
    start: usize,
}

impl Pages {
    /// The caller has bound the allocation thread to this context.
    pub(super) fn new(context: &Arc<CudaContext>, len: usize) -> Option<Self> {
        // SAFETY: sysconf takes no pointers. Skip registration if the
        // allocation cannot contain a whole number of private pages.
        let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
        if !page.is_power_of_two() || !len.is_multiple_of(page) || len == 0 {
            return None;
        }
        let mut bytes = Vec::<u8>::new();
        bytes.try_reserve_exact(len.checked_add(page - 1)?).ok()?;
        let start = bytes.as_ptr().align_offset(page);
        if start >= page {
            return None;
        }
        // SAFETY: this page-aligned subrange belongs entirely to the Vec.
        // The huge-page hint is optional and never affects adjacent allocations.
        unsafe {
            libc::madvise(
                bytes.as_mut_ptr().add(start).cast(),
                len,
                libc::MADV_HUGEPAGE,
            );
        }
        bytes.resize(start + len, 0);
        // SAFETY: the allocation stays at a fixed address until unregistered.
        // Block ownership prevents reuse while a transfer or write is pending.
        unsafe { sys::cuMemHostRegister_v2(bytes[start..].as_mut_ptr().cast(), len, 0) }
            .result()
            .ok()?;
        Some(Self {
            context: context.clone(),
            bytes,
            start,
        })
    }

    pub(super) fn as_slice(&self) -> &[u8] {
        &self.bytes[self.start..]
    }

    pub(super) fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.bytes[self.start..]
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        // SAFETY: the final owner unregisters exactly the original base.
        let result = self.context.bind_to_thread().and_then(|_| unsafe {
            sys::cuMemHostUnregister(self.as_mut_slice().as_mut_ptr().cast()).result()
        });
        if let Err(error) = result {
            // Never recycle a range the driver may still own.
            std::mem::forget(std::mem::take(&mut self.bytes));
            self.context.record_err::<()>(Err(error));
        }
    }
}
