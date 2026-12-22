use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde::Serialize;

use scpk_fs::cache;
use scpk_model::config::VersionScheme;
use scpk_model::filter;
use scpk_model::graph::Graph;
use scpk_resolve::install;

use super::ownership::collect_dep_groups;
use super::scheme::{Metadata, Scheme, Suggestions};
use super::{DepsError, MetadataContext};

#[derive(Debug, Clone, Default)]
pub struct OutdatedOptions {
    pub dependencies: Vec<String>,
    pub filter: Vec<String>,
    pub pre: bool,
    pub scheme: Option<VersionScheme>,
    pub cancel: Option<Arc<AtomicBool>>,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct OutdatedEntry {
    pub id: String,
    pub coord: String,
    pub maven_modules: Vec<String>,
    pub scope: String,
    pub source: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub bundles: Vec<String>,
    pub file: String,
    pub path: Vec<String>,
    pub variants: Vec<String>,
    pub current: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compatible: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest: Option<String>,
    #[serde(flatten)]
    pub scheme: Scheme,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct OutdatedReport {
    #[schemars(extend("const" = true))]
    pub ok: bool,
    #[schemars(extend("const" = 1))]
    pub schema_version: u32,
    pub outdated: Vec<OutdatedEntry>,
    pub checked: usize,
    pub up_to_date: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// List compatible and latest versions for selected declarations without modifying the workspace.
pub fn outdated(start: &Path, opts: &OutdatedOptions) -> Result<OutdatedReport, DepsError> {
    let ws = scpk_model::workspace::load(start)?;
    let graph = Graph::build(&ws)?;
    let cwd = start.canonicalize().map_err(|e| DepsError::Usage(format!("cannot access {}: {e}", start.display())))?;
    let selected = filter::select(&ws, &graph, &opts.filter, &cwd)?;
    let groups = collect_dep_groups(&ws, &selected, &opts.dependencies);
    let mut warnings = ws.warnings.clone();
    warnings.extend(
        super::ownership::managed_members(&ws, &selected, &opts.dependencies)
            .iter()
            .map(|coord| super::ownership::managed_warning(coord)),
    );
    if groups.is_empty() {
        return Ok(OutdatedReport {
            ok: true,
            schema_version: 1,
            outdated: Vec::new(),
            checked: 0,
            up_to_date: 0,
            warnings,
        });
    }

    let (repos, machine) = install::repositories(&ws)?;
    let cache = cache::cache_dir();

    let mut outdated_list = Vec::new();
    let mut checked = 0usize;
    let mut up_to_date = 0usize;

    let rctx = MetadataContext::new(
        &ws,
        scpk_resolve::resolver::ResolverContext::new(machine, &repos, &cache),
        opts.cancel.as_deref(),
    )?;
    let mut metadata = Metadata::new(&ws, &rctx, opts.scheme, true);
    for g in groups {
        checked += g.scopes.len();
        let (cand, scheme) = metadata.candidates(&g, opts.pre, &mut warnings, Suggestions::Both)?;
        if cand.compatible.is_none() && cand.latest.is_none() {
            up_to_date += g.scopes.len();
        } else {
            for (scope, consumers) in g.scopes {
                outdated_list.push(OutdatedEntry {
                    id: g.target.id(&g.coord),
                    coord: g.coord.to_string(),
                    maven_modules: consumers.maven_modules.into_iter().collect(),
                    scope: scope.to_owned(),
                    source: g.target.source.clone(),
                    bundles: consumers.bundles.into_iter().collect(),
                    file: scpk_model::diag::slash_path(&g.target.file),
                    path: g.target.path.clone(),
                    variants: consumers.variants.into_iter().collect(),
                    current: g.current.clone(),
                    compatible: cand.compatible.clone(),
                    latest: cand.latest.clone(),
                    scheme,
                });
            }
        }
    }

    Ok(OutdatedReport { ok: true, schema_version: 1, outdated: outdated_list, checked, up_to_date, warnings })
}
