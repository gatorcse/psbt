//! scpm: a fast, package-manager-first workspace tool for Scala.
//!
//! See `internal-docs/design.md` in the repository for the design this crate implements.

// Diagnostics are deliberately rich values; they are only built on error paths.
#![allow(clippy::result_large_err)]

pub mod aot;
pub(crate) mod bsp;
pub(crate) mod classfile;
pub mod cli;
pub mod compile;
pub(crate) mod config;
pub mod console;
pub(crate) mod convert;
pub mod coord;
pub mod daemon;
pub mod deps;
pub(crate) mod diag;
pub(crate) mod doctor;
pub(crate) mod explain;
pub mod fetch;
pub(crate) mod filter;
pub(crate) mod foreign;
pub(crate) mod graph;
pub mod helpers;
pub mod ide;
pub mod import;
pub(crate) mod init;
pub mod install;
pub(crate) mod jdk;
pub mod lockfile;
pub mod machine;
pub mod mcp;
pub(crate) mod merge;
pub mod natives;
pub(crate) mod out_layout;
pub(crate) mod platform;
pub mod repo;
pub(crate) mod report;
pub mod resolver;
pub mod rpc;
pub(crate) mod selector;
pub mod semver;
pub(crate) mod sources;
pub mod system;
pub mod testing;
pub(crate) mod testkit;
pub(crate) mod toolchain;
pub(crate) mod version;
pub(crate) mod version_scheme;
pub(crate) mod why;
pub mod worker;
pub(crate) mod worker_slot;
pub mod workspace;
pub(crate) mod worktree;
pub(crate) mod yaml_blocks;
pub(crate) mod yaml_edit;

pub(crate) use scpm_fs::{cache, fs_util, journal, lock, protocol_stdout, uri};
