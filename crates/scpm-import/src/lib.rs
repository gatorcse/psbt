//! Project initialization, workspace conversion, testkit extraction, and sbt import for `scpm`.

// Diagnostics are deliberately rich values; they are only built on error paths.
#![allow(clippy::result_large_err)]

pub mod convert;
pub mod import;
pub mod init;
pub mod testkit;
