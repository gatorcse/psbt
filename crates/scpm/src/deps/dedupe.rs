//! `scpm dedupe`: detect and collapse duplicate or diverging dependency versions across
//! workspace modules, catalogs, and locked variants.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_yaml_ng::Value;

use crate::coord::Coord;
use crate::graph::Graph;
use crate::install::InstallOptions;
use crate::lockfile::Lockfile;
use crate::semver::{MavenVersion, Range};
use crate::version::VersionSpec;
use crate::workspace;

use super::yaml_edit;
use super::{
    DepScope, DepsError, StagedFile, acquire_manifest_lock, commit_manifests_and_install, extract_dep_spec_str,
    module_manifest_path, rel_display, settings_file_path,
};

#[derive(Debug, Clone, Default)]
pub struct DedupeOptions {
    /// Preview deduplication actions without editing files or locking.
    pub dry_run: bool,
    /// Edit manifests without running `scpm install`.
    pub no_lock: bool,
    /// Promote coordinates shared by 2+ modules into the workspace default `catalog:`.
    pub catalog: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupeAction {
    pub coord: String,
    pub module: String,
    pub file: String,
    pub scope: String,
    pub from: String,
    pub to: String,
    pub reason: String,
}

/// An artifact that resolves to more than one version across workspace variants in `scpm-lock.yaml`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LockDuplicate {
    /// `org:artifact`
    pub module: String,
    /// `version -> variant ids`
    pub versions: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DedupeReport {
    pub dry_run: bool,
    pub locked: bool,
    pub actions: Vec<DedupeAction>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub lock_duplicates: Vec<LockDuplicate>,
    pub files_modified: Vec<String>,
    pub lockfile_written: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

struct DirectOcc {
    module_name: String,
    file: PathBuf,
    scope: DepScope,
    spec: String,
    exact_version: Option<String>,
}

fn scan_module_direct_deps(module_name: &str, file: &Path, text: &str) -> Vec<(String, DirectOcc)> {
    let Ok(raw) = serde_yaml_ng::from_str::<Value>(text) else {
        return Vec::new();
    };
    let Some(root) = raw.as_mapping() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for scope in DepScope::ALL {
        let Some(map) = root.get(scope.yaml_key()).and_then(Value::as_mapping) else {
            continue;
        };
        for (k, v) in map {
            let Some(coord_str) = k.as_str() else { continue };
            if Coord::parse(coord_str).is_err() {
                continue;
            }
            let Some(spec) = extract_dep_spec_str(v) else {
                continue;
            };
            if spec.is_empty() {
                continue;
            }
            let exact_version = match VersionSpec::parse(&spec) {
                VersionSpec::Exact { version } => Some(version),
                _ => None,
            };
            out.push((
                coord_str.to_string(),
                DirectOcc {
                    module_name: module_name.to_string(),
                    file: file.to_path_buf(),
                    scope,
                    spec,
                    exact_version,
                },
            ));
        }
    }
    out
}

fn find_lock_duplicates(lock: &Lockfile) -> Vec<LockDuplicate> {
    let mut by_module: BTreeMap<String, BTreeMap<String, BTreeSet<String>>> = BTreeMap::new();
    for (variant_id, vlock) in &lock.variants {
        for cp in vlock.classpaths() {
            for key in cp.artifact_keys() {
                let coords = key.split('@').next().unwrap_or(key);
                let mut parts = coords.split(':');
                let (Some(g), Some(a), Some(v)) = (parts.next(), parts.next(), parts.next()) else {
                    continue;
                };
                by_module
                    .entry(format!("{g}:{a}"))
                    .or_default()
                    .entry(v.to_string())
                    .or_default()
                    .insert(variant_id.clone());
            }
        }
    }
    by_module
        .into_iter()
        .filter(|(_, versions)| versions.len() > 1)
        .map(|(module, versions)| LockDuplicate {
            module,
            versions: versions.into_iter().map(|(v, ids)| (v, ids.into_iter().collect())).collect(),
        })
        .collect()
}

fn read_lock_duplicates(root: &Path, warnings: &mut Vec<String>) -> Vec<LockDuplicate> {
    match Lockfile::read(root) {
        Ok(Some(l)) => find_lock_duplicates(&l),
        Ok(None) => Vec::new(),
        Err(e) => {
            warnings.push(format!("cannot read scpm-lock.yaml to check cross-variant duplicates: {e}"));
            Vec::new()
        }
    }
}

pub fn dedupe(start: &Path, opts: &DedupeOptions) -> Result<DedupeReport, DepsError> {
    let initial_ws = workspace::load(start)?;
    let manifest_lock = (!opts.dry_run).then(|| acquire_manifest_lock(&initial_ws.root)).transpose()?;
    let ws = if manifest_lock.is_some() { workspace::load(&initial_ws.root)? } else { initial_ws };
    let _graph = Graph::build(&ws)?;
    let mut warnings = ws.warnings.clone();

    let settings_path = settings_file_path(&ws);
    let mut original_texts: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut file_texts: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut modified_paths: BTreeSet<PathBuf> = BTreeSet::new();

    let settings_text = fs::read_to_string(&settings_path)
        .map_err(|e| DepsError::Command(format!("cannot read {}: {e}", settings_path.display())))?;
    original_texts.insert(settings_path.clone(), settings_text.clone());
    file_texts.insert(settings_path.clone(), settings_text);

    // Scan every module manifest in the workspace.
    let mut by_coord: BTreeMap<String, Vec<DirectOcc>> = BTreeMap::new();
    for m in &ws.modules {
        let path = module_manifest_path(&ws, m);
        let text = if let Some(t) = file_texts.get(&path) {
            t.clone()
        } else {
            let t = fs::read_to_string(&path)
                .map_err(|e| DepsError::Command(format!("cannot read {}: {e}", path.display())))?;
            original_texts.insert(path.clone(), t.clone());
            file_texts.insert(path.clone(), t.clone());
            t
        };
        for (coord, occ) in scan_module_direct_deps(&m.name, &path, &text) {
            by_coord.entry(coord).or_default().push(occ);
        }
    }

    let mut actions: Vec<DedupeAction> = Vec::new();

    for (coord, occs) in &by_coord {
        let cat_entry = ws.config.catalog.get(coord).map(|v| v.0.clone());
        let cat_exact = cat_entry.as_deref().and_then(|s| match VersionSpec::parse(s) {
            VersionSpec::Exact { version } => Some(version),
            _ => None,
        });

        let mut exact_versions: Vec<String> = occs.iter().filter_map(|o| o.exact_version.clone()).collect();
        if let Some(ref cv) = cat_exact {
            exact_versions.push(cv.clone());
        }
        if exact_versions.is_empty() {
            continue;
        }
        let highest = exact_versions
            .iter()
            .max_by(|a, b| MavenVersion::parse(a).cmp(&MavenVersion::parse(b)))
            .cloned()
            .expect("non-empty");

        let direct_exact_occs: Vec<&DirectOcc> = occs.iter().filter(|o| o.exact_version.is_some()).collect();

        if let Some(ref cat_spec) = cat_entry {
            // Coordinate already exists in workspace `catalog:`:
            // - For an exact catalog entry, raise it to the highest workspace exact version so no
            //   module is downgraded when switching to `catalog`.
            // - For a ranged catalog entry, only replace a direct pin when the catalog range
            //   actually includes that pinned version; otherwise keep the direct pin and warn.
            let cat_range = match VersionSpec::parse(cat_spec) {
                VersionSpec::Range { range } => Range::parse(&range).ok(),
                _ => None,
            };
            if let Some(ref cv) = cat_exact
                && MavenVersion::parse(&highest) > MavenVersion::parse(cv)
            {
                let cur = file_texts.get(&settings_path).expect("loaded").clone();
                let edited = yaml_edit::upsert_map_entry(&cur, "catalog", coord, &highest)?;
                if edited != cur {
                    file_texts.insert(settings_path.clone(), edited);
                    modified_paths.insert(settings_path.clone());
                }
                actions.push(DedupeAction {
                    coord: coord.clone(),
                    module: "workspace".into(),
                    file: rel_display(&ws.root, &settings_path),
                    scope: "catalog".into(),
                    from: cat_spec.clone(),
                    to: highest.clone(),
                    reason: format!("raised default catalog entry to highest workspace version `{highest}`"),
                });
            }
            for occ in &direct_exact_occs {
                let Some(ref ev) = occ.exact_version else { continue };
                let allowed_by_catalog = if cat_exact.is_some() {
                    true
                } else if let Some(ref range) = cat_range {
                    range.matches(&MavenVersion::parse(ev))
                } else {
                    false
                };
                if !allowed_by_catalog {
                    warnings.push(format!(
                        "kept direct pin `{coord}: {ev}` in {} ({}): default catalog constraint `{cat_spec}` does not include `{ev}`",
                        rel_display(&ws.root, &occ.file),
                        occ.scope.yaml_key()
                    ));
                    continue;
                }
                let cur = file_texts.get(&occ.file).expect("loaded").clone();
                let edited = yaml_edit::upsert_map_entry(&cur, occ.scope.yaml_key(), coord, "catalog")?;
                if edited != cur {
                    file_texts.insert(occ.file.clone(), edited);
                    modified_paths.insert(occ.file.clone());
                }
                actions.push(DedupeAction {
                    coord: coord.clone(),
                    module: occ.module_name.clone(),
                    file: rel_display(&ws.root, &occ.file),
                    scope: occ.scope.yaml_key().to_string(),
                    from: occ.spec.clone(),
                    to: "catalog".into(),
                    reason: "aligned direct dependency with workspace catalog".into(),
                });
            }
        } else {
            let distinct_versions: BTreeSet<&str> =
                direct_exact_occs.iter().filter_map(|o| o.exact_version.as_deref()).collect();
            let distinct_modules: BTreeSet<&str> = direct_exact_occs.iter().map(|o| o.module_name.as_str()).collect();

            if opts.catalog && distinct_modules.len() > 1 {
                // Promote shared dependency into the workspace default catalog.
                let cur = file_texts.get(&settings_path).expect("loaded").clone();
                let edited = yaml_edit::upsert_map_entry(&cur, "catalog", coord, &highest)?;
                if edited != cur {
                    file_texts.insert(settings_path.clone(), edited);
                    modified_paths.insert(settings_path.clone());
                }
                actions.push(DedupeAction {
                    coord: coord.clone(),
                    module: "workspace".into(),
                    file: rel_display(&ws.root, &settings_path),
                    scope: "catalog".into(),
                    from: String::new(),
                    to: highest.clone(),
                    reason: format!(
                        "promoted coordinate shared by {} modules to default catalog",
                        distinct_modules.len()
                    ),
                });
                for occ in &direct_exact_occs {
                    let cur = file_texts.get(&occ.file).expect("loaded").clone();
                    let edited = yaml_edit::upsert_map_entry(&cur, occ.scope.yaml_key(), coord, "catalog")?;
                    if edited != cur {
                        file_texts.insert(occ.file.clone(), edited);
                        modified_paths.insert(occ.file.clone());
                    }
                    actions.push(DedupeAction {
                        coord: coord.clone(),
                        module: occ.module_name.clone(),
                        file: rel_display(&ws.root, &occ.file),
                        scope: occ.scope.yaml_key().to_string(),
                        from: occ.spec.clone(),
                        to: "catalog".into(),
                        reason: "replaced duplicate direct version with catalog reference".into(),
                    });
                }
            } else if distinct_versions.len() > 1 {
                // Align lower exact versions to the highest declared version.
                for occ in &direct_exact_occs {
                    let Some(ref ev) = occ.exact_version else { continue };
                    if MavenVersion::parse(ev) < MavenVersion::parse(&highest) {
                        let cur = file_texts.get(&occ.file).expect("loaded").clone();
                        let edited = yaml_edit::upsert_map_entry(&cur, occ.scope.yaml_key(), coord, &highest)?;
                        if edited != cur {
                            file_texts.insert(occ.file.clone(), edited);
                            modified_paths.insert(occ.file.clone());
                        }
                        actions.push(DedupeAction {
                            coord: coord.clone(),
                            module: occ.module_name.clone(),
                            file: rel_display(&ws.root, &occ.file),
                            scope: occ.scope.yaml_key().to_string(),
                            from: occ.spec.clone(),
                            to: highest.clone(),
                            reason: format!("aligned diverging version to highest workspace version `{highest}`"),
                        });
                    }
                }
            }
        }
    }

    let files_modified: Vec<String> = modified_paths.iter().map(|p| rel_display(&ws.root, p)).collect();

    if opts.dry_run || modified_paths.is_empty() {
        let lock_duplicates = read_lock_duplicates(&ws.root, &mut warnings);
        return Ok(DedupeReport {
            dry_run: opts.dry_run,
            locked: false,
            actions,
            lock_duplicates,
            files_modified,
            lockfile_written: false,
            warnings,
        });
    }

    let staged: Vec<StagedFile> = modified_paths
        .iter()
        .filter_map(|path| {
            let updated = file_texts.get(path)?.clone();
            let original = original_texts.get(path)?.as_bytes().to_vec();
            Some(StagedFile { path: path.clone(), original, updated })
        })
        .collect();

    let manifest_lock = manifest_lock.as_ref().expect("manifest lock acquired for non-dry-run");
    let install_opts = (!opts.no_lock).then(|| InstallOptions { frozen: false, ..Default::default() });
    let (install_summary, reloaded_ws) = commit_manifests_and_install(&ws.root, manifest_lock, &staged, install_opts)?;
    let (locked, lockfile_written) = match install_summary {
        Some(summary) => {
            warnings.extend(summary.warnings);
            (true, summary.lockfile_written)
        }
        None => (false, false),
    };

    let scan_root = reloaded_ws.as_ref().map_or(ws.root.as_path(), |w| w.root.as_path());
    let lock_duplicates = read_lock_duplicates(scan_root, &mut warnings);

    Ok(DedupeReport { dry_run: false, locked, actions, lock_duplicates, files_modified, lockfile_written, warnings })
}

pub fn render_dedupe(report: &DedupeReport) -> String {
    let mut out = String::new();
    if report.actions.is_empty() && report.lock_duplicates.is_empty() {
        return "No duplicate dependency versions found.\n".to_string();
    }
    let verb = if report.dry_run { "Would align" } else { "Aligned" };
    for a in &report.actions {
        if a.from.is_empty() {
            out.push_str(&format!("{verb} {} in {} ({}): -> {} ({})\n", a.coord, a.file, a.scope, a.to, a.reason));
        } else {
            out.push_str(&format!(
                "{verb} {} in {} ({}): {} -> {} ({})\n",
                a.coord, a.file, a.scope, a.from, a.to, a.reason
            ));
        }
    }
    if !report.files_modified.is_empty() {
        let label = if report.dry_run { "Would modify" } else { "Modified" };
        out.push_str(&format!("{label}: {}\n", report.files_modified.join(", ")));
    }
    if report.lockfile_written {
        out.push_str("Updated scpm-lock.yaml\n");
    }
    if !report.lock_duplicates.is_empty() {
        out.push_str("\nCross-variant lockfile version differences (consider pinning via `overrides:`):\n");
        for dup in &report.lock_duplicates {
            let parts: Vec<String> =
                dup.versions.iter().map(|(v, vars)| format!("{v} ({})", vars.join(", "))).collect();
            out.push_str(&format!("  {}: {}\n", dup.module, parts.join("; ")));
        }
    }
    out
}
