//! `scpm import sbt`: converts an existing sbt build (`build.sbt`, `project/plugins.sbt`,
//! `project/build.properties`, `project/*.scala`) into `scpm-workspace.yaml` and `scpm.yaml`
//! manifests.
//!
//! All generated YAML files are deserialized against [`WorkspaceFile`] / [`ModuleFile`] and
//! validated with [`crate::workspace::load`] and [`crate::graph::Graph::build`] before returning.
//! Existing `scpm.yaml` / `scpm-workspace.yaml` files are never overwritten unless `--force` is
//! passed, and `--dry-run` previews planned files and warnings without modifying the output
//! directory (validation still uses temporary storage).

pub mod emit;
pub mod extract;
pub mod parser;
pub mod plugins;

use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::{Component, Path, PathBuf};

use serde::Serialize;
use sha2::{Digest as _, Sha256};

use crate::config::{MODULE_FILE, ModuleFile, WORKSPACE_FILE, WorkspaceFile};
use crate::diag::{Diagnostic, Diagnostics};
use crate::graph::Graph;
use crate::workspace;

use self::emit::{EmissionPlan, EmittedFile};
use self::plugins::{PluginMapping, PluginStatus};

/// Options for `scpm import sbt`.
#[derive(Debug, Default, Clone)]
pub struct ImportOptions {
    /// Preview planned files and warnings without modifying the output directory
    /// (validation still uses temporary storage).
    pub dry_run: bool,
    /// Overwrite existing `scpm.yaml` / `scpm-workspace.yaml` files.
    pub force: bool,
    /// Write generated manifests into this directory instead of the sbt project root.
    pub output: Option<PathBuf>,
}

/// A structured warning produced during sbt import.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportWarning {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    pub kind: &'static str,
    pub message: String,
}

/// Summary of one imported module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportedModuleSummary {
    pub name: String,
    pub dir: String,
    pub scala: Vec<String>,
    pub platforms: Vec<String>,
}

/// One file created or planned by `scpm import sbt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportedFile {
    pub path: String,
    /// `"create"` or `"overwrite"`.
    pub action: &'static str,
}

/// Structured report for `scpm import sbt` (used directly for `--json`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportReport {
    /// `"single-module"` or `"workspace"`.
    pub kind: &'static str,
    #[serde(serialize_with = "crate::diag::ser_path")]
    pub source: PathBuf,
    #[serde(serialize_with = "crate::diag::ser_path")]
    pub output: PathBuf,
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sbt_version: Option<String>,
    pub modules: Vec<ImportedModuleSummary>,
    /// Relative paths of files written (or planned in `--dry-run`).
    pub created: Vec<String>,
    pub files: Vec<ImportedFile>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<PluginMapping>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<ImportWarning>,
    /// Planned file contents (only populated for text rendering in `--dry-run`, omitted from JSON).
    #[serde(skip)]
    pub planned_contents: Vec<(String, String)>,
}

#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    /// Bad arguments, missing `build.sbt`, or existing manifests without `--force`.
    #[error("{0}")]
    Usage(String),
    #[error("{0}")]
    Io(String),
    /// Generated manifests failed deserialization or `workspace::load`; changes were rolled back.
    #[error("generated manifests failed validation, so no changes were kept")]
    Invalid(Diagnostics),
}

