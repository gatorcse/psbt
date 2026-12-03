//! `scpm import sbt`: converts an existing sbt build (`build.sbt`, `project/plugins.sbt`,
//! `project/build.properties`, `project/*.scala`) into `scpm-workspace.yaml` and `scpm.yaml`
//! manifests.
//!
//! All generated YAML files are deserialized against [`WorkspaceFile`] / [`ModuleFile`] and
//! validated with [`crate::workspace::load`] and [`crate::graph::Graph::build`] before returning.
//! Existing `scpm.yaml` / `scpm-workspace.yaml` files are never overwritten unless `--force` is
//! passed, and `--dry-run` previews planned files and warnings without touching the filesystem.

pub mod emit;
pub mod extract;
pub mod parser;
pub mod plugins;

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::config::{MODULE_FILE, ModuleFile, WORKSPACE_FILE, WorkspaceFile};
use crate::diag::{Diagnostic, Diagnostics};
use crate::graph::Graph;
use crate::workspace;

use self::emit::{EmissionPlan, EmittedFile};
use self::plugins::{PluginMapping, PluginStatus};

/// Options for `scpm import sbt`.
#[derive(Debug, Default, Clone)]
pub struct ImportOptions {
    /// Print planned files and warnings without writing anything to disk.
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
            } else {
                out.clone()
            }
        }
        None => source.clone(),
    };

    let mut build = extract::extract_build(sbt_version, &project_scala, &plugin_sbt, &root_sbt);
    let mut warnings = std::mem::take(&mut build.warnings);
    let plan = emit::build_plan(&source, &output_dir, &build, &mut warnings);

    // Validate every generated file in isolation and via `workspace::load` + `Graph::build`.
    validate_plan(&plan)?;

    // Determine create vs overwrite for each planned file and check overwrite protection.
    let mut existing = Vec::new();
    let mut file_records = Vec::with_capacity(plan.files.len());
    for f in &plan.files {
        let dest = join_rel_path(&output_dir, &f.rel_path);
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
        write_plan_transactional(&output_dir, &plan)?;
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

    match workspace::load(&val_dir) {
        Ok(ws) => {
            Graph::build(&ws).map_err(ImportError::Invalid)?;
            Ok(())
        }
        Err(diags) if plan.has_non_jvm_platforms && only_phase2_platform_errors(&diags) => {
            // Re-validate everything else with non-JVM platforms replaced by `[jvm]` so any real
            // config bug (bad selector, invalid dep, graph cycle) is still caught!
            let jvm_tmp = tempfile::tempdir().map_err(|e| ImportError::Io(format!("cannot create temp dir: {e}")))?;
            let jvm_dir = jvm_tmp.path().join("project");
            fs::create_dir_all(&jvm_dir).map_err(|e| ImportError::Io(format!("cannot create temp dir: {e}")))?;
            let jvm_files: Vec<EmittedFile> = plan
                .files
                .iter()
                .map(|f| EmittedFile {
                    rel_path: f.rel_path.clone(),
                    content: strip_non_jvm_platforms_for_validation(&f.content),
                    is_workspace_file: f.is_workspace_file,
                    is_single_module: f.is_single_module,
                })
                .collect();
            write_files_to_dir(&jvm_dir, &jvm_files)?;
            let ws = workspace::load(&jvm_dir).map_err(ImportError::Invalid)?;
            Graph::build(&ws).map_err(ImportError::Invalid)?;
            Ok(())
        }
        Err(diags) => Err(ImportError::Invalid(diags)),
    }
}

fn only_phase2_platform_errors(diags: &Diagnostics) -> bool {
    !diags.is_empty()
        && diags.0.iter().all(|d| {
            d.key.as_deref() == Some("platforms")
                && (d.message.contains("the `js` platform is not supported yet")
                    || d.message.contains("the `native` platform is not supported yet"))
        })
}

