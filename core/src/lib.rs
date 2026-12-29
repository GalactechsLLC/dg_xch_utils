#[cfg(all(feature = "network", not(any(feature = "ring", feature = "aws-lc"))))]
compile_error!("the network feature requires a TLS provider: enable aws-lc or ring");

pub mod blockchain;
pub mod branding;
pub mod clvm;
#[cfg(feature = "network")]
pub mod compute;
pub mod config;
pub mod consensus;
pub mod constants;
pub mod curry_and_treehash;
pub mod errors;
pub mod formatting;
#[cfg(feature = "network")]
pub mod plots;
pub mod pool;
#[cfg(feature = "network")]
pub mod protocols;
pub mod signatures;
#[cfg(feature = "network")]
pub mod ssl;
pub mod traits;
pub mod utils;

fn _version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
fn _pkg_name() -> &'static str {
    env!("CARGO_PKG_NAME")
}

#[must_use]
pub fn version() -> String {
    format!("{}: {}", _pkg_name(), _version())
}

#[test]
fn test_version() {
    println!("{}", version());
}
