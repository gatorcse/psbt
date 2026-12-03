//! `scpm add <coord>[@<version>] ...`: add dependencies with comment-preserving, rollback-safe
//! edits and automatic lockfile updates (design §5.5).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde::Serialize;

use crate::coord::Coord;
use crate::graph::Graph;
use crate::install::{self, InstallOptions, InstallSummary};
use crate::semver::{MavenVersion, Range, latest_release};
use crate::version::VersionSpec;
use crate::workspace::{self, Module, Workspace};

use super::metadata::fetch_versions_batch;
use super::yaml_edit;
use super::{
    DepScope, DepsError, StagedFile, acquire_manifest_lock, artifact_name_for, catalog_spec,
    commit_manifests_and_install, extract_dep_spec_str, module_manifest_path, normalize_catalog_arg, rel_display,
    resolve_target_module, settings_file_path,
};

#[derive(Debug, Clone, Default)]
pub struct AddOptions {
    /// `<coord>` or `<coord>@<version>` specs.
    pub specs: Vec<String>,
    /// Target module name (inferred from cwd or single-module workspace if `None`).
    pub module: Option<String>,
    /// Target dependency section (default: `dependencies`).
    pub scope: DepScope,
    /// `None` = direct version in module manifest; `Some("")` or `Some("default")` = default
    /// `catalog:`; `Some(name)` = `catalogs.<name>:`.
    pub catalog: Option<String>,
    /// Write caret ranges (`^x.y.z`) instead of exact versions (design §5.5).
    pub save_range: bool,
    /// Preview changes without modifying files or locking.
    pub dry_run: bool,
    /// Edit manifests without running `scpm install`.
    pub no_lock: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddedDep {
    pub coord: String,
    /// Resolved or user-specified version/range written to manifest or catalog.
    pub version: String,
    /// Value written in the module manifest (`version` or `catalog` / `catalog:<name>`).
    pub manifest_spec: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_spec: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddReport {
    pub module: String,
    pub scope: DepScope,
    pub dry_run: bool,
    pub locked: bool,
    pub added: Vec<AddedDep>,
    pub files_modified: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install: Option<InstallSummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Parsed CLI dependency argument: `<coord>` or `<coord>@<version>`.
struct ParsedSpec {
    coord_key: String,
    coord: Option<Coord>,
    version: Option<String>,
}

fn parse_add_spec(raw: &str, ws: &Workspace) -> Result<ParsedSpec, DepsError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DepsError::Usage("dependency specification must not be empty".into()));
    }
    let (coord_part, version_part) = match trimmed.split_once('@') {
        Some((c, v)) => {
            let v = v.trim();
            if v.is_empty() {
                return Err(DepsError::Usage(format!("missing version after `@` in `{trimmed}`")));
            }
            (c.trim(), Some(v.to_string()))
        }
        None => (trimmed, None),
    };

    // Allow workspace module references like `core@workspace:*` or bare `core` when `core` is a workspace module.
    if !coord_part.contains(':') {
        if ws.module(coord_part).is_some() {
            let ver = version_part.unwrap_or_else(|| "workspace:*".to_string());
            if !ver.starts_with("workspace:") {
                return Err(DepsError::Usage(format!(
                    "`{coord_part}` is a workspace module; use `{coord_part}@workspace:*`"
                )));
            }
            return Ok(ParsedSpec { coord_key: coord_part.to_string(), coord: None, version: Some(ver) });
        }
        return Err(DepsError::Usage(format!(
            "invalid dependency `{trimmed}`: expected `org:name[@version]`, `org::name[@version]`, or `org:::name[@version]`"
        )));
    }

    let coord = Coord::parse(coord_part).map_err(|e| {
        if e.reason.contains("too many `:`") {
            DepsError::Usage(format!(
                "invalid coordinate `{coord_part}`: {e}\n  help: separate the version with `@`, e.g. `org::name@1.2.3`"
            ))
        } else {
            DepsError::Usage(e.to_string())
        }
    })?;

    if let Some(ref v) = version_part {
        match VersionSpec::parse(v) {
            VersionSpec::Range { range } => {
                Range::parse(&range).map_err(|e| DepsError::Usage(format!("`{trimmed}`: {e}")))?;
            }
            VersionSpec::Workspace { .. } => {
                return Err(DepsError::Usage(format!("`{trimmed}`: `workspace:*` is only for workspace modules")));
            }
            VersionSpec::Exact { .. } | VersionSpec::Catalog { .. } => {}
        }
    }

    Ok(ParsedSpec { coord_key: coord.to_string(), coord: Some(coord), version: version_part })
}

