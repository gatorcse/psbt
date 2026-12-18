use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde::Serialize;

use scpm_fs::cache;
use scpm_model::config::VersionScheme;
use scpm_model::diag::slash_path;
use scpm_model::filter;
use scpm_model::graph::Graph;
use scpm_model::version::VersionSpec;
use scpm_model::workspace::Workspace;
use scpm_model::yaml_edit;
use scpm_resolve::install::{self, InstallSummary};

use super::ownership::{DepGroup, collect_dep_groups};
use super::scheme::{Metadata, Scheme};
use super::{DepsError, EditPlan, MetadataContext, ParsedDepArg, matches_dep, parse_dep_arg};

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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub bundles: Vec<String>,
    pub coord: String,
    pub from: String,
    pub to: String,
    #[serde(flatten)]
    pub scheme: Scheme,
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

#[derive(Clone, PartialEq, Eq)]
enum Request {
    Automatic,
    Pin(String),
}

/// Bind arguments to actual declaration coordinates before looking up any
/// metadata. A short name can select a cross-built coordinate as well.
fn requests(
    groups: &[DepGroup],
    args: &[String],
    ws: &scpm_model::workspace::Workspace,
    selected: &std::collections::BTreeSet<String>,
    warnings: &mut Vec<String>,
) -> Result<BTreeMap<String, Request>, DepsError> {
    let mut requests = BTreeMap::new();
    for raw in args {
        let (name, request) = match parse_dep_arg(raw, true)? {
            ParsedDepArg::External { coord, spec: Some(VersionSpec::Exact { version }) } => {
                (coord.to_string(), Request::Pin(version))
            }
            ParsedDepArg::External { coord, spec: None } => (coord.to_string(), Request::Automatic),
            ParsedDepArg::External { coord, spec: Some(other) } => {
                return Err(DepsError::Usage(format!(
                    "cannot update `{coord}` to `{other}`; specify an exact version or omit the version"
                )));
            }
            ParsedDepArg::Workspace { module, .. } => {
                return Err(DepsError::Usage(format!(
                    "`{module}` is a workspace module; `scpm update` applies to external dependencies"
                )));
            }
        };
        let mut matched = false;
        for g in groups.iter().filter(|g| matches_dep(&g.coord, &name)) {
            matched = true;
            if let Some(previous) = requests.insert(g.coord.to_string(), request.clone())
                && previous != request
            {
                return Err(DepsError::Usage(format!(
                    "conflicting update requests for `{}`; specify one exact version or request an automatic update",
                    g.coord
                )));
            }
        }
        let managed = super::ownership::managed_members(ws, selected, &[name]);
        if !matched {
            let reason = match managed.first() {
                Some(coord) => super::ownership::managed_warning(coord),
                None => format!("no matching dependencies found in the selected modules for `{raw}`"),
            };
            return Err(DepsError::Usage(reason));
        }
        for coord in managed {
            let warning = super::ownership::managed_warning(coord);
            if !warnings.contains(&warning) {
                warnings.push(warning);
            }
        }
    }
    Ok(requests)
}

/// Apply explicit pins and compatible updates, preserving ownership of shared declarations.
pub fn update(start: &Path, opts: &UpdateOptions) -> Result<UpdateReport, DepsError> {
    let (ws, mut plan) = EditPlan::load(start)?;
    let graph = Graph::build(&ws)?;
    let cwd = start.canonicalize().map_err(|e| DepsError::Usage(format!("cannot access {}: {e}", start.display())))?;
    let selected = filter::select(&ws, &graph, &opts.filter, &cwd)?;

    let groups = collect_dep_groups(&ws, &selected, &[]);
    let named = !opts.dependencies.is_empty();
    let mut warnings = ws.warnings.clone();
    let requests = requests(&groups, &opts.dependencies, &ws, &selected, &mut warnings)?;
    let mut automatic = Vec::new();
    let mut proposals = vec![None; groups.len()];
    for (g, proposal) in groups.iter().zip(&mut proposals) {
        let request = if named {
            let Some(request) = requests.get(&g.coord.to_string()) else { continue };
            request
        } else {
            if !opts.filter.is_empty() && !g.editable(&selected, false, &mut warnings)? {
                continue;
            }
            &Request::Automatic
        };
        match request {
            Request::Automatic => automatic.push((g, proposal)),
            Request::Pin(version) if version != &g.current => *proposal = Some((version.clone(), Scheme::PIN)),
            Request::Pin(_) => {}
        }
    }

    // Fully pinned --no-install edits do not need repository access.
    if !automatic.is_empty() {
        let (repos, machine) = install::repositories(&ws)?;
        let cache = cache::cache_dir();
        let rctx = MetadataContext {
            resolver: scpm_resolve::resolver::ResolverContext::new(machine, &repos, &cache),
            cancel: opts.cancel.as_deref(),
        };
        let mut metadata = Metadata::new(&ws, &rctx, opts.scheme, opts.latest);
        for (g, proposal) in automatic {
            let (cand, scheme) = metadata.candidates(g, opts.pre, &mut warnings)?;
            if let Some(version) = if opts.latest { cand.latest } else { cand.compatible } {
                *proposal = Some((version, scheme));
            }
        }
    }
    let mut changes = Vec::new();
    for (g, proposal) in groups.iter().zip(proposals) {
        let Some((version, scheme)) = proposal else { continue };
        if !opts.filter.is_empty() && named {
            g.editable(&selected, true, &mut warnings)?;
        }
        apply_version_update(&ws, g, &version, scheme, &mut plan, &mut changes)?;
    }
    plan.verify_versions(&ws, &changes)?;
    if changes.is_empty() || opts.dry_run {
        return Ok(UpdateReport { ok: true, dry_run: opts.dry_run, changes, install: None, warnings });
    }
    let committed = plan.commit_versions(&ws, opts.no_install, opts.cancel.as_deref(), &changes)?;
    let mut commit_warnings = committed.warnings;
    for w in warnings {
        if !commit_warnings.contains(&w) {
            commit_warnings.insert(0, w);
        }
    }
    Ok(UpdateReport { ok: true, dry_run: false, changes, install: committed.install, warnings: commit_warnings })
}

pub(super) fn apply_version_update(
    ws: &Workspace,
    g: &DepGroup,
    new_ver: &str,
    scheme: Scheme,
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
        bundles: g.bundles.iter().cloned().collect(),
        variants: g.variants.iter().cloned().collect(),
        coord,
        from: g.current.clone(),
        to: new_ver.into(),
        scheme,
    });
    Ok(())
}
