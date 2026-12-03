//! `scpm remove <coord> ...`: comment-preserving dependency removal with optional catalog
//! cleanup and rollback-safe re-locking.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use serde::Serialize;
use serde_yaml_ng::Value;

use crate::config::{GeneratorTool, ModuleFile};
use crate::diag::closest;
use crate::graph::Graph;
use crate::install::{InstallOptions, InstallSummary};
use crate::version::VersionSpec;
use crate::workspace::{self, Workspace};

use super::yaml_edit;
use super::{
    DepScope, DepsError, StagedFile, acquire_manifest_lock, commit_manifests_and_install, extract_dep_spec_str,
    module_manifest_path, rel_display, resolve_target_module, settings_file_path,
};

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
            let spec = extract_dep_spec_str(v).unwrap_or_default();
            Some((key, spec))
        })
        .collect()
}

fn spec_matches_catalog(spec: &str, catalog_name: Option<&str>) -> bool {
    match VersionSpec::parse(spec) {
        VersionSpec::Catalog { catalog } => catalog.as_deref() == catalog_name,
        _ => false,
    }
}

/// Splits a compact generator tool spec (`org:name:version`, `org::name:catalog:foo`, etc.) into
/// `(coord, version_spec)`.
fn split_compact_tool_spec(spec: &str) -> Option<(&str, &str)> {
    let first_colon = spec.find(':')?;
    if first_colon == 0 {
        return None;
    }
    let sep_len = spec[first_colon..].bytes().take_while(|&b| b == b':').count();
    if !(1..=3).contains(&sep_len) {
        return None;
    }
    let rest = &spec[first_colon + sep_len..];
    let ver_colon = rest.find(':')?;
    if ver_colon == 0 {
        return None;
    }
    let coord = &spec[..first_colon + sep_len + ver_colon];
    let version = &rest[ver_colon + 1..];
    (!version.is_empty()).then_some((coord, version))
}

