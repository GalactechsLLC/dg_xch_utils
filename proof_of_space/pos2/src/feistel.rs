pub use dg_xch_core::blockchain::proof_of_space::feistel::*;
#[cfg(test)]
use dg_xch_core::blockchain::sized_bytes::Bytes32;

#[cfg(test)]
#[path = "../tests/unit/feistel/tests.rs"]
mod tests;
