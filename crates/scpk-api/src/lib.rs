//! Application operations shared by scpk frontends.

pub mod build;
pub mod contracts;
pub mod daemon;
pub mod deps;
mod diagnostics;
pub mod doctor;
pub mod execution;
pub mod ide;
mod install;
pub mod launch;
mod prepare;
pub mod project;
pub mod query;
pub mod workspace;
pub mod worktree;

// The reporter is also used by the build engine, below the application layer.
pub use scpk_build::report::{Diagnostic, ErrorKind, Position, Range, RunError as CommandError, Severity};

pub use diagnostics::{DiagnosticsReport, DiagnosticsRequest, diagnostics};
pub use install::{InstallError, InstallReport, InstallRequest, InstallSystems, install};
pub use scpk_fs::with_lock_wait_listener;
pub use scpk_ide::BSP_VERSION;
pub use scpk_resolve::install::InstallSummary;

use install::{check_project_jdk, check_system_name};

/// Preserve nested installation errors (including configuration diagnostics) during a build.
fn compile_error(error: scpk_build::toolchain::CompileError) -> CommandError {
    match error {
        scpk_build::toolchain::CompileError::Install(e) => InstallError::from(e).into(),
        other => CommandError::new(other.to_string()),
    }
}
