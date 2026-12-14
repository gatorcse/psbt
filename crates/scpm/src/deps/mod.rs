//! Dependency maintenance commands (`add`, `remove`, `update`, `outdated`, `dedupe`) and shared
//! MCP write-tool implementations (design §5.4, §5.5, §9.3).

mod add;
mod dedupe;
mod outdated;
mod remove;
mod update;

pub(crate) use add::{AddOptions, AddReport, add};
pub(crate) use dedupe::{DedupeOptions, DedupeReport, dedupe};
pub(crate) use outdated::{OutdatedOptions, OutdatedReport, outdated};
pub(crate) use remove::{RemoveOptions, RemoveReport, remove};
pub(crate) use update::{UpdateOptions, UpdateReport, update};

pub use scpm_model::workspace::DepScope;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use scpm_fs::journal::Writer;
use scpm_model::config::{MODULE_FILE, ModuleFile, VersionScheme};
use scpm_model::coord::{Coord, CrossKind};
use scpm_model::diag::Diagnostics;
use scpm_model::filter;
use scpm_model::graph::Graph;
use scpm_model::lockfile::{ClasspathKind, Lockfile};
use scpm_model::platform::Platform;
use scpm_model::version::VersionSpec;
use scpm_model::version_scheme;
use scpm_model::workspace::{self, Module, Variant, VersionSource, Workspace};
use scpm_model::yaml_edit;
use scpm_resolve::install::{self, InstallError, InstallSummary, classpath_request};
use scpm_resolve::machine::Machine;
use scpm_resolve::repo::Repo;
use scpm_resolve::resolver::Resolver;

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
    #[error("{source}\n{detail}")]
    Rollback { source: Box<DepsError>, detail: String },
}

/// Both adapters must retain the classification and context of a failed rollback.
impl From<DepsError> for scpm_api::CommandError {
    fn from(e: DepsError) -> Self {
        match e {
            DepsError::Usage(m) => Self::usage(m),
            DepsError::Config(d) => d.into(),
            DepsError::Install(e) => scpm_api::InstallError::from(e).into(),
            DepsError::Command(m) => Self::new(m),
            DepsError::Rollback { source, detail } => {
                let mut error = Self::from(*source);
                if let Some(mut diags) = error.diagnostics.take() {
                    diags.push(scpm_model::diag::Diagnostic::new(detail));
                    return diags.into();
                }
                error.message.push('\n');
                error.message.push_str(&detail);
                error
            }
        }
    }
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

impl From<scpm_fs::journal::WriteError> for DepsError {
    fn from(e: scpm_fs::journal::WriteError) -> Self {
        DepsError::Command(e.0)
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
    let mut writer = Writer::default();
    let mut written_lock = None;
    let apply = (|| -> Result<_, DepsError> {
        for (path, content) in edits {
            writer.write_or_replace(path, content)?;
        }
        check_cancelled(cancel)?;
        let ws = workspace::load(ws_root)?;
        let graph = Graph::build(&ws)?;
        check_cancelled(cancel)?;
        if no_install {
            return Ok((ws, None));
        }
        let opts = scpm_build::toolchain::install_options();
        let (res, written) = scpm_build::toolchain::install_tracking_lock(&ws, &graph, opts);
        written_lock = written;
        let summary = res?;
        check_cancelled(cancel)?;
        Ok((ws, Some(summary)))
    })();

    let (new_ws, summary) =
        apply.map_err(|source| source.with_rollback(ws_root, writer.undo_checked(), written_lock))?;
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

impl DepsError {
    pub(crate) fn with_rollback(
        self,
        root: &Path,
        mut failures: Vec<scpm_fs::journal::WriteError>,
        written_lock: Option<scpm_model::lockfile::LockfileChange>,
    ) -> Self {
        if let Some(change) = written_lock
            && let Err(e) = install::rollback_lockfile(root, change)
        {
            failures.push(e);
        }
        if failures.is_empty() {
            return self;
        }
        let reasons = failures.into_iter().map(|e| e.0).collect::<Vec<_>>().join("\n  ");
        let detail = format!("incomplete rollback:\n  {reasons}\nReview the affected files and rerun `scpm install`.");
        Self::Rollback { source: Box::new(self), detail }
    }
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
    scpm_model::selector::VariantSelector::parse(sel).is_ok_and(|parsed| parsed.matches(v.platform, v.scala.as_ref()))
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

pub(super) fn collect_dep_groups(
    ws: &Workspace,
    selected: &BTreeSet<String>,
    dep_filters: &[String],
) -> Result<Vec<DepGroup>, DepsError> {
    let mut parsed_mods: HashMap<String, (ModuleFile, Vec<String>)> = HashMap::new();
    for m in &ws.modules {
        let p = ws.root.join(workspace::module_file(m));
        let text =
            fs::read_to_string(&p).map_err(|e| DepsError::Command(format!("cannot read {}: {e}", p.display())))?;
        let mf = ws.parse_module_declarations(&p, &text)?;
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
    Ok(map.into_values().collect())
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
    let host = scpm_jvm::jdk::host().system.clone();
    let jdk = ws
        .config
        .lock
        .jdk
        .as_ref()
        .map(|v| v.0.clone())
        .or_else(|| ws.config.toolchain.jdk.as_deref().and_then(scpm_model::version::jdk_major))
        .unwrap_or_else(|| "25".to_string());
    let mut ingest = |dg: scpm_resolve::resolver::DependencyGraph| {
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
    let matches_inline = |v: Option<&scpm_model::version::Ver>| {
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
}
