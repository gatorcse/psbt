//! scpm: a fast, package-manager-first workspace tool for Scala.
//!
//! See `internal-docs/design.md` in the repository for the design this crate implements.

// Diagnostics are deliberately rich values; they are only built on error paths.
#![allow(clippy::result_large_err)]

pub(crate) mod bsp;
pub mod cli;
pub mod compile;
pub mod console;
pub mod deps;
pub(crate) mod doctor;
pub(crate) mod explain;
pub mod fetch;
pub(crate) mod foreign;
pub mod ide;
pub mod install;
pub mod machine;
pub mod mcp;
pub mod repo;
pub(crate) mod report;
pub mod resolver;
pub(crate) mod sources;
pub mod testing;
pub(crate) mod toolchain;
pub(crate) mod why;
pub(crate) mod worker_slot;
pub(crate) mod worktree;

pub(crate) use scpm_fs::{cache, fs_util, journal, lock, protocol_stdout, uri};
pub use scpm_import::import;
pub(crate) use scpm_import::{convert, init, testkit};
pub use scpm_jvm::{aot, daemon, helpers, rpc, worker};
pub(crate) use scpm_jvm::{classfile, jdk};
pub(crate) use scpm_model::{
    config, diag, filter, graph, out_layout, platform, selector, version, version_scheme, yaml_edit,
};
pub use scpm_model::{coord, lockfile, natives, semver, system, workspace};
