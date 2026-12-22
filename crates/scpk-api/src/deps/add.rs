use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use serde::Serialize;

use scpk_fs::cache;
use scpk_model::coord::{Coord, CrossKind};
use scpk_model::diag::rel_slash_path;
use scpk_model::graph::Graph;
use scpk_model::semver::MavenVersion;
use scpk_model::version::VersionSpec;
use scpk_model::version_scheme;
use scpk_model::workspace::{self, Workspace};
use scpk_model::yaml_edit;
use scpk_resolve::install::{self, InstallSummary};

use super::{
    DepScope, DepsError, EditLocation, EditPlan, EditTarget, MetadataContext, ParsedDepArg, catalog_key,
    fetch_common_versions, parse_dep_arg, select_edit_targets,
};

#[derive(Debug, Clone, Default)]
pub struct AddOptions {
    pub dependencies: Vec<String>,
    pub filter: Vec<String>,
    pub scope: Option<DepScope>,
    /// `None` = inline/existing, `Some("default")` = default `catalog:`, `Some(name)` = `catalogs.<name>`.
    pub catalog: Option<String>,
    pub variant: Option<String>,
    pub no_install: bool,
    pub dry_run: bool,
    pub cancel: Option<Arc<AtomicBool>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddChange {
    pub file: String,
    #[serde(flatten)]
    pub location: EditLocation,
    pub scope: String,
    pub coord: String,
    pub spec: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_version: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddReport {
    pub ok: bool,
    pub dry_run: bool,
    pub changes: Vec<AddChange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install: Option<InstallSummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Add dependencies to the selected declarations, optionally resolving bare coordinates.
pub fn add(start: &Path, opts: &AddOptions) -> Result<AddReport, DepsError> {
    if opts.dependencies.is_empty() {
        return Err(DepsError::Usage("specify at least one dependency to add".into()));
    }
    let (ws, mut plan) = EditPlan::load(start)?;
    let graph = Graph::build(&ws)?;
    let targets = select_edit_targets(&ws, &graph, start, &opts.filter, opts.variant.as_deref())?;
    let scope = opts.scope.unwrap_or(DepScope::Compile);

    let (repos, machine) = install::repositories(&ws)?;
    let cache = cache::cache_dir();
    let rctx = MetadataContext::new(
        &ws,
        scpk_resolve::resolver::ResolverContext::new(machine, &repos, &cache),
        opts.cancel.as_deref(),
    )?;
    let mut versions_cache: super::Listings = HashMap::new();
    // Pre-parse all arguments and resolve bare versions before touching files.
    let mut parsed_args: Vec<ParsedDepArg> = Vec::with_capacity(opts.dependencies.len());
    let mut catalog_args = HashMap::new();
    for raw in &opts.dependencies {
        let arg = parse_dep_arg(raw, true)?;
        // One catalog key can only have one planned version. A bare coordinate
        // reuses a pin from the same command, regardless of argument order.
        if opts.catalog.is_some()
            && let ParsedDepArg::External { coord, spec } = &arg
        {
            if let Some(other) = spec
                && !matches!(other, VersionSpec::Exact { .. })
            {
                return Err(DepsError::Usage(format!(
                    "cannot use `{other}` with `--catalog`; pass an exact version or omit it"
                )));
            }
            let index = *catalog_args.entry(coord.clone()).or_insert(parsed_args.len());
            if let Some(ParsedDepArg::External { spec: prior, .. }) = parsed_args.get_mut(index) {
                if prior.is_some() && spec.is_some() && prior != spec {
                    return Err(DepsError::Usage(format!("conflicting catalog versions for `{coord}`")));
                }
                if prior.is_none() {
                    prior.clone_from(spec);
                }
                continue;
            }
        }
        parsed_args.push(arg);
    }
    if let Some(catalog) = &opts.catalog {
        let selected = targets.iter().flat_map(|t| &t.variants).map(|v| v.id.as_str()).collect();
        for arg in &parsed_args {
            if let ParsedDepArg::External { coord, spec: Some(VersionSpec::Exact { version }) } = arg {
                super::ownership::check_catalog_pin(&ws, &selected, catalog, coord, version)?;
            }
        }
    }

    let mut changes = Vec::new();

    let res: Result<(), DepsError> = (|| {
        for arg in parsed_args {
            match arg {
                ParsedDepArg::Workspace { module: dep_mod, test: target_test } => {
                    if opts.catalog.is_some() {
                        return Err(DepsError::Usage(format!(
                            "workspace module `{dep_mod}` cannot be added to a catalog"
                        )));
                    }
                    if scope == DepScope::Plugin {
                        return Err(DepsError::Usage(format!(
                            "workspace module `{dep_mod}` cannot be added as a compiler plugin"
                        )));
                    }
                    if target_test && scope != DepScope::Test {
                        return Err(DepsError::Usage(
                            "`workspace:test` is only allowed in `testDependencies` (pass `--test`)".into(),
                        ));
                    }
                    if ws.module(&dep_mod).is_none() {
                        return Err(DepsError::Usage(format!("unknown workspace module `{dep_mod}`")));
                    }
                    let ver_spec = if target_test { "workspace:test" } else { "workspace:*" };
                    for target in &targets {
                        let m = target.module;
                        if m.name == dep_mod {
                            return Err(DepsError::Usage(format!("module `{}` cannot depend on itself", m.name)));
                        }
                        let path = ws.root.join(workspace::module_file(m));
                        let text = plan.text(&path)?;
                        if dep_mod == "bundles" {
                            let raw = ws.parse_module_declarations(&path, text)?;
                            let local = target.selector.map_or(Some(&raw), |s| raw.variants.get(s));
                            let has_list = local
                                .and_then(|t| scope.entries(t).get("bundles"))
                                .is_some_and(|s| s.version().is_none());
                            let inherited = target
                                .variants
                                .iter()
                                .any(|v| v.bundle_selections.keys().any(|s| s.key() == scope.key()));
                            if has_list || inherited {
                                return Err(DepsError::Usage(format!(
                                    "cannot replace `{}.bundles` with a sibling dependency while it selects workspace bundles",
                                    scope.key()
                                )));
                            }
                        }
                        let updated = yaml_edit::set_entry(text, &target.path(scope), &dep_mod, ver_spec)?;
                        plan.set(&path, updated)?;
                        changes.push(AddChange {
                            file: rel_slash_path(&ws.root, &path),
                            location: target.location(),
                            scope: scope.key().to_string(),
                            coord: dep_mod.clone(),
                            spec: ver_spec.into(),
                            resolved_version: None,
                        });
                    }
                }
                ParsedDepArg::External { coord, spec } => {
                    if scope == DepScope::Plugin && targets.iter().any(|t| t.variants.iter().any(|v| v.scala.is_none()))
                    {
                        return Err(DepsError::Usage("Java-only modules cannot have compiler plugins".into()));
                    }
                    if matches!(spec, Some(VersionSpec::Bom)) {
                        if scope == DepScope::Plugin {
                            return Err(DepsError::Usage("compiler plugins cannot use a BOM-managed version".into()));
                        }
                        if let Some(v) = targets.iter().flat_map(|t| &t.variants).find(|v| v.boms.is_empty()) {
                            return Err(DepsError::Usage(format!("{} imports no applicable BOM for {coord}", v.id)));
                        }
                    }
                    let coord_str = coord.to_string();
                    let (module_spec, catalog_write) = match (&opts.catalog, spec) {
                        (Some(cat), Some(VersionSpec::Exact { version })) => {
                            let cat_ref =
                                if cat == "default" { "catalog".to_string() } else { format!("catalog:{cat}") };
                            (cat_ref, Some((cat.clone(), version)))
                        }
                        (Some(_), Some(_)) => unreachable!("catalog arguments were validated before planning"),
                        (Some(cat), None) => {
                            let existing = if cat == "default" {
                                ws.config.catalog.get(&coord_str)
                            } else {
                                ws.config.catalogs.get(cat).and_then(|t| t.get(&coord_str))
                            };
                            let version = match existing {
                                Some(v) => v.0.clone(),
                                None => resolve_latest_stable(&rctx, &coord, &targets, &mut versions_cache)?,
                            };
                            let cat_ref =
                                if cat == "default" { "catalog".to_string() } else { format!("catalog:{cat}") };
                            (cat_ref, Some((cat.clone(), version)))
                        }
                        (None, Some(s)) => (s.to_string(), None),
                        (None, None) => {
                            if ws.config.catalog.contains_key(&coord_str) {
                                ("catalog".to_string(), None)
                            } else {
                                let latest = resolve_latest_stable(&rctx, &coord, &targets, &mut versions_cache)?;
                                (latest, None)
                            }
                        }
                    };

                    let resolved_ver = match catalog_write {
                        Some((_, ver))
                            if resolve_spec_preview(&ws, &coord_str, &module_spec).as_ref() == Some(&ver) =>
                        {
                            Some(ver)
                        }
                        Some((cat_name, ver)) => {
                            let ws_settings_path = ws.root.join(ws.setting_file(&catalog_key(&cat_name)));
                            let text = plan.text(&ws_settings_path)?;
                            let updated = if cat_name == "default" {
                                yaml_edit::set_entry(text, &["catalog"], &coord_str, &ver)?
                            } else {
                                yaml_edit::set_entry(text, &["catalogs", &cat_name], &coord_str, &ver)?
                            };
                            plan.set(&ws_settings_path, updated)?;
                            changes.push(AddChange {
                                file: rel_slash_path(&ws.root, &ws_settings_path),
                                location: EditLocation::default(),
                                scope: if cat_name == "default" {
                                    "catalog".into()
                                } else {
                                    format!("catalogs.{cat_name}")
                                },
                                coord: coord_str.clone(),
                                spec: ver.clone(),
                                resolved_version: Some(ver.clone()),
                            });
                            Some(ver)
                        }
                        None => resolve_spec_preview(&ws, &coord_str, &module_spec),
                    };
                    for target in &targets {
                        let path = ws.root.join(workspace::module_file(target.module));
                        let text = plan.text(&path)?;
                        let updated = yaml_edit::set_entry(text, &target.path(scope), &coord_str, &module_spec)?;
                        plan.set(&path, updated)?;
                        changes.push(AddChange {
                            file: rel_slash_path(&ws.root, &path),
                            location: target.location(),
                            scope: scope.key().to_string(),
                            coord: coord_str.clone(),
                            spec: module_spec.clone(),
                            resolved_version: resolved_ver.clone(),
                        });
                    }
                }
            }
        }
        Ok(())
    })();
    res?;

    if opts.dry_run {
        return Ok(AddReport { ok: true, dry_run: true, changes, install: None, warnings: ws.warnings });
    }
    let committed = plan.commit(&ws, opts.no_install, opts.cancel.as_deref())?;
    Ok(AddReport { ok: true, dry_run: false, changes, install: committed.install, warnings: committed.warnings })
}

fn resolve_spec_preview(ws: &Workspace, coord: &str, spec: &str) -> Option<String> {
    match VersionSpec::parse(spec).ok()? {
        VersionSpec::Exact { version } => Some(version),
        VersionSpec::Catalog { catalog: None } => ws.config.catalog.get(coord).map(|v| v.0.clone()),
        VersionSpec::Catalog { catalog: Some(name) } => {
            ws.config.catalogs.get(&name).and_then(|c| c.get(coord)).map(|v| v.0.clone())
        }
        VersionSpec::Bom | VersionSpec::Workspace { .. } => None,
    }
}

fn resolve_latest_stable(
    ctx: &MetadataContext<'_>,
    coord: &Coord,
    targets: &[EditTarget<'_>],
    versions_cache: &mut super::Listings,
) -> Result<String, DepsError> {
    let mut maven_modules = BTreeSet::new();
    for target in targets {
        for v in &target.variants {
            if v.scala.is_none() && coord.cross != CrossKind::Java {
                return Err(DepsError::Usage(format!(
                    "`{coord}` needs a Scala version, but `{}` is Java-only (`scala: none`)",
                    target.module.name
                )));
            }
            let art = match &v.scala {
                Some(s) => coord.artifact_name(&s.full, v.platform),
                None => coord.name.clone(),
            };
            maven_modules.insert(format!("{}:{}", coord.org, art));
        }
    }
    let all = fetch_common_versions(ctx, &maven_modules, versions_cache, |_, e| e)?;
    if all.is_empty() {
        return Err(DepsError::Command(format!(
            "no published versions found for `{coord}` ({}) in configured repositories",
            maven_modules.into_iter().collect::<Vec<_>>().join(", ")
        )));
    }
    let mut ordered: Vec<_> = all.iter().collect();
    // Retain the previous tie break and only consider prereleases if no
    // stable version exists at all.
    if ordered.iter().any(|v| !version_scheme::is_prerelease(v)) {
        ordered.retain(|v| !version_scheme::is_prerelease(v));
    }
    ordered.sort_by_cached_key(|v| MavenVersion::parse(v));
    for version in ordered.into_iter().rev() {
        if let super::Eligibility::Eligible(_) = ctx.eligibility(versions_cache, &maven_modules, version, false)? {
            return Ok(version.clone());
        }
    }
    Err(DepsError::Command(format!("no version of `{coord}` meets policy.minimumReleaseAge")))
}
