//! Application operations shared by scpm frontends.

mod install;

pub use install::{InstallError, InstallReport, InstallRequest, InstallSystems, install};

// Also used by the CLI until its implicit install paths migrate to this crate.
pub use install::{check_project_jdk, check_system_name};
