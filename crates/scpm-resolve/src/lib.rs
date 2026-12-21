//! Repository configuration, machine settings, dependency resolution, artifact fetching, and
//! lockfile installation for `scpm`.
//!
//! To include the experimental graph codec when testing this crate alone,
//! run `cargo nextest run -p scpm-resolve --features lock-graphs`.

// Diagnostics are deliberately rich values; they are only built on error paths.
#![allow(clippy::result_large_err)]

pub mod fetch;
pub mod foreign;
pub mod install;
pub mod machine;
pub mod repo;
pub mod resolver;

#[cfg(feature = "lock-graphs")]
pub mod lock_graph;