/// Imports an sbt project at `source_dir`.
pub fn import_sbt(source_dir: &Path, opts: &ImportOptions) -> Result<ImportReport, ImportError> {
    if !source_dir.exists() {
        return Err(ImportError::Usage(format!("{} does not exist", source_dir.display())));
    }
    if !source_dir.is_dir() {
        return Err(ImportError::Usage(format!("{} is a file, not a directory", source_dir.display())));
    }
    let source = source_dir
        .canonicalize()
        .map_err(|e| ImportError::Io(format!("cannot access {}: {e}", source_dir.display())))?;

    let root_sbt_paths = collect_sbt_files(&source)?;
    if root_sbt_paths.is_empty() {
        return Err(ImportError::Usage(format!(
            "no `build.sbt` (or `*.sbt` file) found in {}\n  help: pass the path to an sbt project directory",
            source.display()
        )));
    }

    let project_dir = source.join("project");
    let sbt_version = read_optional_file(&project_dir.join("build.properties"))?
        .and_then(|txt| extract::parse_build_properties(&txt));

    let plugin_sbt_paths = if project_dir.is_dir() { collect_sbt_files(&project_dir)? } else { Vec::new() };
    let project_scala_paths =
        if project_dir.is_dir() { collect_project_scala_files(&project_dir)? } else { Vec::new() };

    type ParsedSource = (String, Vec<parser::Spanned<parser::Stmt>>);
    let parse_list = |paths: &[PathBuf]| -> Result<Vec<ParsedSource>, ImportError> {
        let mut out = Vec::with_capacity(paths.len());
        for p in paths {
            let text =
                fs::read_to_string(p).map_err(|e| ImportError::Io(format!("cannot read {}: {e}", p.display())))?;
            let rel = crate::diag::slash_path(p.strip_prefix(&source).unwrap_or(p));
            let stmts = parser::parse_file(&text);
            out.push((rel, stmts));
        }
        Ok(out)
    };

    let project_scala = parse_list(&project_scala_paths)?;
    let plugin_sbt = parse_list(&plugin_sbt_paths)?;
    let root_sbt = parse_list(&root_sbt_paths)?;

    let output_dir = match &opts.output {
        Some(out) => {
            if out.is_file() {
                return Err(ImportError::Usage(format!("--output {}: is a file, not a directory", out.display())));
            }
            if out.exists() {
                out.canonicalize().map_err(|e| ImportError::Io(format!("cannot access {}: {e}", out.display())))?
            } else if out.is_relative() {
                std::env::current_dir()
                    .map_err(|e| ImportError::Io(format!("cannot determine current directory: {e}")))?
                    .join(out)
            } else {
                out.clone()
            }
        }
        None => source.clone(),
    };

    let mut build = extract::extract_build(sbt_version, &project_scala, &plugin_sbt, &root_sbt);
    let mut warnings = std::mem::take(&mut build.warnings);
    let plan = emit::build_plan(&source, &output_dir, &build, &mut warnings);

    // Reject any relative output path that escapes the output root (via `..`, absolute paths,
    // or symlinks redirecting outside the root) before validation or writing.
    for f in &plan.files {
        ensure_no_symlink_escape(&output_dir, &f.rel_path)?;
    }

    // Validate every generated file in isolation and via `workspace::load` + `Graph::build`.
    validate_plan(&plan)?;

    // Determine create vs overwrite for each planned file and check overwrite protection.
    let mut existing = Vec::new();
    let mut file_records = Vec::with_capacity(plan.files.len());
    for f in &plan.files {
        let dest = join_safe_rel_path(&output_dir, &f.rel_path)?;
        let exists = dest.exists();
        if exists {
            existing.push(f.rel_path.clone());
        }
        file_records
            .push(ImportedFile { path: f.rel_path.clone(), action: if exists { "overwrite" } else { "create" } });
    }

    // Also guard against leaving a stale conflicting root manifest (e.g., scpm-workspace.yaml when emitting single-module)
    if !opts.dry_run && !opts.force {
        for root_manifest in [WORKSPACE_FILE, MODULE_FILE] {
            if output_dir.join(root_manifest).exists() && !existing.iter().any(|e| e == root_manifest) {
                existing.push(root_manifest.to_string());
            }
        }
    }

    if !existing.is_empty() && !opts.force && !opts.dry_run {
        return Err(ImportError::Usage(format!(
            "refusing to overwrite existing scpm manifest(s) in {}: {}\n  help: pass --force to overwrite, or --dry-run to preview",
            output_dir.display(),
            existing.join(", ")
        )));
    }

    let created: Vec<String> = plan.files.iter().map(|f| f.rel_path.clone()).collect();
    let planned_contents: Vec<(String, String)> = if opts.dry_run {
        plan.files.iter().map(|f| (f.rel_path.clone(), f.content.clone())).collect()
    } else {
        Vec::new()
    };

    if !opts.dry_run {
        write_plan_transactional(&output_dir, &plan, opts.force)?;
        // Canonicalize output_dir now that it definitely exists
    }

    let final_output = if output_dir.exists() { output_dir.canonicalize().unwrap_or(output_dir) } else { output_dir };

    Ok(ImportReport {
        kind: plan.kind,
        source,
        output: final_output,
        dry_run: opts.dry_run,
        sbt_version: build.sbt_version,
        modules: plan.modules,
        created,
        files: file_records,
        plugins: build.plugins.mappings,
        warnings,
        planned_contents,
    })
}

/// Deserializes every emitted file against scpm's config structs and validates the whole
/// generated workspace with `workspace::load` and `Graph::build` in a temporary directory.
fn validate_plan(plan: &EmissionPlan) -> Result<(), ImportError> {
    // 1. Direct struct deserialization check on every emitted file
    for f in &plan.files {
        if f.is_workspace_file {
            serde_yaml_ng::from_str::<WorkspaceFile>(&f.content)
                .map_err(|e| ImportError::Invalid(Diagnostic::from_yaml_syntax(Path::new(&f.rel_path), e).into()))?;
        } else if !f.is_single_module {
            serde_yaml_ng::from_str::<ModuleFile>(&f.content)
                .map_err(|e| ImportError::Invalid(Diagnostic::from_yaml_syntax(Path::new(&f.rel_path), e).into()))?;
        }
    }

    // 2. Full `workspace::load` + `Graph::build` check in an isolated temp directory whose
    // basename is a valid scpm module name (unlike `.tmpXXXXXX`).
    let tmp = tempfile::tempdir().map_err(|e| ImportError::Io(format!("cannot create temp dir: {e}")))?;
    let val_dir = tmp.path().join("project");
    fs::create_dir_all(&val_dir).map_err(|e| ImportError::Io(format!("cannot create temp dir: {e}")))?;
    write_files_to_dir(&val_dir, &plan.files)?;

    let ws = workspace::load(&val_dir).map_err(ImportError::Invalid)?;
    Graph::build(&ws).map_err(ImportError::Invalid)?;
    Ok(())
}

