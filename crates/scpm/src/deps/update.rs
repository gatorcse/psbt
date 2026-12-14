use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde::Serialize;

use scpm_fs::cache;
use scpm_model::config::VersionScheme;
use scpm_model::diag::rel_slash_path;
use scpm_model::filter;
use scpm_model::graph::Graph;
use scpm_model::lockfile::Lockfile;
use scpm_model::version::VersionSpec;
use scpm_model::version_scheme;
use scpm_model::workspace::{self, Variant, Workspace};
use scpm_model::yaml_edit;
use scpm_resolve::install::{self, InstallSummary};

use super::{
    DeclTarget, DepGroup, DepsError, ParsedDepArg, ResolverCtx, collect_dep_groups, collect_variant_metadata,
    commit_edits, fetch_common_versions, module_extends_chain, parse_dep_arg, read_file_cached,
    scope_map_has_coord_version, selector_matches_variant, settings_manifest_path,
};

#[derive(Debug, Clone, Default)]
pub struct UpdateOptions {
    pub dependencies: Vec<String>,
    pub filter: Vec<String>,
    pub latest: bool,
    pub pre: bool,
    pub scheme: Option<VersionScheme>,
    pub no_install: bool,
    pub dry_run: bool,
    pub cancel: Option<Arc<AtomicBool>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateChange {
    pub file: String,
    pub source: String,
    pub coord: String,
    pub from: String,
    pub to: String,
    pub version_scheme: VersionScheme,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateReport {
    pub ok: bool,
    pub dry_run: bool,
    pub changes: Vec<UpdateChange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install: Option<InstallSummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(skip)]
    pub(crate) refresh: Option<(Workspace, Lockfile)>,
}

pub fn update(start: &Path, opts: &UpdateOptions) -> Result<UpdateReport, DepsError> {
    let ws = workspace::load(start)?;
    let graph = Graph::build(&ws)?;
    let cwd = start.canonicalize().map_err(|e| DepsError::Usage(format!("cannot access {}: {e}", start.display())))?;
    let selected = filter::select(&ws, &graph, &opts.filter, &cwd)?;

    // Check if explicit pinned versions were passed (e.g. `org.typelevel::cats-core:2.13.0`).
    let mut explicit_pins: BTreeMap<String, String> = BTreeMap::new();
    let mut name_filters: Vec<String> = Vec::new();
    for raw in &opts.dependencies {
        match parse_dep_arg(raw, true)? {
            ParsedDepArg::External { coord, spec: Some(VersionSpec::Exact { version }) } => {
                explicit_pins.insert(coord.to_string(), version.clone());
                name_filters.push(coord.to_string());
            }
            ParsedDepArg::External { coord, spec: Some(other) } => {
                return Err(DepsError::Usage(format!(
                    "cannot update `{coord}` to `{other}`; specify an exact version or omit the version"
                )));
            }
            ParsedDepArg::External { coord, spec: None } => {
                name_filters.push(coord.to_string());
            }
            ParsedDepArg::Workspace { module: m, .. } => {
                return Err(DepsError::Usage(format!(
                    "`{m}` is a workspace module; `scpm update` applies to external dependencies"
                )));
            }
        }
    }

    let groups = collect_dep_groups(&ws, &selected, &name_filters)?;
    if !name_filters.is_empty() && groups.is_empty() {
        return Err(DepsError::Usage(format!(
            "no matching dependencies found in the selected modules ({})",
            name_filters.join(", ")
        )));
    }

    let (repos, machine) = install::repositories(&ws).map_err(DepsError::Install)?;
    let cache = cache::cache_dir();
    let mut warnings = ws.warnings.clone();

    let mut file_bufs: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut changes: Vec<UpdateChange> = Vec::new();

    if !explicit_pins.is_empty() {
        for g in &groups {
            let coord_str = g.coord.to_string();
            let Some(new_ver) = explicit_pins.get(&coord_str) else { continue };
            if new_ver == &g.current {
                continue;
            }
            apply_version_update(
                &ws,
                g,
                new_ver,
                opts.scheme.unwrap_or(VersionScheme::EarlySemver),
                &mut file_bufs,
                &mut changes,
            )?;
        }
    } else {
        let mut versions_cache: HashMap<String, Vec<String>> = HashMap::new();
        let strict_schemes = !opts.latest && opts.scheme.is_none();
        let rctx = ResolverCtx { machine, repos: &repos, cache: &cache, cancel: opts.cancel.as_deref() };
        let res: Result<(), DepsError> = (|| {
            let pom_schemes = if opts.scheme.is_some() {
                HashMap::new()
            } else {
                collect_variant_metadata(&ws, &graph, &selected, &rctx, strict_schemes, &mut warnings)?.pom_schemes
            };
            for g in &groups {
                let available = fetch_common_versions(&rctx, &g.maven_modules, &mut versions_cache)?;
                let pom_scheme = g.maven_modules.iter().find_map(|mm| pom_schemes.get(mm).copied());
                let scheme = opts.scheme.or(pom_scheme).unwrap_or(VersionScheme::EarlySemver);
                let cand = version_scheme::pick_candidates(&available, &g.current, scheme, opts.pre);
                let chosen = if opts.latest { cand.latest } else { cand.compatible };
                if let Some(new_ver) = chosen {
                    apply_version_update(&ws, g, &new_ver, scheme, &mut file_bufs, &mut changes)?;
                }
            }
            Ok(())
        })();
        res?;
    }

    if changes.is_empty() || opts.dry_run {
        return Ok(UpdateReport { ok: true, dry_run: opts.dry_run, changes, install: None, warnings, refresh: None });
    }
    let committed = commit_edits(&ws.root, &file_bufs, opts.no_install, opts.cancel.as_deref())?;
    let mut commit_warnings = committed.warnings;
    for w in warnings {
        if !commit_warnings.contains(&w) {
            commit_warnings.insert(0, w);
        }
    }
    Ok(UpdateReport {
        ok: true,
        dry_run: false,
        changes,
        install: committed.install,
        warnings: commit_warnings,
        refresh: committed.refresh,
    })
}

fn push_unique_update_change(
    changes: &mut Vec<UpdateChange>,
    file: String,
    source: String,
    coord: String,
    from: String,
    to: String,
    version_scheme: VersionScheme,
) {
    if !changes.iter().any(|c| c.file == file && c.source == source && c.coord == coord && c.from == from && c.to == to)
    {
        changes.push(UpdateChange { file, source, coord, from, to, version_scheme });
    }
}

pub(super) fn apply_version_update(
    ws: &Workspace,
    g: &DepGroup,
    new_ver: &str,
    scheme: VersionScheme,
    file_bufs: &mut BTreeMap<PathBuf, String>,
    changes: &mut Vec<UpdateChange>,
) -> Result<(), DepsError> {
    let coord_str = g.coord.to_string();
    let ws_settings_path = settings_manifest_path(ws);
    match &g.target {
        DeclTarget::Catalog(cat_name) => {
            let text = read_file_cached(file_bufs, &ws_settings_path)?;
            let updated = if cat_name == "default" {
                yaml_edit::set_entry(&text, &["catalog"], &coord_str, new_ver)?
            } else {
                yaml_edit::set_entry(&text, &["catalogs", cat_name], &coord_str, new_ver)?
            };
            file_bufs.insert(ws_settings_path.clone(), updated);
            push_unique_update_change(
                changes,
                rel_slash_path(&ws.root, &ws_settings_path),
                g.source_label.clone(),
                coord_str,
                g.current.clone(),
                new_ver.to_string(),
                scheme,
            );
        }
        DeclTarget::WorkspaceBom => {
            let text = read_file_cached(file_bufs, &ws_settings_path)?;
            let updated = yaml_edit::set_entry(&text, &["boms"], &coord_str, new_ver)?;
            file_bufs.insert(ws_settings_path.clone(), updated);
            push_unique_update_change(
                changes,
                rel_slash_path(&ws.root, &ws_settings_path),
                "workspace.boms".into(),
                coord_str,
                g.current.clone(),
                new_ver.to_string(),
                scheme,
            );
        }
        DeclTarget::Module(mod_name) => {
            let Some(m) = ws.module(mod_name) else {
                return Err(DepsError::Command(format!("module `{mod_name}` not found")));
            };
            let mod_path = ws.root.join(workspace::module_file(m));
            let mut mod_text = read_file_cached(file_bufs, &mod_path)?;
            let parsed_mod = ws.parse_module_declarations(&mod_path, &mod_text)?;
            let selected_variants: Vec<&Variant> = g.variants.iter().filter_map(|vid| ws.variant(vid)).collect();

            let mut remaining: Vec<&Variant> = Vec::new();
            let mut updated_mod_selectors: BTreeSet<String> = BTreeSet::new();
            let mut updated_mod_top = false;

            for v in &selected_variants {
                let matching_sels: Vec<String> = parsed_mod
                    .variants
                    .iter()
                    .filter(|(sel, vm)| {
                        selector_matches_variant(sel, v)
                            && scope_map_has_coord_version(vm, &g.scope, &coord_str, &g.current)
                    })
                    .map(|(sel, _)| sel.clone())
                    .collect();
                if !matching_sels.is_empty() {
                    updated_mod_selectors.extend(matching_sels);
                } else {
                    remaining.push(*v);
                }
            }
            for sel in &updated_mod_selectors {
                mod_text = yaml_edit::set_entry(&mod_text, &["variants", sel, &g.scope], &coord_str, new_ver)?;
            }
            if !remaining.is_empty() && scope_map_has_coord_version(&parsed_mod, &g.scope, &coord_str, &g.current) {
                mod_text = yaml_edit::set_entry(&mod_text, &[&g.scope], &coord_str, new_ver)?;
                updated_mod_top = true;
                remaining.clear();
            }
            if !updated_mod_selectors.is_empty() || updated_mod_top {
                file_bufs.insert(mod_path.clone(), mod_text);
                push_unique_update_change(
                    changes,
                    rel_slash_path(&ws.root, &mod_path),
                    mod_name.clone(),
                    coord_str.clone(),
                    g.current.clone(),
                    new_ver.to_string(),
                    scheme,
                );
            }
            if remaining.is_empty() {
                return Ok(());
            }

            // Remaining variants inherit from a preset in this module's `extends` closure.
            let chain = module_extends_chain(ws, &parsed_mod.extends);
            let mut ws_text = read_file_cached(file_bufs, &ws_settings_path)?;
            let mut preset_updated = false;
            for v in remaining {
                for pname in chain.iter().rev() {
                    let Some(preset) = ws.config.presets.get(pname) else { continue };
                    let matching_sels: Vec<String> = preset
                        .variants
                        .iter()
                        .filter(|(sel, vm)| {
                            selector_matches_variant(sel, v)
                                && scope_map_has_coord_version(vm, &g.scope, &coord_str, &g.current)
                        })
                        .map(|(sel, _)| sel.clone())
                        .collect();
                    if !matching_sels.is_empty() {
                        for sel in matching_sels {
                            ws_text = yaml_edit::set_entry(
                                &ws_text,
                                &["presets", pname, "variants", &sel, &g.scope],
                                &coord_str,
                                new_ver,
                            )?;
                            preset_updated = true;
                        }
                        break;
                    }
                    if scope_map_has_coord_version(preset, &g.scope, &coord_str, &g.current) {
                        ws_text = yaml_edit::set_entry(&ws_text, &["presets", pname, &g.scope], &coord_str, new_ver)?;
                        preset_updated = true;
                        break;
                    }
                }
            }
            if preset_updated {
                file_bufs.insert(ws_settings_path.clone(), ws_text);
                push_unique_update_change(
                    changes,
                    rel_slash_path(&ws.root, &ws_settings_path),
                    "presets".into(),
                    coord_str,
                    g.current.clone(),
                    new_ver.to_string(),
                    scheme,
                );
            }
        }
    }
    Ok(())
}
