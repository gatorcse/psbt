//! Configuration, coordinates, diagnostics, workspace loading, dependency graph, and lockfile
//! model for `scpk`.

// Diagnostics are deliberately rich values; they are only built on error paths.
#![allow(clippy::result_large_err)]

pub mod config;
pub mod coord;
pub mod diag;
pub mod filter;
pub mod graph;
pub mod lockfile;
pub(crate) mod merge;
pub mod natives;
pub mod out_layout;
pub mod platform;
pub mod release_age;
pub mod selector;
pub mod semver;
pub mod system;
pub mod version;
pub mod version_scheme;
pub mod workspace;
pub mod yaml_blocks;
pub mod yaml_edit;
