//! Workspace-level Maven repository and dependency override collection.

use std::collections::{BTreeSet, HashMap};

use indexmap::IndexMap;

use crate::config::{Repository, RepositoryDef};
use crate::repo::CENTRAL_URL;
use crate::version::{Ver, VersionSpec};

use super::super::ImportWarning;
use super::super::sbt_export::{SbtBuildExport, SbtModuleDep, SbtResolver};
use super::deps::{format_coord, is_auto_scala_dep, is_managed_scala_artifact};
use super::sanitize_module_name;

pub(super) fn collect_repositories(export: &SbtBuildExport, warnings: &mut Vec<ImportWarning>) -> Vec<Repository> {
    let mut raw: Vec<&SbtResolver> = export.build_resolvers.iter().collect();
    for p in &export.projects {
        raw.extend(p.resolvers.iter());
    }
    let mut seen_urls = BTreeSet::new();
    let mut seen_ids = BTreeSet::new();
    let mut custom: Vec<RepositoryDef> = Vec::new();
    let mut warned_non_maven = BTreeSet::new();

    for r in raw {
        if r.kind == "maven"
            && let Some(url) = &r.url
        {
            let trimmed = url.trim();
            let lower = trimmed.to_ascii_lowercase();
            if !(lower.starts_with("https://") || lower.starts_with("http://")) {
                if warned_non_maven.insert((r.kind.clone(), r.name.clone())) {
                    warnings.push(ImportWarning {
                        scope: "repositories".into(),
                        message: format!(
                            "skipped Maven resolver `{}` (`{trimmed}`): scpm supports only HTTP/HTTPS repositories",
                            r.name
                        ),
                        help: None,
                    });
                }
                continue;
            }
            let norm = normalize_repo_url(trimmed);
            if is_central_url(&norm) || !seen_urls.insert(norm.clone()) {
                continue;
            }
            let base_id = sanitize_repo_id(&r.name);
            let mut id = base_id.clone();
            let mut idx = 2usize;
            while !seen_ids.insert(id.clone()) || id == "central" {
                id = format!("{base_id}-{idx}");
                idx += 1;
            }
            custom.push(RepositoryDef {
                id,
                url: norm,
                credentials: None,
                allow_insecure_credentials: false,
                exclusive_groups: None,
                also_serves: None,
            });
        } else if r.kind != "maven" && warned_non_maven.insert((r.kind.clone(), r.name.clone())) {
            warnings.push(ImportWarning {
                scope: "repositories".into(),
                message: format!("skipped non-Maven resolver `{}` ({})", r.name, r.kind),
                help: Some(
                    "scpm supports Maven HTTP/HTTPS repositories (`repositories:` in `scpm-workspace.yaml`)".into(),
                ),
            });
        }
    }

    if custom.is_empty() {
        return Vec::new();
    }
    let mut out = vec![Repository::Named("central".into())];
    out.extend(custom.into_iter().map(Repository::Full));
    out
}

fn normalize_repo_url(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.ends_with('/') { trimmed.to_string() } else { format!("{trimmed}/") }
}

fn is_central_url(norm: &str) -> bool {
    norm == CENTRAL_URL || norm == "https://repo.maven.apache.org/maven2/" || norm == "http://repo1.maven.org/maven2/"
}

fn sanitize_repo_id(name: &str) -> String {
    let s = sanitize_module_name(name);
    if s.is_empty() { "repo".into() } else { s }
}

pub(super) fn collect_overrides(
    export: &SbtBuildExport,
    skipped_projects: &HashMap<String, String>,
    warnings: &mut Vec<ImportWarning>,
) -> IndexMap<String, Ver> {
    let mut all: Vec<(&str, &SbtModuleDep)> =
        export.build_dependency_overrides.iter().map(|d| ("workspace", d)).collect();
    for p in &export.projects {
        if skipped_projects.contains_key(&p.id) {
            continue;
        }
        for d in &p.dependency_overrides {
            all.push((p.id.as_str(), d));
        }
    }
    let mut out: IndexMap<String, Ver> = IndexMap::new();
    for (scope, dep) in all {
        if is_auto_scala_dep(dep) || is_managed_scala_artifact(dep) {
            continue;
        }
        let Some(coord) = format_coord(scope, dep, None, true, warnings) else { continue };
        let rev = dep.revision.trim();
        if !matches!(VersionSpec::parse(rev), Ok(VersionSpec::Exact { .. })) {
            warnings.push(ImportWarning {
                scope: scope.to_string(),
                message: format!("skipped dependencyOverride `{coord}` with non-exact version `{rev}`"),
                help: None,
            });
            continue;
        }
        match out.get(&coord) {
            Some(prev) if prev.as_str() != rev => {
                warnings.push(ImportWarning {
                    scope: scope.to_string(),
                    message: format!(
                        "conflicting `dependencyOverrides` for `{coord}` (`{prev}` vs `{rev}`); kept `{prev}`"
                    ),
                    help: None,
                });
            }
            Some(_) => {}
            None => {
                out.insert(coord, Ver(rev.to_string()));
            }
        }
    }
    out
}
