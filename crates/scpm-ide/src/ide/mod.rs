//! IDE integration (design §10): Metals v2's `.metals/mbt.json` ([`metals`]), native
//! IntelliJ project files ([`idea`]), both generated from the workspace and the lockfile, and
//! the BSP connection file `.bsp/scpm.json` ([`bsp`]) for `scpm bsp`.
//!
//! Neither generator resolves anything: classpaths are the lock's, and jars resolve into the
//! coursier cache exactly as for `scpm compile`. Sources jars are not in the lock (design §5.4):
//! the explicit `scpm ide …` commands fetch missing ones through the resolver, which
//! verifies them against the repository's checksums. Nothing about them is recorded except a
//! local list of modules that publish none (`.scpm/ide/no-sources`), tagged with a fingerprint
//! of the repositories and credentials it was made with. The automatic refresh after installs
//! ([`refresh`]) only uses sources jars that are already cached, so it never starts a resolver.

pub mod bsp;
pub mod idea;
pub mod metals;

use std::path::{Path, PathBuf};

use serde::Serialize;

use scpm_build::compile::CompileError;
use scpm_build::toolchain::Toolchain;
use scpm_model::lockfile::ProjectedLock;
use scpm_model::workspace::Workspace;
use scpm_resolve::install::InstallError;

pub use scpm_build::sources::SourcesOptions;
pub use scpm_fs::fs_util::sha256_hex;
pub use scpm_fs::uri::file_uri;

#[derive(Debug, thiserror::Error)]
pub enum IdeError {
    #[error(transparent)]
    Install(#[from] InstallError),
    #[error(transparent)]
    Compile(#[from] CompileError),
    #[error("cannot write {}: {source}", .path.display())]
    Write { path: PathBuf, source: std::io::Error },
    #[error("{0}")]
    Other(String),
}

/// Writes `content` to `path` (creating parent directories) unless the file already has exactly
/// that content. The write is atomic: a temporary file in the same directory renamed into place.
/// A replaced file keeps its permissions; a new one gets `0644` (temporary files are created
/// `0600`). Returns whether the file was written.
pub fn write_if_changed(path: &Path, content: &str) -> Result<bool, IdeError> {
    scpm_fs::fs_util::write_if_changed(path, content)
        .map_err(|source| IdeError::Write { path: path.to_path_buf(), source })
}

/// What [`refresh`] regenerated.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Refreshed {
    /// Files written (relative to the workspace root).
    pub written: Vec<String>,
    pub warnings: Vec<String>,
}

/// After a non-frozen install (explicit, or before `compile`/`test`/`run`): regenerates the
/// IDE files scpm maintains, writing only files whose content changed.
///
/// - `.metals/mbt.json` when scpm wrote its current content (or the workspace sets
///   `ide.metals: true`), unless a Metals importer script (`*.mbt.sh`, …) owns it.
/// - The IntelliJ files when `scpm ide idea` ran before (or the workspace sets `ide.idea: true`).
/// - `.bsp/scpm.json` when scpm wrote it (`scpm ide bsp`), so it names the current binary.
///
/// Only cached sources jars are used, so no resolver starts; failures become warnings and
/// never fail the command. With no file in play, it returns after a few small reads.
pub fn refresh(ws: &Workspace, lock: &ProjectedLock) -> Refreshed {
    refresh_with(ws, lock, RefreshOptions { idea: true })
}

/// Refresh managed files without rewriting IntelliJ's native project while it imports over BSP.
pub fn refresh_during_bsp_import(ws: &Workspace, lock: &ProjectedLock) -> Refreshed {
    refresh_with(ws, lock, RefreshOptions { idea: false })
}

/// Refreshes IDE files after a dependency command and appends any warnings to `install` and
/// `warnings`.
pub fn refresh_for_report(
    target: Option<(Workspace, ProjectedLock)>,
    install: Option<&mut scpm_resolve::install::InstallSummary>,
    warnings: &mut Vec<String>,
) {
    let Some((ws, lock)) = target else { return };
    let refreshed = refresh(&ws, &lock);
    if !refreshed.warnings.is_empty() {
        if let Some(summary) = install {
            summary.warnings.extend(refreshed.warnings.iter().cloned());
        }
        warnings.extend(refreshed.warnings);
    }
}

/// Which IDE files [`refresh_with`] may touch.
#[derive(Debug, Clone, Copy)]
struct RefreshOptions {
    /// The native IntelliJ files (`scpm bsp` leaves them alone: IntelliJ imports over BSP then).
    idea: bool,
}

/// [`refresh`], optionally leaving the IntelliJ files alone.
fn refresh_with(ws: &Workspace, lock: &ProjectedLock, what: RefreshOptions) -> Refreshed {
    let mut out = Refreshed::default();
    match bsp::refresh(&ws.root) {
        Ok(true) => out.written.push(bsp::CONNECTION_FILE.to_string()),
        Ok(false) => {}
        Err(e) => out.warnings.push(format!("could not update {}: {e}", bsp::CONNECTION_FILE)),
    }
    let ide = ws.config.ide.clone().unwrap_or_default();
    let mut metals = ide.metals.unwrap_or(false) || metals::owned(&ws.root);
    if metals && let Some(script) = metals::importer_script(&ws.root) {
        metals = false;
        if ide.metals == Some(true) {
            out.warnings.push(format!(
                "not updating {}: Metals runs the importer `{script}`, which writes it; have the script run `scpm ide metals-v2 --output \"$MBT_OUTPUT_FILE\"`",
                metals::MBT_JSON
            ));
        }
    }
    let idea = what.idea && (ide.idea.unwrap_or(false) || idea::generated_before(&ws.root));
    if !metals && !idea {
        return out;
    }
    let tc = match Toolchain::new(ws, lock) {
        Ok(tc) => tc,
        Err(e) => {
            out.warnings.push(format!("could not update IDE files: {e}"));
            return out;
        }
    };
    let sources = SourcesOptions { fetch: false, refresh: false };
    if metals {
        match metals::generate(&tc, &metals::Options { output: None, sources, ..Default::default() }) {
            Ok(s) => {
                out.warnings.extend(s.warnings);
                if s.written {
                    out.written.push(s.path);
                }
            }
            Err(e) => out.warnings.push(format!("could not update {}: {e}", metals::MBT_JSON)),
        }
    }
    if idea {
        match idea::generate(&tc, &idea::Options { sources, force: false }) {
            Ok(s) => {
                if !s.written.is_empty() {
                    out.warnings.extend(s.skipped_warning());
                }
                out.warnings.extend(s.warnings);
                out.written.extend(s.written);
            }
            Err(e) => out.warnings.push(format!("could not update the IntelliJ project files: {e}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn unchanged_files_are_not_rewritten_and_new_ones_are_readable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b.json");
        assert!(write_if_changed(&path, "x").unwrap());
        assert!(!write_if_changed(&path, "x").unwrap());
        assert!(write_if_changed(&path, "y").unwrap());
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1, "no temporary files left");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o644);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o664)).unwrap();
            write_if_changed(&path, "z").unwrap();
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o664, "kept on replace");
        }
    }
}
