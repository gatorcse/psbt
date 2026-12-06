//! Dependency maintenance commands (`add`, `remove`, `update`, `outdated`, `dedupe`) and shared
//! MCP write-tool implementations (design §5.4, §5.5, §9.3).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;
use serde_yaml_ng::Value;

use crate::cache;
use crate::config::{MODULE_FILE, ModuleFile, VersionConflictPolicy, VersionScheme};
use crate::coord::{Coord, CrossKind};
use crate::diag::Diagnostics;
use crate::filter;
use crate::graph::Graph;
use crate::ide;
use crate::install::{self, ClasspathKind, InstallError, InstallOptions, InstallSummary, classpath_request};
use crate::journal::Writer;
use crate::lockfile::Lockfile;
use crate::platform::Platform;
use crate::repo::Repo;
use crate::resolver::{ResolverSlot, Sidecar};
use crate::semver::MavenVersion;
use crate::version::VersionSpec;
use crate::version_scheme::{self, scheme_name};
use crate::workspace::{self, Module, Scope, VersionSource, Workspace};
use crate::yaml_edit;

#[derive(Debug, thiserror::Error)]
pub enum DepsError {
    #[error("{0}")]
    Usage(String),
    #[error(transparent)]
    Config(#[from] Diagnostics),
    #[error(transparent)]
    Install(#[from] InstallError),
    #[error("{0}")]
    Command(String),
}

impl From<filter::FilterError> for DepsError {
    fn from(e: filter::FilterError) -> Self {
        DepsError::Usage(e.to_string())
    }
}

impl From<yaml_edit::EditError> for DepsError {
    fn from(e: yaml_edit::EditError) -> Self {
        DepsError::Command(e.0)
    }
}

impl From<crate::journal::WriteError> for DepsError {
    fn from(e: crate::journal::WriteError) -> Self {
        DepsError::Command(e.0)
    }
}

/// Which manifest key a dependency belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DepScope {
    Compile,
    Provided,
    Runtime,
    Test,
    Plugin,
}

impl DepScope {
    pub const ALL: [DepScope; 5] =
        [DepScope::Compile, DepScope::Provided, DepScope::Runtime, DepScope::Test, DepScope::Plugin];

    pub fn key(self) -> &'static str {
        match self {
            DepScope::Compile => "dependencies",
            DepScope::Provided => "providedDependencies",
            DepScope::Runtime => "runtimeDependencies",
            DepScope::Test => "testDependencies",
            DepScope::Plugin => "compilerPlugins",
        }
    }

    pub fn from_scope(s: Scope) -> Self {
        match s {
            Scope::Compile => DepScope::Compile,
            Scope::Provided => DepScope::Provided,
            Scope::Runtime => DepScope::Runtime,
            Scope::Test => DepScope::Test,
        }
    }
}

/// A parsed dependency specification from CLI / MCP arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedDepArg {
    Workspace(String),
    External { coord: Coord, spec: Option<VersionSpec> },
}

fn parse_dep_arg(raw: &str, allow_bare: bool) -> Result<ParsedDepArg, DepsError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(DepsError::Usage("dependency specification must not be empty".into()));
    }
    if let Some((coord_part, ver_part)) = raw.split_once('@') {
        if !coord_part.contains(':') {
            return parse_workspace_arg(coord_part, ver_part);
        }
        let coord = Coord::parse(coord_part).map_err(|e| DepsError::Usage(e.to_string()))?;
        let spec = parse_exact_or_catalog(ver_part)?;
        return Ok(ParsedDepArg::External { coord, spec: Some(spec) });
    }
    if !raw.contains(':') {
        return Ok(ParsedDepArg::Workspace(raw.to_string()));
    }
    if let Some((coord_part, rest)) = raw.rsplit_once(":workspace:") {
        return parse_workspace_arg(coord_part, &format!("workspace:{rest}"));
    }
    if let Some((coord_part, rest)) = raw.rsplit_once(":catalog:") {
        let coord = Coord::parse(coord_part).map_err(|e| DepsError::Usage(e.to_string()))?;
        let spec = parse_exact_or_catalog(&format!("catalog:{rest}"))?;
        return Ok(ParsedDepArg::External { coord, spec: Some(spec) });
    }
    if let Some(coord_part) = raw.strip_suffix(":catalog") {
        let coord = Coord::parse(coord_part).map_err(|e| DepsError::Usage(e.to_string()))?;
        return Ok(ParsedDepArg::External { coord, spec: Some(VersionSpec::Catalog { catalog: None }) });
    }
    if let Ok(coord) = Coord::parse(raw) {
        if !allow_bare {
            return Err(DepsError::Usage(format!("expected `{raw}:<version>` or `{raw}@<version>`")));
        }
        return Ok(ParsedDepArg::External { coord, spec: None });
    }
    let Some((coord_part, ver_part)) = raw.rsplit_once(':') else {
        return Err(DepsError::Usage(format!("invalid dependency `{raw}`")));
    };
    if coord_part.ends_with(':') || ver_part.is_empty() {
        return Err(DepsError::Usage(format!("invalid dependency `{raw}`")));
    }
    let coord = Coord::parse(coord_part).map_err(|e| DepsError::Usage(e.to_string()))?;
    let spec = parse_exact_or_catalog(ver_part)?;
    Ok(ParsedDepArg::External { coord, spec: Some(spec) })
}

fn parse_workspace_arg(module: &str, ver: &str) -> Result<ParsedDepArg, DepsError> {
    let spec = VersionSpec::parse(ver).map_err(|e| DepsError::Usage(format!("{e}\n  help: {}", e.help())))?;
    match spec {
        VersionSpec::Workspace { range } if range == "*" => Ok(ParsedDepArg::Workspace(module.to_string())),
        VersionSpec::Workspace { range } => {
            Err(DepsError::Usage(format!("`workspace:{range}` is not supported; use `workspace:*`")))
        }
        _ => Err(DepsError::Usage(format!(
            "`{module}` has no `:` separator; workspace modules require `workspace:*` and external coordinates use `org:name` or `org::name`"
        ))),
    }
}

fn parse_exact_or_catalog(ver: &str) -> Result<VersionSpec, DepsError> {
    let spec = VersionSpec::parse(ver).map_err(|e| DepsError::Usage(format!("{e}\n  help: {}", e.help())))?;
    if matches!(spec, VersionSpec::Workspace { .. }) {
        return Err(DepsError::Usage("`workspace:*` only applies to workspace module names without `:`".into()));
    }
    Ok(spec)
}

/// Lazy one-shot or persistent sidecar handle so a single command reuses one resolver JVM.
fn check_cancelled(cancel: Option<&AtomicBool>) -> Result<(), DepsError> {
    if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
        return Err(DepsError::Command("was stopped (request cancelled)".into()));
    }
    Ok(())
}

struct SidecarSession<'a> {
    slot: Option<&'a ResolverSlot>,
    oneshot: std::cell::OnceCell<Sidecar>,
    machine: &'a crate::machine::Machine,
    repos: &'a [Repo],
    cancel: Option<Arc<AtomicBool>>,
}

impl<'a> SidecarSession<'a> {
    fn new(
        slot: Option<&'a ResolverSlot>,
        machine: &'a crate::machine::Machine,
        repos: &'a [Repo],
        cancel: Option<Arc<AtomicBool>>,
    ) -> Self {
        SidecarSession { slot, oneshot: std::cell::OnceCell::new(), machine, repos, cancel }
    }

    fn run<T>(&self, mut f: impl FnMut(&Sidecar) -> Result<T, crate::resolver::ResolverError>) -> Result<T, DepsError> {
        check_cancelled(self.cancel.as_deref())?;
        if let Some(p) = &self.machine.proxy {
            for r in self.repos {
                p.route(r.fetch_url())
                    .map_err(|e| DepsError::Install(InstallError::Repo(crate::repo::RepoError::Config(e))))?;
            }
        }
        if let Some(slot) = self.slot {
            return slot.run(self.machine, self.repos, f).map_err(|e| DepsError::Install(e.into()));
        }
        let s = match self.oneshot.get() {
            Some(s) => s,
            None => {
                let started = Sidecar::start(self.machine, self.repos).map_err(|e| DepsError::Install(e.into()))?;
                self.oneshot.get_or_init(|| started)
            }
        };
        f(s).map_err(|e| DepsError::Install(e.into()))
    }

    fn finish(self) {
        if let Some(s) = self.oneshot.into_inner() {
            s.shutdown();
        }
    }
}

