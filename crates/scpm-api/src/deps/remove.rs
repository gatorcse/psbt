use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde::Serialize;

use scpm_model::config::ModuleFile;
use scpm_model::coord::Coord;
use scpm_model::diag::rel_slash_path;
use scpm_model::graph::Graph;
use scpm_model::version::VersionSpec;
use scpm_model::workspace::{self, DeclarationOwner, Workspace};
use scpm_model::yaml_edit;
use scpm_resolve::install::InstallSummary;

use super::{DepScope, DepsError, EditLocation, EditPlan, select_edit_targets};

#[derive(Debug, Clone, Default)]
pub struct RemoveOptions {
    pub dependencies: Vec<String>,
    pub filter: Vec<String>,
    pub scope: Option<DepScope>,
    pub variant: Option<String>,
    pub prune_catalog: bool,
    pub no_install: bool,
    pub dry_run: bool,
    pub cancel: Option<Arc<AtomicBool>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveChange {
    pub file: String,
    #[serde(flatten)]
    pub location: EditLocation,
    pub scope: String,
    pub coord: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoveReport {
    pub ok: bool,
    pub dry_run: bool,
    pub changes: Vec<RemoveChange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install: Option<InstallSummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Remove matching local declarations, optionally pruning unused catalog entries.
pub fn remove(start: &Path, opts: &RemoveOptions) -> Result<RemoveReport, DepsError> {
    if opts.dependencies.is_empty() {
        return Err(DepsError::Usage("specify at least one dependency to remove".into()));
    }
    let (ws, mut plan) = EditPlan::load(start)?;
    let graph = Graph::build(&ws)?;
    let targets = select_edit_targets(&ws, &graph, start, &opts.filter, opts.variant.as_deref())?;
    let scopes: Vec<DepScope> = match opts.scope {
        Some(s) => vec![s],
        None => DepScope::ALL.to_vec(),
    };

    let mut changes = Vec::new();

    for dep_name in &opts.dependencies {
        let mut removed_any = false;
        for target in &targets {
            let path = ws.root.join(workspace::module_file(target.module));
            let mut text = plan.text(&path)?.to_owned();
            let parsed_mod = ws.parse_module_declarations(&path, &text)?;
            let mut removed_here = false;
            for &sc in &scopes {
                let yaml_path = target.path(sc);
                // Check exact match or fallback `org:name` matching `org::name`.
                let matched_keys = matching_dep_keys(&parsed_mod, target.selector, sc, dep_name)?;
                for key in matched_keys {
                    if let Some(next) = yaml_edit::remove_entry(&text, &yaml_path, &key)? {
                        text = next;
                        removed_here = true;
                        removed_any = true;
                        changes.push(RemoveChange {
                            file: rel_slash_path(&ws.root, &path),
                            location: target.location(),
                            scope: sc.key().to_string(),
                            coord: key,
                        });
                    }
                }
            }
            if removed_here {
                plan.set(&path, text)?;
            }
        }
        if !removed_any {
            if let Some(bundle) = targets.iter().flat_map(|t| &t.variants).flat_map(|v| &v.dependencies).find_map(|d| {
                let name = d.bundle()?;
                (scopes.iter().any(|sc| sc.key() == d.declaration.scope) && super::matches_dep(&d.coord, dep_name))
                    .then_some(name)
            }) {
                return Err(DepsError::Usage(format!(
                    "`{dep_name}` comes from workspace bundle `{bundle}` in {}; remove the bundle selection or edit the shared bundle",
                    ws.setting_file(&format!("bundles.{bundle}"))
                )));
            }
            let preset = targets
                .iter()
                .flat_map(|t| &t.variants)
                .flat_map(|v| v.dependencies.iter().chain(&v.compiler_plugins))
                .find(|d| {
                    matches!(d.declaration.owner, DeclarationOwner::Preset(_))
                        && scopes.iter().any(|sc| sc.key() == d.declaration.scope)
                        && super::matches_dep(&d.coord, dep_name)
                });
            let hint = preset.map_or_else(String::new, |d| {
                format!(
                    " (inherited from a preset in {} at `{}`)",
                    scpm_model::diag::slash_path(&d.declaration.file),
                    d.declaration.path().join(".")
                )
            });
            return Err(DepsError::Usage(format!("`{dep_name}` is not declared in the selected module(s){hint}")));
        }
    }

    if opts.prune_catalog {
        prune_unused_catalog_entries(&ws, &mut plan, &mut changes)?;
    }

    if opts.dry_run {
        return Ok(RemoveReport { ok: true, dry_run: true, changes, install: None, warnings: ws.warnings });
    }
    let committed = plan.commit(&ws, opts.no_install, opts.cancel.as_deref())?;
    Ok(RemoveReport { ok: true, dry_run: false, changes, install: committed.install, warnings: committed.warnings })
}

fn matching_dep_keys(
    m: &ModuleFile,
    variant: Option<&str>,
    scope: DepScope,
    query: &str,
) -> Result<Vec<String>, DepsError> {
    let target = match variant {
        Some(sel) => m.variants.get(sel),
        None => Some(m),
    };
    let Some(target) = target else { return Ok(Vec::new()) };
    let keys: Vec<_> = scope.entries(target).iter().filter_map(|(key, spec)| spec.version().map(|_| key)).collect();
    let exact: Vec<String> = keys.iter().filter(|k| ***k == query).map(|k| (*k).clone()).collect();
    if !exact.is_empty() {
        return Ok(exact);
    }
    // Convenience: allow `org:name` to match `org::name` or `org:::name` only when unambiguous.
    if !query.contains("::") && query.contains(':') {
        let matches: Vec<String> = keys
            .iter()
            .filter(|k| Coord::parse(k).is_ok_and(|c| format!("{}:{}", c.org, c.name) == query))
            .map(|k| (*k).clone())
            .collect();
        if matches.len() > 1 {
            return Err(DepsError::Usage(format!(
                "`{query}` matches multiple declarations ({}); specify the full coordinate",
                matches.join(", ")
            )));
        }
        return Ok(matches);
    }
    Ok(Vec::new())
}

fn prune_unused_catalog_entries(
    ws: &Workspace,
    plan: &mut EditPlan,
    changes: &mut Vec<RemoveChange>,
) -> Result<(), DepsError> {
    // Check referenced catalog entries after removing from manifests.
    let mut used_default = BTreeSet::new();
    let mut used_named: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let collect_from_module =
        |mf: &ModuleFile, used_default: &mut BTreeSet<String>, used_named: &mut BTreeMap<String, BTreeSet<String>>| {
            for (coord, ver_str) in mf
                .dependencies
                .iter()
                .chain(&mf.provided_dependencies)
                .chain(&mf.runtime_dependencies)
                .chain(&mf.test_dependencies)
                .chain(&mf.compiler_plugins)
                .filter_map(|(k, v)| Some((k, v.version()?)))
                .chain(mf.boms.iter())
            {
                if let Ok(VersionSpec::Catalog { catalog }) = VersionSpec::parse(ver_str.as_str()) {
                    match catalog {
                        None => {
                            used_default.insert(coord.clone());
                        }
                        Some(name) => {
                            used_named.entry(name).or_default().insert(coord.clone());
                        }
                    }
                }
            }
            for gen_def in mf.generators.values() {
                if let Some(tool) = &gen_def.tool
                    && let Some(raw_coord) = tool.coord.as_deref()
                {
                    let Ok((coord_str, embedded_ver)) = workspace::split_tool_coord(raw_coord) else { continue };
                    let ver_str = tool.version.as_ref().map(|v| v.as_str()).or(embedded_ver);
                    if let Some(ver_str) = ver_str
                        && let Ok(VersionSpec::Catalog { catalog }) = VersionSpec::parse(ver_str)
                    {
                        match catalog {
                            None => {
                                used_default.insert(coord_str.to_string());
                            }
                            Some(name) => {
                                used_named.entry(name).or_default().insert(coord_str.to_string());
                            }
                        }
                    }
                }
            }
        };
    for m in &ws.modules {
        let p = ws.root.join(workspace::module_file(m));
        let text = plan.text(&p)?;
        let mf = ws.parse_module_declarations(&p, text)?;
        collect_from_module(&mf, &mut used_default, &mut used_named);
        for v in mf.variants.values() {
            collect_from_module(v, &mut used_default, &mut used_named);
        }
    }
    for preset in ws.config.presets.values() {
        collect_from_module(preset, &mut used_default, &mut used_named);
        for v in preset.variants.values() {
            collect_from_module(v, &mut used_default, &mut used_named);
        }
    }
    // Bundle definitions remain valid even when no module currently selects them.
    let members = ws.config.bundles.values().flat_map(|bundle| bundle.members());
    for (coord, ver_str) in ws.config.boms.iter().map(|(k, v)| (k.as_str(), v.as_str())).chain(members) {
        if let Ok(VersionSpec::Catalog { catalog }) = VersionSpec::parse(ver_str) {
            match catalog {
                None => {
                    used_default.insert(coord.to_owned());
                }
                Some(name) => {
                    used_named.entry(name).or_default().insert(coord.to_owned());
                }
            }
        }
    }
    let catalogs = std::iter::once(("default", &ws.config.catalog, Some(&used_default)))
        .chain(ws.config.catalogs.iter().map(|(name, entries)| (name.as_str(), entries, used_named.get(name))));
    for (name, entries, used) in catalogs {
        let scope = super::catalog_key(name);
        let file = ws.setting_file(&scope);
        let settings_path = ws.root.join(file);
        let path: &[&str] = if name == "default" { &["catalog"] } else { &["catalogs", name] };
        for key in entries.keys() {
            if key == "scala" || used.is_some_and(|u| u.contains(key)) {
                continue;
            }
            let text = plan.text(&settings_path)?;
            let next = if ws.config.delegated_file(&scope).is_some() {
                yaml_edit::remove_entry_keep_map(text, path, key)?
            } else {
                yaml_edit::remove_entry(text, path, key)?
            };
            if let Some(next) = next {
                plan.set(&settings_path, next)?;
                changes.push(RemoveChange {
                    file: file.to_owned(),
                    location: EditLocation::default(),
                    scope: scope.clone(),
                    coord: key.clone(),
                });
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn prune_aborts_if_a_module_becomes_invalid_or_unreadable_after_load() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("scpm-workspace.yaml");
        let manifest = dir.path().join("app").join("scpm.yaml");
        let original = "modules: [app]\ncatalog:\n  org.fix:live: 1.0.0\n";
        fs::create_dir(dir.path().join("app")).unwrap();
        fs::write(&settings, original).unwrap();
        fs::write(&manifest, "scala: none\ndependencies:\n  org.fix:live: catalog\n").unwrap();
        let (ws, mut plan) = EditPlan::load(dir.path()).unwrap();
        let mut changes = Vec::new();
        // Parsing pending edits must still propagate a file-anchored configuration error.
        let path = ws.root.join("app").join("scpm.yaml");
        plan.set(&path, "dependencies: [".into()).unwrap();
        let err = prune_unused_catalog_entries(&ws, &mut plan, &mut changes).unwrap_err();
        let DepsError::Config(diags) = err else { panic!("{err}") };
        assert_eq!(diags.0[0].file, Some(Path::new("app").join("scpm.yaml")));
        assert!(changes.is_empty());

        // A module disappearing after planning invalidates the whole edit before writes.
        let (ws, mut plan) = EditPlan::load(dir.path()).unwrap();
        prune_unused_catalog_entries(&ws, &mut plan, &mut changes).unwrap();
        assert!(changes.is_empty());
        fs::remove_file(&manifest).unwrap();
        let err = plan.commit(&ws, true, None).err().unwrap();
        assert!(err.to_string().contains("scpm.yaml"), "{err}");
        assert_eq!(fs::read_to_string(settings).unwrap(), original);
    }
}
