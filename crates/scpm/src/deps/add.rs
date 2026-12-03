//! `scpm add <coord>[@<version>] ...`: add dependencies with comment-preserving, rollback-safe
//! edits and automatic lockfile updates (design §5.5).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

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

/// Existing catalog pin for `coord_key` in the target catalog, if `--catalog` is active and the
/// entry already exists.
fn existing_catalog_pin(ws: &Workspace, catalog: &Option<Option<String>>, coord_key: &str) -> Option<String> {
    let target = catalog.as_ref()?;
    match target {
        None => ws.config.catalog.get(coord_key).map(|v| v.0.clone()),
        Some(name) => ws.config.catalogs.get(name).and_then(|m| m.get(coord_key)).map(|v| v.0.clone()),
    }
}

/// Collects every `(org, artifact)` pair that must support the resolved version for `coord`:
/// - For direct additions (`catalog.is_none()`): all variants of the target `module`.
/// - For `--catalog` additions: all variants of the target `module` PLUS every variant in the
///   workspace that already consumes `coord` from that catalog.
fn affected_artifacts_for_coord(
    ws: &Workspace,
    module: &Module,
    catalog: &Option<Option<String>>,
    coord: &Coord,
) -> BTreeSet<(String, String)> {
    let mut pairs = BTreeSet::new();
    for v in &module.variants {
        pairs.insert((coord.org.clone(), artifact_name_for(v, coord)));
    }
    if let Some(target_cat) = catalog {
        for v in ws.variants() {
            let gen_deps = v.generators.values().filter_map(|g| g.tool.as_ref()).map(|t| &t.dependency);
            for dep in v.dependencies.iter().chain(&v.compiler_plugins).chain(&v.boms).chain(gen_deps) {
                if dep.coord == *coord
                    && let VersionSpec::Catalog { catalog: ref dep_cat } = VersionSpec::parse(&dep.spec)
                    && dep_cat == target_cat
                {
                    pairs.insert((coord.org.clone(), artifact_name_for(v, coord)));
                }
            }
        }
    }
    pairs
}

/// Snapshot of workspace inputs that determine omitted-version lookup results, used to detect
/// concurrent workspace changes between pre-lock lookup and acquiring `.scpm/manifest.lock`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LookupInputs {
    module_name: String,
    module_path: PathBuf,
    settings_path: PathBuf,
    /// Existing catalog pin for each omitted-version coord (preserved instead of overwritten).
    existing_catalog_pins: BTreeMap<String, Option<String>>,
    /// Affected `(org, artifact)` pairs for each omitted-version coord needing repository lookup.
    artifacts_by_coord: BTreeMap<String, BTreeSet<(String, String)>>,
    /// Canonical serialization of configured workspace repositories.
    repos_fingerprint: String,
}

fn build_lookup_inputs(
    ws: &Workspace,
    module: &Module,
    parsed: &[ParsedSpec],
    catalog: &Option<Option<String>>,
) -> LookupInputs {
    let mut existing_catalog_pins = BTreeMap::new();
    let mut artifacts_by_coord = BTreeMap::new();
    for spec in parsed {
        if spec.version.is_some() {
            continue;
        }
        let Some(ref coord) = spec.coord else { continue };
        let pin = existing_catalog_pin(ws, catalog, &spec.coord_key);
        let needs_lookup = pin.is_none();
        existing_catalog_pins.insert(spec.coord_key.clone(), pin);
        if needs_lookup {
            artifacts_by_coord.insert(spec.coord_key.clone(), affected_artifacts_for_coord(ws, module, catalog, coord));
        }
    }
    let repos_fingerprint = serde_json::to_string(&ws.repositories()).unwrap_or_default();
    LookupInputs {
        module_name: module.name.clone(),
        module_path: module_manifest_path(ws, module),
        settings_path: settings_file_path(ws),
        existing_catalog_pins,
        artifacts_by_coord,
        repos_fingerprint,
    }
}

