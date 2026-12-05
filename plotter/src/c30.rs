//! Gigahorse 3.0 C30 k32 OG plotting.
use std::path::PathBuf;
const LEVEL: u8 = 30;
#[cfg(feature = "cuda")]
const EMBEDDED_HELPER: &[u8] = include_bytes!(env!("DGX_C30_EMBEDDED_HELPER"));
pub struct Request {
    pub farmer_public_key: [u8; 48],
    pub pool_public_key: [u8; 48],
    pub output: PathBuf,
    pub scratch: PathBuf,
    pub fast_scratch: Option<PathBuf>,
    pub secondary_scratch: Option<PathBuf>,
    /// RAM table-cache budget; zero keeps the resumable disk-only pipeline.
    pub memory_mib: u64,
    pub cuda_helper: Option<PathBuf>,
    pub device: usize,
}

pub fn check(
    path: &std::path::Path,
    device: usize,
    challenges: u64,
) -> Result<usize, std::io::Error> {
    crate::gh3::check_level(path, Some(LEVEL), None, device, challenges)
}

include!("gh3_impl.rs");
#[cfg(test)]
include!("gh3_tests.rs");
