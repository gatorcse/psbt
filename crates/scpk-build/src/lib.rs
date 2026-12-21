//! Build toolchain, compilation, testing, console, reporting, sources, worker slots, and
//! worktree management for `scpk`.

// Diagnostics are deliberately rich values; they are only built on error paths.
#![allow(clippy::result_large_err)]

pub mod compile;
pub mod console;
mod generators;
pub mod output;
pub mod report;
pub mod session;
pub mod sources;
pub mod testing;
pub mod toolchain;
pub mod worker_slot;
pub mod worktree;
