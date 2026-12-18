//! Create or import projects and expose the corresponding configuration schemas.

use crate::CommandError;
use scpm_import::{import, init};
use scpm_model::config::{self, ModuleFile, WorkspaceFile};
use scpm_model::diag::Diagnostics;
use std::path::Path;

pub use scpm_import::import::{ImportOptions, ImportReport, is_builtin_sbt_plugin};
pub use scpm_import::init::{InitOptions, InitReport};
pub use scpm_model::config::WORKSPACE_FILE;

/// Preserve the introductory message separately for clients that display
/// individual diagnostics, as well as in the complete structured error.
#[derive(Debug, thiserror::Error)]
#[error("{}", .error.message)]
pub struct WorkspaceError {
    pub context: Option<String>,
    pub error: CommandError,
}

impl WorkspaceError {
    fn invalid(context: String, diagnostics: Diagnostics) -> Self {
        let mut error = CommandError::from(diagnostics);
        error.message = format!("{context}\n{}", error.message);
        Self { context: Some(context), error }
    }
}

pub fn init(start: &Path, path: &Path, options: &InitOptions) -> Result<InitReport, WorkspaceError> {
    use init::InitError;
    init::init(&start.join(path), options).map_err(|error| {
        let message = error.to_string();
        let error = match error {
            InitError::Invalid(d) | InitError::Workspace(d) => return WorkspaceError::invalid(message, d),
            InitError::Usage(_) => CommandError::usage(message),
            InitError::Io(_) => CommandError::new(message),
        };
        WorkspaceError { context: None, error }
    })
}

pub fn import_sbt(start: &Path, options: &ImportOptions) -> Result<ImportReport, WorkspaceError> {
    use import::ImportError;
    import::import_sbt(start, options).map_err(|error| {
        let message = error.to_string();
        let error = match error {
            ImportError::Invalid(d) => return WorkspaceError::invalid(message, d),
            ImportError::Usage(_) => CommandError::usage(message),
            ImportError::Io(_) | ImportError::Sbt(_) => CommandError::new(message),
        };
        WorkspaceError { context: None, error }
    })
}

#[derive(Clone, Copy, Debug)]
pub enum SchemaFile {
    Workspace,
    Module,
    SingleModule,
    UserConfig,
}

pub fn schema(file: SchemaFile) -> schemars::Schema {
    match file {
        SchemaFile::Workspace => schemars::schema_for!(WorkspaceFile),
        SchemaFile::Module => schemars::schema_for!(ModuleFile),
        SchemaFile::SingleModule => config::single_module_schema(),
        SchemaFile::UserConfig => schemars::schema_for!(scpm_resolve::machine::UserConfigFile),
    }
}