fn write_files_to_dir(root: &Path, files: &[EmittedFile]) -> Result<(), ImportError> {
    for f in files {
        let dest = ensure_no_symlink_escape(root, &f.rel_path)?;
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| ImportError::Io(format!("cannot create {}: {e}", parent.display())))?;
        }
        fs::write(&dest, &f.content).map_err(|e| ImportError::Io(format!("cannot write {}: {e}", dest.display())))?;
    }
    Ok(())
}

/// Acquires an exclusive advisory lock keyed to `canon_root` so concurrent `scpm import sbt`
/// runs targeting the same output directory cannot interleave writes or rollbacks.
fn acquire_output_lock(canon_root: &Path) -> Result<fs::File, ImportError> {
    let mut hasher = Sha256::new();
    hasher.update(canon_root.as_os_str().as_encoded_bytes());
    #[cfg(unix)]
    {
        // Include UID so different users on a shared `/tmp` never collide on the same lock file.
        // SAFETY: `geteuid` has no preconditions and always succeeds.
        let uid = unsafe { libc::geteuid() };
        hasher.update(uid.to_le_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for b in &digest[..16] {
        let _ = write!(hex, "{b:02x}");
    }
    let lock_dir = dirs::cache_dir()
        .map(|d| d.join("scpm").join("locks"))
        .filter(|d| fs::create_dir_all(d).is_ok())
        .unwrap_or_else(std::env::temp_dir);
    let lock_path = lock_dir.join(format!("scpm-import-{hex}.lock"));
    let mut opts = fs::OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts
        .open(&lock_path)
        .map_err(|e| ImportError::Io(format!("cannot open import lock {}: {e}", lock_path.display())))?;
    file.lock().map_err(|e| ImportError::Io(format!("cannot lock {}: {e}", lock_path.display())))?;
    Ok(file)
}

fn open_create_new_nofollow(path: &Path) -> io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path)
}

fn read_file_nofollow(path: &Path) -> Result<Option<Vec<u8>>, ImportError> {
    #[cfg(not(unix))]
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(ImportError::Usage(format!("refusing to write through symlink `{}`", path.display())));
        }
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ImportError::Io(format!("cannot inspect {}: {e}", path.display()))),
    }

    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = match opts.open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            return Err(ImportError::Usage(format!("refusing to write through symlink `{}`", path.display())));
        }
        Err(e) => return Err(ImportError::Io(format!("cannot read existing {}: {e}", path.display()))),
    };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| ImportError::Io(format!("cannot read existing {}: {e}", path.display())))?;
    Ok(Some(bytes))
}

/// Stages `bytes` into a new sibling temporary file in the destination's canonical parent
/// directory and atomically renames it into place so existing hard links retain their original
/// contents and symlinks are never followed.
fn write_staged_atomic(canon_root: &Path, rel_path: &str, bytes: &[u8]) -> Result<PathBuf, ImportError> {
    let dest = ensure_no_symlink_escape(canon_root, rel_path)?;
    let parent = dest
        .parent()
        .ok_or_else(|| ImportError::Io(format!("destination `{}` has no parent directory", dest.display())))?;
    let canon_parent =
        parent.canonicalize().map_err(|e| ImportError::Io(format!("cannot access {}: {e}", parent.display())))?;
    if !canon_parent.starts_with(canon_root) {
        return Err(ImportError::Usage(format!(
            "refusing to write outside output root {}: `{rel_path}` resolves outside root",
            canon_root.display(),
        )));
    }
    let existing_perms = match fs::symlink_metadata(&dest) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(ImportError::Usage(format!("refusing to write through symlink `{}`", dest.display())));
        }
        Ok(meta) => Some(meta.permissions()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(ImportError::Io(format!("cannot inspect {}: {e}", dest.display()))),
    };

    let mut tmp = tempfile::Builder::new()
        .prefix(".scpm-import-")
        .tempfile_in(&canon_parent)
        .map_err(|e| ImportError::Io(format!("cannot stage file in {}: {e}", canon_parent.display())))?;
    tmp.write_all(bytes)
        .and_then(|()| tmp.flush())
        .map_err(|e| ImportError::Io(format!("cannot write staged file for {}: {e}", dest.display())))?;
    if let Some(perms) = existing_perms {
        fs::set_permissions(tmp.path(), perms)
            .map_err(|e| ImportError::Io(format!("cannot preserve permissions for {}: {e}", dest.display())))?;
    }

    // Re-verify path components and root containment immediately before renaming into place.
    let dest = ensure_no_symlink_escape(canon_root, rel_path)?;
    let check_parent = dest
        .parent()
        .ok_or_else(|| ImportError::Io(format!("destination `{}` has no parent directory", dest.display())))?
        .canonicalize()
        .map_err(|e| ImportError::Io(format!("cannot access parent of {}: {e}", dest.display())))?;
    if !check_parent.starts_with(canon_root) {
        return Err(ImportError::Usage(format!(
            "refusing to write outside output root {}: `{rel_path}` resolves outside root",
            canon_root.display(),
        )));
    }
    tmp.persist(&dest).map_err(|e| ImportError::Io(format!("cannot replace {}: {}", dest.display(), e.error)))?;
    Ok(dest)
}