/// Selects modules targeted by `add`/`remove`, defaulting to the lone module or current directory.
fn select_target_modules<'a>(
    ws: &'a Workspace,
    graph: &Graph,
    start: &Path,
    filters: &[String],
    variant: Option<&str>,
) -> Result<Vec<&'a Module>, DepsError> {
    let cwd = start.canonicalize().map_err(|e| DepsError::Usage(format!("cannot access {}: {e}", start.display())))?;
    if !filters.is_empty() {
        let selected = filter::select(ws, graph, filters, &cwd)?;
        let mut out = Vec::new();
        for m in &ws.modules {
            let count = m.variants.iter().filter(|v| selected.contains(&v.id)).count();
            if count == 0 {
                continue;
            }
            if variant.is_none() && count != m.variants.len() {
                return Err(DepsError::Usage(format!(
                    "filter matches only {} of {} variants in `{}`; select the whole module with `-F {}` or pass `--variant <selector>`",
                    count,
                    m.variants.len(),
                    m.name,
                    m.name
                )));
            }
            out.push(m);
        }
        if out.is_empty() {
            return Err(DepsError::Usage("no modules matched --filter".into()));
        }
        return Ok(out);
    }
    if ws.modules.len() == 1 {
        return Ok(vec![&ws.modules[0]]);
    }
    // Match the deepest module directory containing `cwd` (excluding root `.` unless exact).
    let mut best: Option<(usize, &Module)> = None;
    for m in &ws.modules {
        let dir = if m.dir == "." { ws.root.clone() } else { ws.root.join(&m.dir) };
        let Ok(canon) = dir.canonicalize() else { continue };
        if cwd.starts_with(&canon) {
            let depth = if m.dir == "." { 0 } else { canon.components().count() };
            if best.is_none_or(|(d, _)| depth > d) {
                best = Some((depth, m));
            }
        }
    }
    if let Some((depth, m)) = best
        && (depth > 0 || ws.modules.len() == 1)
    {
        return Ok(vec![m]);
    }
    let names: Vec<&str> = ws.modules.iter().map(|m| m.name.as_str()).collect();
    Err(DepsError::Usage(format!(
        "workspace has {} modules ({}); select target module(s) with `-F <module>`",
        names.len(),
        names.join(", ")
    )))
}

fn module_manifest_path(ws: &Workspace, m: &Module) -> PathBuf {
    if m.dir == "." { ws.root.join(MODULE_FILE) } else { ws.root.join(&m.dir).join(MODULE_FILE) }
}

fn settings_manifest_path(ws: &Workspace) -> PathBuf {
    ws.workspace_file.clone().unwrap_or_else(|| ws.root.join(MODULE_FILE))
}

fn rel_path(root: &Path, p: &Path) -> String {
    p.strip_prefix(root).unwrap_or(p).to_string_lossy().replace('\\', "/")
}

/// Applies buffered file edits transactionally with [`Writer`], reloads the workspace, and runs
/// `install` unless `no_install` is true. Rolls back all edits (and any updated lockfile) on
/// failure or cancellation.
fn commit_edits(
    ws_root: &Path,
    edits: &BTreeMap<PathBuf, String>,
    no_install: bool,
    resolver: Option<Arc<ResolverSlot>>,
    cancel: Option<&AtomicBool>,
) -> Result<(Option<InstallSummary>, Vec<String>), DepsError> {
    check_cancelled(cancel)?;
    let prev_lock = (!no_install).then(|| fs::read(ws_root.join(crate::lockfile::LOCK_FILE)).ok()).flatten();
    let mut writer = Writer::default();
    for (path, content) in edits {
        if let Err(e) = writer.write_or_replace(path, content) {
            writer.undo();
            return Err(e.into());
        }
    }
    if let Err(e) = check_cancelled(cancel) {
        writer.undo();
        return Err(e);
    }
    let loaded = workspace::load(ws_root).and_then(|w| Graph::build(&w).map(|g| (w, g)));
    let (new_ws, new_graph) = match loaded {
        Ok(pair) => pair,
        Err(diags) => {
            writer.undo();
            return Err(DepsError::Config(diags));
        }
    };
    if no_install {
        return Ok((None, new_ws.warnings));
    }
    if let Err(e) = check_cancelled(cancel) {
        writer.undo();
        return Err(e);
    }
    let opts = InstallOptions { frozen: false, resolver, ..Default::default() };
    let (res, written_lock) = install::install_tracking_lock(&new_ws, &new_graph, opts);
    let mut summary = match res {
        Ok(s) => s,
        Err(e) => {
            writer.undo();
            install::rollback_lockfile(ws_root, prev_lock.as_deref(), written_lock.as_deref());
            return Err(DepsError::Install(e));
        }
    };
    if let Err(e) = check_cancelled(cancel) {
        writer.undo();
        install::rollback_lockfile(ws_root, prev_lock.as_deref(), written_lock.as_deref());
        return Err(e);
    }
    summary.warnings.splice(0..0, new_ws.warnings.iter().cloned());
    if let Ok(Some(lock)) = Lockfile::read(&new_ws.root)
        && let Ok((proj, _)) = install::host_projection(&lock)
    {
        let refreshed = ide::refresh(&new_ws, &proj);
        summary.warnings.extend(refreshed.warnings);
    }
    let warnings = summary.warnings.clone();
    Ok((Some(summary), warnings))
}

