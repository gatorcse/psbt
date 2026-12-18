//! Select before installing. Keep the selection available to CI even when preparation
//! fails so it can remove stale reports and finish a single, file-annotated run.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use scpm_build::toolchain;
use scpm_model::filter;
use scpm_model::graph::Graph;
use scpm_model::lockfile::ProjectedLock;
use scpm_model::workspace::{self, Workspace};
use scpm_resolve::install::{InstallError as EngineError, Installed};

use crate::{InstallError, InstallReport, check_project_jdk};

#[derive(Clone, Copy, Debug)]
pub enum BuildRequest {
    Compile { tests: bool, frozen: bool },
    Test { preview: bool, frozen: bool },
    Ci,
}

impl BuildRequest {
    pub fn command(self) -> &'static str {
        match self {
            Self::Compile { .. } => "compile",
            Self::Test { .. } => "test",
            Self::Ci => "ci",
        }
    }

    fn test_dep_notice(self, ws: &Workspace) -> Option<String> {
        match self {
            Self::Compile { tests: true, .. } | Self::Test { preview: false, .. } | Self::Ci => {
                workspace::test_dep_notice(ws)
            }
            _ => None,
        }
    }
}

#[derive(Debug)]
pub struct BuildPlan {
    request: BuildRequest,
    workspace: Workspace,
    graph: Graph,
    selected: BTreeSet<String>,
}

#[derive(Debug)]
pub struct PreparedBuild<'a> {
    pub workspace: &'a Workspace,
    pub graph: &'a Graph,
    pub selected: &'a BTreeSet<String>,
    pub lock: ProjectedLock,
    pub install: InstallReport,
    /// Separate from explicit-install notes, which implicit installs don't display.
    pub test_dep_notice: Option<String>,
}

/// Selection and install failures retain diagnostics collected before the failure.
#[derive(Debug, thiserror::Error)]
#[error("{error}")]
pub struct PreparationError {
    #[source]
    pub error: InstallError,
    pub warnings: Vec<String>,
    pub test_dep_notice: Option<String>,
}

impl BuildPlan {
    pub fn select(start: &Path, selectors: &[String], request: BuildRequest) -> Result<Self, PreparationError> {
        let workspace = workspace::load(start).map_err(|error| PreparationError {
            error: error.into(),
            warnings: Vec::new(),
            test_dep_notice: None,
        })?;
        // A discovery warning may explain why the requested module wasn't found.
        let fail = |error| PreparationError {
            error,
            warnings: workspace.warnings.clone(),
            test_dep_notice: request.test_dep_notice(&workspace),
        };
        let graph = Graph::build(&workspace).map_err(|error| fail(error.into()))?;
        let here = start
            .canonicalize()
            .map_err(|e| fail(InstallError::Usage(format!("cannot access {}: {e}", start.display()))))?;
        let selected = filter::select(&workspace, &graph, selectors, &here)
            .map_err(|e| fail(InstallError::Usage(e.to_string())))?;
        Ok(Self { request, workspace, graph, selected })
    }

    pub fn root(&self) -> &Path {
        &self.workspace.root
    }

    pub fn selected(&self) -> &BTreeSet<String> {
        &self.selected
    }

    pub fn prepare(&self, cancelled: Option<&AtomicBool>) -> Result<PreparedBuild<'_>, PreparationError> {
        self.prepare_with_wait(cancelled, |_| {})
    }

    pub(crate) fn prepare_with_wait(
        &self,
        cancelled: Option<&AtomicBool>,
        waiting: fn(&str),
    ) -> Result<PreparedBuild<'_>, PreparationError> {
        let request = self.request;
        let ws = &self.workspace;
        let frozen = match request {
            BuildRequest::Compile { frozen, .. } | BuildRequest::Test { frozen, .. } => {
                frozen || scpm_fs::fs_util::in_ci()
            }
            BuildRequest::Ci => true,
        };
        let test_dep_notice = request.test_dep_notice(ws);
        let mut warnings = ws.warnings.clone();
        let installed = if cancelled.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            Err(InstallError::from(EngineError::Cancelled))
        } else {
            check_project_jdk(ws, frozen).and_then(|warning| {
                warnings.extend(warning);
                // Keep the selected snapshot and recorded systems. Worker compatibility is
                // checked separately. Once the install commits, finish the refresh with it.
                toolchain::ensure_with_cancel(ws, &self.graph, frozen, cancelled, waiting).map_err(InstallError::from)
            })
        };
        let Installed { lock, mut summary, .. } = match installed {
            Ok(installed) => installed,
            Err(error) => return Err(PreparationError { error, warnings, test_dep_notice }),
        };
        summary.warnings.splice(0..0, warnings);
        let refresh = !frozen && !matches!(request, BuildRequest::Test { preview: true, .. });
        let install = InstallReport::finish(ws, &lock, summary, refresh);
        Ok(PreparedBuild {
            workspace: ws,
            graph: &self.graph,
            selected: &self.selected,
            lock,
            install,
            test_dep_notice,
        })
    }
}
