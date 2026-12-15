//! Dependency maintenance commands (`add`, `remove`, `update`, `outdated`, `dedupe`) and shared
//! MCP write-tool implementations (design §5.4, §5.5, §9.3).

mod add;
mod dedupe;
mod outdated;
mod ownership;
mod remove;
mod transaction;
mod update;

pub(crate) use add::{AddOptions, AddReport, add};
pub(crate) use dedupe::{DedupeOptions, DedupeReport, dedupe};
pub(crate) use outdated::{OutdatedOptions, OutdatedReport, outdated};
pub(crate) use remove::{RemoveOptions, RemoveReport, remove};
pub(crate) use update::{UpdateOptions, UpdateReport, update};

pub use scpm_model::workspace::DepScope;

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use scpm_model::config::{MODULE_FILE, VersionScheme};
use scpm_model::coord::Coord;
use scpm_model::diag::Diagnostics;
use scpm_model::filter;
use scpm_model::graph::Graph;
use scpm_model::lockfile::ClasspathKind;
use scpm_model::platform::Platform;
use scpm_model::selector::VariantSelector;
use scpm_model::version::VersionSpec;
use scpm_model::version_scheme;
use scpm_model::workspace::{Module, Variant, Workspace};
use scpm_model::yaml_edit;
use scpm_resolve::install::{self, InstallError, classpath_request};
use scpm_resolve::machine::Machine;
use scpm_resolve::repo::Repo;
use scpm_resolve::resolver::Resolver;

use transaction::EditPlan;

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

/// A manifest edit applies to the entire YAML block. Never narrow its
/// consumer list by intersecting it with the filter after choosing the block.
struct EditTarget<'a> {
    module: &'a Module,
    selector: Option<&'a str>,
    variants: Vec<&'a Variant>,
}

/// Catalog rows have no module or overlay. Module rows name the exact
/// selector (when present) and the variants covered by that block.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub(crate) struct EditLocation {
    pub module: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<String>,
}

impl EditTarget<'_> {
    fn location(&self) -> EditLocation {
        EditLocation {
            module: Some(self.module.name.clone()),
            variant: self.selector.map(str::to_owned),
            variants: self.variants.iter().map(|v| v.id.clone()).collect(),
        }
    }

    fn path(&self, scope: DepScope) -> Vec<&str> {
        match self.selector {
            Some(sel) => vec!["variants", sel, scope.key()],
            None => vec![scope.key()],
        }
    }
}

fn select_edit_targets<'a>(
    ws: &'a Workspace,
    graph: &Graph,
    start: &Path,
    filters: &[String],
    variant: Option<&'a str>,
) -> Result<Vec<EditTarget<'a>>, DepsError> {
    let selector = variant
        .map(|key| {
            VariantSelector::parse(key)
                .map(|sel| (key, sel))
                .map_err(|e| DepsError::Usage(format!("invalid variant selector `{key}`: {e}")))
        })
        .transpose()?;
    let cwd = start.canonicalize().map_err(|e| DepsError::Usage(format!("cannot access {}: {e}", start.display())))?;
    let selected = if filters.is_empty() {
        default_module(ws, &cwd)?.variants.iter().map(|v| v.id.clone()).collect()
    } else {
        filter::select(ws, graph, filters, &cwd)?
    };
    let mut targets = Vec::new();
    for module in &ws.modules {
        let count = module.variants.iter().filter(|v| selected.contains(&v.id)).count();
        if count == 0 {
            continue;
        }
        let variants = if let Some((key, sel)) = &selector {
            let matched: Vec<_> =
                module.variants.iter().filter(|v| sel.matches(v.platform, v.scala.as_ref())).collect();
            if matched.is_empty() {
                return Err(DepsError::Usage(format!("--variant `{key}` matches no variant in `{}`", module.name)));
            }
            if let Some(excluded) = matched.iter().find(|v| !selected.contains(&v.id)) {
                return Err(DepsError::Usage(format!(
                    "--variant `{key}` would edit `{}`, which is excluded by --filter",
                    excluded.id
                )));
            }
            matched
        } else {
            if count != module.variants.len() {
                return Err(DepsError::Usage(format!(
                    "filter matches only {} of {} variants in `{}`; select the whole module with `-F {}` or pass `--variant <selector>`",
                    count,
                    module.variants.len(),
                    module.name,
                    module.name
                )));
            }
            module.variants.iter().collect()
        };
        targets.push(EditTarget { module, selector: variant, variants });
    }
    if targets.is_empty() {
        return Err(DepsError::Usage("no modules matched --filter".into()));
    }
    Ok(targets)
}

fn default_module<'a>(ws: &'a Workspace, cwd: &Path) -> Result<&'a Module, DepsError> {
    if ws.modules.len() == 1 {
        return Ok(&ws.modules[0]);
    }
    // In a multi-module workspace, match the deepest non-root module containing `cwd`.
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
        && depth > 0
    {
        return Ok(m);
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
        self.with_rollback_failures(failures)
    }

    fn with_rollback_failures(self, failures: Vec<scpm_fs::journal::WriteError>) -> Self {
        if failures.is_empty() {
            return self;
        }
        let reasons = failures.into_iter().map(|e| e.0).collect::<Vec<_>>().join("\n  ");
        let detail = format!("incomplete rollback:\n  {reasons}\nReview the affected files and rerun `scpm install`.");
        Self::Rollback { source: Box::new(self), detail }
    }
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
