use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Serialize;

use scpm_fs::cache;
use scpm_model::config::{VersionConflictPolicy, VersionScheme};
use scpm_model::filter;
use scpm_model::graph::Graph;
use scpm_model::lockfile::ProjectedLock;
use scpm_model::semver::MavenVersion;
use scpm_model::workspace::Workspace;
use scpm_resolve::install::{self, InstallSummary};

use super::ownership::{DepGroup, collect_dep_groups};
use super::scheme::{Metadata, Scheme};
use super::update::{UpdateChange, apply_version_update};
use super::{DepsError, EditPlan, ResolverCtx, resolved_versions};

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
    #[serde(flatten)]
    pub scheme: Scheme,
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
    pub(crate) refresh: Option<(Workspace, ProjectedLock)>,
}

/// Keep disjoint Scala binary lines independent. A shared declaration can
/// connect several lines, so group by overlap, regardless of artifact order.
#[derive(Default)]
struct Bucket<'a> {
    artifacts: BTreeSet<&'a String>,
    groups: Vec<&'a DepGroup>,
}

fn buckets(groups: &[DepGroup]) -> impl Iterator<Item = Bucket<'_>> {
    let mut by_coord = BTreeMap::<String, Vec<Bucket>>::new();
    for group in groups {
        let partitions = by_coord.entry(group.coord.to_string()).or_default();
        let mut merged = Bucket::default();
        for i in (0..partitions.len()).rev() {
            if group.maven_modules.iter().any(|m| partitions[i].artifacts.contains(m)) {
                let mut existing = partitions.remove(i);
                existing.artifacts.append(&mut merged.artifacts);
                existing.groups.append(&mut merged.groups);
                merged = existing;
            }
        }
        merged.artifacts.extend(&group.maven_modules);
        merged.groups.push(group);
        partitions.push(merged);
    }
    by_coord.into_values().flatten()
}

pub fn dedupe(start: &Path, opts: &DedupeOptions) -> Result<DedupeReport, DepsError> {
    let (ws, mut plan) = EditPlan::load(start)?;
    let graph = Graph::build(&ws)?;
    let cwd = start.canonicalize().map_err(|e| DepsError::Usage(format!("cannot access {}: {e}", start.display())))?;
    let selected = filter::select(&ws, &graph, &opts.filter, &cwd)?;
    let groups = collect_dep_groups(&ws, &selected, &opts.dependencies);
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
    let resolved_versions = resolved_versions(&ws, &graph, &selected, &rctx, &mut warnings)?;
    let mut metadata = Metadata::new(&ws, &rctx, opts.scheme, opts.force);

    let mut changes: Vec<UpdateChange> = Vec::new();
    let mut conflicts: Vec<DedupeConflict> = Vec::new();
    let mut skipped = false;

    for Bucket { artifacts, groups: bucket } in buckets(&groups) {
        let coord_str = bucket[0].coord.to_string();
        let mut versions: BTreeSet<String> = bucket.iter().map(|g| g.current.clone()).collect();
        for module in &artifacts {
            if let Some(resolved) = resolved_versions.get(*module) {
                versions.extend(resolved.iter().cloned());
            }
        }
        if versions.len() <= 1 {
            continue;
        }
        let target = versions.iter().max_by_key(|v| MavenVersion::parse(v)).expect("non-empty").clone();
        // Check each source version, including older declarations that lost
        // reconciliation. The target's own POM cannot relax an older scheme.
        let mut sources = Vec::new();
        for &g in bucket.iter().filter(|g| g.current != target) {
            let editable =
                opts.filter.is_empty() || g.editable(&selected, !opts.dependencies.is_empty(), &mut warnings)?;
            skipped |= !editable;
            sources.push((g, editable));
        }
        // Protected sources constrain edits to other declarations, but don't
        // require POM lookups if there is nothing to edit.
        let has_edits = sources.iter().any(|(_, editable)| *editable);
        let mut edits = Vec::new();
        let mut conflict = None;
        for (g, editable) in sources {
            if !editable && (!has_edits || opts.force) {
                continue;
            }
            let mut allowed = vec![target.clone()];
            let scheme = metadata.restrict(g, &mut allowed, &mut warnings)?;
            if allowed.is_empty() {
                conflict.get_or_insert((g.current.clone(), scheme));
            }
            if editable {
                edits.push((g, scheme));
            }
        }
        if !opts.force && conflict.is_none() {
            'resolved: for module in &artifacts {
                for version in resolved_versions.get(*module).into_iter().flatten().filter(|v| *v != &target) {
                    // Declarations were handled above, including any the filter protects.
                    if bucket.iter().any(|g| g.current == *version && g.maven_modules.contains(*module)) {
                        continue;
                    }
                    let scheme = metadata.scheme(module, version, &mut warnings)?;
                    if !scheme.compatible(version, &target) {
                        conflict = Some((version.clone(), scheme));
                        break 'resolved;
                    }
                }
            }
        }
        if !opts.force
            && let Some((version, scheme)) = conflict
        {
            conflicts.push(DedupeConflict {
                coord: coord_str.clone(),
                versions: versions.into_iter().collect(),
                target: target.clone(),
                scheme,
                message: format!(
                    "`{coord_str}` has incompatible versions ({version}) under {scheme} (target `{target}`); pass `--force` to unify anyway"
                ),
            });
            continue;
        }

        for (g, scheme) in edits {
            // A failed graph lookup can leave a declared target unverified. Only
            // skip metadata for a single artifact already resolved at this version.
            let needs_metadata = artifacts.len() > 1
                || g.maven_modules.iter().any(|mm| !resolved_versions.get(mm).is_some_and(|vs| vs.contains(&target)));
            if needs_metadata && !metadata.versions(g)?.contains(&target) {
                let modules = g.maven_modules.iter().cloned().collect::<Vec<_>>().join(", ");
                return Err(DepsError::Command(format!(
                    "cannot dedupe `{coord_str}` to {target}: version must be available for all affected artifacts ({modules})"
                )));
            }
            apply_version_update(&ws, g, &target, scheme, &mut plan, &mut changes)?;
        }
    }

    let conflict_policy = ws.config.policy.version_conflicts.unwrap_or_default();
    if !conflicts.is_empty() && !opts.check && conflict_policy == VersionConflictPolicy::Error {
        let msgs: Vec<&str> = conflicts.iter().map(|c| c.message.as_str()).collect();
        return Err(DepsError::Command(format!("cannot dedupe incompatible versions:\n  {}", msgs.join("\n  "))));
    }

    plan.verify_versions(&ws, &changes)?;
    if opts.check {
        let ok = changes.is_empty() && conflicts.is_empty() && !skipped;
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
    let committed = plan.commit_versions(&ws, opts.no_install, None, &changes)?;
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
