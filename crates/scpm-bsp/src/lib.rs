//! Build Server Protocol (BSP) adapter for `scpm bsp`.
//! Connection-file generation lives in [`scpm_ide::ide::bsp`].

mod bsp;

pub use bsp::serve;
