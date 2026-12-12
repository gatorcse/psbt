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

pub use scpm_build::{compile, console, testing};
pub(crate) use scpm_build::{report, sources, toolchain, worker_slot, worktree};

pub(crate) use scpm_fs::{cache, fs_util, journal, lock, protocol_stdout};
pub(crate) use scpm_ide::bsp;
pub use scpm_ide::ide;
pub use scpm_import::import;
pub(crate) use scpm_import::{convert, init, testkit};
pub(crate) use scpm_jvm::jdk;
pub use scpm_jvm::{aot, daemon, helpers, rpc, worker};
pub(crate) use scpm_model::{
    config, diag, filter, graph, out_layout, platform, selector, version, version_scheme, yaml_edit,
};
pub use scpm_model::{coord, lockfile, natives, semver, system, workspace};
pub(crate) use scpm_resolve::foreign;
pub use scpm_resolve::{fetch, install, machine, repo, resolver};
