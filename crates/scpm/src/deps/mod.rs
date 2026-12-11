//! Dependency maintenance commands (`add`, `remove`, `update`, `outdated`, `dedupe`) and shared
//! MCP write-tool implementations (design §5.4, §5.5, §9.3).

mod add;
mod dedupe;
mod outdated;
mod remove;
mod update;

pub use add::{AddChange, AddOptions, AddReport, add};
pub use dedupe::{DedupeConflict, DedupeOptions, DedupeReport, dedupe};
pub use outdated::{OutdatedEntry, OutdatedOptions, OutdatedReport, outdated};
pub use remove::{RemoveChange, RemoveOptions, RemoveReport, remove};
pub use update::{UpdateChange, UpdateOptions, UpdateReport, update};

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;
use serde_yaml_ng::Value;

use crate::config::{MODULE_FILE, ModuleFile, VersionScheme};
use crate::coord::{Coord, CrossKind};
use crate::diag::Diagnostics;
use crate::filter;
use crate::graph::Graph;
use crate::install::{self, ClasspathKind, InstallError, InstallOptions, InstallSummary, classpath_request};
use crate::journal::Writer;
use crate::lockfile::Lockfile;
use crate::machine::Machine;
use crate::platform::Platform;
use crate::repo::Repo;
use crate::resolver::Resolver;
use crate::version::VersionSpec;
use crate::version_scheme;
use crate::workspace::{self, Module, Scope, Variant, VersionSource, Workspace};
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

impl FromStr for DepScope {
    type Err = DepsError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "compile" => Ok(DepScope::Compile),
            "provided" => Ok(DepScope::Provided),
            "runtime" => Ok(DepScope::Runtime),
            "test" => Ok(DepScope::Test),
            "plugin" => Ok(DepScope::Plugin),
            other => Err(DepsError::Usage(format!("unknown scope `{other}`"))),
        }
    }
}

/// A parsed dependency specification from CLI / MCP arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ParsedDepArg {
    Workspace { module: String, test: bool },
    External { coord: Coord, spec: Option<VersionSpec> },
}