enum UndoOp {
    RemoveDir(PathBuf),
    RemoveFile { path: PathBuf, rel_path: String, written_bytes: Vec<u8> },
    RestoreFile { path: PathBuf, rel_path: String, prev_bytes: Vec<u8>, written_bytes: Vec<u8> },
}

fn rollback_undo_ops(canon_root: Option<&Path>, ops: Vec<UndoOp>) {
    for op in ops.into_iter().rev() {
        match op {
            UndoOp::RemoveDir(d) => {
                if fs::symlink_metadata(&d).is_ok_and(|m| !m.file_type().is_symlink()) {
                    let _ = fs::remove_dir(&d);
                }
            }
            UndoOp::RemoveFile { path, rel_path, written_bytes } => {
                if let Some(root) = canon_root
                    && ensure_no_symlink_escape(root, &rel_path).is_ok()
                    && read_file_nofollow(&path).ok().flatten().as_deref() == Some(written_bytes.as_slice())
                {
                    let _ = fs::remove_file(&path);
                }
            }
            UndoOp::RestoreFile { path, rel_path, prev_bytes, written_bytes } => {
                if let Some(root) = canon_root
                    && ensure_no_symlink_escape(root, &rel_path).is_ok()
                    && read_file_nofollow(&path).ok().flatten().as_deref() == Some(written_bytes.as_slice())
                {
                    let _ = write_staged_atomic(root, &rel_path, &prev_bytes);
                }
            }
        }
    }
}

/// Writes all planned files with full rollback on any I/O error or post-write validation failure.
fn write_plan_transactional(output_dir: &Path, plan: &EmissionPlan, force: bool) -> Result<(), ImportError> {
    let abs_output = if output_dir.is_relative() {
        std::env::current_dir()
            .map_err(|e| ImportError::Io(format!("cannot determine current directory: {e}")))?
            .join(output_dir)
    } else {
        output_dir.to_path_buf()
    };

    let mut undo_stack: Vec<UndoOp> = Vec::new();

    fn create_dirs(dir: &Path, undo_stack: &mut Vec<UndoOp>) -> Result<(), ImportError> {
        let missing: Vec<PathBuf> =
            dir.ancestors().take_while(|a| !a.as_os_str().is_empty() && !a.exists()).map(Path::to_path_buf).collect();
        for d in missing.into_iter().rev() {
            match fs::create_dir(&d) {
                Ok(()) => undo_stack.push(UndoOp::RemoveDir(d)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && d.is_dir() => {}
                Err(e) => return Err(ImportError::Io(format!("cannot create {}: {e}", d.display()))),
            }
        }
        Ok(())
    }

    let mut canon_root_holder: Option<PathBuf> = None;
    let mut _lock_guard: Option<fs::File> = None;

    let result: Result<(), ImportError> = (|| {
        create_dirs(&abs_output, &mut undo_stack)?;
        let canon_root = abs_output
            .canonicalize()
            .map_err(|e| ImportError::Io(format!("cannot access {}: {e}", abs_output.display())))?;
        _lock_guard = Some(acquire_output_lock(&canon_root)?);
        canon_root_holder = Some(canon_root.clone());

        for f in &plan.files {
            let dest = ensure_no_symlink_escape(&canon_root, &f.rel_path)?;
            if let Some(parent) = dest.parent() {
                create_dirs(parent, &mut undo_stack)?;
                let canon_parent = parent
                    .canonicalize()
                    .map_err(|e| ImportError::Io(format!("cannot access {}: {e}", parent.display())))?;
                if !canon_parent.starts_with(&canon_root) {
                    return Err(ImportError::Usage(format!(
                        "refusing to write outside output root {}: `{}` resolves outside root",
                        canon_root.display(),
                        f.rel_path
                    )));
                }
            }
            // Re-verify all components and that the destination itself is not a symlink.
            let dest = ensure_no_symlink_escape(&canon_root, &f.rel_path)?;

            if !force {
                let mut file = open_create_new_nofollow(&dest).map_err(|e| {
                    if e.kind() == io::ErrorKind::AlreadyExists {
                        ImportError::Usage(format!(
                            "refusing to overwrite existing scpm manifest(s) in {}: {}\n  help: pass --force to overwrite, or --dry-run to preview",
                            output_dir.display(),
                            f.rel_path
                        ))
                    } else {
                        #[cfg(unix)]
                        if e.raw_os_error() == Some(libc::ELOOP) {
                            return ImportError::Usage(format!(
                                "refusing to write through symlink `{}`",
                                dest.display()
                            ));
                        }
                        ImportError::Io(format!("cannot write {}: {e}", dest.display()))
                    }
                })?;
                if let Err(e) = file.write_all(f.content.as_bytes()).and_then(|()| file.flush()) {
                    drop(file);
                    let _ = fs::remove_file(&dest);
                    return Err(ImportError::Io(format!("cannot write {}: {e}", dest.display())));
                }
                undo_stack.push(UndoOp::RemoveFile {
                    path: dest,
                    rel_path: f.rel_path.clone(),
                    written_bytes: f.content.as_bytes().to_vec(),
                });
            } else {
                let prev = read_file_nofollow(&dest)?;
                let written_dest = write_staged_atomic(&canon_root, &f.rel_path, f.content.as_bytes())?;
                match prev {
                    Some(prev_bytes) => undo_stack.push(UndoOp::RestoreFile {
                        path: written_dest,
                        rel_path: f.rel_path.clone(),
                        prev_bytes,
                        written_bytes: f.content.as_bytes().to_vec(),
                    }),
                    None => undo_stack.push(UndoOp::RemoveFile {
                        path: written_dest,
                        rel_path: f.rel_path.clone(),
                        written_bytes: f.content.as_bytes().to_vec(),
                    }),
                }
            }
        }
        // Final on-disk workspace::load + Graph::build verification.
        let ws = workspace::load(&canon_root).map_err(ImportError::Invalid)?;
        Graph::build(&ws).map_err(ImportError::Invalid)?;
        Ok(())
    })();

    if result.is_err() {
        rollback_undo_ops(canon_root_holder.as_deref(), undo_stack);
    }
    drop(_lock_guard);
    result
}

/// Validates and splits a `/`-separated relative path into safe normal OS path segments,
/// rejecting absolute paths, drive prefixes, and `..` parent traversal.
fn parse_safe_rel_segments(rel: &str) -> Result<Vec<&str>, ImportError> {
    if rel.is_empty() || rel.starts_with('/') || rel.starts_with('\\') || Path::new(rel).is_absolute() {
        return Err(ImportError::Usage(format!("refusing to write outside output root: `{rel}` is an absolute path")));
    }
    let mut segments = Vec::new();
    for segment in rel.split(['/', '\\']) {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(ImportError::Usage(format!(
                "refusing to write outside output root: `{rel}` contains a `..` parent component"
            )));
        }
        let mut comps = Path::new(segment).components();
        match (comps.next(), comps.next()) {
            (Some(Component::Normal(_)), None) => segments.push(segment),
            _ => {
                return Err(ImportError::Usage(format!(
                    "refusing to write outside output root: `{rel}` contains an unsafe path component `{segment}`"
                )));
            }
        }
    }
    if segments.is_empty() {
        return Err(ImportError::Usage(format!("refusing to write to invalid relative path `{rel}`")));
    }
    Ok(segments)
}

