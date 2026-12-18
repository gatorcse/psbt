//! Complete conversion operations. Only the application owns staged extraction and recovery.

use std::path::Path;

use scpm_build::toolchain;
use scpm_import::convert::{self, ConvertError};
use scpm_import::testkit;
use scpm_resolve::install::InstallSummary;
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

/// Convert a single-module project into a workspace.
pub fn convert_workspace(start: &Path, opts: &ConvertOptions) -> Result<ConvertReport, DepsError> {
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
    let mut staged = testkit::extract_testkit_staged(start, &request.extraction)?;
    let mut install = None;
    // A preview has no staged workspace and must never run the installer.
    if !request.no_install
        && let Some((ws, graph)) = staged.workspace.take()
    {
        let (result, written_lock) = toolchain::install_tracking_lock(&ws, &graph, toolchain::install_options(), None);
        let installed = match result {
            Ok(installed) => installed,
            Err(error) => {
                return Err(DepsError::from(error).with_rollback(&ws.root, staged.rollback(), written_lock));
            }
        };
        let report = crate::InstallReport::finish(&ws, &installed.lock, installed.summary, true);
        staged.report.warnings.extend(report.summary.warnings.iter().cloned());
        install = Some(report.summary);
    }
    Ok(TestkitReport { extraction: staged.finish(), install })
}