/// Replaces `platforms: [jvm, js, ...]` with `platforms: [jvm]` and removes `js:` / `native:`
/// variant blocks strictly for secondary JVM-only validation of non-JVM cross-project builds.
fn strip_non_jvm_platforms_for_validation(yaml: &str) -> String {
    let Ok(mut val) = serde_yaml_ng::from_str::<serde_yaml_ng::Value>(yaml) else {
        return yaml.to_string();
    };
    if let Some(map) = val.as_mapping_mut() {
        if map.contains_key("platforms") {
            map.insert("platforms".into(), serde_yaml_ng::Value::Sequence(vec!["jvm".into()]));
        }
        if let Some(serde_yaml_ng::Value::Mapping(variants)) = map.get_mut("variants") {
            variants.retain(|k, _| {
                k.as_str()
                    .is_none_or(|s| !matches!(s, "js" | "native") && !s.starts_with("js-") && !s.starts_with("native-"))
            });
        }
    }
    serde_yaml_ng::to_string(&val).unwrap_or_else(|_| yaml.to_string())
}

fn write_files_to_dir(root: &Path, files: &[EmittedFile]) -> Result<(), ImportError> {
    for f in files {
        let dest = join_rel_path(root, &f.rel_path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| ImportError::Io(format!("cannot create {}: {e}", parent.display())))?;
        }
        fs::write(&dest, &f.content).map_err(|e| ImportError::Io(format!("cannot write {}: {e}", dest.display())))?;
    }
    Ok(())
}

/// Writes all planned files with full rollback on any I/O error or post-write validation failure.
fn write_plan_transactional(output_dir: &Path, plan: &EmissionPlan) -> Result<(), ImportError> {
    enum UndoOp {
        RemoveDir(PathBuf),
        RemoveFile(PathBuf),
        RestoreFile(PathBuf, Vec<u8>),
    }

    let mut undo_stack: Vec<UndoOp> = Vec::new();
    let rollback = |ops: Vec<UndoOp>| {
        for op in ops.into_iter().rev() {
            match op {
                UndoOp::RemoveDir(d) => {
                    let _ = fs::remove_dir(&d);
                }
                UndoOp::RemoveFile(f) => {
                    let _ = fs::remove_file(&f);
                }
                UndoOp::RestoreFile(f, bytes) => {
                    let _ = fs::write(&f, bytes);
                }
            }
        }
    };

    fn create_dirs(dir: &Path, undo_stack: &mut Vec<UndoOp>) -> Result<(), ImportError> {
        let missing: Vec<PathBuf> = dir.ancestors().take_while(|a| !a.exists()).map(Path::to_path_buf).collect();
        for d in missing.into_iter().rev() {
            match fs::create_dir(&d) {
                Ok(()) => undo_stack.push(UndoOp::RemoveDir(d)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && d.is_dir() => {}
                Err(e) => return Err(ImportError::Io(format!("cannot create {}: {e}", d.display()))),
            }
        }
        Ok(())
    }

    let result: Result<(), ImportError> = (|| {
        create_dirs(output_dir, &mut undo_stack)?;
        for f in &plan.files {
            let dest = join_rel_path(output_dir, &f.rel_path);
            if let Some(parent) = dest.parent() {
                create_dirs(parent, &mut undo_stack)?;
            }
            if dest.exists() {
                let prev = fs::read(&dest)
                    .map_err(|e| ImportError::Io(format!("cannot read existing {}: {e}", dest.display())))?;
                undo_stack.push(UndoOp::RestoreFile(dest.clone(), prev));
            } else {
                undo_stack.push(UndoOp::RemoveFile(dest.clone()));
            }
            fs::write(&dest, &f.content)
                .map_err(|e| ImportError::Io(format!("cannot write {}: {e}", dest.display())))?;
        }
        // Final on-disk workspace::load verification (for JVM workspaces)
        if !plan.has_non_jvm_platforms {
            let ws = workspace::load(output_dir).map_err(ImportError::Invalid)?;
            Graph::build(&ws).map_err(ImportError::Invalid)?;
        }
        Ok(())
    })();

    if result.is_err() {
        rollback(undo_stack);
    }
    result
}

/// Joins a `/`-separated relative path onto `base` using OS path components (never literal `/`).
fn join_rel_path(base: &Path, rel: &str) -> PathBuf {
    let mut p = base.to_path_buf();
    for segment in rel.split('/') {
        if !segment.is_empty() && segment != "." {
            p.push(segment);
        }
    }
    p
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
        let _ = writeln!(out, "\nDry run complete: no files were written. Re-run without --dry-run to apply.");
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
}