/// Picks the latest non-prerelease version across all affected artifacts for each coord in
/// `inputs.artifacts_by_coord` from configured repositories.
fn resolve_latest_for_add(
    ws: &Workspace,
    inputs: &LookupInputs,
    catalog: &Option<Option<String>>,
    warnings: &mut Vec<String>,
) -> Result<BTreeMap<String, String>, DepsError> {
    if inputs.artifacts_by_coord.is_empty() {
        return Ok(BTreeMap::new());
    }
    let (repos, machine) = install::repositories(ws)?;
    let mut query_pairs: Vec<(String, String)> = Vec::new();
    for pairs in inputs.artifacts_by_coord.values() {
        for pair in pairs {
            if !query_pairs.contains(pair) {
                query_pairs.push(pair.clone());
            }
        }
    }
    let fetched = fetch_versions_batch(&query_pairs, &repos, machine).map_err(DepsError::Command)?;
    let mut chosen = BTreeMap::new();

    for (coord_key, pairs) in &inputs.artifacts_by_coord {
        let mut per_artifact: Vec<(String, Vec<String>)> = Vec::new();
        let mut read_errors: Vec<String> = Vec::new();
        for (org, art) in pairs {
            let full = format!("{org}:{art}");
            match fetched.get(&(org.clone(), art.clone())) {
                Some(res) => {
                    if res.failed_completely() {
                        read_errors.push(format!("{full}: {}", res.errors.join("; ")));
                    } else {
                        if !res.errors.is_empty() {
                            warnings.push(format!("{full}: incomplete metadata search ({})", res.errors.join("; ")));
                        }
                        per_artifact.push((full, res.versions.clone()));
                    }
                }
                None => read_errors.push(format!("{full}: metadata query did not complete")),
            }
        }
        if !read_errors.is_empty() {
            return Err(DepsError::Command(format!(
                "cannot resolve latest version of `{coord_key}`: metadata lookup failed: {}",
                read_errors.join("; ")
            )));
        }
        if per_artifact.is_empty() {
            return Err(DepsError::Command(format!(
                "cannot resolve latest version of `{coord_key}`: no repositories queried"
            )));
        }
        // Require a release published for EVERY affected variant/consumer (never fall back to the
        // union across variants).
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
        let best = pick_latest_release(&common).ok_or_else(|| {
            let detail = if per_artifact.len() > 1 && per_artifact.iter().any(|(_, list)| !list.is_empty()) {
                let arts: Vec<&str> = per_artifact.iter().map(|(a, _)| a.as_str()).collect();
                if catalog.is_some() {
                    format!(
                        "no common non-prerelease version is published for all affected catalog consumers ({})",
                        arts.join(", ")
                    )
                } else {
                    format!(
                        "no common non-prerelease version is published for all variants of `{}` ({})",
                        inputs.module_name,
                        arts.join(", ")
                    )
                }
            } else {
                "no non-prerelease version found in configured repositories".to_string()
            };
            DepsError::Command(format!("cannot resolve latest version of `{coord_key}`: {detail}"))
        })?;
        chosen.insert(coord_key.clone(), best.to_string());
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

    let initial_parsed: Vec<ParsedSpec> =
        opts.specs.iter().map(|s| parse_add_spec(s, &initial_ws)).collect::<Result<_, _>>()?;

    // Resolve latest versions for specs that omitted `@<version>` before acquiring the manifest
    // lock (preserving any existing catalog pin).
    let initial_inputs = build_lookup_inputs(&initial_ws, initial_module, &initial_parsed, &catalog);
    let mut latest_map = resolve_latest_for_add(&initial_ws, &initial_inputs, &catalog, &mut warnings)?;

    let manifest_lock = (!opts.dry_run).then(|| acquire_manifest_lock(&initial_ws.root)).transpose()?;
    let (ws, parsed, active_inputs) = if manifest_lock.is_some() {
        let reloaded_ws = workspace::load(&initial_ws.root)?;
        let _reloaded_graph = Graph::build(&reloaded_ws)?;
        let reloaded_module = resolve_target_module(&reloaded_ws, start, opts.module.as_deref())?;
        let reloaded_parsed: Vec<ParsedSpec> =
            opts.specs.iter().map(|s| parse_add_spec(s, &reloaded_ws)).collect::<Result<_, _>>()?;
        let reloaded_inputs = build_lookup_inputs(&reloaded_ws, reloaded_module, &reloaded_parsed, &catalog);
        if reloaded_inputs != initial_inputs {
            warnings = reloaded_ws.warnings.clone();
            latest_map = resolve_latest_for_add(&reloaded_ws, &reloaded_inputs, &catalog, &mut warnings)?;
        }
        (reloaded_ws, reloaded_parsed, reloaded_inputs)
    } else {
        (initial_ws, initial_parsed, initial_inputs)
    };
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
        let existing_pin = if spec.version.is_none() {
            active_inputs.existing_catalog_pins.get(&spec.coord_key).cloned().flatten()
        } else {
            None
        };
        let raw_version = match (&spec.version, &existing_pin) {
            (Some(v), _) => v.clone(),
            (None, Some(pin)) => pin.clone(),
            (None, None) => latest_map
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
        let formatted_version = if is_workspace_dep || existing_pin.is_some() {
            raw_version
        } else {
            apply_save_range(&raw_version, opts.save_range)
        };
        let prev = existing_spec(&module_text, section, &spec.coord_key);

        let (manifest_spec, catalog_label) = match &catalog {
            Some(cat_name) => {
                // Preserve an existing catalog pin when `@<version>` was omitted; otherwise write
                // the version into catalog / catalogs.<name> and reference it in module manifest.
                if existing_pin.is_none() {
                    let target_text = if same_file {
                        &mut module_text
                    } else {
                        settings_text.as_mut().expect("settings_text loaded")
                    };
                    let edited = match cat_name {
                        None => {
                            yaml_edit::upsert_map_entry(target_text, "catalog", &spec.coord_key, &formatted_version)?
                        }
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

    let manifest_lock = manifest_lock.as_ref().expect("manifest lock acquired for non-dry-run");
    let install_opts = (!opts.no_lock).then(|| InstallOptions { frozen: false, ..Default::default() });
    let (install_summary, _) = commit_manifests_and_install(&ws.root, manifest_lock, &staged, install_opts)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn write_ws(files: &[(&str, &str)]) -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::tempdir().unwrap();
        for (rel, content) in files {
            let p = dir.path().join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&p, content).unwrap();
        }
        let ws = workspace::load(dir.path()).unwrap();
        (dir, ws)
    }

    #[test]
    fn affected_artifacts_intersects_catalog_consumers_and_lookup_inputs_detect_changes() {
        let (dir, ws) = write_ws(&[
            ("scpm-workspace.yaml", "modules: ['modules/*']\ncatalog:\n  com.example::shared: 1.0.0\n"),
            ("modules/a/scpm.yaml", "scala: 3.9.0\n"),
            ("modules/b/scpm.yaml", "scala: 2.13.16\ndependencies:\n  com.example::shared: catalog\n"),
        ]);
        let mod_a = ws.module("a").unwrap();
        let coord = Coord::parse("com.example::shared").unwrap();

        // Catalog addition collects BOTH `a` (Scala 3) and `b` (Scala 2.13) consumers.
        let cat_arts = affected_artifacts_for_coord(&ws, mod_a, &Some(None), &coord);
        assert!(cat_arts.contains(&("com.example".into(), "shared_3".into())));
        assert!(cat_arts.contains(&("com.example".into(), "shared_2.13".into())));

        // Direct addition stays scoped strictly to module `a`.
        let direct_arts = affected_artifacts_for_coord(&ws, mod_a, &None, &coord);
        assert_eq!(direct_arts, BTreeSet::from([("com.example".into(), "shared_3".into())]));

        // LookupInputs detects Scala/artifact and repository changes on reload.
        let parsed = vec![parse_add_spec("com.example::fresh", &ws).unwrap()];
        let snap1 = build_lookup_inputs(&ws, mod_a, &parsed, &None);

        fs::write(dir.path().join("modules/a/scpm.yaml"), "scala: 2.13.16\n").unwrap();
        let ws2 = workspace::load(dir.path()).unwrap();
        let snap2 = build_lookup_inputs(&ws2, ws2.module("a").unwrap(), &parsed, &None);
        assert_ne!(snap1, snap2, "Scala version / artifact set change must invalidate lookup snapshot");

        fs::write(
            dir.path().join("scpm-workspace.yaml"),
            "modules: ['modules/*']\nrepositories:\n  - id: custom\n    url: https://example.com/maven/\ncatalog:\n  com.example::shared: 1.0.0\n",
        )
        .unwrap();
        let ws3 = workspace::load(dir.path()).unwrap();
        let snap3 = build_lookup_inputs(&ws3, ws3.module("a").unwrap(), &parsed, &None);
        assert_ne!(snap2, snap3, "repository change must invalidate lookup snapshot");
    }
}
