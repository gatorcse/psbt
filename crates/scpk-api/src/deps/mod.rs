//! Dependency maintenance and project conversion operations.
//!
//! Pass the invocation directory as the starting point for workspace and filter resolution.
//! A successful edit includes any requested installation and managed IDE refresh.
//! Previews leave the workspace untouched. With installation disabled an edit still
//! validates the new manifests, but skips lockfile updates and IDE generation.

mod add;
mod candidates;
mod convert;
mod dedupe;
mod eject;
mod inventory;
mod outdated;
mod ownership;
mod remove;
mod scheme;
mod transaction;
mod update;

pub use add::{AddChange, AddOptions, AddReport, add};
pub use candidates::{CandidateOptions, CandidateReport, candidates, candidates_with_options};
pub use dedupe::{DedupeConflict, DedupeOptions, DedupeReport, dedupe};
pub use eject::{EjectChange, EjectOptions, EjectReport, eject};
pub use inventory::{Consumer, Declaration, Inventory, Resolution, SelectedArtifact, inventory};
pub use outdated::{OutdatedEntry, OutdatedOptions, OutdatedReport, outdated};
pub use remove::{RemoveChange, RemoveOptions, RemoveReport, remove};
pub use update::{TargetedPin, UpdateChange, UpdateOptions, UpdateReport, update};

pub use convert::{TestkitReport, TestkitRequest, convert_testkit, convert_workspace};
pub use scheme::Scheme;
pub use scpk_import::convert::{ConvertOptions, ConvertReport};
pub use scpk_import::testkit::{ExtractTestkitOptions, ExtractTestkitReport};
pub use scpk_model::config::VersionScheme;
pub use scpk_model::version_scheme::parse_scheme;
pub use scpk_model::workspace::DepScope;

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use scpk_model::coord::Coord;
use scpk_model::diag::Diagnostics;
use scpk_model::filter;
use scpk_model::graph::Graph;
use scpk_model::lockfile::ClasspathKind;
use scpk_model::platform::Platform;
use scpk_model::selector::VariantSelector;
use scpk_model::version::VersionSpec;
use scpk_model::workspace::{Module, Variant, Workspace};
use scpk_model::yaml_edit;
use scpk_resolve::install::{self, InstallError, classpath_request};
use scpk_resolve::resolver::ResolverContext;

use transaction::EditPlan;

