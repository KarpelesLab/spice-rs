//! Shared harness code for the fuzz targets.
//!
//! The drivers live in the main crate's `tests/robustness/drivers.rs` so the
//! stable `cargo test --test robustness` sweep and these targets exercise
//! exactly the same code paths; a crash found here replays there with
//! `SPICE_FUZZ_REPRO=<target>:<hex> cargo test --test robustness repro`.

#[path = "../../tests/robustness/drivers.rs"]
mod drivers;

pub use drivers::*;