/// Picks the latest non-prerelease version across `module`'s variants from configured repositories.
fn resolve_latest_for_module(
    ws: &Workspace,
    module: &Module,
    coords: &[&Coord],
    warnings: &mut Vec<String>,
) -> Result<BTreeMap<String, String>, DepsError> {
    if coords.is_empty() {
        return Ok(BTreeMap::new());
    }
    let (repos, machine) = install::repositories(ws)?;
    let mut query_pairs: Vec<(String, String)> = Vec::new();
    for coord in coords {
        for v in &module.variants {
            let art = artifact_name_for(v, coord);
            let pair = (coord.org.clone(), art);
            if !query_pairs.contains(&pair) {
                query_pairs.push(pair);
            }
        }
    }
    let fetched = fetch_versions_batch(&query_pairs, &repos, machine).map_err(DepsError::Command)?;
    let mut chosen = BTreeMap::new();

    for coord in coords {
        let mut per_variant: Vec<(String, Vec<String>)> = Vec::new();
        let mut read_errors: Vec<String> = Vec::new();
        let mut seen_art = BTreeSet::new();
        for v in &module.variants {
            let art = artifact_name_for(v, coord);
            if !seen_art.insert(art.clone()) {
                continue;
            }
            match fetched.get(&(coord.org.clone(), art.clone())) {
                Some(res) => {
                    if res.failed_completely() {
                        read_errors.push(format!("{}:{art}: {}", coord.org, res.errors.join("; ")));
                    } else {
                        if !res.errors.is_empty() {
                            warnings.push(format!(
                                "{}:{art}: incomplete metadata search ({})",
                                coord.org,
                                res.errors.join("; ")
                            ));
                        }
                        per_variant.push((art, res.versions.clone()));
                    }
                }
                None => read_errors.push(format!("{}:{art}: metadata query did not complete", coord.org)),
            }
        }
        if !read_errors.is_empty() {
            return Err(DepsError::Command(format!(
                "cannot resolve latest version of `{coord}`: metadata lookup failed: {}",
                read_errors.join("; ")
            )));
        }
        if per_variant.is_empty() {
            return Err(DepsError::Command(format!(
                "cannot resolve latest version of `{coord}`: no repositories queried"
            )));
        }
        // Require a release published for EVERY variant of the module when adding a shared
        // declaration (never fall back to the union across variants).
        let common: Vec<String> = if per_variant.len() == 1 {
            per_variant[0].1.clone()
        } else {
            per_variant[0]
                .1
                .iter()
                .filter(|ver| per_variant[1..].iter().all(|(_, list)| list.contains(ver)))
                .cloned()
                .collect()
        };
        let best = pick_latest_release(&common).ok_or_else(|| {
            let detail = if per_variant.len() > 1 && per_variant.iter().any(|(_, list)| !list.is_empty()) {
                let arts: Vec<&str> = per_variant.iter().map(|(a, _)| a.as_str()).collect();
                format!(
                    "no common non-prerelease version is published for all variants of `{}` ({})",
                    module.name,
                    arts.join(", ")
                )
            } else {
                "no non-prerelease version found in configured repositories".to_string()
            };
            DepsError::Command(format!("cannot resolve latest version of `{coord}`: {detail}"))
        })?;
        chosen.insert(coord.to_string(), best.to_string());
    }
    Ok(chosen)
}

/// Highest non-prerelease version, preferring plain (unflavoured) versions over flavoured ones.
fn pick_latest_release(versions: &[String]) -> Option<&str> {
    let plain: Vec<&str> = versions
        .iter()
        .map(String::as_str)
        .filter(|s| {
            let mv = MavenVersion::parse(s);
            !mv.is_prerelease() && mv.flavour().is_none()
        })
        .collect();
    if let Some(p) = latest_release(plain) {
        return Some(p);
    }
    latest_release(versions.iter().map(String::as_str))
}

/// Applies `--save-range` to a concrete version (leaving existing ranges unchanged).
fn apply_save_range(version: &str, save_range: bool) -> String {
    if !save_range {
        return version.to_string();
    }
    match VersionSpec::parse(version) {
        VersionSpec::Exact { version } => format!("^{version}"),
        _ => version.to_string(),
    }
}

/// Reads an existing entry's raw string spec from a module YAML file, if present.
fn existing_spec(text: &str, section: &str, key: &str) -> Option<String> {
    let raw: serde_yaml_ng::Value = serde_yaml_ng::from_str(text).ok()?;
    let val = raw.as_mapping()?.get(section)?.as_mapping()?.get(key)?;
    extract_dep_spec_str(val)
}