/// Joins a validated `/`-separated relative path onto `base` using OS path components (never literal `/`).
fn join_safe_rel_path(base: &Path, rel: &str) -> Result<PathBuf, ImportError> {
    let segments = parse_safe_rel_segments(rel)?;
    let mut p = base.to_path_buf();
    for seg in segments {
        p.push(seg);
    }
    Ok(p)
}

/// Joins a validated relative path onto `root` and verifies that no existing symlink along the
/// path or at the destination can redirect writes outside `root`.
fn ensure_no_symlink_escape(root: &Path, rel: &str) -> Result<PathBuf, ImportError> {
    let segments = parse_safe_rel_segments(rel)?;
    let mut dest = root.to_path_buf();
    for seg in &segments {
        dest.push(seg);
    }

    if !root.exists() {
        return Ok(dest);
    }
    let canon_root =
        root.canonicalize().map_err(|e| ImportError::Io(format!("cannot access {}: {e}", root.display())))?;

    let mut cur = canon_root.clone();
    for (idx, seg) in segments.iter().enumerate() {
        cur.push(seg);
        let is_last = idx + 1 == segments.len();
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    if is_last {
                        return Err(ImportError::Usage(format!(
                            "refusing to write through symlink `{}`",
                            cur.display()
                        )));
                    }
                    let resolved = cur.canonicalize().map_err(|e| {
                        ImportError::Usage(format!("refusing to write through broken symlink `{}`: {e}", cur.display()))
                    })?;
                    if !resolved.starts_with(&canon_root) {
                        return Err(ImportError::Usage(format!(
                            "refusing to write outside output root {}: `{}` resolves to {}",
                            canon_root.display(),
                            cur.display(),
                            resolved.display()
                        )));
                    }
                    return Err(ImportError::Usage(format!("refusing to write through symlink `{}`", cur.display())));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => break,
            Err(e) => return Err(ImportError::Io(format!("cannot inspect {}: {e}", cur.display()))),
        }
    }

    let mut canon_dest = canon_root;
    for seg in &segments {
        canon_dest.push(seg);
    }
    Ok(canon_dest)
}

