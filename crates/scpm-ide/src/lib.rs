//! IDE integration (IntelliJ IDEA, Metals, `.bsp/scpm.json`) and Build Server Protocol (BSP)
//! server for `scpm`.

// Diagnostics are deliberately rich values; they are only built on error paths.
#![allow(clippy::result_large_err)]

/// The BSP version scpm implements (a narrow subset of it; design §10.3).
pub const BSP_VERSION: &str = "2.1.0";

pub mod bsp;
pub mod ide;
