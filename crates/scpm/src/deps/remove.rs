//! `scpm remove <coord> ...`: comment-preserving dependency removal with optional catalog
//! cleanup and rollback-safe re-locking.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use serde::Serialize;
use serde_yaml_ng::Value;

use crate::diag::closest;
use crate::graph::Graph;
use crate::install::{self, InstallOptions, InstallSummary};
use crate::journal::Writer;
use crate::version::VersionSpec;
use crate::workspace::{self, Workspace};

use super::yaml_edit;
use super::{DepScope, DepsError, module_manifest_path, rel_display, resolve_target_module, settings_file_path};

#[derive(Debug, Clone, Default)]
pub struct RemoveOptions {
    /// Coordinates (or workspace module names) to remove.
    pub coords: Vec<String>,
    /// Target module name (inferred from cwd or single-module workspace if `None`).
    pub module: Option<String>,
    /// Optional scope restriction; if `None`, removes from every dependency section where present.
    pub scope: Option<DepScope>,
    /// Remove unreferenced entries from workspace `catalog:` / `catalogs.<name>:` too.
    pub prune_catalog: bool,
    /// Preview removals without modifying files or locking.
    pub dry_run: bool,
    /// Edit manifests without running `scpm install`.
    pub no_lock: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemovedDep {
    pub coord: String,
    pub scope: DepScope,
    pub previous_spec: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pruned_catalog: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveReport {
    pub module: String,
    pub dry_run: bool,
    pub locked: bool,
    pub removed: Vec<RemovedDep>,
    pub files_modified: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install: Option<InstallSummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

fn read_section_entries(text: &str, section: &str) -> Vec<(String, String)> {
    let Ok(raw) = serde_yaml_ng::from_str::<Value>(text) else {
        return Vec::new();
    };
    let Some(map) = raw.as_mapping().and_then(|m| m.get(section)).and_then(Value::as_mapping) else {
        return Vec::new();
    };
    map.iter()
        .filter_map(|(k, v)| {
            let key = k.as_str()?.to_string();
            let spec = match v {
                Value::String(s) => s.clone(),
                Value::Mapping(dm) => dm.get("version").and_then(Value::as_str).unwrap_or("").to_string(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            };
            Some((key, spec))
        })
        .collect()
}

/// Checks if any module in `ws` (other than `skip_module`, whose edited text is checked
/// separately) still references `coord` from `catalog_name` (`None` = default catalog).
fn catalog_still_referenced(
    ws: &Workspace,
    skip_module: &str,
    edited_module_text: &str,
    coord: &str,
    catalog_name: Option<&str>,
) -> bool {
    let matches_ref = |spec: &str| match VersionSpec::parse(spec) {
        VersionSpec::Catalog { catalog } => catalog.as_deref() == catalog_name,
        _ => false,
    };
    // Check remaining sections of the edited module first.
    for scope in DepScope::ALL {
        for (k, spec) in read_section_entries(edited_module_text, scope.yaml_key()) {
            if k == coord && matches_ref(&spec) {
                return true;
            }
        }
    }
    // Check all other modules in the workspace.
    for m in &ws.modules {
        if m.name == skip_module {
            continue;
        }
        for v in &m.variants {
            for dep in v.dependencies.iter().chain(&v.compiler_plugins).chain(&v.boms) {
                if dep.coord.to_string() == coord && matches_ref(&dep.spec) {
                    return true;
                }
            }
        }
    }
    false
}

pub fn remove(start: &Path, opts: &RemoveOptions) -> Result<RemoveReport, DepsError> {
    if opts.coords.is_empty() {
        return Err(DepsError::Usage("specify at least one dependency to remove".into()));
    }
    let ws = workspace::load(start)?;
    let _graph = Graph::build(&ws)?;
    let module = resolve_target_module(&ws, start, opts.module.as_deref())?;
    let mut warnings = ws.warnings.clone();

    let module_path = module_manifest_path(&ws, module);
    let settings_path = settings_file_path(&ws);
    let same_file = module_path == settings_path;

    let mut module_text = fs::read_to_string(&module_path)
        .map_err(|e| DepsError::Command(format!("cannot read {}: {e}", module_path.display())))?;
    let mut settings_text = if !same_file && opts.prune_catalog {
        Some(
            fs::read_to_string(&settings_path)
                .map_err(|e| DepsError::Command(format!("cannot read {}: {e}", settings_path.display())))?,
        )
    } else {
        None
    };

    let search_scopes: Vec<DepScope> = match opts.scope {
        Some(s) => vec![s],
        None => DepScope::ALL.to_vec(),
    };

    let mut removed: Vec<RemovedDep> = Vec::new();
    let mut module_changed = false;
    let mut settings_changed = false;
    let mut maybe_prune: Vec<(String, Option<String>)> = Vec::new();

    for raw_coord in &opts.coords {
        let coord = raw_coord.trim();
        if coord.is_empty() {
            return Err(DepsError::Usage("dependency coordinate must not be empty".into()));
        }
        let mut found_any = false;
        for &scope in &search_scopes {
            let section = scope.yaml_key();
            let entries = read_section_entries(&module_text, section);
            if let Some((_, prev_spec)) = entries.iter().find(|(k, _)| k == coord)
                && let Some(edited) = yaml_edit::remove_map_entry(&module_text, section, coord)?
            {
                module_text = edited;
                module_changed = true;
                found_any = true;
                if opts.prune_catalog
                    && let VersionSpec::Catalog { catalog } = VersionSpec::parse(prev_spec)
                {
                    maybe_prune.push((coord.to_string(), catalog));
                }
                removed.push(RemovedDep {
                    coord: coord.to_string(),
                    scope,
                    previous_spec: prev_spec.clone(),
                    pruned_catalog: None,
                });
            }
        }
        if !found_any {
            let declared: BTreeSet<String> = search_scopes
                .iter()
                .flat_map(|s| read_section_entries(&module_text, s.yaml_key()))
                .map(|(k, _)| k)
                .collect();
            let names: Vec<&str> = declared.iter().map(String::as_str).collect();
            let help = match closest(coord, names.iter().copied()) {
                Some(b) => format!("\n  help: did you mean `{b}`?"),
                None if names.is_empty() => {
                    format!("\n  help: module `{}` has no declared dependencies there", module.name)
                }
                None => format!("\n  help: declared dependencies: {}", names.join(", ")),
            };
            return Err(DepsError::Usage(format!(
                "dependency `{coord}` is not declared in `{}` ({}){help}",
                module.name,
                rel_display(&ws.root, &module_path)
            )));
        }
    }

    // Optional catalog pruning for entries no longer referenced anywhere in the workspace.
    if opts.prune_catalog {
        for (coord, cat_name) in maybe_prune {
            if !catalog_still_referenced(&ws, &module.name, &module_text, &coord, cat_name.as_deref()) {
                let target =
                    if same_file { &mut module_text } else { settings_text.as_mut().expect("settings_text loaded") };
                let edited = match &cat_name {
                    None => yaml_edit::remove_map_entry(target, "catalog", &coord)?,
                    Some(name) => yaml_edit::remove_nested_map_entry(target, "catalogs", name, &coord)?,
                };
                if let Some(new_text) = edited {
                    *target = new_text;
                    if same_file {
                        module_changed = true;
                    } else {
                        settings_changed = true;
                    }
                    let label = cat_name.unwrap_or_else(|| "default".to_string());
                    for r in &mut removed {
                        if r.coord == coord {
                            r.pruned_catalog = Some(label.clone());
                        }
                    }
                }
            }
        }
    }

    let mut files_modified = Vec::new();
    if settings_changed {
        files_modified.push(rel_display(&ws.root, &settings_path));
    }
    if module_changed {
        files_modified.push(rel_display(&ws.root, &module_path));
    }

    if opts.dry_run {
        return Ok(RemoveReport {
            module: module.name.clone(),
            dry_run: true,
            locked: false,
            removed,
            files_modified,
            install: None,
            warnings,
        });
    }

    let mut journal = Writer::default();
    let write_res: Result<(), DepsError> = (|| {
        if let Some(ref st) = settings_text
            && settings_changed
        {
            journal.replace(&settings_path, st)?;
        }
        if module_changed {
            journal.replace(&module_path, &module_text)?;
        }
        Ok(())
    })();
    if let Err(e) = write_res {
        journal.undo();
        return Err(e);
    }

    let (new_ws, new_graph) = match workspace::load(&ws.root).and_then(|w| Graph::build(&w).map(|g| (w, g))) {
        Ok(pair) => pair,
        Err(diags) => {
            journal.undo();
            return Err(DepsError::Config(diags));
        }
    };

    let install_summary = if opts.no_lock {
        None
    } else {
        match install::install(&new_ws, &new_graph, InstallOptions { frozen: false, ..Default::default() }) {
            Ok(summary) => {
                warnings.extend(summary.warnings.iter().cloned());
                Some(summary)
            }
            Err(e) => {
                journal.undo();
                return Err(DepsError::Install(e));
            }
        }
    };

    Ok(RemoveReport {
        module: module.name.clone(),
        dry_run: false,
        locked: install_summary.is_some(),
        removed,
        files_modified,
        install: install_summary,
        warnings,
    })
}

pub fn render_remove(report: &RemoveReport) -> String {
    let mut out = String::new();
    let verb = if report.dry_run { "Would remove" } else { "Removed" };
    for dep in &report.removed {
        let pruned = match &dep.pruned_catalog {
            Some(c) => format!(" (pruned from {c} catalog)"),
            None => String::new(),
        };
        out.push_str(&format!("{verb} {} from {} ({}){pruned}\n", dep.coord, report.module, dep.scope.yaml_key()));
    }
    if !report.files_modified.is_empty() {
        let label = if report.dry_run { "Would modify" } else { "Modified" };
        out.push_str(&format!("{label}: {}\n", report.files_modified.join(", ")));
    }
    if let Some(ref inst) = report.install
        && inst.lockfile_written
    {
        out.push_str("Updated scpm-lock.yaml\n");
    }
    out
}