fn mapping_references_catalog(map: &serde_yaml_ng::Mapping, coord: &str, catalog_name: Option<&str>) -> bool {
    for section in DepScope::ALL.iter().map(|s| s.yaml_key()).chain(std::iter::once("boms")) {
        if let Some(entries) = map.get(section).and_then(Value::as_mapping)
            && let Some(val) = entries.get(coord)
            && extract_dep_spec_str(val).is_some_and(|spec| spec_matches_catalog(&spec, catalog_name))
        {
            return true;
        }
    }
    if let Some(gens) = map.get("generators").and_then(Value::as_mapping) {
        for gen_val in gens.values() {
            let Some(tool_val) = gen_val.as_mapping().and_then(|g| g.get("tool")) else {
                continue;
            };
            match tool_val {
                Value::String(s) => {
                    if let Some((c, v)) = split_compact_tool_spec(s)
                        && c == coord
                        && spec_matches_catalog(v, catalog_name)
                    {
                        return true;
                    }
                }
                Value::Mapping(tm) => {
                    let c = tm.get("coord").and_then(Value::as_str);
                    let v = tm.get("version").and_then(extract_dep_spec_str);
                    if c == Some(coord) && v.as_deref().is_some_and(|s| spec_matches_catalog(s, catalog_name)) {
                        return true;
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(variants) = map.get("variants").and_then(Value::as_mapping) {
        for v_val in variants.values() {
            if let Some(vm) = v_val.as_mapping()
                && mapping_references_catalog(vm, coord, catalog_name)
            {
                return true;
            }
        }
    }
    false
}

fn module_file_references_catalog(mf: &ModuleFile, coord: &str, catalog_name: Option<&str>) -> bool {
    let dep_maps = [
        &mf.dependencies,
        &mf.test_dependencies,
        &mf.provided_dependencies,
        &mf.runtime_dependencies,
        &mf.compiler_plugins,
    ];
    for map in dep_maps {
        if let Some(spec) = map.get(coord)
            && spec_matches_catalog(&spec.version().0, catalog_name)
        {
            return true;
        }
    }
    if let Some(ver) = mf.boms.get(coord)
        && spec_matches_catalog(&ver.0, catalog_name)
    {
        return true;
    }
    for gen_def in mf.generators.values() {
        let Some(tool) = &gen_def.tool else { continue };
        match tool {
            GeneratorTool::Compact(s) => {
                if let Some((c, v)) = split_compact_tool_spec(s)
                    && c == coord
                    && spec_matches_catalog(v, catalog_name)
                {
                    return true;
                }
            }
            GeneratorTool::Detailed(d) => {
                if d.coord == coord && spec_matches_catalog(&d.version.0, catalog_name) {
                    return true;
                }
            }
        }
    }
    for v_override in mf.variants.values() {
        if module_file_references_catalog(v_override, coord, catalog_name) {
            return true;
        }
    }
    false
}

/// Checks whether ANY consumer in the workspace — across all scopes, BOMs, generator tools,
/// workspace presets, variant overrides, and every module (including the edited module) — still
/// references `coord` from `catalog_name` (`None` = default catalog). Both dry-run and apply use
/// this exact check.
fn catalog_still_referenced(
    ws: &Workspace,
    skip_module: &str,
    edited_module_text: &str,
    coord: &str,
    catalog_name: Option<&str>,
) -> bool {
    // 1. Check the edited module's staged YAML (all scopes, BOMs, generator tools, variant overrides).
    if let Ok(raw) = serde_yaml_ng::from_str::<Value>(edited_module_text)
        && let Some(map) = raw.as_mapping()
        && mapping_references_catalog(map, coord, catalog_name)
    {
        return true;
    }
    // 2. Check workspace-level BOMs and presets (which modules may extend, including the edited module).
    if ws.config.boms.get(coord).is_some_and(|v| spec_matches_catalog(&v.0, catalog_name)) {
        return true;
    }
    for preset in ws.config.presets.values() {
        if module_file_references_catalog(preset, coord, catalog_name) {
            return true;
        }
    }
    if coord == "scala" && ws.config.toolchain.scala.as_ref().is_some_and(|v| spec_matches_catalog(&v.0, catalog_name))
    {
        return true;
    }
    // 3. Check all other modules in the workspace (dependencies, plugins, BOMs, and generator tools).
    for m in &ws.modules {
        if m.name == skip_module {
            continue;
        }
        for v in &m.variants {
            let gen_deps = v.generators.values().filter_map(|g| g.tool.as_ref()).map(|t| &t.dependency);
            for dep in v.dependencies.iter().chain(&v.compiler_plugins).chain(&v.boms).chain(gen_deps) {
                if dep.coord.to_string() == coord && spec_matches_catalog(&dep.spec, catalog_name) {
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
    let initial_ws = workspace::load(start)?;
    let manifest_lock = (!opts.dry_run).then(|| acquire_manifest_lock(&initial_ws.root)).transpose()?;
    let ws = if manifest_lock.is_some() { workspace::load(&initial_ws.root)? } else { initial_ws };
    let _graph = Graph::build(&ws)?;
    let module = resolve_target_module(&ws, start, opts.module.as_deref())?;
    let mut warnings = ws.warnings.clone();

    let module_path = module_manifest_path(&ws, module);
    let settings_path = settings_file_path(&ws);
    let same_file = module_path == settings_path;

    let module_orig = fs::read_to_string(&module_path)
        .map_err(|e| DepsError::Command(format!("cannot read {}: {e}", module_path.display())))?;
    let mut module_text = module_orig.clone();
    let settings_orig = if !same_file && opts.prune_catalog {
        Some(
            fs::read_to_string(&settings_path)
                .map_err(|e| DepsError::Command(format!("cannot read {}: {e}", settings_path.display())))?,
        )
    } else {
        None
    };
    let mut settings_text = settings_orig.clone();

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
                    let key = (coord.to_string(), catalog);
                    if !maybe_prune.contains(&key) {
                        maybe_prune.push(key);
                    }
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
                    let label = cat_name.clone().unwrap_or_else(|| "default".to_string());
                    for r in &mut removed {
                        if r.coord == coord
                            && let VersionSpec::Catalog { catalog } = VersionSpec::parse(&r.previous_spec)
                            && catalog == cat_name
                        {
                            r.pruned_catalog = Some(label.clone());
                        }
                    }
                }
            }
        }
    }

    let mut files_modified = Vec::new();
    let mut staged = Vec::new();
    if settings_changed && let (Some(orig), Some(st)) = (settings_orig, settings_text) {
        files_modified.push(rel_display(&ws.root, &settings_path));
        staged.push(StagedFile { path: settings_path, original: orig.into_bytes(), updated: st });
    }
    if module_changed {
        files_modified.push(rel_display(&ws.root, &module_path));
        staged.push(StagedFile { path: module_path, original: module_orig.into_bytes(), updated: module_text });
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

    let manifest_lock = manifest_lock.as_ref().expect("manifest lock acquired for non-dry-run");
    let install_opts = (!opts.no_lock).then(|| InstallOptions { frozen: false, ..Default::default() });
    let (install_summary, _) = commit_manifests_and_install(&ws.root, manifest_lock, &staged, install_opts)?;
    if let Some(ref summary) = install_summary {
        warnings.extend(summary.warnings.iter().cloned());
    }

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
