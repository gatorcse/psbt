use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde::Serialize;

use scpm_fs::cache;
use scpm_model::config::VersionScheme;
use scpm_model::filter;
use scpm_model::graph::Graph;
use scpm_model::version_scheme;
use scpm_resolve::install;

use super::ownership::collect_dep_groups;
use super::{DepsError, ResolverCtx, collect_variant_metadata, fetch_common_versions};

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
    pub file: String,
    pub path: Vec<String>,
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

pub fn outdated(start: &Path, opts: &OutdatedOptions) -> Result<OutdatedReport, DepsError> {
    let ws = scpm_model::workspace::load(start)?;
    let graph = Graph::build(&ws)?;
    let cwd = start.canonicalize().map_err(|e| DepsError::Usage(format!("cannot access {}: {e}", start.display())))?;
    let selected = filter::select(&ws, &graph, &opts.filter, &cwd)?;
    let groups = collect_dep_groups(&ws, &selected, &opts.dependencies);
    if groups.is_empty() {
        return Ok(OutdatedReport { ok: true, outdated: Vec::new(), checked: 0, up_to_date: 0, warnings: ws.warnings });
    }

    let (repos, machine) = install::repositories(&ws).map_err(DepsError::Install)?;
    let cache = cache::cache_dir();
    let mut warnings = ws.warnings.clone();

    let mut versions_cache: HashMap<String, Vec<String>> = HashMap::new();
    let mut outdated_list = Vec::new();
    let mut checked = 0usize;
    let mut up_to_date = 0usize;

    let rctx = ResolverCtx { machine, repos: &repos, cache: &cache, cancel: opts.cancel.as_deref() };
    let res: Result<(), DepsError> = (|| {
        let pom_schemes = if opts.scheme.is_some() {
            HashMap::new()
        } else {
            collect_variant_metadata(&ws, &graph, &selected, &rctx, false, &mut warnings)?.pom_schemes
        };
        for g in groups {
            checked += g.scopes.len();
            let available = fetch_common_versions(&rctx, &g.maven_modules, &mut versions_cache)?;
            let pom_scheme = g.maven_modules.iter().find_map(|mm| pom_schemes.get(mm).copied());
            let (scheme, scheme_source) = match (opts.scheme, pom_scheme) {
                (Some(s), _) => (s, "flag"),
                (None, Some(s)) => (s, "pom"),
                (None, None) => (VersionScheme::EarlySemver, "default"),
            };
            let cand = version_scheme::pick_candidates(&available, &g.current, scheme, opts.pre);
            if cand.compatible.is_none() && cand.latest.is_none() {
                up_to_date += g.scopes.len();
            } else {
                for (scope, consumers) in g.scopes {
                    outdated_list.push(OutdatedEntry {
                        coord: g.coord.to_string(),
                        maven_modules: consumers.maven_modules.into_iter().collect(),
                        scope: scope.to_owned(),
                        source: g.target.source.clone(),
                        file: scpm_model::diag::slash_path(&g.target.file),
                        path: g.target.path.clone(),
                        variants: consumers.variants.into_iter().collect(),
                        current: g.current.clone(),
                        compatible: cand.compatible.clone(),
                        latest: cand.latest.clone(),
                        version_scheme: scheme,
                        scheme_source,
                    });
                }
            }
        }
        Ok(())
    })();
    res?;

    Ok(OutdatedReport { ok: true, outdated: outdated_list, checked, up_to_date, warnings })
}
