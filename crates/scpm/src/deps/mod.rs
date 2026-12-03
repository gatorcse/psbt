//! Dependency maintenance commands: `add`, `remove`, `update`, `outdated`, and `dedupe`
//! (design §5.4, §5.5).
//!
//! Both the CLI and MCP server call these functions directly. Manifest edits preserve comments
//! via [`yaml_edit`] and are journaled with [`crate::journal::Writer`] so failed workspace loads
//! or installs roll back cleanly.

pub mod add;
pub mod dedupe;
pub mod metadata;
pub mod outdated;
pub mod remove;
pub mod update;
pub mod yaml_edit;

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::config::{MODULE_FILE, WORKSPACE_FILE};
use crate::coord::Coord;
use crate::diag::{Diagnostics, closest};
use crate::filter::FilterError;
use crate::install::InstallError;
use crate::journal::WriteError;
use crate::workspace::{Module, Variant, Workspace};

pub use add::{AddOptions, AddReport, AddedDep, add, render_add};
pub use dedupe::{DedupeAction, DedupeOptions, DedupeReport, LockDuplicate, dedupe, render_dedupe};
pub use outdated::{OutdatedEntry, OutdatedOptions, OutdatedReport, UncheckedEntry, outdated, render_outdated};
pub use remove::{RemoveOptions, RemoveReport, RemovedDep, remove, render_remove};
pub use update::{DepUpdate, UpdateOptions, UpdateReport, render_update, update};

/// Dependency section in `scpm.yaml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DepScope {
    #[default]
    Compile,
    Test,
    Provided,
    Runtime,
    Plugin,
}

impl DepScope {
    pub const ALL: [DepScope; 5] =
        [DepScope::Compile, DepScope::Test, DepScope::Provided, DepScope::Runtime, DepScope::Plugin];

