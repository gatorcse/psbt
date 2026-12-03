//! `scpm update [selector...]`: re-resolve version ranges within declared bounds (default), or
//! bump exact/catalog specs with `--latest`, updating manifests and `scpm-lock.yaml` safely.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::filter;
use crate::graph::Graph;
use crate::install::{self, InstallOptions, Reselect};
use crate::journal::Writer;
use crate::lockfile::Lockfile;
use crate::semver::{MavenVersion, Range};
use crate::version::VersionSpec;
use crate::workspace::{self, Workspace};

use super::metadata::fetch_versions_batch;
use super::outdated::{current_version_of, pick_latest_for};
use super::yaml_edit;
use super::{
    DepScope, DepsError, artifact_name_for, module_manifest_path, rel_display, selector_matches_coord,
    settings_file_path,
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

/// Finds which YAML dependency section(s) in `module_text` declare `coord`.
fn declared_sections(module_text: &str, coord: &str) -> Vec<DepScope> {
    let Ok(raw) = serde_yaml_ng::from_str::<serde_yaml_ng::Value>(module_text) else {
        return Vec::new();
    };
    let Some(root) = raw.as_mapping() else {
        return Vec::new();
    };
    DepScope::ALL
        .into_iter()
        .filter(|s| {
            root.get(s.yaml_key()).and_then(serde_yaml_ng::Value::as_mapping).is_some_and(|m| m.contains_key(coord))
        })
        .collect()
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

    // Collect matching dependencies across selected variants.
    struct Candidate {
        coord_str: String,
        org: String,
        artifact: String,
        raw_spec: String,
        effective: VersionSpec,
        current: String,
        module_name: String,
        variant_id: String,
    }

    let mut candidates: Vec<Candidate> = Vec::new();
    let mut query_pairs: Vec<(String, String)> = Vec::new();
    let mut matched_coords: BTreeSet<String> = BTreeSet::new();

    for m in &ws.modules {
        for v in m.variants.iter().filter(|v| selected.contains(&v.id)) {
            for dep in v.dependencies.iter().chain(&v.compiler_plugins).chain(&v.boms) {
                let artifact = artifact_name_for(v, &dep.coord);
                let matches_sel = opts.selectors.is_empty()
                    || opts.selectors.iter().any(|s| selector_matches_coord(s, &dep.coord, &artifact));
                if !matches_sel {
                    continue;
                }
                let Some(current) = current_version_of(lock.as_ref(), v, dep) else {
                    continue;
                };
                if !opts.latest && !matches!(dep.version, VersionSpec::Range { .. }) {
                    continue;
                }
                let pair = (dep.coord.org.clone(), artifact.clone());
                if !query_pairs.contains(&pair) {
                    query_pairs.push(pair);
                }
                matched_coords.insert(dep.coord.to_string());
                candidates.push(Candidate {
                    coord_str: dep.coord.to_string(),
                    org: dep.coord.org.clone(),
                    artifact,
                    raw_spec: dep.spec.clone(),
                    effective: dep.version.clone(),
                    current,
                    module_name: m.name.clone(),
                    variant_id: v.id.clone(),
                });
            }
        }
    }

    if !opts.selectors.is_empty() && candidates.is_empty() && opts.latest {
        return Err(DepsError::Usage(format!("no declared dependencies matched: {}", opts.selectors.join(", "))));
    }

    let fetched = fetch_versions_batch(&query_pairs, &repos, machine).map_err(DepsError::Command)?;

    // Plan updates and optional manifest edits (for `--latest`).
    let mut file_texts: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut modified_paths: BTreeSet<PathBuf> = BTreeSet::new();
    let mut updates_map: BTreeMap<(String, String, String, String), DepUpdate> = BTreeMap::new();
    let mut reselect_coords: BTreeSet<String> = BTreeSet::new();

    let load_file = |map: &mut BTreeMap<PathBuf, String>, path: &Path| -> Result<String, DepsError> {
        if let Some(t) = map.get(path) {
            return Ok(t.clone());
        }
        let text =
            fs::read_to_string(path).map_err(|e| DepsError::Command(format!("cannot read {}: {e}", path.display())))?;
        map.insert(path.to_path_buf(), text.clone());
        Ok(text)
    };

    for cand in &candidates {
        let available = match fetched.get(&(cand.org.clone(), cand.artifact.clone())) {
            Some(Ok(v)) => v.as_slice(),
            Some(Err(e)) => {
                warnings.push(format!("{}:{}: {e}", cand.org, cand.artifact));
                continue;
            }
            None => continue,
        };
        if available.is_empty() {
            continue;
        }
        let target_ver = if opts.latest {
            pick_latest_for(available, &cand.current, false)
        } else if let VersionSpec::Range { ref range } = cand.effective {
            Range::parse(range).ok().and_then(|r| r.select(available.iter().map(String::as_str))).map(str::to_string)
        } else {
            None
        };
        let Some(new_ver) = target_ver else { continue };
        if MavenVersion::parse(&new_ver) <= MavenVersion::parse(&cand.current) {
            continue;
        }

        let eff_from = cand.effective.to_string();
        let (eff_to, location) = if opts.latest {
            let next_spec = bumped_spec(&eff_from, &new_ver);
            match VersionSpec::parse(&cand.raw_spec) {
                VersionSpec::Catalog { catalog } => {
                    let settings_path = settings_file_path(&ws);
                    let cur_text = load_file(&mut file_texts, &settings_path)?;
                    let edited = match &catalog {
                        None => yaml_edit::upsert_map_entry(&cur_text, "catalog", &cand.coord_str, &next_spec)?,
                        Some(name) => yaml_edit::upsert_nested_map_entry(
                            &cur_text,
                            "catalogs",
                            name,
                            &cand.coord_str,
                            &next_spec,
                        )?,
                    };
                    if edited != cur_text {
                        file_texts.insert(settings_path.clone(), edited);
                        modified_paths.insert(settings_path.clone());
                    }
                    let loc = match catalog {
                        None => format!("{} (catalog)", rel_display(&ws.root, &settings_path)),
                        Some(name) => format!("{} (catalogs.{name})", rel_display(&ws.root, &settings_path)),
                    };
                    (next_spec, loc)
                }
                _ => {
                    let module = ws.module(&cand.module_name).expect("module exists");
                    let mod_path = module_manifest_path(&ws, module);
                    let mut cur_text = load_file(&mut file_texts, &mod_path)?;
                    let sections = declared_sections(&cur_text, &cand.coord_str);
                    for s in sections {
                        let edited = yaml_edit::upsert_map_entry(&cur_text, s.yaml_key(), &cand.coord_str, &next_spec)?;
                        if edited != cur_text {
                            cur_text = edited;
                            modified_paths.insert(mod_path.clone());
                        }
                    }
                    file_texts.insert(mod_path.clone(), cur_text);
                    (next_spec, rel_display(&ws.root, &mod_path))
                }
            }
        } else {
            reselect_coords.insert(cand.coord_str.clone());
            let loc = match VersionSpec::parse(&cand.raw_spec) {
                VersionSpec::Catalog { catalog: None } => "catalog (lock)".to_string(),
                VersionSpec::Catalog { catalog: Some(c) } => format!("catalog:{c} (lock)"),
                _ => format!("{} (lock)", cand.module_name),
            };
            (eff_from.clone(), loc)
        };

        let key = (cand.coord_str.clone(), cand.current.clone(), new_ver.clone(), location.clone());
        let entry = updates_map.entry(key).or_insert_with(|| DepUpdate {
            coord: cand.coord_str.clone(),
            from: cand.current.clone(),
            to: new_ver.clone(),
            spec_from: eff_from,
            spec_to: eff_to,
            location,
            variants: Vec::new(),
        });
        if !entry.variants.contains(&cand.variant_id) {
            entry.variants.push(cand.variant_id.clone());
        }
    }

    let updates: Vec<DepUpdate> = updates_map.into_values().collect();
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

    let mut journal = Writer::default();
    for path in &modified_paths {
        if let Some(new_text) = file_texts.get(path)
            && let Err(e) = journal.replace(path, new_text)
        {
            journal.undo();
            return Err(e.into());
        }
    }

    let (active_ws, active_graph) = if modified_paths.is_empty() {
        (ws, graph)
    } else {
        match workspace::load(&ws.root).and_then(|w| Graph::build(&w).map(|g| (w, g))) {
            Ok(pair) => pair,
            Err(diags) => {
                journal.undo();
                return Err(DepsError::Config(diags));
            }
        }
    };

    let reselect = if reselect_coords.is_empty() {
        Reselect::None
    } else {
        let variants_opt = if opts.filters.is_empty() { None } else { Some(selected) };
        Reselect::Matching { variants: variants_opt, coords: Some(reselect_coords) }
    };

    let install_summary = match install::install(
        &active_ws,
        &active_graph,
        InstallOptions { frozen: false, reselect, ..Default::default() },
    ) {
        Ok(s) => s,
        Err(e) => {
            journal.undo();
            return Err(DepsError::Install(e));
        }
    };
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
