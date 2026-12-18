//! Complete conversion operations. Only the application owns staged extraction and recovery.

use std::path::Path;

use scpm_build::toolchain;
use scpm_import::convert::{self, ConvertError};
use scpm_import::testkit;
use scpm_model::workspace;
use scpm_resolve::install::{InstallGuard, InstallSummary};
use serde::Serialize;

use super::{ConvertOptions, ConvertReport, DepsError, ExtractTestkitOptions, ExtractTestkitReport};

impl From<ConvertError> for DepsError {
    fn from(error: ConvertError) -> Self {
        let context = error.to_string();
        match error {
            ConvertError::Project(diagnostics) | ConvertError::Invalid(diagnostics) => {
                Self::ConversionConfig { context, diagnostics }
            }
            ConvertError::Io(message) => Self::Command(message),
            ConvertError::Usage(message) => Self::Usage(message),
        }
    }
}

// Recheck the workspace boundary after waiting. A queued conversion must
// never stage files under a different root from the one it has locked.
fn conversion_guard(start: &Path) -> Result<InstallGuard, DepsError> {
    let workspace = workspace::find_root(start).map_err(ConvertError::Project)?;
    let guard = InstallGuard::acquire(&workspace.0, None)?;
    if workspace::find_root(start).map_err(ConvertError::Project)? != workspace {
        return Err(DepsError::Command("workspace changed while waiting for conversion. Retry the command.".into()));
    }
    Ok(guard)
}

/// Convert a single-module project into a workspace.
pub fn convert_workspace(start: &Path, opts: &ConvertOptions) -> Result<ConvertReport, DepsError> {
    let _guard = conversion_guard(start)?;
    Ok(convert::to_workspace(start, opts)?)
}

#[derive(Debug, Clone, Default)]
pub struct TestkitRequest {
    pub extraction: ExtractTestkitOptions,
    pub no_install: bool,
}

#[derive(Debug, Serialize)]
pub struct TestkitReport {
    #[serde(flatten)]
    pub extraction: ExtractTestkitReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install: Option<InstallSummary>,
}

/// Extract a testkit, rolling back staged edits and the lock if installation fails.
pub fn convert_testkit(start: &Path, request: &TestkitRequest) -> Result<TestkitReport, DepsError> {
    let guard = (!request.extraction.dry_run).then(|| conversion_guard(start)).transpose()?;
    let mut staged = testkit::extract_testkit_staged(start, &request.extraction)?;
    let mut install = None;
    if let (Some(guard), Some((ws, graph))) = (&guard, staged.workspace.take()) {
        if request.no_install {
            staged.report.warnings.extend(ws.warnings);
        } else {
            let (result, written_lock) =
                toolchain::install_tracking_lock(&ws, &graph, toolchain::install_options(), Some(guard));
            let installed = match result {
                Ok(installed) => installed,
                Err(error) => {
                    return Err(DepsError::from(error).with_rollback(guard, staged.rollback(), written_lock));
                }
            };
            let summary = super::transaction::finish_install(guard, &ws, installed);
            staged.report.warnings.extend(summary.warnings.iter().cloned());
            install = Some(summary);
        }
    }
    Ok(TestkitReport { extraction: staged.finish(), install })
}
