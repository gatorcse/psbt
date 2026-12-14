//! Optimistic planning and guarded publication shared by dependency commands.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use scpm_fs::journal::Writer;
use scpm_model::graph::Graph;
use scpm_model::lockfile::Lockfile;
use scpm_model::workspace::{self, Workspace};
use scpm_resolve::install::{InstallGuard, InstallSummary};

use super::update::UpdateChange;
use super::{DepsError, check_cancelled, ownership};

pub(super) struct CommitResult {
    pub(super) install: Option<InstallSummary>,
    pub(super) warnings: Vec<String>,
    pub(super) refresh: Option<(Workspace, Lockfile)>,
}

/// Every read and every proposed edit belongs to one version of the workspace.
/// Never re-read a manifest midway through planning (e.g. after a version lookup).
pub(super) struct EditPlan {
    start: PathBuf,
    files: BTreeMap<PathBuf, Manifest>,
}

struct Manifest {
    original: String,
    proposed: Option<String>,
}

fn missing_input(path: &Path) -> DepsError {
    DepsError::Command(format!("{} was not loaded", path.display()))
}

impl EditPlan {
    pub(super) fn load(start: &Path) -> Result<(Workspace, Self), DepsError> {
        let mut files = BTreeMap::new();
        let ws = workspace::load_recording(start, |path, text| {
            files.insert(path.to_owned(), Manifest { original: text.to_owned(), proposed: None });
        })?;
        Ok((ws, Self { start: start.to_owned(), files }))
    }

    pub(super) fn text(&self, path: &Path) -> Result<&str, DepsError> {
        let file = self.files.get(path).ok_or_else(|| missing_input(path))?;
        Ok(file.proposed.as_deref().unwrap_or(&file.original))
    }

    pub(super) fn set(&mut self, path: &Path, text: String) -> Result<(), DepsError> {
        let file = self.files.get_mut(path).ok_or_else(|| missing_input(path))?;
        file.proposed = Some(text);
        Ok(())
    }

    fn validate(&self, ws: &Workspace) -> Result<(), DepsError> {
        let conflict = |path: &Path| {
            DepsError::Command(format!(
                "dependency edit conflict: {} changed while planning; retry the command",
                path.display()
            ))
        };
        for (path, file) in &self.files {
            let current = fs::read(path).map_err(|e| {
                DepsError::Command(format!(
                    "dependency edit conflict: cannot verify {}: {e}; retry the command",
                    path.display()
                ))
            })?;
            if current != file.original.as_bytes() {
                return Err(conflict(path));
            }
        }
        // A newly discovered module can introduce a catalog use, even if none of the
        // original files changed. Also reject a new workspace boundary above a module.
        let (root, settings) = workspace::find_root(&self.start)?;
        if root != ws.root || settings != ws.workspace_file {
            return Err(conflict(&self.start));
        }
        let modules = workspace::module_files(ws);
        if modules.len() != ws.modules.len() || modules.iter().any(|p| !self.files.contains_key(p)) {
            return Err(conflict(&ws.root));
        }
        Ok(())
    }

    /// Check the same in-memory proposal for dry runs and real writes.
    pub(super) fn verify_versions(&self, ws: &Workspace, changes: &[UpdateChange]) -> Result<(), DepsError> {
        if changes.is_empty() {
            return Ok(());
        }
        let proposed =
            workspace::reload_from(ws, |path| self.text(path).map(str::to_owned).map_err(std::io::Error::other))?;
        ownership::verify_versions(ws, &proposed, changes)
    }

    pub(super) fn commit(
        self,
        workspace: &Workspace,
        no_install: bool,
        cancel: Option<&AtomicBool>,
    ) -> Result<CommitResult, DepsError> {
        self.commit_versions(workspace, no_install, cancel, &[])
    }

    /// Applies buffered file edits transactionally with [`Writer`], reloads the workspace, and runs
    /// `install` unless `no_install` is true. Rolls back all edits (and any updated lockfile) on
    /// failure or cancellation. Returns the reloaded workspace and host-projected lockfile so callers
    /// can refresh IDE files outside `deps`.
    pub(super) fn commit_versions(
        self,
        workspace: &Workspace,
        no_install: bool,
        cancel: Option<&AtomicBool>,
        changes: &[UpdateChange],
    ) -> Result<CommitResult, DepsError> {
        check_cancelled(cancel)?;
        let ws_root = &workspace.root;
        let guard = InstallGuard::acquire(ws_root, cancel)?;
        self.validate(workspace)?;
        check_cancelled(cancel)?;
        let mut writer = Writer::default();
        let mut written_lock = None;
        let apply = (|| -> Result<_, DepsError> {
            for (path, file) in self.files {
                if let Some(content) = file.proposed {
                    check_cancelled(cancel)?;
                    writer.replace_if_unchanged(&path, file.original.as_bytes(), &content)?;
                }
            }
            check_cancelled(cancel)?;
            let ws = workspace::load(ws_root)?;
            if !changes.is_empty() {
                ownership::verify_versions(workspace, &ws, changes)?;
            }
            let graph = Graph::build(&ws)?;
            check_cancelled(cancel)?;
            if no_install {
                return Ok((ws, None));
            }
            let opts = scpm_build::toolchain::install_options();
            let (res, written) = scpm_build::toolchain::install_tracking_lock(&ws, &graph, opts, Some(&guard));
            written_lock = written;
            let summary = res?;
            check_cancelled(cancel)?;
            Ok((ws, Some(summary)))
        })();

        let (new_ws, summary) = apply.map_err(|source| {
            let mut failures = writer.undo_checked();
            if let Some(change) = written_lock
                && let Err(e) = guard.rollback_lockfile(change)
            {
                failures.push(e);
            }
            source.with_rollback_failures(failures)
        })?;
        let Some(mut summary) = summary else {
            return Ok(CommitResult { install: None, warnings: new_ws.warnings, refresh: None });
        };
        summary.warnings.splice(0..0, new_ws.warnings.iter().cloned());
        let warnings = summary.warnings.clone();
        let refresh = Lockfile::read(&new_ws.root)
            .ok()
            .flatten()
            .and_then(|lock| scpm_build::toolchain::host_projection(&lock).ok().map(|(proj, _)| (new_ws, proj)));
        Ok(CommitResult { install: Some(summary), warnings, refresh })
    }
}
