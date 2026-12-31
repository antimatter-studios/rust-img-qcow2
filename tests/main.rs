//! Every integration test that needs no process of its own, built as one
//! program (rust-fs-core#544): one link instead of one per file. A new file
//! in tests/ is not compiled unless it is declared here or given its own
//! `[[test]]` in Cargo.toml; tests/feature_gated_targets.rs fails if neither.

mod common;

mod changelog;
mod ci_profile;
#[cfg(feature = "cli")]
mod cli_read;
#[cfg(feature = "cli")]
mod cli_write;
mod feature_gated_targets;
mod ffi_is_opt_in;
mod release_attestation;
mod salvage;
mod siblings_the_contract_promises;
mod synthetic;