    /// YAML key in `scpm.yaml` for this scope.
    pub fn yaml_key(self) -> &'static str {
        match self {
            DepScope::Compile => "dependencies",
            DepScope::Test => "testDependencies",
            DepScope::Provided => "providedDependencies",
            DepScope::Runtime => "runtimeDependencies",
            DepScope::Plugin => "compilerPlugins",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        match s {
            "compile" | "dependencies" => Some(Self::Compile),
            "test" | "testDependencies" => Some(Self::Test),
            "provided" | "providedDependencies" => Some(Self::Provided),
            "runtime" | "runtimeDependencies" => Some(Self::Runtime),
            "plugin" | "compilerPlugins" => Some(Self::Plugin),
            _ => None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DepsError {
    #[error("{0}")]
    Config(#[from] Diagnostics),
    #[error("{0}")]
    Usage(String),
    #[error(transparent)]
    Install(#[from] InstallError),
    #[error("{0}")]
    Command(String),
}

impl From<WriteError> for DepsError {
    fn from(e: WriteError) -> Self {
        DepsError::Command(e.0)
    }
}

impl From<yaml_edit::EditError> for DepsError {
    fn from(e: yaml_edit::EditError) -> Self {
        DepsError::Command(e.0)
    }
}

impl From<FilterError> for DepsError {
    fn from(e: FilterError) -> Self {
        DepsError::Usage(e.to_string())
    }
}

/// Path to `module`'s `scpm.yaml` file (built with OS path components, no literal `/`).
pub(crate) fn module_manifest_path(ws: &Workspace, module: &Module) -> PathBuf {
    if module.dir == "." {
        return ws.root.join(MODULE_FILE);
    }
    let mut path = ws.root.clone();
    for seg in module.dir.split('/') {
        if !seg.is_empty() && seg != "." {
            path.push(seg);
        }
    }
    path.push(MODULE_FILE);
    path
}

/// Path to the file holding workspace-level settings (`scpm-workspace.yaml` or root `scpm.yaml`).
pub(crate) fn settings_file_path(ws: &Workspace) -> PathBuf {
    ws.workspace_file.clone().unwrap_or_else(|| ws.root.join(MODULE_FILE))
}

/// Relative `/`-separated display path inside `ws.root`.
pub(crate) fn rel_display(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/")
}

/// Resolves the target module for `scpm add` / `scpm remove`:
/// 1. Explicit `--module <name>`,
/// 2. The only module in a single-module workspace,
/// 3. The module whose directory contains `start` (the invocation directory).
pub(crate) fn resolve_target_module<'a>(
    ws: &'a Workspace,
    start: &Path,
    explicit: Option<&str>,
) -> Result<&'a Module, DepsError> {
    if let Some(name) = explicit {
        return ws.module(name).ok_or_else(|| {
            let known: Vec<&str> = ws.modules.iter().map(|m| m.name.as_str()).collect();
            let help = match closest(name, known.iter().copied()) {
                Some(b) => format!("\n  help: did you mean `{b}`?"),
                None if known.is_empty() => String::new(),
                None => format!("\n  help: available modules: {}", known.join(", ")),
            };
            DepsError::Usage(format!("unknown module `{name}`{help}"))
        });
    }
    if ws.modules.len() == 1 {
        return Ok(&ws.modules[0]);
    }
    if ws.modules.is_empty() {
        return Err(DepsError::Usage(format!(
            "the workspace has no modules (check `modules:` in {})",
            ws.settings_file()
        )));
    }
    // Infer from `start` if it is inside a module's directory.
    if let Ok(canon_start) = start.canonicalize() {
        let mut best: Option<(&Module, usize)> = None;
        for m in &ws.modules {
            let mdir = module_manifest_path(ws, m).parent().map(Path::to_path_buf).unwrap_or_else(|| ws.root.clone());
            if let Ok(canon_dir) = mdir.canonicalize()
                && canon_start.starts_with(&canon_dir)
            {
                let depth = canon_dir.components().count();
                if best.is_none_or(|(_, d)| depth > d) {
                    best = Some((m, depth));
                }
            }
        }
        if let Some((m, _)) = best {
            return Ok(m);
        }
    }
    let names: Vec<&str> = ws.modules.iter().map(|m| m.name.as_str()).collect();
    Err(DepsError::Usage(format!(
        "workspace has {} modules; pass `--module <name>` (or run from inside a module directory)\n  help: modules: {}",
        names.len(),
        names.join(", ")
    )))
}

/// Published artifact name for `coord` in `variant`.
pub(crate) fn artifact_name_for(variant: &Variant, coord: &Coord) -> String {
    match &variant.scala {
        Some(s) => coord.artifact_name(&s.full, variant.platform),
        None => coord.name.clone(),
    }
}

/// Checks if a coordinate matches a user-supplied selector (`org::name`, `org:name`, `name`, or
/// glob pattern containing `*`).
pub(crate) fn selector_matches_coord(selector: &str, coord: &Coord, artifact_name: &str) -> bool {
    let s = selector.trim();
    if s.is_empty() {
        return true;
    }
    let coord_str = coord.to_string();
    if s == coord_str || s == format!("{}:{}", coord.org, coord.name) || s == format!("{}:{artifact_name}", coord.org) {
        return true;
    }
    if s == coord.name || s == artifact_name {
        return true;
    }
    if s.contains('*')
        && let Ok(glob) = globset::Glob::new(s).map(|g| g.compile_matcher())
    {
        return glob.is_match(&coord_str)
            || glob.is_match(format!("{}:{}", coord.org, coord.name))
            || glob.is_match(&coord.name);
    }
    false
}

/// Formats the target catalog name for display (`"default"` vs named catalog).
pub(crate) fn catalog_spec(catalog: Option<&str>) -> String {
    match catalog {
        None | Some("") | Some("default") => "catalog".to_string(),
        Some(name) => format!("catalog:{name}"),
    }
}

/// Normalizes `--catalog [NAME]` into `Option<Option<String>>` where `Some(None)` is the default
/// catalog and `Some(Some(name))` is a named catalog (rejecting `"default"` as a named catalog
/// key and routing it to the default catalog).
pub(crate) fn normalize_catalog_arg(raw: Option<String>) -> Result<Option<Option<String>>, DepsError> {
    let Some(val) = raw else {
        return Ok(None);
    };
    let trimmed = val.trim();
    if trimmed.is_empty() || trimmed == "default" {
        return Ok(Some(None));
    }
    if !trimmed.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')) {
        return Err(DepsError::Usage(format!("invalid catalog name `{trimmed}`; use letters, digits, `-`, or `_`")));
    }
    Ok(Some(Some(trimmed.to_string())))
}

/// Reads the workspace settings file name for user messages (`scpm-workspace.yaml` or `scpm.yaml`).
#[allow(dead_code)]
pub(crate) fn workspace_or_module_file(ws: &Workspace) -> &'static str {
    if ws.workspace_file.is_some() { WORKSPACE_FILE } else { MODULE_FILE }
}

/// Extracts a dependency version spec string from a raw YAML value (either a scalar `Ver` or a
/// detailed mapping's `version` field deserialized as `Ver`, matching workspace loading).
pub(crate) fn extract_dep_spec_str(val: &serde_yaml_ng::Value) -> Option<String> {
    match val {
        serde_yaml_ng::Value::Mapping(m) => {
            let v = m.get("version")?;
            serde_yaml_ng::from_value::<crate::version::Ver>(v.clone()).ok().map(|ver| ver.0)
        }
        other => serde_yaml_ng::from_value::<crate::version::Ver>(other.clone()).ok().map(|ver| ver.0),
    }
}

/// Held advisory lock on `.scpm/manifest.lock`, serializing manifest read/edit/write/rollback
/// across `scpm` processes and threads in one workspace.
pub(crate) struct ManifestLock(#[allow(dead_code)] std::fs::File);

/// Serializes manifest-mutating dependency commands (`add`, `remove`, `dedupe`, `update`) across
/// processes and threads in one workspace using `.scpm/manifest.lock` (distinct from
/// `.scpm/install.lock` so lock ordering is always `manifest.lock -> install.lock`).
pub(crate) fn acquire_manifest_lock(root: &Path) -> Result<ManifestLock, DepsError> {
    let dir = root.join(".scpm");
    std::fs::create_dir_all(&dir).map_err(|e| DepsError::Command(format!("cannot create {}: {e}", dir.display())))?;
    let path = dir.join("manifest.lock");
    let err = |e: std::io::Error| DepsError::Command(format!("cannot lock {}: {e}", path.display()));
    let file =
        std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path).map_err(err)?;
    match file.try_lock() {
        Ok(()) => return Ok(ManifestLock(file)),
        Err(std::fs::TryLockError::WouldBlock) => {
            eprintln!("waiting for another scpm manifest edit in this workspace to finish…");
            let _ = std::io::Write::flush(&mut std::io::stderr());
        }
        Err(std::fs::TryLockError::Error(e)) => return Err(err(e)),
    }
    loop {
        match file.lock() {
            Ok(()) => return Ok(ManifestLock(file)),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(err(e)),
        }
    }
}

/// A staged manifest replacement paired with the exact bytes originally read from disk.
pub(crate) struct StagedFile {
    pub path: PathBuf,
    pub original: Vec<u8>,
    pub updated: String,
}

fn rollback_summary(undo_errs: &[WriteError]) -> String {
    let joined = undo_errs.iter().map(|e| e.0.as_str()).collect::<Vec<_>>().join("; ");
    format!("rollback also failed: {joined}")
}

fn attach_rollback_to_write(e: WriteError, undo_errs: &[WriteError]) -> DepsError {
    if undo_errs.is_empty() {
        e.into()
    } else {
        DepsError::Command(format!("{}; {}", e.0, rollback_summary(undo_errs)))
    }
}

fn attach_rollback_to_install(err: InstallError, undo_errs: &[WriteError]) -> InstallError {
    if undo_errs.is_empty() {
        return err;
    }
    let summary = rollback_summary(undo_errs);
    match err {
        InstallError::MachineConfig(mut diags) => {
            diags.push(crate::diag::Diagnostic::new(summary));
            InstallError::MachineConfig(diags)
        }
        InstallError::Workspace(mut diags) => {
            diags.push(crate::diag::Diagnostic::new(summary));
            InstallError::Workspace(diags)
        }
        InstallError::Repo(crate::repo::RepoError::CredentialClash(mut diag)) => {
            diag.message = format!("{}; {summary}", diag.message);
            InstallError::Repo(crate::repo::RepoError::CredentialClash(diag))
        }
        InstallError::Repo(crate::repo::RepoError::Config(msg)) => {
            InstallError::Repo(crate::repo::RepoError::Config(format!("{msg}; {summary}")))
        }
        InstallError::Resolve(msg) => InstallError::Resolve(format!("{msg}\n  error: {summary}")),
        InstallError::Unsupported(msg) => InstallError::Unsupported(format!("{msg}\n  error: {summary}")),
        InstallError::Systems(msg) => InstallError::Systems(format!("{msg}\n  error: {summary}")),
        InstallError::WithNotice { error, notice } => {
            InstallError::WithNotice { error: Box::new(attach_rollback_to_install(*error, undo_errs)), notice }
        }
        other => InstallError::WithNotice { error: Box::new(other), notice: summary },
    }
}

/// Writes `staged` manifest edits with compare-before-write protection, validates the resulting
/// workspace, optionally runs `install::install` with `scpm-lock.yaml` snapshotted into the same
/// journal, and rolls back BOTH manifests and `scpm-lock.yaml` cleanly on any failure (including
/// post-lockfile restore failures).
///
/// Requires a held [`ManifestLock`] so compare-and-write and undo-check-and-restore are
/// coordinated across `scpm` processes (external editors outside `scpm`'s lock can still race).
pub(crate) fn commit_manifests_and_install(
    root: &Path,
    _lock: &ManifestLock,
    staged: &[StagedFile],
    install_opts: Option<crate::install::InstallOptions>,
) -> Result<(Option<crate::install::InstallSummary>, Option<Workspace>), DepsError> {
    let mut journal = crate::journal::Writer::default();

    for file in staged {
        if let Err(e) = journal.replace_checked(&file.path, &file.original, &file.updated) {
            let undo_errs = journal.undo();
            return Err(attach_rollback_to_write(e, &undo_errs));
        }
    }

    let reloaded = if !staged.is_empty() || install_opts.is_some() {
        match crate::workspace::load(root).and_then(|w| crate::graph::Graph::build(&w).map(|g| (w, g))) {
            Ok(pair) => Some(pair),
            Err(mut diags) => {
                let undo_errs = journal.undo();
                if !undo_errs.is_empty() {
                    diags.push(crate::diag::Diagnostic::new(rollback_summary(&undo_errs)));
                }
                return Err(DepsError::Config(diags));
            }
        }
    } else {
        None
    };

    let Some(opts) = install_opts else {
        return Ok((None, reloaded.map(|(w, _)| w)));
    };

    let (new_ws, new_graph) = reloaded.expect("workspace loaded for install");
    let lock_path = root.join(crate::lockfile::LOCK_FILE);
    if let Err(e) = journal.snapshot_file(&lock_path) {
        let undo_errs = journal.undo();
        return Err(attach_rollback_to_write(e, &undo_errs));
    }

    match crate::install::install(&new_ws, &new_graph, opts) {
        Ok(summary) => Ok((Some(summary), Some(new_ws))),
        Err(e) => {
            let undo_errs = journal.undo();
            Err(DepsError::Install(attach_rollback_to_install(e, &undo_errs)))
        }
    }
}
