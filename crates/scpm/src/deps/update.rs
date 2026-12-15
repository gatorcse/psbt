use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde::Serialize;

use scpm_fs::cache;
use scpm_model::config::VersionScheme;
use scpm_model::diag::slash_path;
use scpm_model::filter;
use scpm_model::graph::Graph;
use scpm_model::lockfile::ProjectedLock;
use scpm_model::version::VersionSpec;
use scpm_model::version_scheme;
use scpm_model::workspace::Workspace;
use scpm_model::yaml_edit;
use scpm_resolve::install::{self, InstallSummary};

use super::ownership::{DepGroup, collect_dep_groups};
use super::{
    DepsError, EditPlan, ParsedDepArg, ResolverCtx, collect_variant_metadata, fetch_common_versions, parse_dep_arg,
};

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
    pub path: Vec<String>,
    pub variants: Vec<String>,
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
    #[serde(skip)]
    pub(crate) refresh: Option<(Workspace, ProjectedLock)>,
}

pub fn update(start: &Path, opts: &UpdateOptions) -> Result<UpdateReport, DepsError> {
    let (ws, mut plan) = EditPlan::load(start)?;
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
            ParsedDepArg::Workspace { module: m, .. } => {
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

    let mut warnings = ws.warnings.clone();
    // Skip protected settings in bulk without contacting repositories.
    // For named requests check ownership only if a change is actually needed.
    let mut candidates = Vec::new();
    for g in &groups {
        if opts.filter.is_empty() || !name_filters.is_empty() || g.editable(&selected, false, &mut warnings)? {
            candidates.push(g);
        }
    }
    let mut proposals = Vec::new();
    if !explicit_pins.is_empty() {
        for g in candidates {
            let Some(new_ver) = explicit_pins.get(&g.coord.to_string()) else { continue };
            if new_ver != &g.current {
                proposals.push((g, new_ver.clone(), opts.scheme.unwrap_or(VersionScheme::EarlySemver)));
            }
        }
    } else if !candidates.is_empty() {
        let (repos, machine) = install::repositories(&ws).map_err(DepsError::Install)?;
        let cache = cache::cache_dir();
        let mut versions_cache: HashMap<String, Vec<String>> = HashMap::new();
        let strict_schemes = !opts.latest && opts.scheme.is_none();
        let rctx = ResolverCtx { machine, repos: &repos, cache: &cache, cancel: opts.cancel.as_deref() };
        let pom_schemes = if opts.scheme.is_some() {
            HashMap::new()
        } else {
            collect_variant_metadata(&ws, &graph, &selected, &rctx, strict_schemes, &mut warnings)?.pom_schemes
        };
        for g in candidates {
            let available = fetch_common_versions(&rctx, &g.maven_modules, &mut versions_cache)?;
            let pom_scheme = g.maven_modules.iter().find_map(|mm| pom_schemes.get(mm).copied());
            let scheme = opts.scheme.or(pom_scheme).unwrap_or(VersionScheme::EarlySemver);
            let cand = version_scheme::pick_candidates(&available, &g.current, scheme, opts.pre);
            let chosen = if opts.latest { cand.latest } else { cand.compatible };
            if let Some(new_ver) = chosen {
                proposals.push((g, new_ver, scheme));
            }
        }
    }
    let mut changes = Vec::new();
    for (g, version, scheme) in proposals {
        if !opts.filter.is_empty() && !name_filters.is_empty() {
            g.editable(&selected, true, &mut warnings)?;
        }
        apply_version_update(&ws, g, &version, scheme, &mut plan, &mut changes)?;
    }
    plan.verify_versions(&ws, &changes)?;
    if changes.is_empty() || opts.dry_run {
        return Ok(UpdateReport { ok: true, dry_run: opts.dry_run, changes, install: None, warnings, refresh: None });
    }
    let committed = plan.commit_versions(&ws, opts.no_install, opts.cancel.as_deref(), &changes)?;
    let mut commit_warnings = committed.warnings;
    for w in warnings {
        if !commit_warnings.contains(&w) {
            commit_warnings.insert(0, w);
        }
    }
    Ok(UpdateReport {
        ok: true,
        dry_run: false,
        changes,
        install: committed.install,
        warnings: commit_warnings,
        refresh: committed.refresh,
    })
}

pub(super) fn apply_version_update(
    ws: &Workspace,
    g: &DepGroup,
    new_ver: &str,
    scheme: VersionScheme,
    plan: &mut EditPlan,
    changes: &mut Vec<UpdateChange>,
) -> Result<(), DepsError> {
    let file = ws.root.join(&g.target.file);
    let path: Vec<_> = g.target.path.iter().map(String::as_str).collect();
    let coord = g.coord.to_string();
    let updated = yaml_edit::set_entry(plan.text(&file)?, &path, &coord, new_ver)?;
    plan.set(&file, updated)?;
    changes.push(UpdateChange {
        file: slash_path(&g.target.file),
        path: g.target.path.clone(),
        source: g.target.source.clone(),
        variants: g.variants.iter().cloned().collect(),
        coord,
        from: g.current.clone(),
        to: new_ver.into(),
        version_scheme: scheme,
    });
    Ok(())
}