#[derive(Debug, thiserror::Error)]
pub enum DepsError {
    #[error("{0}")]
    Usage(String),
    #[error(transparent)]
    Config(#[from] Diagnostics),
    #[error("{context}\n{diagnostics}")]
    ConversionConfig { context: String, diagnostics: Diagnostics },
    #[error(transparent)]
    Install(#[from] crate::InstallError),
    #[error("{0}")]
    Command(String),
    #[error("{source}\n{detail}")]
    Rollback { source: Box<DepsError>, detail: String },
}

/// Both adapters must retain the classification and context of a failed rollback.
impl From<DepsError> for crate::CommandError {
    fn from(e: DepsError) -> Self {
        match e {
            DepsError::Usage(m) => Self::usage(m),
            DepsError::Config(d) => d.into(),
            DepsError::ConversionConfig { context, diagnostics } => {
                let mut error = Self::from(diagnostics);
                error.message = format!("{context}\n{}", error.message);
                error
            }
            DepsError::Install(e) => e.into(),
            DepsError::Command(m) => Self::new(m),
            DepsError::Rollback { source, detail } => {
                let mut error = Self::from(*source);
                if let Some(mut diags) = error.diagnostics.take() {
                    diags.push(scpk_model::diag::Diagnostic::new(detail));
                    return diags.into();
                }
                error.message.push('\n');
                error.message.push_str(&detail);
                error
            }
        }
    }
}

impl From<InstallError> for DepsError {
    fn from(error: InstallError) -> Self {
        Self::Install(error.into())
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

impl From<scpk_fs::journal::WriteError> for DepsError {
    fn from(e: scpk_fs::journal::WriteError) -> Self {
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
        let spec = parse_external_version(ver_part)?;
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
        let spec = parse_external_version(&format!("catalog:{rest}"))?;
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
    let spec = parse_external_version(ver_part)?;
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

fn parse_external_version(ver: &str) -> Result<VersionSpec, DepsError> {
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
pub struct EditLocation {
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

pub(super) fn catalog_key(name: &str) -> String {
    if name == "default" { "catalog".into() } else { format!("catalogs.{name}") }
}

impl DepsError {
    fn with_rollback(
        self,
        guard: &install::InstallGuard,
        mut failures: Vec<scpk_fs::journal::WriteError>,
        written_lock: Option<scpk_model::lockfile::LockfileChange>,
    ) -> Self {
        if let Some(change) = written_lock
            && let Err(e) = guard.rollback_lockfile(change)
        {
            failures.push(e);
        }
        self.with_rollback_failures(failures)
    }

    fn with_rollback_failures(self, failures: Vec<scpk_fs::journal::WriteError>) -> Self {
        if failures.is_empty() {
            return self;
        }
        let reasons = failures.into_iter().map(|e| e.0).collect::<Vec<_>>().join("\n  ");
        let detail = format!("incomplete rollback:\n  {reasons}\nReview the affected files and rerun `scpk install`.");
        Self::Rollback { source: Box::new(self), detail }
    }
}

fn matches_dep_filter(coord: &Coord, filters: &[String]) -> bool {
    filters.is_empty() || filters.iter().any(|f| matches_dep(coord, f.split('@').next().unwrap_or(f)))
}

fn matches_dep(coord: &Coord, name: &str) -> bool {
    name == coord.name || name == coord.to_string() || name == format!("{}:{}", coord.org, coord.name)
}

type Listings = HashMap<String, scpk_resolve::resolver::VersionListing>;

enum Eligibility {
    Eligible(Option<std::time::SystemTime>),
    Blocked(String),
}

pub(super) struct MetadataContext<'a> {
    age: Option<scpk_model::release_age::ReleaseAge>,
    dates: scpk_resolve::resolver::PomDates<'a>,
    resolver: ResolverContext<'a>,
    pub(super) cancel: Option<&'a AtomicBool>,
}

impl<'a> MetadataContext<'a> {
    fn new(ws: &Workspace, resolver: ResolverContext<'a>, cancel: Option<&'a AtomicBool>) -> Result<Self, DepsError> {
        let age = scpk_model::release_age::ReleaseAge::parse(&ws.config.policy).map_err(Diagnostics::from)?;
        Ok(Self { age, dates: scpk_resolve::resolver::PomDates::new(resolver), resolver, cancel })
    }

    /// A catalog pin is only as old as its newest concrete Maven release.
    /// Never claim a complete date when an exempt consumer went unchecked.
    fn eligibility(
        &self,
        listings: &Listings,
        modules: &BTreeSet<String>,
        version: &str,
        dates: bool,
    ) -> Result<Eligibility, DepsError> {
        if self.age.is_none() && !dates {
            return Ok(Eligibility::Eligible(None));
        }
        let required: Vec<_> =
            modules.iter().filter(|m| !self.age.as_ref().is_some_and(|age| age.exempt(m, version))).collect();
        if required.is_empty() {
            return Ok(Eligibility::Eligible(None));
        }
        self.check_access()?;
        let sources: Vec<_> = required.iter().map(|m| &listings[*m]).collect();
        let timestamps = self.dates.lookup(&sources, version).map_err(InstallError::from)?;
        let mut complete = required.len() == modules.len();
        let mut newest = None;
        for (module, timestamp) in required.into_iter().zip(timestamps) {
            if let Some(age) = &self.age
                && let Err(reason) = age.check(module, version, timestamp)
            {
                return Ok(Eligibility::Blocked(reason));
            }
            complete &= timestamp.is_some();
            newest = newest.max(timestamp);
        }
        Ok(Eligibility::Eligible(if complete { newest } else { None }))
    }

    fn check_access(&self) -> Result<(), DepsError> {
        check_cancelled(self.cancel)?;
        self.resolver.machine.check_proxies(self.resolver.repos).map_err(|e| DepsError::from(InstallError::from(e)))
    }
}

fn metadata_jdk(ws: &Workspace) -> String {
    ws.config
        .lock
        .jdk
        .as_ref()
        .map(|v| v.0.clone())
        .or_else(|| ws.config.toolchain.jdk.as_deref().and_then(scpk_model::version::jdk_major))
        .unwrap_or_else(|| "25".to_string())
}

/// Keep dedupe's resolved targets separate from compatibility of declared versions.
/// A classpath graph can evict the very version whose POM we need to check.
fn resolved_versions(
    ws: &Workspace,
    graph: &Graph,
    selected: &BTreeSet<String>,
    ctx: &MetadataContext<'_>,
    warnings: &mut Vec<String>,
) -> Result<HashMap<String, BTreeSet<String>>, DepsError> {
    let mut versions: HashMap<String, BTreeSet<String>> = HashMap::new();
    let host = scpk_jvm::jdk::host().system.clone();
    let jdk = metadata_jdk(ws);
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
            ctx.check_access()?;
            match ctx.resolver.graph(&req, &host, &jdk) {
                Ok(dg) => {
                    for node in dg.nodes {
                        versions.entry(node.module).or_default().insert(node.version);
                    }
                }
                Err(e) => warnings.push(format!("could not inspect resolved versions for `{}` ({e})", v.id)),
            }
        }
    }
    Ok(versions)
}

pub(super) fn fetch_common_versions<'a>(
    ctx: &MetadataContext<'_>,
    maven_modules: impl IntoIterator<Item = &'a String>,
    versions_cache: &mut Listings,
    on_failure: impl Fn(&str, DepsError) -> DepsError,
) -> Result<Vec<String>, DepsError> {
    let mut common: Option<Vec<String>> = None;
    for mm in maven_modules {
        let list = match versions_cache.get(mm) {
            Some(v) => v.versions.clone(),
            None => {
                ctx.check_access()?;
                let fetched = ctx
                    .resolver
                    .version_listing(mm, true)
                    .map_err(|e| on_failure(mm, DepsError::from(InstallError::from(e))))?;
                let versions = fetched.versions.clone();
                versions_cache.insert(mm.clone(), fetched);
                versions
            }
        };
        common = Some(match common {
            None => list,
            Some(prev) => {
                let available: std::collections::HashSet<_> = list.into_iter().collect();
                prev.into_iter().filter(|v| available.contains(v)).collect()
            }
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

    #[test]
    fn rollback_keeps_the_original_configuration_diagnostic_and_classification() {
        use crate::{CommandError, ErrorKind};
        use scpk_fs::journal::WriteError;
        let original = scpk_model::diag::Diagnostic::new("invalid version").in_file("scpk.yaml");
        for error in [
            DepsError::Config(original.clone().into()),
            DepsError::from(install::InstallError::Workspace(original.clone().into())),
        ] {
            let error =
                error.with_rollback_failures(vec![WriteError("newer save".into()), WriteError("disk full".into())]);
            let CommandError { kind: ErrorKind::Config, message, diagnostics: Some(diags), .. } =
                CommandError::from(error)
            else {
                panic!("lost config error")
            };
            assert_eq!(message, format!("{}\n{}", original, diags.0[1]));
            assert_eq!(diags.0[0], original);
            assert!(diags.0[1].message.contains("newer save"));
            assert!(diags.0[1].message.contains("disk full"));
        }
    }
}
