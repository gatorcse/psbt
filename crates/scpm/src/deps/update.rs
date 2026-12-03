//! `scpm update [selector...]`: re-resolve version ranges within declared bounds (default), or
//! bump exact/catalog specs with `--latest`, updating manifests and `scpm-lock.yaml` safely.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::filter;
use crate::graph::Graph;
use crate::install::{self, InstallOptions, Reselect};
use crate::lockfile::Lockfile;
use crate::semver::{MavenVersion, Range};
use crate::version::VersionSpec;
use crate::workspace::{self, Dependency, Scope, Workspace};

use super::metadata::fetch_versions_batch;
use super::outdated::{current_version_of, pick_latest_for, update_baseline_of};
use super::yaml_edit;
use super::{
    DepsError, StagedFile, acquire_manifest_lock, artifact_name_for, commit_manifests_and_install,
    module_manifest_path, rel_display, selector_matches_coord, settings_file_path,
};

#[derive(Debug, Clone, Default)]
pub struct UpdateOptions {
    /// Coordinate selectors (`org::name`, `name`, `org::*`); empty means all dependencies.
    pub selectors: Vec<String>,
    /// Workspace module/variant selectors (`-F`).
    pub filters: Vec<String>,
    /// Bump exact specs and range lower bounds in manifests/catalogs to the latest release.
    pub latest: bool,
    /// Preview updates without writing manifests or lockfile.
    pub dry_run: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DepUpdate {
    pub coord: String,
    pub from: String,
    pub to: String,
    pub spec_from: String,
    pub spec_to: String,
    pub location: String,
    pub variants: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateReport {
    pub dry_run: bool,
    pub latest: bool,
    pub updates: Vec<DepUpdate>,
    pub files_modified: Vec<String>,
    pub lockfile_written: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Computes the updated manifest spec when bumping a dependency to `new_version` under `--latest`,
/// preserving `^` / `~` range prefixes when present.
fn bumped_spec(old_spec: &str, new_version: &str) -> String {
    let trimmed = old_spec.trim();
    if trimmed.starts_with('^') {
        format!("^{new_version}")
    } else if trimmed.starts_with('~') {
        format!("~{new_version}")
    } else if matches!(VersionSpec::parse(trimmed), VersionSpec::Range { .. }) {
        // Keep range if it already includes `new_version`, otherwise move to `^new_version`.
        if Range::parse(trimmed).is_ok_and(|r| r.matches(&MavenVersion::parse(new_version))) {
            trimmed.to_string()
        } else {
            format!("^{new_version}")
        }
    } else {
        new_version.to_string()
    }
}

/// The specific YAML declaration edited by `--latest` (shared across all variants that read it).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum EditTarget {
    DefaultCatalog { file: PathBuf, coord: String },
    NamedCatalog { file: PathBuf, catalog: String, coord: String },
    ModuleSection { file: PathBuf, section: &'static str, coord: String },
    WorkspaceBom { file: PathBuf, coord: String },
    Uneditable { module: String, section: &'static str, coord: String },
}

fn section_for_dep(dep: &Dependency, is_plugin: bool, is_bom: bool) -> &'static str {
    if is_bom {
        "boms"
    } else if is_plugin {
        "compilerPlugins"
    } else {
        match dep.scope {
            Scope::Compile => "dependencies",
            Scope::Test => "testDependencies",
            Scope::Provided => "providedDependencies",
            Scope::Runtime => "runtimeDependencies",
        }
    }
}

fn file_declares_key(text: &str, section: &str, key: &str) -> bool {
    serde_yaml_ng::from_str::<serde_yaml_ng::Value>(text)
        .ok()
        .and_then(|raw| raw.as_mapping()?.get(section)?.as_mapping()?.contains_key(key).then_some(()))
        .is_some()
}

fn push_unique_warning(warnings: &mut Vec<String>, msg: String) {
    if !warnings.contains(&msg) {
        warnings.push(msg);
    }
}

pub fn update(start: &Path, opts: &UpdateOptions) -> Result<UpdateReport, DepsError> {
    let ws = workspace::load(start)?;
    let graph = Graph::build(&ws)?;
    let cwd = start.canonicalize().map_err(|e| DepsError::Usage(format!("cannot access {}: {e}", start.display())))?;
    let selected = filter::select(&ws, &graph, &opts.filters, &cwd)?;
    let (repos, machine) = install::repositories(&ws)?;

    let mut warnings = ws.warnings.clone();
    warnings.extend(machine.warnings.iter().cloned());

    let lock = match Lockfile::read(&ws.root) {
        Ok(l) => l,
        Err(e) => {
            warnings.push(format!("cannot read scpm-lock.yaml ({e})"));
            None
        }
    };

    let settings_path = settings_file_path(&ws);
    let mut original_texts: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut file_texts: BTreeMap<PathBuf, String> = BTreeMap::new();

    let load_file = |orig: &mut BTreeMap<PathBuf, String>,
                     cur: &mut BTreeMap<PathBuf, String>,
                     path: &Path|
     -> Result<String, DepsError> {
        if let Some(t) = cur.get(path) {
            return Ok(t.clone());
        }
        let text =
            fs::read_to_string(path).map_err(|e| DepsError::Command(format!("cannot read {}: {e}", path.display())))?;
        orig.insert(path.to_path_buf(), text.clone());
        cur.insert(path.to_path_buf(), text.clone());
        Ok(text)
    };

    // Collect every dependency occurrence across the ENTIRE workspace, marking which ones belong
    // to selected variants and match the user's selectors. This lets `--latest` discover all
    // affected consumers of a shared declaration (such as a catalog entry or multi-variant module
    // manifest) even when `-F` restricts the invocation to a subset of variants.
    struct Occurrence {
        coord_str: String,
        org: String,
        artifact: String,
        raw_spec: String,
        effective: VersionSpec,
        /// Manifest exact pin (if exact), else locked version: used as the update lower bound.
        baseline: Option<String>,
        /// Locked version (if locked), else manifest exact pin: used for reporting `from`.
        current_display: Option<String>,
        module_name: String,
        variant_id: String,
        target: EditTarget,
        is_selected_match: bool,
    }

    let mut all_occurrences: Vec<Occurrence> = Vec::new();
    let settings_text_cache = load_file(&mut original_texts, &mut file_texts, &settings_path)?;

    for m in &ws.modules {
        let mod_path = module_manifest_path(&ws, m);
        let mod_text = load_file(&mut original_texts, &mut file_texts, &mod_path)?;
        for v in &m.variants {
            let in_selected = selected.contains(&v.id);
            let deps_iter = v
                .dependencies
                .iter()
                .map(|d| (d, false, false, false))
                .chain(v.compiler_plugins.iter().map(|d| (d, true, false, false)))
                .chain(v.boms.iter().map(|d| (d, false, true, false)))
                .chain(
                    v.generators.values().filter_map(|g| g.tool.as_ref()).map(|t| (&t.dependency, false, false, true)),
                );

            for (dep, is_plugin, is_bom, is_gen_tool) in deps_iter {
                let coord_str = dep.coord.to_string();
                let artifact = artifact_name_for(v, &dep.coord);
                let section = section_for_dep(dep, is_plugin, is_bom);
                let target = match VersionSpec::parse(&dep.spec) {
                    VersionSpec::Catalog { catalog: None } => {
                        EditTarget::DefaultCatalog { file: settings_path.clone(), coord: coord_str.clone() }
                    }
                    VersionSpec::Catalog { catalog: Some(name) } => EditTarget::NamedCatalog {
                        file: settings_path.clone(),
                        catalog: name,
                        coord: coord_str.clone(),
                    },
                    _ if is_gen_tool => EditTarget::Uneditable {
                        module: m.name.clone(),
                        section: "generators",
                        coord: coord_str.clone(),
                    },
                    _ => {
                        if file_declares_key(&mod_text, section, &coord_str) {
                            EditTarget::ModuleSection { file: mod_path.clone(), section, coord: coord_str.clone() }
                        } else if is_bom
                            && ws.workspace_file.is_some()
                            && file_declares_key(&settings_text_cache, "boms", &coord_str)
                        {
                            EditTarget::WorkspaceBom { file: settings_path.clone(), coord: coord_str.clone() }
                        } else {
                            EditTarget::Uneditable { module: m.name.clone(), section, coord: coord_str.clone() }
                        }
                    }
                };
                let matches_sel = !is_gen_tool
                    && in_selected
                    && (opts.selectors.is_empty()
                        || opts.selectors.iter().any(|s| selector_matches_coord(s, &dep.coord, &artifact)));
                let baseline = update_baseline_of(lock.as_ref(), v, dep);
                let current_display = current_version_of(lock.as_ref(), v, dep).or_else(|| baseline.clone());
                let eligible_mode = opts.latest || matches!(dep.version, VersionSpec::Range { .. });
                let is_selected_match = matches_sel && baseline.is_some() && eligible_mode;

                all_occurrences.push(Occurrence {
                    coord_str,
                    org: dep.coord.org.clone(),
                    artifact,
                    raw_spec: dep.spec.clone(),
                    effective: dep.version.clone(),
                    baseline,
                    current_display,
                    module_name: m.name.clone(),
                    variant_id: v.id.clone(),
                    target,
                    is_selected_match,
                });
            }
        }
    }

    let any_selected_match = all_occurrences.iter().any(|o| o.is_selected_match);
    if !opts.selectors.is_empty() && !any_selected_match && opts.latest {
        return Err(DepsError::Usage(format!("no declared dependencies matched: {}", opts.selectors.join(", "))));
    }

    // Determine which (org, artifact) pairs must be queried.
    let mut query_pairs: Vec<(String, String)> = Vec::new();
    let mut active_targets: BTreeSet<EditTarget> = BTreeSet::new();
    if opts.latest {
        for occ in &all_occurrences {
            if occ.is_selected_match {
                active_targets.insert(occ.target.clone());
            }
        }
        // Query metadata for EVERY consumer of every active shared EditTarget (including consumers
        // outside `-F`), so we choose one version available to ALL affected variants.
        for occ in &all_occurrences {
            if active_targets.contains(&occ.target) {
                let pair = (occ.org.clone(), occ.artifact.clone());
                if !query_pairs.contains(&pair) {
                    query_pairs.push(pair);
                }
            }
        }
    } else {
        for occ in &all_occurrences {
            if occ.is_selected_match {
                let pair = (occ.org.clone(), occ.artifact.clone());
                if !query_pairs.contains(&pair) {
                    query_pairs.push(pair);
                }
            }
        }
    }

    let fetched = fetch_versions_batch(&query_pairs, &repos, machine).map_err(DepsError::Command)?;

    let mut modified_paths: BTreeSet<PathBuf> = BTreeSet::new();
    let mut updates: Vec<DepUpdate> = Vec::new();
    let mut reselect_pairs: BTreeSet<(String, String)> = BTreeSet::new();

    if opts.latest {
        // Group ALL affected occurrences by their shared `EditTarget`.
        let mut by_target: BTreeMap<EditTarget, Vec<&Occurrence>> = BTreeMap::new();
        for occ in &all_occurrences {
            if active_targets.contains(&occ.target) {
                by_target.entry(occ.target.clone()).or_default().push(occ);
            }
        }

        for (target, occs) in by_target {
            if let EditTarget::Uneditable { module, section, coord } = target {
                push_unique_warning(
                    &mut warnings,
                    format!(
                        "cannot automatically update `{coord}` in `{module}` (`{section}`): not directly declared \
                         there (likely inherited from a preset or variant override); edit it by hand"
                    ),
                );
                continue;
            }

            // Collect available version lists for EVERY affected variant's artifact.
            let mut per_artifact: Vec<(String, Vec<String>)> = Vec::new();
            let mut seen_pairs: BTreeSet<(String, String)> = BTreeSet::new();
            let mut any_fetch_failed = false;
            for occ in &occs {
                let pair = (occ.org.clone(), occ.artifact.clone());
                if !seen_pairs.insert(pair.clone()) {
                    continue;
                }
                match fetched.get(&pair) {
                    Some(res) => {
                        if !res.errors.is_empty() {
                            push_unique_warning(
                                &mut warnings,
                                format!("{}:{}: {}", occ.org, occ.artifact, res.errors.join("; ")),
                            );
                        }
                        if res.failed_completely() {
                            any_fetch_failed = true;
                        } else {
                            per_artifact.push((format!("{}:{}", occ.org, occ.artifact), res.versions.clone()));
                        }
                    }
                    None => {
                        any_fetch_failed = true;
                    }
                }
            }
            if any_fetch_failed || per_artifact.is_empty() {
                continue;
            }

            // Compute strict intersection of versions available to ALL affected variants.
            let common: Vec<String> = if per_artifact.len() == 1 {
                per_artifact[0].1.clone()
            } else {
                per_artifact[0]
                    .1
                    .iter()
                    .filter(|ver| per_artifact[1..].iter().all(|(_, list)| list.contains(ver)))
                    .cloned()
                    .collect()
            };

            // Lower bound: highest effective baseline across affected occurrences (uses manifest
            // exact pin when exact, never a stale lock version).
            let Some(baseline) = occs
                .iter()
                .filter_map(|o| o.baseline.as_deref())
                .max_by(|a, b| MavenVersion::parse(a).cmp(&MavenVersion::parse(b)))
                .map(str::to_string)
            else {
                continue;
            };
            let from_display = occs
                .iter()
                .filter(|o| o.is_selected_match)
                .filter_map(|o| o.current_display.as_deref())
                .min_by(|a, b| MavenVersion::parse(a).cmp(&MavenVersion::parse(b)))
                .unwrap_or(&baseline)
                .to_string();

            let target_ver = pick_latest_for(&common, &baseline, false);
            let Some(new_ver) = target_ver else {
                if per_artifact.len() > 1 {
                    let any_newer = per_artifact.iter().any(|(_, list)| {
                        pick_latest_for(list, &baseline, false)
                            .is_some_and(|v| MavenVersion::parse(&v) > MavenVersion::parse(&baseline))
                    });
                    if any_newer {
                        let arts: Vec<&str> = per_artifact.iter().map(|(a, _)| a.as_str()).collect();
                        push_unique_warning(
                            &mut warnings,
                            format!(
                                "skipped `{}`: no newer release is published for all affected variants ({})",
                                occs[0].coord_str,
                                arts.join(", ")
                            ),
                        );
                    }
                }
                continue;
            };
            if MavenVersion::parse(&new_ver) <= MavenVersion::parse(&baseline) {
                if per_artifact.len() > 1 {
                    let any_newer = per_artifact.iter().any(|(_, list)| {
                        pick_latest_for(list, &baseline, false)
                            .is_some_and(|v| MavenVersion::parse(&v) > MavenVersion::parse(&baseline))
                    });
                    if any_newer {
                        let arts: Vec<&str> = per_artifact.iter().map(|(a, _)| a.as_str()).collect();
                        push_unique_warning(
                            &mut warnings,
                            format!(
                                "held `{}` at `{baseline}`: no newer release is published for all affected variants ({})",
                                occs[0].coord_str,
                                arts.join(", ")
                            ),
                        );
                    }
                }
                continue;
            }

            let eff_from = occs[0].effective.to_string();
            let next_spec = bumped_spec(&eff_from, &new_ver);

            // Stage ONE edit for this shared target.
            let (edit_path, edited, location) = match &target {
                EditTarget::DefaultCatalog { file, coord } => {
                    let cur = load_file(&mut original_texts, &mut file_texts, file)?;
                    let edited = yaml_edit::upsert_map_entry(&cur, "catalog", coord, &next_spec)?;
                    let loc = format!("{} (catalog)", rel_display(&ws.root, file));
                    (file.clone(), edited, loc)
                }
                EditTarget::NamedCatalog { file, catalog, coord } => {
                    let cur = load_file(&mut original_texts, &mut file_texts, file)?;
                    let edited = yaml_edit::upsert_nested_map_entry(&cur, "catalogs", catalog, coord, &next_spec)?;
                    let loc = format!("{} (catalogs.{catalog})", rel_display(&ws.root, file));
                    (file.clone(), edited, loc)
                }
                EditTarget::ModuleSection { file, section, coord } => {
                    let cur = load_file(&mut original_texts, &mut file_texts, file)?;
                    let edited = yaml_edit::upsert_map_entry(&cur, section, coord, &next_spec)?;
                    let loc = if *section == "boms" {
                        format!("{} (boms)", rel_display(&ws.root, file))
                    } else {
                        rel_display(&ws.root, file)
                    };
                    (file.clone(), edited, loc)
                }
                EditTarget::WorkspaceBom { file, coord } => {
                    let cur = load_file(&mut original_texts, &mut file_texts, file)?;
                    let edited = yaml_edit::upsert_map_entry(&cur, "boms", coord, &next_spec)?;
                    let loc = format!("{} (boms)", rel_display(&ws.root, file));
                    (file.clone(), edited, loc)
                }
                EditTarget::Uneditable { .. } => unreachable!(),
            };

            let prev = file_texts.get(&edit_path).map(String::as_str).unwrap_or("");
            if edited == prev {
                push_unique_warning(
                    &mut warnings,
                    format!(
                        "no manifest change was produced for `{}` in {location} (spec already `{next_spec}`)",
                        occs[0].coord_str
                    ),
                );
                continue;
            }
            file_texts.insert(edit_path.clone(), edited);
            modified_paths.insert(edit_path);

            let mut affected_variants: Vec<String> = Vec::new();
            for o in &occs {
                if !affected_variants.contains(&o.variant_id) {
                    affected_variants.push(o.variant_id.clone());
                }
            }
            updates.push(DepUpdate {
                coord: occs[0].coord_str.clone(),
                from: from_display,
                to: new_ver,
                spec_from: eff_from,
                spec_to: next_spec,
                location,
                variants: affected_variants,
            });
        }
    } else {
        // Default mode: re-resolve version ranges within their declared bounds in `scpm-lock.yaml`.
        let mut updates_map: BTreeMap<(String, String, String, String), DepUpdate> = BTreeMap::new();
        for occ in all_occurrences.iter().filter(|o| o.is_selected_match) {
            let Some(ref baseline) = occ.baseline else { continue };
            let pair = (occ.org.clone(), occ.artifact.clone());
            let Some(res) = fetched.get(&pair) else { continue };
            if !res.errors.is_empty() {
                push_unique_warning(&mut warnings, format!("{}:{}: {}", occ.org, occ.artifact, res.errors.join("; ")));
            }
            if res.failed_completely() || res.versions.is_empty() {
                continue;
            }
            let VersionSpec::Range { ref range } = occ.effective else { continue };
            let Some(new_ver) = Range::parse(range)
                .ok()
                .and_then(|r| r.select(res.versions.iter().map(String::as_str)))
                .map(str::to_string)
            else {
                continue;
            };
            if MavenVersion::parse(&new_ver) <= MavenVersion::parse(baseline) {
                continue;
            }

            // Record ONLY the exact `(variant_id, coord)` pair that passed the upgrade check so
            // unplanned variants preserve their locked version and seed.
            reselect_pairs.insert((occ.variant_id.clone(), occ.coord_str.clone()));
            let eff_from = occ.effective.to_string();
            let loc = match VersionSpec::parse(&occ.raw_spec) {
                VersionSpec::Catalog { catalog: None } => "catalog (lock)".to_string(),
                VersionSpec::Catalog { catalog: Some(c) } => format!("catalog:{c} (lock)"),
                _ => format!("{} (lock)", occ.module_name),
            };
            let from_display = occ.current_display.clone().unwrap_or_else(|| baseline.clone());
            let key = (occ.coord_str.clone(), from_display.clone(), new_ver.clone(), loc.clone());
            let entry = updates_map.entry(key).or_insert_with(|| DepUpdate {
                coord: occ.coord_str.clone(),
                from: from_display,
                to: new_ver,
                spec_from: eff_from.clone(),
                spec_to: eff_from,
                location: loc,
                variants: Vec::new(),
            });
            if !entry.variants.contains(&occ.variant_id) {
                entry.variants.push(occ.variant_id.clone());
            }
        }
        updates = updates_map.into_values().collect();
    }

    let files_modified: Vec<String> = modified_paths.iter().map(|p| rel_display(&ws.root, p)).collect();

    if opts.dry_run || updates.is_empty() {
        return Ok(UpdateReport {
            dry_run: opts.dry_run,
            latest: opts.latest,
            updates,
            files_modified,
            lockfile_written: false,
            warnings,
        });
    }

    let _manifest_lock = acquire_manifest_lock(&ws.root)?;
    let staged: Vec<StagedFile> = modified_paths
        .iter()
        .filter_map(|path| {
            let updated = file_texts.get(path)?.clone();
            let original = original_texts.get(path)?.as_bytes().to_vec();
            Some(StagedFile { path: path.clone(), original, updated })
        })
        .collect();

    let reselect = if reselect_pairs.is_empty() { Reselect::None } else { Reselect::Pairs(reselect_pairs) };
    let (install_summary, _) = commit_manifests_and_install(
        &ws.root,
        &staged,
        Some(InstallOptions { frozen: false, reselect, ..Default::default() }),
    )?;
    let install_summary = install_summary.expect("install ran");
    warnings.extend(install_summary.warnings);

    Ok(UpdateReport {
        dry_run: false,
        latest: opts.latest,
        updates,
        files_modified,
        lockfile_written: install_summary.lockfile_written,
        warnings,
    })
}

pub fn render_update(report: &UpdateReport) -> String {
    if report.updates.is_empty() {
        return "All matching dependencies are already up to date.\n".to_string();
    }
    let mut out = String::new();
    let verb = if report.dry_run { "Would update" } else { "Updated" };
    for u in &report.updates {
        let spec_change =
            if u.spec_from != u.spec_to { format!(" [{} -> {}]", u.spec_from, u.spec_to) } else { String::new() };
        out.push_str(&format!("{verb} {}: {} -> {}{spec_change} ({})\n", u.coord, u.from, u.to, u.location));
    }
    if !report.files_modified.is_empty() {
        let label = if report.dry_run { "Would modify" } else { "Modified" };
        out.push_str(&format!("{label}: {}\n", report.files_modified.join(", ")));
    }
    if report.lockfile_written {
        out.push_str("Updated scpm-lock.yaml\n");
    }
    out
}

#[allow(dead_code)]
fn _uses_ws(_: &Workspace) {}