// -------------------------------------------------------------------------------------------------
// `scpm add`
// -------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct AddOptions {
    pub dependencies: Vec<String>,
    pub filter: Vec<String>,
    pub scope: Option<DepScope>,
    /// `None` = inline/existing, `Some("default")` = default `catalog:`, `Some(name)` = `catalogs.<name>`.
    pub catalog: Option<String>,
    pub variant: Option<String>,
    pub no_install: bool,
    pub dry_run: bool,
    pub cancel: Option<Arc<AtomicBool>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddChange {
    pub file: String,
    pub module: Option<String>,
    pub scope: String,
    pub coord: String,
    pub spec: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_version: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddReport {
    pub ok: bool,
    pub dry_run: bool,
    pub changes: Vec<AddChange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install: Option<InstallSummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

pub fn add(start: &Path, opts: &AddOptions, resolver: Option<Arc<ResolverSlot>>) -> Result<AddReport, DepsError> {
    if opts.dependencies.is_empty() {
        return Err(DepsError::Usage("specify at least one dependency to add".into()));
    }
    let ws = workspace::load(start)?;
    let graph = Graph::build(&ws)?;
    let targets = select_target_modules(&ws, &graph, start, &opts.filter, opts.variant.as_deref())?;
    let scope = opts.scope.unwrap_or(DepScope::Compile);
    if let Some(sel) = &opts.variant {
        crate::selector::VariantSelector::parse(sel)
            .map_err(|e| DepsError::Usage(format!("invalid variant selector `{sel}`: {e}")))?;
    }

    let (repos, machine) = install::repositories(&ws).map_err(DepsError::Install)?;
    let cache = cache::cache_dir();
    let session = SidecarSession::new(resolver.as_deref(), machine, &repos, opts.cancel.clone());
    // Pre-parse all arguments and resolve bare versions before touching files.
    let mut parsed_args = Vec::with_capacity(opts.dependencies.len());
    for raw in &opts.dependencies {
        parsed_args.push(parse_dep_arg(raw, true)?);
    }

    let mut file_bufs: BTreeMap<PathBuf, String> = BTreeMap::new();
    let read_buf = |bufs: &mut BTreeMap<PathBuf, String>, path: &Path| -> Result<String, DepsError> {
        if let Some(existing) = bufs.get(path) {
            return Ok(existing.clone());
        }
        let text =
            fs::read_to_string(path).map_err(|e| DepsError::Command(format!("cannot read {}: {e}", path.display())))?;
        bufs.insert(path.to_path_buf(), text.clone());
        Ok(text)
    };

    let mut changes = Vec::new();
    let ws_settings_path = settings_manifest_path(&ws);

    let res: Result<(), DepsError> = (|| {
        for arg in parsed_args {
            match arg {
                ParsedDepArg::Workspace(dep_mod) => {
                    if opts.catalog.is_some() {
                        return Err(DepsError::Usage(format!(
                            "workspace module `{dep_mod}` cannot be added to a catalog"
                        )));
                    }
                    if scope == DepScope::Plugin {
                        return Err(DepsError::Usage(format!(
                            "workspace module `{dep_mod}` cannot be added as a compiler plugin"
                        )));
                    }
                    if ws.module(&dep_mod).is_none() {
                        return Err(DepsError::Usage(format!("unknown workspace module `{dep_mod}`")));
                    }
                    for m in &targets {
                        if m.name == dep_mod {
                            return Err(DepsError::Usage(format!("module `{}` cannot depend on itself", m.name)));
                        }
                        let path = module_manifest_path(&ws, m);
                        let text = read_buf(&mut file_bufs, &path)?;
                        let yaml_path = module_edit_path(opts.variant.as_deref(), scope.key());
                        let refs: Vec<&str> = yaml_path.iter().map(String::as_str).collect();
                        let updated = yaml_edit::set_entry(&text, &refs, &dep_mod, "workspace:*")?;
                        file_bufs.insert(path.clone(), updated);
                        changes.push(AddChange {
                            file: rel_path(&ws.root, &path),
                            module: Some(m.name.clone()),
                            scope: scope.key().to_string(),
                            coord: dep_mod.clone(),
                            spec: "workspace:*".into(),
                            resolved_version: None,
                        });
                    }
                }
                ParsedDepArg::External { coord, spec } => {
                    if scope == DepScope::Plugin && targets.iter().any(|m| m.variants.iter().all(|v| v.scala.is_none()))
                    {
                        return Err(DepsError::Usage("Java-only modules cannot have compiler plugins".into()));
                    }
                    let coord_str = coord.to_string();
                    let (module_spec, catalog_write) = match (&opts.catalog, spec) {
                        (Some(cat), Some(VersionSpec::Exact { version })) => {
                            let cat_ref =
                                if cat == "default" { "catalog".to_string() } else { format!("catalog:{cat}") };
                            (cat_ref, Some((cat.clone(), version)))
                        }
                        (Some(_), Some(other)) => {
                            return Err(DepsError::Usage(format!(
                                "cannot use `{other}` with `--catalog`; pass an exact version or omit it"
                            )));
                        }
                        (Some(cat), None) => {
                            let existing = if cat == "default" {
                                ws.config.catalog.get(&coord_str)
                            } else {
                                ws.config.catalogs.get(cat).and_then(|t| t.get(&coord_str))
                            };
                            let version = match existing {
                                Some(v) => v.0.clone(),
                                None => resolve_latest_stable(&session, &repos, &cache, &coord, &targets)?,
                            };
                            let cat_ref =
                                if cat == "default" { "catalog".to_string() } else { format!("catalog:{cat}") };
                            (cat_ref, Some((cat.clone(), version)))
                        }
                        (None, Some(s)) => (s.to_string(), None),
                        (None, None) => {
                            if ws.config.catalog.contains_key(&coord_str) {
                                ("catalog".to_string(), None)
                            } else {
                                let latest = resolve_latest_stable(&session, &repos, &cache, &coord, &targets)?;
                                (latest, None)
                            }
                        }
                    };

                    let (resolved_ver, cat_write_info) = match catalog_write {
                        Some((cat_name, ver)) => {
                            let text = read_buf(&mut file_bufs, &ws_settings_path)?;
                            let updated = if cat_name == "default" {
                                yaml_edit::set_entry(&text, &["catalog"], &coord_str, &ver)?
                            } else {
                                yaml_edit::set_entry(&text, &["catalogs", &cat_name], &coord_str, &ver)?
                            };
                            file_bufs.insert(ws_settings_path.clone(), updated);
                            changes.push(AddChange {
                                file: rel_path(&ws.root, &ws_settings_path),
                                module: None,
                                scope: if cat_name == "default" {
                                    "catalog".into()
                                } else {
                                    format!("catalogs.{cat_name}")
                                },
                                coord: coord_str.clone(),
                                spec: ver.clone(),
                                resolved_version: Some(ver.clone()),
                            });
                            (Some(ver), true)
                        }
                        None => (resolve_spec_preview(&ws, &coord_str, &module_spec), false),
                    };
                    let _ = cat_write_info;
                    for m in &targets {
                        let path = module_manifest_path(&ws, m);
                        let text = read_buf(&mut file_bufs, &path)?;
                        let yaml_path = module_edit_path(opts.variant.as_deref(), scope.key());
                        let refs: Vec<&str> = yaml_path.iter().map(String::as_str).collect();
                        let updated = yaml_edit::set_entry(&text, &refs, &coord_str, &module_spec)?;
                        file_bufs.insert(path.clone(), updated);
                        changes.push(AddChange {
                            file: rel_path(&ws.root, &path),
                            module: Some(m.name.clone()),
                            scope: scope.key().to_string(),
                            coord: coord_str.clone(),
                            spec: module_spec.clone(),
                            resolved_version: resolved_ver.clone(),
                        });
                    }
                }
            }
        }
        Ok(())
    })();
    session.finish();
    res?;

    if opts.dry_run {
        return Ok(AddReport { ok: true, dry_run: true, changes, install: None, warnings: ws.warnings });
    }
    let (install, warnings) = commit_edits(&ws.root, &file_bufs, opts.no_install, resolver, opts.cancel.as_deref())?;
    Ok(AddReport { ok: true, dry_run: false, changes, install, warnings })
}

fn resolve_spec_preview(ws: &Workspace, coord: &str, spec: &str) -> Option<String> {
    match VersionSpec::parse(spec).ok()? {
        VersionSpec::Exact { version } => Some(version),
        VersionSpec::Catalog { catalog: None } => ws.config.catalog.get(coord).map(|v| v.0.clone()),
        VersionSpec::Catalog { catalog: Some(name) } => {
            ws.config.catalogs.get(&name).and_then(|c| c.get(coord)).map(|v| v.0.clone())
        }
        VersionSpec::Workspace { .. } => None,
    }
}

fn resolve_latest_stable(
    session: &SidecarSession<'_>,
    repos: &[Repo],
    cache: &Path,
    coord: &Coord,
    targets: &[&Module],
) -> Result<String, DepsError> {
    let mut maven_modules = BTreeSet::new();
    for m in targets {
        for v in &m.variants {
            if v.scala.is_none() && coord.cross != CrossKind::Java {
                return Err(DepsError::Usage(format!(
                    "`{coord}` needs a Scala version, but `{}` is Java-only (`scala: none`)",
                    m.name
                )));
            }
            let art = match &v.scala {
                Some(s) => coord.artifact_name(&s.full, v.platform),
                None => coord.name.clone(),
            };
            maven_modules.insert(format!("{}:{}", coord.org, art));
        }
    }
    let mut common_versions: Option<Vec<String>> = None;
    for mm in &maven_modules {
        let versions = session.run(|s| s.list_versions_with_refresh(mm, repos, cache, true))?;
        common_versions = Some(match common_versions {
            None => versions,
            Some(prev) => prev.into_iter().filter(|v| versions.contains(v)).collect(),
        });
    }
    let all = common_versions.unwrap_or_default();
    if all.is_empty() {
        return Err(DepsError::Command(format!(
            "no published versions found for `{coord}` ({}) in configured repositories",
            maven_modules.into_iter().collect::<Vec<_>>().join(", ")
        )));
    }
    let best_stable =
        all.iter().filter(|v| !version_scheme::is_prerelease(v)).max_by_key(|v| MavenVersion::parse(v)).cloned();
    let best = best_stable.or_else(|| all.iter().max_by_key(|v| MavenVersion::parse(v)).cloned());
    Ok(best.expect("all is non-empty"))
}

fn module_edit_path(variant: Option<&str>, scope_key: &str) -> Vec<String> {
    match variant {
        Some(sel) => vec!["variants".to_string(), sel.to_string(), scope_key.to_string()],
        None => vec![scope_key.to_string()],
    }
}

// -------------------------------------------------------------------------------------------------
// `scpm remove`
// -------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct RemoveOptions {
    pub dependencies: Vec<String>,
    pub filter: Vec<String>,
    pub scope: Option<DepScope>,
    pub variant: Option<String>,
    pub prune_catalog: bool,
    pub no_install: bool,
    pub dry_run: bool,
    pub cancel: Option<Arc<AtomicBool>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveChange {
    pub file: String,
    pub module: Option<String>,
    pub scope: String,
    pub coord: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveReport {
    pub ok: bool,
    pub dry_run: bool,
    pub changes: Vec<RemoveChange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install: Option<InstallSummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

pub fn remove(
    start: &Path,
    opts: &RemoveOptions,
    resolver: Option<Arc<ResolverSlot>>,
) -> Result<RemoveReport, DepsError> {
    if opts.dependencies.is_empty() {
        return Err(DepsError::Usage("specify at least one dependency to remove".into()));
    }
    let ws = workspace::load(start)?;
    let graph = Graph::build(&ws)?;
    let targets = select_target_modules(&ws, &graph, start, &opts.filter, opts.variant.as_deref())?;
    let scopes: Vec<DepScope> = match opts.scope {
        Some(s) => vec![s],
        None => DepScope::ALL.to_vec(),
    };

    let mut file_bufs: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut changes = Vec::new();

    for dep_name in &opts.dependencies {
        let mut removed_any = false;
        for m in &targets {
            let path = module_manifest_path(&ws, m);
            let mut text = match file_bufs.get(&path) {
                Some(t) => t.clone(),
                None => fs::read_to_string(&path)
                    .map_err(|e| DepsError::Command(format!("cannot read {}: {e}", path.display())))?,
            };
            let parsed_mod = parse_module_file(&ws, &text);
            let mut removed_here = false;
            for &sc in &scopes {
                let yaml_path = module_edit_path(opts.variant.as_deref(), sc.key());
                let refs: Vec<&str> = yaml_path.iter().map(String::as_str).collect();
                // Check exact match or fallback `org:name` matching `org::name`.
                let matched_keys = matching_dep_keys(&parsed_mod, opts.variant.as_deref(), sc, dep_name)?;
                for key in matched_keys {
                    if let Some(next) = yaml_edit::remove_entry(&text, &refs, &key)? {
                        text = next;
                        removed_here = true;
                        removed_any = true;
                        changes.push(RemoveChange {
                            file: rel_path(&ws.root, &path),
                            module: Some(m.name.clone()),
                            scope: sc.key().to_string(),
                            coord: key,
                        });
                    }
                }
            }
            if removed_here {
                file_bufs.insert(path, text);
            }
        }
        if !removed_any {
            let inherited_from_preset = targets.iter().any(|m| {
                m.variants.iter().any(|v| {
                    v.dependencies.iter().any(|d| d.coord.to_string() == *dep_name)
                        || v.compiler_plugins.iter().any(|d| d.coord.to_string() == *dep_name)
                })
            });
            let hint = if inherited_from_preset {
                " (it is inherited from a preset in the workspace config; remove it from `presets:` directly)"
            } else {
                ""
            };
            return Err(DepsError::Usage(format!("`{dep_name}` is not declared in the selected module(s){hint}")));
        }
    }

    if opts.prune_catalog {
        prune_unused_catalog_entries(&ws, &mut file_bufs, &mut changes)?;
    }

    if opts.dry_run {
        return Ok(RemoveReport { ok: true, dry_run: true, changes, install: None, warnings: ws.warnings });
    }
    let (install, warnings) = commit_edits(&ws.root, &file_bufs, opts.no_install, resolver, opts.cancel.as_deref())?;
    Ok(RemoveReport { ok: true, dry_run: false, changes, install, warnings })
}

fn matching_dep_keys(
    m: &ModuleFile,
    variant: Option<&str>,
    scope: DepScope,
    query: &str,
) -> Result<Vec<String>, DepsError> {
    let target = match variant {
        Some(sel) => m.variants.get(sel),
        None => Some(m),
    };
    let Some(target) = target else { return Ok(Vec::new()) };
    let keys: Vec<&String> = match scope {
        DepScope::Compile => target.dependencies.keys().collect(),
        DepScope::Provided => target.provided_dependencies.keys().collect(),
        DepScope::Runtime => target.runtime_dependencies.keys().collect(),
        DepScope::Test => target.test_dependencies.keys().collect(),
        DepScope::Plugin => target.compiler_plugins.keys().collect(),
    };
    let exact: Vec<String> = keys.iter().filter(|k| ***k == query).map(|k| (*k).clone()).collect();
    if !exact.is_empty() {
        return Ok(exact);
    }
    // Convenience: allow `org:name` to match `org::name` or `org:::name` only when unambiguous.
    if !query.contains("::") && query.contains(':') {
        let matches: Vec<String> = keys
            .iter()
            .filter(|k| Coord::parse(k).is_ok_and(|c| format!("{}:{}", c.org, c.name) == query))
            .map(|k| (*k).clone())
            .collect();
        if matches.len() > 1 {
            return Err(DepsError::Usage(format!(
                "`{query}` matches multiple declarations ({}); specify the full coordinate",
                matches.join(", ")
            )));
        }
        return Ok(matches);
    }
    Ok(Vec::new())
}

fn prune_unused_catalog_entries(
    ws: &Workspace,
    file_bufs: &mut BTreeMap<PathBuf, String>,
    changes: &mut Vec<RemoveChange>,
) -> Result<(), DepsError> {
    // Check referenced catalog entries after removing from manifests.
    let mut used_default = BTreeSet::new();
    let mut used_named: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let collect_from_module =
        |mf: &ModuleFile, used_default: &mut BTreeSet<String>, used_named: &mut BTreeMap<String, BTreeSet<String>>| {
            for (coord, ver_str) in mf
                .dependencies
                .iter()
                .chain(&mf.provided_dependencies)
                .chain(&mf.runtime_dependencies)
                .chain(&mf.test_dependencies)
                .chain(&mf.compiler_plugins)
                .map(|(k, v)| (k, v.version()))
                .chain(mf.boms.iter())
            {
                if let Ok(VersionSpec::Catalog { catalog }) = VersionSpec::parse(ver_str.as_str()) {
                    match catalog {
                        None => {
                            used_default.insert(coord.clone());
                        }
                        Some(name) => {
                            used_named.entry(name).or_default().insert(coord.clone());
                        }
                    }
                }
            }
            for gen_def in mf.generators.values() {
                if let Some(tool) = &gen_def.tool
                    && let Some(raw_coord) = tool.coord.as_deref()
                {
                    let (coord_str, embedded_ver) = if let Some(idx) = raw_coord.rfind(":catalog:") {
                        (&raw_coord[..idx], Some(&raw_coord[idx + 1..]))
                    } else if let Some(prefix) = raw_coord.strip_suffix(":catalog") {
                        (prefix, Some("catalog"))
                    } else if crate::coord::Coord::parse(raw_coord).is_ok() {
                        (raw_coord, None)
                    } else if let Some((prefix, ver)) = raw_coord.rsplit_once(':') {
                        (prefix, Some(ver))
                    } else {
                        (raw_coord, None)
                    };
                    let ver_str = tool.version.as_ref().map(|v| v.as_str()).or(embedded_ver);
                    if let Some(ver_str) = ver_str
                        && let Ok(VersionSpec::Catalog { catalog }) = VersionSpec::parse(ver_str)
                    {
                        match catalog {
                            None => {
                                used_default.insert(coord_str.to_string());
                            }
                            Some(name) => {
                                used_named.entry(name).or_default().insert(coord_str.to_string());
                            }
                        }
                    }
                }
            }
        };
    for m in &ws.modules {
        let p = module_manifest_path(ws, m);
        let text = match file_bufs.get(&p) {
            Some(t) => t.clone(),
            None => fs::read_to_string(&p).unwrap_or_default(),
        };
        let mf = parse_module_file(ws, &text);
        collect_from_module(&mf, &mut used_default, &mut used_named);
        for v in mf.variants.values() {
            collect_from_module(v, &mut used_default, &mut used_named);
        }
    }
    for preset in ws.config.presets.values() {
        collect_from_module(preset, &mut used_default, &mut used_named);
        for v in preset.variants.values() {
            collect_from_module(v, &mut used_default, &mut used_named);
        }
    }
    for (coord, ver_str) in &ws.config.boms {
        if let Ok(VersionSpec::Catalog { catalog }) = VersionSpec::parse(ver_str.as_str()) {
            match catalog {
                None => {
                    used_default.insert(coord.clone());
                }
                Some(name) => {
                    used_named.entry(name).or_default().insert(coord.clone());
                }
            }
        }
    }
    let settings_path = settings_manifest_path(ws);
    let mut text = match file_bufs.get(&settings_path) {
        Some(t) => t.clone(),
        None => fs::read_to_string(&settings_path)
            .map_err(|e| DepsError::Command(format!("cannot read {}: {e}", settings_path.display())))?,
    };
    let mut changed = false;
    for key in ws.config.catalog.keys() {
        if key != "scala"
            && !used_default.contains(key)
            && let Some(next) = yaml_edit::remove_entry(&text, &["catalog"], key)?
        {
            text = next;
            changed = true;
            changes.push(RemoveChange {
                file: rel_path(&ws.root, &settings_path),
                module: None,
                scope: "catalog".into(),
                coord: key.clone(),
            });
        }
    }
    for (cat_name, entries) in &ws.config.catalogs {
        let used = used_named.get(cat_name);
        for key in entries.keys() {
            if key != "scala"
                && !used.is_some_and(|u| u.contains(key))
                && let Some(next) = yaml_edit::remove_entry(&text, &["catalogs", cat_name], key)?
            {
                text = next;
                changed = true;
                changes.push(RemoveChange {
                    file: rel_path(&ws.root, &settings_path),
                    module: None,
                    scope: format!("catalogs.{cat_name}"),
                    coord: key.clone(),
                });
            }
        }
    }
    if changed {
        file_bufs.insert(settings_path, text);
    }
    Ok(())
}

// -------------------------------------------------------------------------------------------------
// `scpm outdated` and `scpm update`
// -------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct OutdatedOptions {
    pub dependencies: Vec<String>,
    pub filter: Vec<String>,
    pub pre: bool,
    pub scheme: Option<VersionScheme>,
    pub cancel: Option<Arc<AtomicBool>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutdatedEntry {
    pub coord: String,
    pub maven_modules: Vec<String>,
    pub scope: String,
    pub source: String,
    pub variants: Vec<String>,
    pub current: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compatible: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest: Option<String>,
    pub version_scheme: VersionScheme,
    pub scheme_source: &'static str,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutdatedReport {
    pub ok: bool,
    pub outdated: Vec<OutdatedEntry>,
    pub checked: usize,
    pub up_to_date: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum DeclTarget {
    Catalog(String),
    WorkspaceBom,
    Module(String),
}

#[derive(Debug, Clone)]
struct DepGroup {
    target: DeclTarget,
    coord: Coord,
    scope: String,
    current: String,
    variants: BTreeSet<String>,
    maven_modules: BTreeSet<String>,
    source_label: String,
}

fn matches_dep_filter(coord: &Coord, filters: &[String]) -> bool {
    if filters.is_empty() {
        return true;
    }
    let full = coord.to_string();
    let base = format!("{}:{}", coord.org, coord.name);
    filters.iter().any(|f| {
        let f_coord = f.split('@').next().unwrap_or(f);
        f_coord == full || f_coord == base || coord.name == f_coord
    })
}

/// Presets extended by a module in depth-first application order (parents before children).
fn module_extends_chain(ws: &Workspace, extends: &[String]) -> Vec<String> {
    fn visit(ws: &Workspace, name: &str, seen: &mut HashSet<String>, out: &mut Vec<String>) {
        if !seen.insert(name.to_string()) {
            return;
        }
        if let Some(preset) = ws.config.presets.get(name) {
            for parent in &preset.extends {
                visit(ws, parent, seen, out);
            }
            out.push(name.to_string());
        }
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for name in extends {
        visit(ws, name, &mut seen, &mut out);
    }
    out
}

fn selector_matches_variant(sel: &str, v: &crate::workspace::Variant) -> bool {
    crate::selector::VariantSelector::parse(sel).is_ok_and(|parsed| parsed.matches(v.platform, v.scala.as_ref()))
}

fn variant_declares_bom_locally(
    ws: &Workspace,
    parsed_mod: &ModuleFile,
    extends_chain: &[String],
    v: &crate::workspace::Variant,
    coord_str: &str,
    expected_ver: &str,
) -> bool {
    if parsed_mod.variants.iter().any(|(sel, vm)| {
        selector_matches_variant(sel, v) && scope_map_has_coord_version(vm, "boms", coord_str, expected_ver)
    }) || scope_map_has_coord_version(parsed_mod, "boms", coord_str, expected_ver)
    {
        return true;
    }
    for pname in extends_chain.iter().rev() {
        if let Some(preset) = ws.config.presets.get(pname)
            && (preset.variants.iter().any(|(sel, vm)| {
                selector_matches_variant(sel, v) && scope_map_has_coord_version(vm, "boms", coord_str, expected_ver)
            }) || scope_map_has_coord_version(preset, "boms", coord_str, expected_ver))
        {
            return true;
        }
    }
    false
}

fn collect_dep_groups(ws: &Workspace, selected: &BTreeSet<String>, dep_filters: &[String]) -> Vec<DepGroup> {
    let mut parsed_mods: HashMap<String, (ModuleFile, Vec<String>)> = HashMap::new();
    for m in &ws.modules {
        let p = module_manifest_path(ws, m);
        let mf = fs::read_to_string(&p).map(|t| parse_module_file(ws, &t)).unwrap_or_default();
        let chain = module_extends_chain(ws, &mf.extends);
        parsed_mods.insert(m.name.clone(), (mf, chain));
    }

    let mut map: BTreeMap<(DeclTarget, String, String, String), DepGroup> = BTreeMap::new();
    for v in ws.variants() {
        if !selected.contains(&v.id) {
            continue;
        }
        let items = v
            .dependencies
            .iter()
            .map(|d| (DepScope::from_scope(d.scope).key(), d))
            .chain(v.compiler_plugins.iter().map(|d| ("compilerPlugins", d)))
            .chain(v.boms.iter().map(|d| ("boms", d)));
        for (scope_key, dep) in items {
            if !matches_dep_filter(&dep.coord, dep_filters) {
                continue;
            }
            if v.scala.is_none() && dep.coord.cross != CrossKind::Java {
                continue;
            }
            let art = match &v.scala {
                Some(s) => dep.coord.artifact_name(&s.full, v.platform),
                None => dep.coord.name.clone(),
            };
            let mm = format!("{}:{}", dep.coord.org, art);
            let coord_str = dep.coord.to_string();
            let (target, source_label, effective_scope) = match dep.source.last() {
                Some(VersionSource::Catalog { name, .. }) => {
                    let label = if name == "default" { "catalog".to_string() } else { format!("catalog:{name}") };
                    (DeclTarget::Catalog(name.clone()), label, scope_key.to_string())
                }
                _ if scope_key == "boms"
                    && parsed_mods.get(&v.module).is_none_or(|(mf, chain)| {
                        !variant_declares_bom_locally(ws, mf, chain, v, &coord_str, &dep.version)
                    })
                    && ws.config.boms.get(&coord_str).is_some_and(|ver| ver.0 == dep.version) =>
                {
                    (DeclTarget::WorkspaceBom, "workspace.boms".to_string(), scope_key.to_string())
                }
                _ => (DeclTarget::Module(v.module.clone()), v.module.clone(), scope_key.to_string()),
            };
            let key = (target.clone(), coord_str, effective_scope.clone(), dep.version.clone());
            let entry = map.entry(key).or_insert_with(|| DepGroup {
                target,
                coord: dep.coord.clone(),
                scope: effective_scope,
                current: dep.version.clone(),
                variants: BTreeSet::new(),
                maven_modules: BTreeSet::new(),
                source_label,
            });
            entry.variants.insert(v.id.clone());
            entry.maven_modules.insert(mm);
        }
    }
    map.into_values().collect()
}

struct VariantMetadata {
    resolved_versions: HashMap<String, Vec<String>>,
    pom_schemes: HashMap<String, VersionScheme>,
}

/// Fetches resolved graph versions and POM `info.versionScheme` metadata for `selected` JVM
/// variants (dependencies, BOMs, and compiler plugins).
fn collect_variant_metadata(
    ws: &Workspace,
    graph: &Graph,
    selected: &BTreeSet<String>,
    session: &SidecarSession<'_>,
    cache: &Path,
    strict_errors: bool,
    warnings: &mut Vec<String>,
) -> Result<VariantMetadata, DepsError> {
    let mut resolved_versions: HashMap<String, Vec<String>> = HashMap::new();
    let mut pom_schemes: HashMap<String, VersionScheme> = HashMap::new();
    let host = crate::system::host().system.clone();
    let jdk = ws
        .config
        .lock
        .jdk
        .as_ref()
        .map(|v| v.0.clone())
        .or_else(|| ws.config.toolchain.jdk.as_deref().and_then(install::jdk_major))
        .unwrap_or_else(|| "25".to_string());
    let mut ingest = |dg: crate::resolver::DependencyGraph| {
        for node in dg.nodes {
            resolved_versions.entry(node.module.clone()).or_default().push(node.version);
            if let Some(raw) = &node.version_scheme
                && let Some(parsed) = version_scheme::parse_scheme(raw)
            {
                pom_schemes.insert(node.module, parsed);
            }
        }
    };
    for v in ws.variants() {
        if !selected.contains(&v.id) || v.platform != Platform::Jvm {
            continue;
        }
        let mut reqs = Vec::new();
        if !v.dependencies.is_empty() || !v.boms.is_empty() {
            reqs.push(classpath_request(ws, graph, v, ClasspathKind::TestRuntime, &jdk));
        }
        if !v.compiler_plugins.is_empty() {
            reqs.push(install::plugin_request(ws, v, &jdk));
        }
        for req in reqs {
            match session.run(|s| s.graph(&req, &host, &jdk, session.repos, cache)) {
                Ok(dg) => ingest(dg),
                Err(e) if strict_errors => return Err(e),
                Err(e) => warnings.push(format!(
                    "could not inspect POM metadata for `{}` ({e}); compatibility falls back to `early-semver` unless `--scheme` is given",
                    v.id
                )),
            }
        }
    }
    Ok(VariantMetadata { resolved_versions, pom_schemes })
}

pub fn outdated(
    start: &Path,
    opts: &OutdatedOptions,
    resolver: Option<Arc<ResolverSlot>>,
) -> Result<OutdatedReport, DepsError> {
    let ws = workspace::load(start)?;
    let graph = Graph::build(&ws)?;
    let cwd = start.canonicalize().map_err(|e| DepsError::Usage(format!("cannot access {}: {e}", start.display())))?;
    let selected = filter::select(&ws, &graph, &opts.filter, &cwd)?;
    let groups = collect_dep_groups(&ws, &selected, &opts.dependencies);
    if groups.is_empty() {
        return Ok(OutdatedReport { ok: true, outdated: Vec::new(), checked: 0, up_to_date: 0, warnings: ws.warnings });
    }

    let (repos, machine) = install::repositories(&ws).map_err(DepsError::Install)?;
    let cache = cache::cache_dir();
    let session = SidecarSession::new(resolver.as_deref(), machine, &repos, opts.cancel.clone());
    let mut warnings = ws.warnings.clone();

    let mut versions_cache: HashMap<String, Vec<String>> = HashMap::new();
    let mut outdated_list = Vec::new();
    let mut checked = 0usize;
    let mut up_to_date = 0usize;

    let res: Result<(), DepsError> = (|| {
        let pom_schemes = if opts.scheme.is_some() {
            HashMap::new()
        } else {
            collect_variant_metadata(&ws, &graph, &selected, &session, &cache, false, &mut warnings)?.pom_schemes
        };
        for g in groups {
            checked += 1;
            let mut common: Option<Vec<String>> = None;
            for mm in &g.maven_modules {
                let list = match versions_cache.get(mm) {
                    Some(v) => v.clone(),
                    None => {
                        let fetched = session.run(|s| s.list_versions_with_refresh(mm, &repos, &cache, true))?;
                        versions_cache.insert(mm.clone(), fetched.clone());
                        fetched
                    }
                };
                common = Some(match common {
                    None => list,
                    Some(prev) => prev.into_iter().filter(|v| list.contains(v)).collect(),
                });
            }
            let available = common.unwrap_or_default();
            let pom_scheme = g.maven_modules.iter().find_map(|mm| pom_schemes.get(mm).copied());
            let (scheme, scheme_source) = match (opts.scheme, pom_scheme) {
                (Some(s), _) => (s, "flag"),
                (None, Some(s)) => (s, "pom"),
                (None, None) => (VersionScheme::EarlySemver, "default"),
            };
            let cand = version_scheme::pick_candidates(&available, &g.current, scheme, opts.pre);
            if cand.compatible.is_none() && cand.latest.is_none() {
                up_to_date += 1;
            } else {
                outdated_list.push(OutdatedEntry {
                    coord: g.coord.to_string(),
                    maven_modules: g.maven_modules.into_iter().collect(),
                    scope: g.scope,
                    source: g.source_label,
                    variants: g.variants.into_iter().collect(),
                    current: g.current,
                    compatible: cand.compatible,
                    latest: cand.latest,
                    version_scheme: scheme,
                    scheme_source,
                });
            }
        }
        Ok(())
    })();
    session.finish();
    res?;

    Ok(OutdatedReport { ok: true, outdated: outdated_list, checked, up_to_date, warnings })
}

#[derive(Debug, Clone, Default)]
pub struct UpdateOptions {
    pub dependencies: Vec<String>,
    pub filter: Vec<String>,
    pub latest: bool,
    pub pre: bool,
    pub scheme: Option<VersionScheme>,
    pub no_install: bool,
    pub dry_run: bool,
    pub cancel: Option<Arc<AtomicBool>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateChange {
    pub file: String,
    pub source: String,
    pub coord: String,
    pub from: String,
    pub to: String,
    pub version_scheme: VersionScheme,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateReport {
    pub ok: bool,
    pub dry_run: bool,
    pub changes: Vec<UpdateChange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install: Option<InstallSummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

pub fn update(
    start: &Path,
    opts: &UpdateOptions,
    resolver: Option<Arc<ResolverSlot>>,
) -> Result<UpdateReport, DepsError> {
    let ws = workspace::load(start)?;
    let graph = Graph::build(&ws)?;
    let cwd = start.canonicalize().map_err(|e| DepsError::Usage(format!("cannot access {}: {e}", start.display())))?;
    let selected = filter::select(&ws, &graph, &opts.filter, &cwd)?;

    // Check if explicit pinned versions were passed (e.g. `org.typelevel::cats-core:2.13.0`).
    let mut explicit_pins: BTreeMap<String, String> = BTreeMap::new();
    let mut name_filters: Vec<String> = Vec::new();
    for raw in &opts.dependencies {
        match parse_dep_arg(raw, true)? {
            ParsedDepArg::External { coord, spec: Some(VersionSpec::Exact { version }) } => {
                explicit_pins.insert(coord.to_string(), version.clone());
                name_filters.push(coord.to_string());
            }
            ParsedDepArg::External { coord, spec: Some(other) } => {
                return Err(DepsError::Usage(format!(
                    "cannot update `{coord}` to `{other}`; specify an exact version or omit the version"
                )));
            }
            ParsedDepArg::External { coord, spec: None } => {
                name_filters.push(coord.to_string());
            }
            ParsedDepArg::Workspace(m) => {
                return Err(DepsError::Usage(format!(
                    "`{m}` is a workspace module; `scpm update` applies to external dependencies"
                )));
            }
        }
    }

    let groups = collect_dep_groups(&ws, &selected, &name_filters);
    if !name_filters.is_empty() && groups.is_empty() {
        return Err(DepsError::Usage(format!(
            "no matching dependencies found in the selected modules ({})",
            name_filters.join(", ")
        )));
    }

    let (repos, machine) = install::repositories(&ws).map_err(DepsError::Install)?;
    let cache = cache::cache_dir();
    let session = SidecarSession::new(resolver.as_deref(), machine, &repos, opts.cancel.clone());
    let mut warnings = ws.warnings.clone();

    let mut file_bufs: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut changes: Vec<UpdateChange> = Vec::new();

    if !explicit_pins.is_empty() {
        session.finish();
        for g in &groups {
            let coord_str = g.coord.to_string();
            let Some(new_ver) = explicit_pins.get(&coord_str) else { continue };
            if new_ver == &g.current {
                continue;
            }
            apply_version_update(
                &ws,
                g,
                new_ver,
                opts.scheme.unwrap_or(VersionScheme::EarlySemver),
                &mut file_bufs,
                &mut changes,
            )?;
        }
    } else {
        let mut versions_cache: HashMap<String, Vec<String>> = HashMap::new();
        let strict_schemes = !opts.latest && opts.scheme.is_none();
        let res: Result<(), DepsError> = (|| {
            let pom_schemes = if opts.scheme.is_some() {
                HashMap::new()
            } else {
                collect_variant_metadata(&ws, &graph, &selected, &session, &cache, strict_schemes, &mut warnings)?
                    .pom_schemes
            };
            for g in &groups {
                let mut common: Option<Vec<String>> = None;
                for mm in &g.maven_modules {
                    let list = match versions_cache.get(mm) {
                        Some(v) => v.clone(),
                        None => {
                            let fetched = session.run(|s| s.list_versions_with_refresh(mm, &repos, &cache, true))?;
                            versions_cache.insert(mm.clone(), fetched.clone());
                            fetched
                        }
                    };
                    common = Some(match common {
                        None => list,
                        Some(prev) => prev.into_iter().filter(|v| list.contains(v)).collect(),
                    });
                }
                let available = common.unwrap_or_default();
                let pom_scheme = g.maven_modules.iter().find_map(|mm| pom_schemes.get(mm).copied());
                let scheme = opts.scheme.or(pom_scheme).unwrap_or(VersionScheme::EarlySemver);
                let cand = version_scheme::pick_candidates(&available, &g.current, scheme, opts.pre);
                let chosen = if opts.latest { cand.latest } else { cand.compatible };
                if let Some(new_ver) = chosen {
                    apply_version_update(&ws, g, &new_ver, scheme, &mut file_bufs, &mut changes)?;
                }
            }
            Ok(())
        })();
        session.finish();
        res?;
    }

    if changes.is_empty() {
        return Ok(UpdateReport { ok: true, dry_run: opts.dry_run, changes, install: None, warnings });
    }
    if opts.dry_run {
        return Ok(UpdateReport { ok: true, dry_run: true, changes, install: None, warnings });
    }
    let (install, mut commit_warnings) =
        commit_edits(&ws.root, &file_bufs, opts.no_install, resolver, opts.cancel.as_deref())?;
    for w in warnings {
        if !commit_warnings.contains(&w) {
            commit_warnings.insert(0, w);
        }
    }
    Ok(UpdateReport { ok: true, dry_run: false, changes, install, warnings: commit_warnings })
}

fn push_unique_update_change(
    changes: &mut Vec<UpdateChange>,
    file: String,
    source: String,
    coord: String,
    from: String,
    to: String,
    version_scheme: VersionScheme,
) {
    if !changes.iter().any(|c| c.file == file && c.source == source && c.coord == coord && c.from == from && c.to == to)
    {
        changes.push(UpdateChange { file, source, coord, from, to, version_scheme });
    }
}

fn apply_version_update(
    ws: &Workspace,
    g: &DepGroup,
    new_ver: &str,
    scheme: VersionScheme,
    file_bufs: &mut BTreeMap<PathBuf, String>,
    changes: &mut Vec<UpdateChange>,
) -> Result<(), DepsError> {
    let coord_str = g.coord.to_string();
    let ws_settings_path = settings_manifest_path(ws);
    match &g.target {
        DeclTarget::Catalog(cat_name) => {
            let text = read_file_cached(file_bufs, &ws_settings_path)?;
            let updated = if cat_name == "default" {
                yaml_edit::set_entry(&text, &["catalog"], &coord_str, new_ver)?
            } else {
                yaml_edit::set_entry(&text, &["catalogs", cat_name], &coord_str, new_ver)?
            };
            file_bufs.insert(ws_settings_path.clone(), updated);
            push_unique_update_change(
                changes,
                rel_path(&ws.root, &ws_settings_path),
                g.source_label.clone(),
                coord_str,
                g.current.clone(),
                new_ver.to_string(),
                scheme,
            );
        }
        DeclTarget::WorkspaceBom => {
            let text = read_file_cached(file_bufs, &ws_settings_path)?;
            let updated = yaml_edit::set_entry(&text, &["boms"], &coord_str, new_ver)?;
            file_bufs.insert(ws_settings_path.clone(), updated);
            push_unique_update_change(
                changes,
                rel_path(&ws.root, &ws_settings_path),
                "workspace.boms".into(),
                coord_str,
                g.current.clone(),
                new_ver.to_string(),
                scheme,
            );
        }
        DeclTarget::Module(mod_name) => {
            let Some(m) = ws.module(mod_name) else {
                return Err(DepsError::Command(format!("module `{mod_name}` not found")));
            };
            let mod_path = module_manifest_path(ws, m);
            let mut mod_text = read_file_cached(file_bufs, &mod_path)?;
            let parsed_mod = parse_module_file(ws, &mod_text);
            let selected_variants: Vec<&crate::workspace::Variant> =
                g.variants.iter().filter_map(|vid| ws.variant(vid)).collect();

            let mut remaining: Vec<&crate::workspace::Variant> = Vec::new();
            let mut updated_mod_selectors: BTreeSet<String> = BTreeSet::new();
            let mut updated_mod_top = false;

            for v in &selected_variants {
                let matching_sels: Vec<String> = parsed_mod
                    .variants
                    .iter()
                    .filter(|(sel, vm)| {
                        selector_matches_variant(sel, v)
                            && scope_map_has_coord_version(vm, &g.scope, &coord_str, &g.current)
                    })
                    .map(|(sel, _)| sel.clone())
                    .collect();
                if !matching_sels.is_empty() {
                    updated_mod_selectors.extend(matching_sels);
                } else {
                    remaining.push(*v);
                }
            }
            for sel in &updated_mod_selectors {
                mod_text = yaml_edit::set_entry(&mod_text, &["variants", sel, &g.scope], &coord_str, new_ver)?;
            }
            if !remaining.is_empty() && scope_map_has_coord_version(&parsed_mod, &g.scope, &coord_str, &g.current) {
                mod_text = yaml_edit::set_entry(&mod_text, &[&g.scope], &coord_str, new_ver)?;
                updated_mod_top = true;
                remaining.clear();
            }
            if !updated_mod_selectors.is_empty() || updated_mod_top {
                file_bufs.insert(mod_path.clone(), mod_text);
                push_unique_update_change(
                    changes,
                    rel_path(&ws.root, &mod_path),
                    mod_name.clone(),
                    coord_str.clone(),
                    g.current.clone(),
                    new_ver.to_string(),
                    scheme,
                );
            }
            if remaining.is_empty() {
                return Ok(());
            }

            // Remaining variants inherit from a preset in this module's `extends` closure.
            let chain = module_extends_chain(ws, &parsed_mod.extends);
            let mut ws_text = read_file_cached(file_bufs, &ws_settings_path)?;
            let mut preset_updated = false;
            for v in remaining {
                for pname in chain.iter().rev() {
                    let Some(preset) = ws.config.presets.get(pname) else { continue };
                    let matching_sels: Vec<String> = preset
                        .variants
                        .iter()
                        .filter(|(sel, vm)| {
                            selector_matches_variant(sel, v)
                                && scope_map_has_coord_version(vm, &g.scope, &coord_str, &g.current)
                        })
                        .map(|(sel, _)| sel.clone())
                        .collect();
                    if !matching_sels.is_empty() {
                        for sel in matching_sels {
                            ws_text = yaml_edit::set_entry(
                                &ws_text,
                                &["presets", pname, "variants", &sel, &g.scope],
                                &coord_str,
                                new_ver,
                            )?;
                            preset_updated = true;
                        }
                        break;
                    }
                    if scope_map_has_coord_version(preset, &g.scope, &coord_str, &g.current) {
                        ws_text = yaml_edit::set_entry(&ws_text, &["presets", pname, &g.scope], &coord_str, new_ver)?;
                        preset_updated = true;
                        break;
                    }
                }
            }
            if preset_updated {
                file_bufs.insert(ws_settings_path.clone(), ws_text);
                push_unique_update_change(
                    changes,
                    rel_path(&ws.root, &ws_settings_path),
                    "presets".into(),
                    coord_str,
                    g.current.clone(),
                    new_ver.to_string(),
                    scheme,
                );
            }
        }
    }
    Ok(())
}

fn scope_map_has_coord_version(m: &ModuleFile, scope_key: &str, coord: &str, expected: &str) -> bool {
    let matches_inline = |v: Option<&crate::version::Ver>| {
        v.is_some_and(
            |s| matches!(VersionSpec::parse(s.as_str()), Ok(VersionSpec::Exact { ref version }) if version == expected),
        )
    };
    match scope_key {
        "dependencies" => matches_inline(m.dependencies.get(coord).map(|d| d.version())),
        "providedDependencies" => matches_inline(m.provided_dependencies.get(coord).map(|d| d.version())),
        "runtimeDependencies" => matches_inline(m.runtime_dependencies.get(coord).map(|d| d.version())),
        "testDependencies" => matches_inline(m.test_dependencies.get(coord).map(|d| d.version())),
        "compilerPlugins" => matches_inline(m.compiler_plugins.get(coord).map(|d| d.version())),
        "boms" => matches_inline(m.boms.get(coord)),
        _ => false,
    }
}

fn parse_module_file(ws: &Workspace, text: &str) -> ModuleFile {
    let Ok(mut val) = serde_yaml_ng::from_str::<Value>(text) else {
        return ModuleFile::default();
    };
    if ws.workspace_file.is_none()
        && let Some(map) = val.as_mapping_mut()
    {
        for key in crate::config::WORKSPACE_ONLY_KEYS {
            map.remove(Value::String((*key).to_string()));
        }
        map.remove(Value::String("ide".to_string()));
    }
    serde_yaml_ng::from_value(val).unwrap_or_default()
}

fn read_file_cached(bufs: &mut BTreeMap<PathBuf, String>, path: &Path) -> Result<String, DepsError> {
    if let Some(existing) = bufs.get(path) {
        return Ok(existing.clone());
    }
    let text =
        fs::read_to_string(path).map_err(|e| DepsError::Command(format!("cannot read {}: {e}", path.display())))?;
    bufs.insert(path.to_path_buf(), text.clone());
    Ok(text)
}

// -------------------------------------------------------------------------------------------------
// `scpm dedupe`
// -------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
pub struct DedupeOptions {
    pub dependencies: Vec<String>,
    pub filter: Vec<String>,
    pub force: bool,
    pub check: bool,
    pub scheme: Option<VersionScheme>,
    pub no_install: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupeConflict {
    pub coord: String,
    pub versions: Vec<String>,
    pub target: String,
    pub version_scheme: VersionScheme,
    pub message: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupeReport {
    pub ok: bool,
    pub dry_run: bool,
    pub changes: Vec<UpdateChange>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<DedupeConflict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install: Option<InstallSummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

pub fn dedupe(
    start: &Path,
    opts: &DedupeOptions,
    resolver: Option<Arc<ResolverSlot>>,
) -> Result<DedupeReport, DepsError> {
    let ws = workspace::load(start)?;
    let graph = Graph::build(&ws)?;
    let cwd = start.canonicalize().map_err(|e| DepsError::Usage(format!("cannot access {}: {e}", start.display())))?;
    let selected = filter::select(&ws, &graph, &opts.filter, &cwd)?;
    let groups = collect_dep_groups(&ws, &selected, &opts.dependencies);
    if groups.is_empty() {
        return Ok(DedupeReport {
            ok: true,
            dry_run: opts.dry_run || opts.check,
            changes: Vec::new(),
            conflicts: Vec::new(),
            install: None,
            warnings: ws.warnings,
        });
    }

    let (repos, machine) = install::repositories(&ws).map_err(DepsError::Install)?;
    let cache = cache::cache_dir();
    let session = SidecarSession::new(resolver.as_deref(), machine, &repos, None);
    let mut warnings = ws.warnings.clone();

    let meta = collect_variant_metadata(&ws, &graph, &selected, &session, &cache, false, &mut warnings);
    session.finish();
    let meta = meta?;
    let resolved_versions = meta.resolved_versions;
    let pom_schemes = meta.pom_schemes;

    // Group by `(coord, scala_binary_bucket)` so Scala 3 (`_3`) and Scala 2.13 (`_2.13`)
    // catalog/module ecosystems aren't conflated if a named catalog intentionally separates them.
    let mut buckets: BTreeMap<(String, String), Vec<&DepGroup>> = BTreeMap::new();
    for g in &groups {
        let bucket_key = match g.coord.cross {
            CrossKind::Java => String::new(),
            CrossKind::Binary | CrossKind::Full => {
                // Separate by the artifact name(s) in this declaration (e.g. `cats-core_3` vs `cats-core_2.13`).
                if matches!(g.target, DeclTarget::Catalog(_)) && g.maven_modules.len() > 1 {
                    "cross".to_string()
                } else {
                    g.maven_modules.iter().next().cloned().unwrap_or_default()
                }
            }
        };
        buckets.entry((g.coord.to_string(), bucket_key)).or_default().push(g);
    }

    let mut file_bufs: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut changes: Vec<UpdateChange> = Vec::new();
    let mut conflicts: Vec<DedupeConflict> = Vec::new();

    for ((coord_str, _), bucket) in buckets {
        let mut versions: BTreeSet<String> = bucket.iter().map(|g| g.current.clone()).collect();
        for g in &bucket {
            for mm in &g.maven_modules {
                if let Some(rvs) = resolved_versions.get(mm) {
                    for rv in rvs {
                        versions.insert(rv.clone());
                    }
                }
            }
        }
        if versions.len() <= 1 {
            continue;
        }
        let target = versions.iter().max_by_key(|v| MavenVersion::parse(v)).expect("non-empty").clone();
        let pom_scheme = bucket.iter().flat_map(|g| g.maven_modules.iter()).find_map(|mm| pom_schemes.get(mm).copied());
        let scheme = opts.scheme.or(pom_scheme).unwrap_or(VersionScheme::EarlySemver);

        let incompat: Vec<String> = versions
            .iter()
            .filter(|v| *v != &target && !version_scheme::is_compatible(scheme, v, &target))
            .cloned()
            .collect();
        if !incompat.is_empty() && !opts.force {
            conflicts.push(DedupeConflict {
                coord: coord_str.clone(),
                versions: versions.into_iter().collect(),
                target: target.clone(),
                version_scheme: scheme,
                message: format!(
                    "`{coord_str}` has incompatible versions ({}) under `{}` (target `{target}`); pass `--force` to unify anyway",
                    incompat.join(", "),
                    scheme_name(scheme)
                ),
            });
            continue;
        }

        for g in bucket {
            if g.current != target {
                apply_version_update(&ws, g, &target, scheme, &mut file_bufs, &mut changes)?;
            }
        }
    }

    let conflict_policy = ws.config.policy.version_conflicts.unwrap_or_default();
    if !conflicts.is_empty() && !opts.check && conflict_policy == VersionConflictPolicy::Error {
        let msgs: Vec<&str> = conflicts.iter().map(|c| c.message.as_str()).collect();
        return Err(DepsError::Command(format!("cannot dedupe incompatible versions:\n  {}", msgs.join("\n  "))));
    }

    if opts.check {
        let ok = changes.is_empty() && conflicts.is_empty();
        return Ok(DedupeReport { ok, dry_run: true, changes, conflicts, install: None, warnings });
    }
    if opts.dry_run || changes.is_empty() {
        return Ok(DedupeReport { ok: true, dry_run: opts.dry_run, changes, conflicts, install: None, warnings });
    }
    let (install, mut commit_warnings) = commit_edits(&ws.root, &file_bufs, opts.no_install, resolver, None)?;
    for c in &conflicts {
        warnings.push(c.message.clone());
    }
    for w in warnings {
        if !commit_warnings.contains(&w) {
            commit_warnings.insert(0, w);
        }
    }
    Ok(DedupeReport { ok: true, dry_run: false, changes, conflicts, install, warnings: commit_warnings })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dependency_arguments() {
        assert_eq!(
            parse_dep_arg("org.typelevel::cats-core:2.13.0", true).unwrap(),
            ParsedDepArg::External {
                coord: Coord::parse("org.typelevel::cats-core").unwrap(),
                spec: Some(VersionSpec::Exact { version: "2.13.0".into() }),
            }
        );
        assert_eq!(
            parse_dep_arg("org.typelevel::cats-core@2.13.0", true).unwrap(),
            ParsedDepArg::External {
                coord: Coord::parse("org.typelevel::cats-core").unwrap(),
                spec: Some(VersionSpec::Exact { version: "2.13.0".into() }),
            }
        );
        assert_eq!(
            parse_dep_arg("org.typelevel::cats-core:catalog", true).unwrap(),
            ParsedDepArg::External {
                coord: Coord::parse("org.typelevel::cats-core").unwrap(),
                spec: Some(VersionSpec::Catalog { catalog: None }),
            }
        );
        assert_eq!(
            parse_dep_arg("org.typelevel::cats-core:catalog:spark", true).unwrap(),
            ParsedDepArg::External {
                coord: Coord::parse("org.typelevel::cats-core").unwrap(),
                spec: Some(VersionSpec::Catalog { catalog: Some("spark".into()) }),
            }
        );
        assert_eq!(
            parse_dep_arg("org.typelevel::cats-core", true).unwrap(),
            ParsedDepArg::External { coord: Coord::parse("org.typelevel::cats-core").unwrap(), spec: None }
        );
        assert_eq!(parse_dep_arg("util", true).unwrap(), ParsedDepArg::Workspace("util".into()));
        assert_eq!(parse_dep_arg("util:workspace:*", true).unwrap(), ParsedDepArg::Workspace("util".into()));
        assert!(parse_dep_arg("org.typelevel::cats-core:^2.13.0", true).is_err());
        assert!(parse_dep_arg("org.typelevel::cats-core@^2.13.0", true).is_err());
    }
}
