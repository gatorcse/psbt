//! Project and connection-file generation for IntelliJ IDEA, Metals and BSP clients.

// Diagnostics are deliberately rich values; they are only built on error paths.
#![allow(clippy::result_large_err)]

/// BSP version advertised by both the connection file and the server handshake.
pub const BSP_VERSION: &str = "2.1.0";

pub mod ide;