fn collect_sbt_files(dir: &Path) -> Result<Vec<PathBuf>, ImportError> {
    let mut files = Vec::new();
    let entries = fs::read_dir(dir).map_err(|e| ImportError::Io(format!("cannot read {}: {e}", dir.display())))?;
    for entry in entries {
        let entry = entry.map_err(|e| ImportError::Io(format!("cannot read {}: {e}", dir.display())))?;
        let path = entry.path();
        if path.is_file() && path.extension().is_some_and(|ext| ext == "sbt") {
            files.push(path);
        }
    }
    // Sort deterministically, placing `build.sbt` / `plugins.sbt` first.
    files.sort_by(|a, b| {
        let rank = |p: &Path| match p.file_name().and_then(|n| n.to_str()) {
            Some("build.sbt" | "plugins.sbt") => 0u8,
            _ => 1u8,
        };
        rank(a).cmp(&rank(b)).then_with(|| a.file_name().cmp(&b.file_name()))
    });
    Ok(files)
}

fn collect_project_scala_files(project_dir: &Path) -> Result<Vec<PathBuf>, ImportError> {
    let mut files = Vec::new();
    collect_scala_recursive(project_dir, &mut files)?;
    files.sort();
    Ok(files)
}

fn collect_scala_recursive(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), ImportError> {
    let entries = fs::read_dir(dir).map_err(|e| ImportError::Io(format!("cannot read {}: {e}", dir.display())))?;
    for entry in entries {
        let entry = entry.map_err(|e| ImportError::Io(format!("cannot read {}: {e}", dir.display())))?;
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if path.is_dir() {
            if matches!(name_str.as_ref(), "target" | "project" | ".bsp" | ".bloop" | ".metals") {
                continue;
            }
            collect_scala_recursive(&path, out)?;
        } else if path.is_file() && path.extension().is_some_and(|ext| ext == "scala") {
            out.push(path);
        }
    }
    Ok(())
}

fn read_optional_file(path: &Path) -> Result<Option<String>, ImportError> {
    match fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ImportError::Io(format!("cannot read {}: {e}", path.display()))),
    }
}

