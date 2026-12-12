//! IDE integration (IntelliJ IDEA, Metals, `.bsp/scpm.json`) and Build Server Protocol (BSP)
//! server for `scpm`.

// Diagnostics are deliberately rich values; they are only built on error paths.
#![allow(clippy::result_large_err)]

pub mod bsp;
pub mod ide;
