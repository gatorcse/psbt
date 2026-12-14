use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Serialize;

use scpm_fs::cache;
use scpm_model::config::{VersionConflictPolicy, VersionScheme};
use scpm_model::coord::CrossKind;
use scpm_model::filter;
use scpm_model::graph::Graph;
use scpm_model::lockfile::Lockfile;
use scpm_model::semver::MavenVersion;
use scpm_model::version_scheme::{self, scheme_name};
use scpm_model::workspace::{self, Workspace};
use scpm_resolve::install::{self, InstallSummary};

use super::update::{UpdateChange, apply_version_update};
use super::{DeclTarget, DepGroup, DepsError, ResolverCtx, collect_dep_groups, collect_variant_metadata, commit_edits};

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
    #[serde(skip)]
    pub(crate) refresh: Option<(Workspace, Lockfile)>,
}

pub fn dedupe(start: &Path, opts: &DedupeOptions) -> Result<DedupeReport, DepsError> {
    let ws = workspace::load(start)?;
    let graph = Graph::build(&ws)?;
    let cwd = start.canonicalize().map_err(|e| DepsError::Usage(format!("cannot access {}: {e}", start.display())))?;
    let selected = filter::select(&ws, &graph, &opts.filter, &cwd)?;
    let groups = collect_dep_groups(&ws, &selected, &opts.dependencies)?;
    if groups.is_empty() {
        return Ok(DedupeReport {
            ok: true,
            dry_run: opts.dry_run || opts.check,
            changes: Vec::new(),
            conflicts: Vec::new(),
            install: None,
            warnings: ws.warnings,
            refresh: None,
        });
    }

    let (repos, machine) = install::repositories(&ws).map_err(DepsError::Install)?;
    let cache = cache::cache_dir();
    let mut warnings = ws.warnings.clone();

    let rctx = ResolverCtx { machine, repos: &repos, cache: &cache, cancel: None };
    let meta = collect_variant_metadata(&ws, &graph, &selected, &rctx, false, &mut warnings)?;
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
        return Ok(DedupeReport { ok, dry_run: true, changes, conflicts, install: None, warnings, refresh: None });
    }
    if opts.dry_run || changes.is_empty() {
        return Ok(DedupeReport {
            ok: true,
            dry_run: opts.dry_run,
            changes,
            conflicts,
            install: None,
            warnings,
            refresh: None,
        });
    }
    let committed = commit_edits(&ws.root, &file_bufs, opts.no_install, None)?;
    for c in &conflicts {
        warnings.push(c.message.clone());
    }
    let mut commit_warnings = committed.warnings;
    for w in warnings {
        if !commit_warnings.contains(&w) {
            commit_warnings.insert(0, w);
        }
    }
    Ok(DedupeReport {
        ok: true,
        dry_run: false,
        changes,
        conflicts,
        install: committed.install,
        warnings: commit_warnings,
        refresh: committed.refresh,
    })
}
