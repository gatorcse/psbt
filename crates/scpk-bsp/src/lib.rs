//! Build Server Protocol (BSP) adapter for `scpk bsp`.
//! Connection-file generation lives in `scpk-ide`.

mod bsp;

pub use bsp::serve;