pub fn add(start: &Path, opts: &AddOptions) -> Result<AddReport, DepsError> {
    if opts.specs.is_empty() {
        return Err(DepsError::Usage(
            "specify at least one dependency to add (e.g. `org.typelevel::cats-core`)".into(),
        ));
    }
    let catalog = normalize_catalog_arg(opts.catalog.clone())?;
    let initial_ws = workspace::load(start)?;
    let _graph = Graph::build(&initial_ws)?;
    let initial_module = resolve_target_module(&initial_ws, start, opts.module.as_deref())?;
    let mut warnings = initial_ws.warnings.clone();

    let parsed: Vec<ParsedSpec> =
        opts.specs.iter().map(|s| parse_add_spec(s, &initial_ws)).collect::<Result<_, _>>()?;

    // Resolve latest versions for specs that omitted `@<version>` before acquiring the manifest lock.
    let need_latest: Vec<&Coord> =
        parsed.iter().filter(|p| p.version.is_none()).filter_map(|p| p.coord.as_ref()).collect();
    let latest_map = resolve_latest_for_module(&initial_ws, initial_module, &need_latest, &mut warnings)?;

    let _manifest_lock = (!opts.dry_run).then(|| acquire_manifest_lock(&initial_ws.root)).transpose()?;
    let ws = if _manifest_lock.is_some() { workspace::load(&initial_ws.root)? } else { initial_ws };
    let module = resolve_target_module(&ws, start, opts.module.as_deref())?;

    let module_path = module_manifest_path(&ws, module);
    let settings_path = settings_file_path(&ws);
    let same_file = module_path == settings_path;

    let module_orig = fs::read_to_string(&module_path)
        .map_err(|e| DepsError::Command(format!("cannot read {}: {e}", module_path.display())))?;
    let mut module_text = module_orig.clone();
    let settings_orig = if !same_file && catalog.is_some() {
        Some(
            fs::read_to_string(&settings_path)
                .map_err(|e| DepsError::Command(format!("cannot read {}: {e}", settings_path.display())))?,
        )
    } else {
        None
    };
    let mut settings_text = settings_orig.clone();

    let section = opts.scope.yaml_key();
    let mut added: Vec<AddedDep> = Vec::new();
    let mut settings_changed = false;
    let mut module_changed = false;

    for spec in &parsed {
        let raw_version = match &spec.version {
            Some(v) => v.clone(),
            None => latest_map
                .get(&spec.coord_key)
                .cloned()
                .ok_or_else(|| DepsError::Command(format!("missing resolved version for `{}`", spec.coord_key)))?,
        };
        let is_workspace_dep = spec.coord.is_none();
        if is_workspace_dep && catalog.is_some() {
            return Err(DepsError::Usage(format!(
                "workspace dependency `{}` cannot be added to a catalog",
                spec.coord_key
            )));
        }
        let formatted_version =
            if is_workspace_dep { raw_version } else { apply_save_range(&raw_version, opts.save_range) };
        let prev = existing_spec(&module_text, section, &spec.coord_key);

        let (manifest_spec, catalog_label) = match &catalog {
            Some(cat_name) => {
                // Write version into catalog / catalogs.<name>, reference it in module manifest.
                let target_text =
                    if same_file { &mut module_text } else { settings_text.as_mut().expect("settings_text loaded") };
                let edited = match cat_name {
                    None => yaml_edit::upsert_map_entry(target_text, "catalog", &spec.coord_key, &formatted_version)?,
                    Some(name) => yaml_edit::upsert_nested_map_entry(
                        target_text,
                        "catalogs",
                        name,
                        &spec.coord_key,
                        &formatted_version,
                    )?,
                };
                if edited != *target_text {
                    *target_text = edited;
                    if same_file {
                        module_changed = true;
                    } else {
                        settings_changed = true;
                    }
                }
                let ref_spec = catalog_spec(cat_name.as_deref());
                (ref_spec, Some(cat_name.clone().unwrap_or_else(|| "default".to_string())))
            }
            None => (formatted_version.clone(), None),
        };

        let edited_mod = yaml_edit::upsert_map_entry(&module_text, section, &spec.coord_key, &manifest_spec)?;
        if edited_mod != module_text {
            module_text = edited_mod;
            module_changed = true;
        }
        added.push(AddedDep {
            coord: spec.coord_key.clone(),
            version: formatted_version,
            manifest_spec,
            catalog: catalog_label,
            previous_spec: prev,
        });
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
        return Ok(AddReport {
            module: module.name.clone(),
            scope: opts.scope,
            dry_run: true,
            locked: false,
            added,
            files_modified,
            install: None,
            warnings,
        });
    }

    let install_opts = (!opts.no_lock).then(|| InstallOptions { frozen: false, ..Default::default() });
    let (install_summary, _) = commit_manifests_and_install(&ws.root, &staged, install_opts)?;
    if let Some(ref summary) = install_summary {
        warnings.extend(summary.warnings.iter().cloned());
    }

    Ok(AddReport {
        module: module.name.clone(),
        scope: opts.scope,
        dry_run: false,
        locked: install_summary.is_some(),
        added,
        files_modified,
        install: install_summary,
        warnings,
    })
}

pub fn render_add(report: &AddReport) -> String {
    let mut out = String::new();
    let verb = if report.dry_run { "Would add" } else { "Added" };
    for dep in &report.added {
        let via = match &dep.catalog {
            Some(c) => format!(" (via {c} catalog -> {})", dep.version),
            None => String::new(),
        };
        out.push_str(&format!(
            "{verb} {} {} to {} ({}){via}\n",
            dep.coord,
            dep.manifest_spec,
            report.module,
            report.scope.yaml_key()
        ));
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