pub(super) fn parse_dep_arg(raw: &str, allow_bare: bool) -> Result<ParsedDepArg, DepsError> {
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
        return Ok(ParsedDepArg::Workspace { module: raw.to_string(), test: false });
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
        VersionSpec::Workspace { range } if range == "*" || range == "test" => {
            Ok(ParsedDepArg::Workspace { module: module.to_string(), test: range == "test" })
        }
        VersionSpec::Workspace { range } => Err(DepsError::Usage(format!(
            "`workspace:{range}` is not supported; use `workspace:*` (or `workspace:test` with `--test`)"
        ))),
        _ => Err(DepsError::Usage(format!(
            "`{module}` has no `:` separator; workspace modules require `workspace:*` (or `workspace:test` with `--test`) and external coordinates use `org:name` or `org::name`"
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

pub(super) fn check_cancelled(cancel: Option<&AtomicBool>) -> Result<(), DepsError> {
    if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
        return Err(DepsError::Command("was stopped (request cancelled)".into()));
    }
    Ok(())
}

pub(super) fn check_resolver_access(
    machine: &Machine,
    repos: &[Repo],
    cancel: Option<&AtomicBool>,
) -> Result<(), DepsError> {
    check_cancelled(cancel)?;
    machine.check_proxies(repos).map_err(|e| DepsError::Install(e.into()))
}

/// Selects modules targeted by `add`/`remove`, defaulting to the lone module or current directory.
pub(super) fn select_target_modules<'a>(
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

pub(super) fn settings_manifest_path(ws: &Workspace) -> PathBuf {
    ws.workspace_file.clone().unwrap_or_else(|| ws.root.join(MODULE_FILE))
}

pub(super) fn module_edit_path(variant: Option<&str>, scope_key: &str) -> Vec<String> {
    match variant {
        Some(sel) => vec!["variants".to_string(), sel.to_string(), scope_key.to_string()],
        None => vec![scope_key.to_string()],
    }
}

pub(super) struct CommitResult {
    pub(super) install: Option<InstallSummary>,
    pub(super) warnings: Vec<String>,
    pub(super) refresh: Option<(Workspace, Lockfile)>,
}

/// Applies buffered file edits transactionally with [`Writer`], reloads the workspace, and runs
/// `install` unless `no_install` is true. Rolls back all edits (and any updated lockfile) on
/// failure or cancellation. Returns the reloaded workspace and host-projected lockfile so callers
/// can refresh IDE files outside `deps`.
pub(super) fn commit_edits(
    ws_root: &Path,
    edits: &BTreeMap<PathBuf, String>,
    no_install: bool,
    cancel: Option<&AtomicBool>,
) -> Result<CommitResult, DepsError> {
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
        return Ok(CommitResult { install: None, warnings: new_ws.warnings, refresh: None });
    }
    if let Err(e) = check_cancelled(cancel) {
        writer.undo();
        return Err(e);
    }
    let opts = InstallOptions { frozen: false, ..Default::default() };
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
    let warnings = summary.warnings.clone();
    let refresh = Lockfile::read(&new_ws.root)
        .ok()
        .flatten()
        .and_then(|lock| install::host_projection(&lock).ok().map(|(proj, _)| (new_ws, proj)));
    Ok(CommitResult { install: Some(summary), warnings, refresh })
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum DeclTarget {
    Catalog(String),
    WorkspaceBom,
    Module(String),
}

#[derive(Debug, Clone)]
pub(super) struct DepGroup {
    pub(super) target: DeclTarget,
    pub(super) coord: Coord,
    pub(super) scope: String,
    pub(super) current: String,
    pub(super) variants: BTreeSet<String>,
    pub(super) maven_modules: BTreeSet<String>,
    pub(super) source_label: String,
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
pub(super) fn module_extends_chain(ws: &Workspace, extends: &[String]) -> Vec<String> {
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

pub(super) fn selector_matches_variant(sel: &str, v: &Variant) -> bool {
    crate::selector::VariantSelector::parse(sel).is_ok_and(|parsed| parsed.matches(v.platform, v.scala.as_ref()))
}

fn variant_declares_bom_locally(
    ws: &Workspace,
    parsed_mod: &ModuleFile,
    extends_chain: &[String],
    v: &Variant,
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

pub(super) fn collect_dep_groups(ws: &Workspace, selected: &BTreeSet<String>, dep_filters: &[String]) -> Vec<DepGroup> {
    let mut parsed_mods: HashMap<String, (ModuleFile, Vec<String>)> = HashMap::new();
    for m in &ws.modules {
        let p = ws.root.join(workspace::module_file(m));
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

pub(super) struct VariantMetadata {
    pub(super) resolved_versions: HashMap<String, Vec<String>>,
    pub(super) pom_schemes: HashMap<String, VersionScheme>,
}

pub(super) struct ResolverCtx<'a> {
    pub(super) machine: &'a Machine,
    pub(super) repos: &'a [Repo],
    pub(super) cache: &'a Path,
    pub(super) cancel: Option<&'a AtomicBool>,
}

/// Fetches resolved graph versions and POM `info.versionScheme` metadata for `selected` JVM
/// variants (dependencies, BOMs, and compiler plugins).
pub(super) fn collect_variant_metadata(
    ws: &Workspace,
    graph: &Graph,
    selected: &BTreeSet<String>,
    ctx: &ResolverCtx<'_>,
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
            check_resolver_access(ctx.machine, ctx.repos, ctx.cancel)?;
            match Resolver::shared()
                .graph(ctx.machine, &req, &host, &jdk, ctx.repos, ctx.cache)
                .map_err(|e| DepsError::Install(e.into()))
            {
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

pub(super) fn fetch_common_versions<'a>(
    ctx: &ResolverCtx<'_>,
    maven_modules: impl IntoIterator<Item = &'a String>,
    versions_cache: &mut HashMap<String, Vec<String>>,
) -> Result<Vec<String>, DepsError> {
    let mut common: Option<Vec<String>> = None;
    for mm in maven_modules {
        let list = match versions_cache.get(mm) {
            Some(v) => v.clone(),
            None => {
                check_resolver_access(ctx.machine, ctx.repos, ctx.cancel)?;
                let fetched = Resolver::shared()
                    .list_versions_with_refresh(ctx.machine, mm, ctx.repos, ctx.cache, true)
                    .map_err(|e| DepsError::Install(e.into()))?;
                versions_cache.insert(mm.clone(), fetched.clone());
                fetched
            }
        };
        common = Some(match common {
            None => list,
            Some(prev) => prev.into_iter().filter(|v| list.contains(v)).collect(),
        });
    }
    Ok(common.unwrap_or_default())
}

pub(super) fn scope_map_has_coord_version(m: &ModuleFile, scope_key: &str, coord: &str, expected: &str) -> bool {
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

pub(super) fn parse_module_file(ws: &Workspace, text: &str) -> ModuleFile {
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

pub(super) fn read_file_cached(bufs: &mut BTreeMap<PathBuf, String>, path: &Path) -> Result<String, DepsError> {
    if let Some(existing) = bufs.get(path) {
        return Ok(existing.clone());
    }
    let text =
        fs::read_to_string(path).map_err(|e| DepsError::Command(format!("cannot read {}: {e}", path.display())))?;
    bufs.insert(path.to_path_buf(), text.clone());
    Ok(text)
}

pub(super) fn read_or_cached(bufs: &BTreeMap<PathBuf, String>, path: &Path) -> Result<String, DepsError> {
    if let Some(existing) = bufs.get(path) {
        return Ok(existing.clone());
    }
    fs::read_to_string(path).map_err(|e| DepsError::Command(format!("cannot read {}: {e}", path.display())))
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
        assert_eq!(
            parse_dep_arg("util", true).unwrap(),
            ParsedDepArg::Workspace { module: "util".into(), test: false }
        );
        assert_eq!(
            parse_dep_arg("util:workspace:*", true).unwrap(),
            ParsedDepArg::Workspace { module: "util".into(), test: false }
        );
        assert_eq!(
            parse_dep_arg("util:workspace:test", true).unwrap(),
            ParsedDepArg::Workspace { module: "util".into(), test: true }
        );
        assert!(parse_dep_arg("org.typelevel::cats-core:^2.13.0", true).is_err());
        assert!(parse_dep_arg("org.typelevel::cats-core@^2.13.0", true).is_err());
    }

    #[test]
    fn parses_dep_scope_from_str() {
        assert_eq!("compile".parse::<DepScope>().unwrap(), DepScope::Compile);
        assert_eq!("provided".parse::<DepScope>().unwrap(), DepScope::Provided);
        assert_eq!("runtime".parse::<DepScope>().unwrap(), DepScope::Runtime);
        assert_eq!("test".parse::<DepScope>().unwrap(), DepScope::Test);
        assert_eq!("plugin".parse::<DepScope>().unwrap(), DepScope::Plugin);
        let err = "bogus".parse::<DepScope>().unwrap_err();
        assert_eq!(err.to_string(), "unknown scope `bogus`");
    }
}
