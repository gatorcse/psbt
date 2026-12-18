//! Build Server Protocol (BSP) adapter for `scpm bsp`.
//! Connection-file generation lives in `scpm-ide`.

mod bsp;

pub use bsp::serve;
