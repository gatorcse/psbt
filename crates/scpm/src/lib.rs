//! scpm: a fast, package-manager-first workspace tool for Scala.
//!
//! See `internal-docs/design.md` in the repository for the design this crate implements.

// Diagnostics are deliberately rich values; they are only built on error paths.
#![allow(clippy::result_large_err)]

pub mod cli;
pub mod deps;
pub(crate) mod doctor;
pub(crate) mod explain;
pub mod mcp;
pub(crate) mod why;

// Re-exports used by `crates/scpm/tests/integration/`.
pub use scpm_build::{compile, testing};
pub use scpm_ide::ide;
pub use scpm_import::import;
pub use scpm_jvm::{aot, daemon, helpers, worker};
pub use scpm_model::{lockfile, natives, system, workspace};
pub use scpm_resolve::{fetch, install, machine, repo, resolver};