/// Formats a human-readable summary of the sbt import result.
pub fn render_text(report: &ImportReport) -> String {
    let mut out = String::new();
    let verb = if report.dry_run { "Planned sbt import (dry run)" } else { "Imported sbt build" };
    let sbt_note = report.sbt_version.as_deref().map(|v| format!(" (sbt {v})")).unwrap_or_default();
    let _ = writeln!(out, "{verb}{sbt_note} as {} in {}", report.kind, report.output.display());

    if !report.modules.is_empty() {
        let _ = writeln!(out, "\nModules ({}):", report.modules.len());
        for m in &report.modules {
            let scala = m.scala.join(", ");
            let plats = m.platforms.join(", ");
            let _ = writeln!(out, "  {}  ({})  scala=[{scala}]  platforms=[{plats}]", m.name, m.dir);
        }
    }

    let _ = writeln!(out, "\nFiles ({}):", report.files.len());
    for f in &report.files {
        let marker = if f.action == "overwrite" { "~" } else { "+" };
        let _ = writeln!(out, "  {marker} {}", f.path);
    }

    if report.dry_run && !report.planned_contents.is_empty() {
        for (path, content) in &report.planned_contents {
            let _ = writeln!(out, "\n--- {path} ---");
            out.push_str(content);
            if !content.ends_with('\n') {
                out.push('\n');
            }
        }
    }

    if !report.plugins.is_empty() {
        let _ = writeln!(out, "\nPlugins ({}):", report.plugins.len());
        for p in &report.plugins {
            let tag = match p.status {
                PluginStatus::Mapped => "mapped",
                PluginStatus::Info => "info",
                PluginStatus::Warning => "warning",
            };
            let _ = writeln!(out, "  [{tag}] {}:{} ({}): {}", p.org, p.name, p.version, p.note);
        }
    }

    if !report.warnings.is_empty() {
        let _ = writeln!(out, "\nWarnings ({}):", report.warnings.len());
        for w in &report.warnings {
            let loc = match (&w.file, w.line) {
                (Some(f), Some(l)) => format!("{f}:{l}: "),
                (Some(f), None) => format!("{f}: "),
                _ => String::new(),
            };
            let _ = writeln!(out, "  warning: {loc}{}", w.message);
        }
    }

    if report.dry_run {
        let _ = writeln!(
            out,
            "\nDry run complete: no files were written to the output directory. Re-run without --dry-run to apply."
        );
    } else {
        let _ = writeln!(out, "\nNext:\n  scpm install\n  scpm compile\n  scpm test");
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_settings_val_and_version_conflict_alignment() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("My App");
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join("build.sbt"),
            r#"
val commonSettings = Seq(
  organization := "com.acme",
  scalacOptions ++= Seq("-deprecation"),
)

lazy val a = (project in file("a"))
  .settings(
    commonSettings,
    scalaVersion := "3.3.4",
    libraryDependencies ++= Seq(
      "org.typelevel" %% "cats-core" % "2.12.0",
      "org.typelevel" %% "cats-core" % "2.11.0" % Test,
    ),
  )

lazy val b = (project in file("b"))
  .settings(
    commonSettings,
    scalaVersion := "3.3.4",
  )
  .dependsOn(a)
"#,
        )
        .unwrap();

        let report = import_sbt(&root, &ImportOptions::default()).unwrap();
        assert_eq!(report.kind, "workspace");
        assert!(report.warnings.iter().any(|w| w.message.contains("conflicting versions")));
        let ws = workspace::load(&root).unwrap();
        assert_eq!(ws.modules.len(), 2);
        let a = ws.module("a").unwrap();
        assert_eq!(a.variants[0].organization.as_deref(), Some("com.acme"));
        assert_eq!(a.variants[0].scalac_options, ["-deprecation"]);
    }

    #[test]
    fn top_level_enable_plugins_scalajs_emits_js_platform() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("web-app");
        fs::create_dir_all(root.join("project")).unwrap();
        fs::write(root.join("project/plugins.sbt"), "addSbtPlugin(\"org.scala-js\" % \"sbt-scalajs\" % \"1.16.0\")\n")
            .unwrap();
        fs::write(
            root.join("build.sbt"),
            r#"
enablePlugins(ScalaJSPlugin)
scalaVersion := "3.3.4"
libraryDependencies += "org.scala-js" %%% "scalajs-dom" % "2.8.0"
"#,
        )
        .unwrap();

        let report = import_sbt(&root, &ImportOptions::default()).unwrap();
        assert_eq!(report.modules[0].platforms, ["js"]);
        let yaml = fs::read_to_string(root.join(MODULE_FILE)).unwrap();
        assert!(yaml.contains("platforms: [js]"), "{yaml}");
        assert!(yaml.contains("org.scala-js::scalajs-dom: 2.8.0"), "{yaml}");
    }

    #[test]
    fn missing_scala_version_defaults_with_warning_and_loads() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("minimal");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("build.sbt"), "name := \"minimal\"\n").unwrap();

        let report = import_sbt(&root, &ImportOptions::default()).unwrap();
        assert!(report.warnings.iter().any(|w| w.kind == "scala-version"));
        let ws = workspace::load(&root).unwrap();
        assert_eq!(ws.modules[0].name, "minimal");
    }

    #[test]
    fn write_plan_transactional_enforces_create_new_and_preserves_existing_file_on_rollback() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("ws");
        fs::create_dir_all(out.join("a")).unwrap();
        fs::create_dir_all(out.join("b")).unwrap();

        // Pre-create b/scpm.yaml; a/scpm.yaml does not exist yet.
        let sentinel = "# pre-existing b\nscala: 3.3.4\n";
        fs::write(out.join("b").join(MODULE_FILE), sentinel).unwrap();

        let plan = EmissionPlan {
            kind: "workspace",
            files: vec![
                EmittedFile {
                    rel_path: format!("a/{MODULE_FILE}"),
                    content: "scala: 3.3.4\n".to_string(),
                    is_workspace_file: false,
                    is_single_module: false,
                },
                EmittedFile {
                    rel_path: format!("b/{MODULE_FILE}"),
                    content: "scala: 2.13.16\n".to_string(),
                    is_workspace_file: false,
                    is_single_module: false,
                },
            ],
            modules: Vec::new(),
        };

        let err = write_plan_transactional(&out, &plan, false).unwrap_err();
        assert!(matches!(err, ImportError::Usage(_)), "{err:?}");
        // First file created by this call must be rolled back; pre-existing second file MUST remain intact!
        assert!(!out.join("a").join(MODULE_FILE).exists());
        assert_eq!(fs::read_to_string(out.join("b").join(MODULE_FILE)).unwrap(), sentinel);
    }

    #[test]
    fn join_safe_rel_path_rejects_traversal_and_absolute_paths() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(matches!(join_safe_rel_path(tmp.path(), "../scpm.yaml"), Err(ImportError::Usage(_))));
        assert!(matches!(join_safe_rel_path(tmp.path(), "a/../../scpm.yaml"), Err(ImportError::Usage(_))));
        assert!(matches!(join_safe_rel_path(tmp.path(), "/etc/scpm.yaml"), Err(ImportError::Usage(_))));
        assert!(matches!(join_safe_rel_path(tmp.path(), ""), Err(ImportError::Usage(_))));
        assert!(join_safe_rel_path(tmp.path(), "modules/core/scpm.yaml").is_ok());
    }

    #[test]
    fn write_plan_transactional_force_replaces_via_rename_preserving_hard_links() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("force-hardlink");
        fs::create_dir_all(&out).unwrap();

        let original = "scala: 2.13.16\n";
        let manifest = out.join(MODULE_FILE);
        let hardlink = out.join("scpm.yaml.hardlink");
        fs::write(&manifest, original).unwrap();
        fs::hard_link(&manifest, &hardlink).unwrap();

        let updated = "scala: 3.3.4\n";
        let plan = EmissionPlan {
            kind: "single-module",
            files: vec![EmittedFile {
                rel_path: MODULE_FILE.to_string(),
                content: updated.to_string(),
                is_workspace_file: false,
                is_single_module: true,
            }],
            modules: Vec::new(),
        };

        write_plan_transactional(&out, &plan, true).unwrap();
        assert_eq!(fs::read_to_string(&manifest).unwrap(), updated);
        // Hard-linked sibling must retain the original inode and contents (not truncated in place).
        assert_eq!(fs::read_to_string(&hardlink).unwrap(), original);
    }

    #[test]
    fn write_plan_transactional_force_rollback_restores_original_and_preserves_hard_link() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("force-rollback");
        fs::create_dir_all(&out).unwrap();

        let original = "scala: 2.13.16\n";
        let manifest = out.join(MODULE_FILE);
        let hardlink = out.join("scpm.yaml.hardlink");
        fs::write(&manifest, original).unwrap();
        fs::hard_link(&manifest, &hardlink).unwrap();

        // Invalid YAML triggers post-write workspace::load failure -> full rollback.
        let plan = EmissionPlan {
            kind: "single-module",
            files: vec![EmittedFile {
                rel_path: MODULE_FILE.to_string(),
                content: "scala: [unterminated\n".to_string(),
                is_workspace_file: false,
                is_single_module: true,
            }],
            modules: Vec::new(),
        };

        let err = write_plan_transactional(&out, &plan, true).unwrap_err();
        assert!(matches!(err, ImportError::Invalid(_)), "{err:?}");
        assert_eq!(fs::read_to_string(&manifest).unwrap(), original);
        assert_eq!(fs::read_to_string(&hardlink).unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn write_plan_transactional_force_refuses_symlink_destination() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("force-symlink");
        fs::create_dir_all(&out).unwrap();

        let outside = tmp.path().join("outside.yaml");
        fs::write(&outside, "secret: keep\n").unwrap();
        symlink(&outside, out.join(MODULE_FILE)).unwrap();

        let plan = EmissionPlan {
            kind: "single-module",
            files: vec![EmittedFile {
                rel_path: MODULE_FILE.to_string(),
                content: "scala: 3.3.4\n".to_string(),
                is_workspace_file: false,
                is_single_module: true,
            }],
            modules: Vec::new(),
        };

        let err = write_plan_transactional(&out, &plan, true).unwrap_err();
        assert!(matches!(err, ImportError::Usage(_)), "{err:?}");
        assert_eq!(fs::read_to_string(&outside).unwrap(), "secret: keep\n");
    }

    #[test]
    fn create_dirs_skips_empty_relative_ancestor() {
        let tmp = tempfile::tempdir().unwrap();
        // Verify relative path ancestors do not attempt to create `Path::new("")`.
        let rel = Path::new("exported/nested");
        let missing: Vec<PathBuf> =
            rel.ancestors().take_while(|a| !a.as_os_str().is_empty() && !a.exists()).map(Path::to_path_buf).collect();
        assert!(!missing.iter().any(|p| p.as_os_str().is_empty()), "{missing:?}");

        // Also exercise `write_plan_transactional` with a nested non-existent output dir.
        let out = tmp.path().join("missing-parent/exported");
        let plan = EmissionPlan {
            kind: "single-module",
            files: vec![EmittedFile {
                rel_path: MODULE_FILE.to_string(),
                content: "scala: 3.3.4\n".to_string(),
                is_workspace_file: false,
                is_single_module: true,
            }],
            modules: Vec::new(),
        };
        write_plan_transactional(&out, &plan, false).unwrap();
        assert!(out.join(MODULE_FILE).is_file());
    }

    #[test]
    fn rollback_skips_files_modified_by_concurrent_process() {
        let tmp = tempfile::tempdir().unwrap();
        let out = tmp.path().join("concurrent-rollback");
        fs::create_dir_all(&out).unwrap();
        let canon_root = out.canonicalize().unwrap();

        let created = canon_root.join("created.yaml");
        let overwritten = canon_root.join("overwritten.yaml");
        let untouched = canon_root.join("untouched.yaml");

        // Simulate concurrent edits after our write:
        fs::write(&created, b"concurrent-created\n").unwrap();
        fs::write(&overwritten, b"concurrent-overwritten\n").unwrap();
        fs::write(&untouched, b"written-by-us\n").unwrap();

        let ops = vec![
            UndoOp::RemoveFile {
                path: created.clone(),
                rel_path: "created.yaml".to_string(),
                written_bytes: b"written-by-us\n".to_vec(),
            },
            UndoOp::RestoreFile {
                path: overwritten.clone(),
                rel_path: "overwritten.yaml".to_string(),
                prev_bytes: b"old-content\n".to_vec(),
                written_bytes: b"written-by-us\n".to_vec(),
            },
            UndoOp::RemoveFile {
                path: untouched.clone(),
                rel_path: "untouched.yaml".to_string(),
                written_bytes: b"written-by-us\n".to_vec(),
            },
        ];

        rollback_undo_ops(Some(&canon_root), ops);
        assert_eq!(fs::read_to_string(&created).unwrap(), "concurrent-created\n");
        assert_eq!(fs::read_to_string(&overwritten).unwrap(), "concurrent-overwritten\n");
        assert!(!untouched.exists());
    }
}
