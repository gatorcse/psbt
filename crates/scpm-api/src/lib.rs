//! Application operations shared by scpm frontends.

pub mod build;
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
pub use scpm_build::report::{Diagnostic, ErrorKind, Position, Range, RunError as CommandError, Severity};

pub use diagnostics::{DiagnosticsReport, DiagnosticsRequest, diagnostics};
pub use install::{InstallError, InstallReport, InstallRequest, InstallSystems, install};
pub use prepare::{BuildPlan, BuildRequest, PreparationError, PreparedBuild};
pub use scpm_fs::with_lock_wait_listener;
pub use scpm_ide::BSP_VERSION;
pub use scpm_resolve::install::InstallSummary;

use install::{check_project_jdk, check_system_name};

/// Preserve nested installation errors (including configuration diagnostics) during a build.
fn compile_error(error: scpm_build::toolchain::CompileError) -> CommandError {
    match error {
        scpm_build::toolchain::CompileError::Install(e) => InstallError::from(e).into(),
        other => CommandError::new(other.to_string()),
    }
}
