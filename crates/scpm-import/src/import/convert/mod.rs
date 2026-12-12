//! Pure conversion from `SbtBuildExport` into an `ImportPlan` (`scpm-workspace.yaml` + `scpm.yaml`s).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use indexmap::IndexMap;

use scpm_model::config::{ModuleFile, Repository, VersionScheme};
use scpm_model::diag::rel_slash_path;
use scpm_model::version::{ScalaVersion, Ver};
use scpm_model::workspace::valid_module_name;

use super::plugins::{
    PluginMappingReport, analyze_plugins, collect_custom_setting_warnings, is_publish_plugin, is_scala_js_plugin,
    is_scala_native_plugin, is_semanticdb_plugin,
};
use super::sbt_export::{SbtBuildExport, SbtProjectExport};
use super::{ImportError, ImportOptions, ImportWarning};

mod deps;
mod options;
mod repos;
mod snapshots;
mod sources;

pub use options::diff_option_lists;

use deps::set_dep_version;
use options::{merge_compile_test_list, merge_compile_test_map};
use repos::{collect_overrides, collect_repositories};
use snapshots::{NormalizedSnapshot, build_module_file, normalize_snapshots};
use sources::{compute_modules_patterns, is_empty_aggregate, is_empty_non_aggregate, relative_dir};

#[derive(Debug, Clone)]
pub struct WorkspacePlan {
    pub modules: Vec<String>,
    pub organization: Option<String>,
    pub toolchain_scala: Option<Ver>,
    pub repositories: Vec<Repository>,
    pub catalog: IndexMap<String, Ver>,
    pub overrides: IndexMap<String, Ver>,
    pub ide_semanticdb: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct ModulePlan {
    pub sbt_id: String,
    pub name: String,
    pub dir: String,
    pub is_single_module: bool,
    pub file: ModuleFile,
    pub variant_ids: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct ImportPlan {
    pub single_module: bool,
    pub workspace: Option<WorkspacePlan>,
    pub modules: Vec<ModulePlan>,
    pub skipped_aggregates: Vec<String>,
    pub plugin_mappings: Vec<PluginMappingReport>,
    pub warnings: Vec<ImportWarning>,
}

struct CandidateProject<'a> {
    proj: &'a SbtProjectExport,
    rel_dir: String,
}

struct NamedCandidate<'a> {
    proj: &'a SbtProjectExport,
    rel_dir: String,
    name: String,
}

struct ClassifiedProjects<'a> {
    candidates: Vec<CandidateProject<'a>>,
    skipped_aggregates: Vec<String>,
    skipped_projects: HashMap<String, String>,
}

struct RawModule<'a> {
    proj: &'a SbtProjectExport,
    rel_dir: String,
    name: String,
    java_only: bool,
    snapshots: Vec<NormalizedSnapshot>,
    main_class: Option<String>,
    jvm_options: Vec<String>,
    env: IndexMap<String, String>,
    organization: Option<String>,
    version: Option<Ver>,
    publish: Option<bool>,
    version_scheme: Option<VersionScheme>,
    semanticdb: bool,
}

/// Converts an evaluated `SbtBuildExport` into an `ImportPlan`.
pub fn plan_import(root: &Path, export: &SbtBuildExport, opts: &ImportOptions) -> Result<ImportPlan, ImportError> {
    let mut warnings = Vec::new();

    // 1. Classify and filter projects.
    let classified = classify_projects(root, export, &mut warnings)?;

    // 2. Assign unique valid scpm module names.
    let (named_candidates, sbt_to_module) = assign_module_names(root, classified.candidates, &mut warnings);

    // Analyze plugins and custom settings across all projects (including skipped JS/Native/aggregates).
    let all_projects: Vec<&SbtProjectExport> = export.projects.iter().collect();
    let mut display_names = sbt_to_module.clone();
    for proj in &export.projects {
        display_names.entry(proj.id.clone()).or_insert_with(|| proj.id.clone());
    }
    let (plugin_mappings, plugin_warnings) = analyze_plugins(&all_projects, &display_names);
    warnings.extend(plugin_warnings);
    warnings.extend(collect_custom_setting_warnings(export, &display_names));

    let single_module = named_candidates.len() == 1 && named_candidates[0].rel_dir == ".";

    // 3. Convert each project into raw ModuleData (per-variant snapshots normalized).
    let mut raw_modules =
        collect_raw_modules(root, &named_candidates, &sbt_to_module, &classified.skipped_projects, &mut warnings);

    // 4. Determine workspace-level organization, default Scala, repositories, overrides, semanticdb, and catalog.
    let ws_org = if single_module {
        raw_modules[0].organization.clone()
    } else {
        export
            .build_organization
            .clone()
            .filter(|s| !s.trim().is_empty() && s != "default")
            .or_else(|| unanimous_org(&raw_modules.iter().map(|m| m.organization.as_deref()).collect::<Vec<_>>()))
    };

    let default_scala = if single_module {
        None
    } else {
        pick_workspace_scala(
            &raw_modules
                .iter()
                .map(|m| {
                    m.snapshots.iter().filter_map(|s| s.scala.as_ref().map(|sv| sv.full.clone())).collect::<Vec<_>>()
                })
                .collect::<Vec<_>>(),
        )
    };

    let repositories = collect_repositories(export, &mut warnings);
    let overrides = collect_overrides(export, &classified.skipped_projects, &mut warnings);
    let ide_semanticdb = raw_modules.iter().any(|m| m.semanticdb).then_some(true);

    let (catalog, toolchain_scala) =
        build_workspace_catalog(&raw_modules, single_module, opts.no_catalog, default_scala.as_deref(), &mut warnings);

    // 5. Build final ModulePlans (diffing cross-built snapshots + rewriting catalog refs).
    let modules = finalize_module_plans(
        root,
        &mut raw_modules,
        single_module,
        opts.no_catalog,
        &catalog,
        ws_org.as_deref(),
        default_scala.as_deref(),
    );

    let workspace = build_workspace_plan(
        root,
        single_module,
        &modules,
        ws_org,
        toolchain_scala,
        repositories,
        catalog,
        overrides,
        ide_semanticdb,
    );

    dedup_warnings(&mut warnings);

    Ok(ImportPlan {
        single_module,
        workspace: Some(workspace),
        modules,
        skipped_aggregates: classified.skipped_aggregates,
        plugin_mappings,
        warnings,
    })
}

fn dedup_warnings(warnings: &mut Vec<ImportWarning>) {
    let mut seen = BTreeSet::new();
    warnings.retain(|w| seen.insert((w.scope.clone(), w.message.clone(), w.help.clone())));
}

fn classify_projects<'a>(
    root: &Path,
    export: &'a SbtBuildExport,
    warnings: &mut Vec<ImportWarning>,
) -> Result<ClassifiedProjects<'a>, ImportError> {
    let mut skipped_aggregates = Vec::new();
    let mut skipped_projects: HashMap<String, String> = HashMap::new();
    let export_root = if export.root_base.is_empty() { root.to_path_buf() } else { PathBuf::from(&export.root_base) };

    // First pass: filter out projects skipped independently of `depended_on_ids` (outside root,
    // non-JVM platforms, unsupported Scala when not an empty aggregate).
    let no_deps: HashSet<&str> = HashSet::new();
    let mut active: Vec<CandidateProject<'a>> = Vec::new();
    for proj in &export.projects {
        for w in &proj.warnings {
            warnings.push(ImportWarning { scope: proj.id.clone(), message: w.clone(), help: None });
        }

        let Some(rel_dir) = relative_dir(&export_root, root, Path::new(&proj.base)) else {
            warnings.push(ImportWarning {
                scope: proj.id.clone(),
                message: format!(
                    "skipped sbt project `{}` because its base directory `{}` is outside workspace root",
                    proj.id, proj.base
                ),
                help: None,
            });
            skipped_projects.insert(proj.id.clone(), "outside workspace root".to_string());
            continue;
        };

        let has_js = proj.auto_plugins.iter().any(|p| is_scala_js_plugin(p));
        let has_native = proj.auto_plugins.iter().any(|p| is_scala_native_plugin(p));
        if has_js || has_native {
            let platform = if has_js { "Scala.js" } else { "Scala Native" };
            warnings.push(ImportWarning {
                scope: proj.id.clone(),
                message: format!(
                    "skipped {platform} project `{}` (non-JVM platforms are planned for Phase 2, #46)",
                    proj.id
                ),
                help: None,
            });
            skipped_projects.insert(proj.id.clone(), format!("{platform} project"));
            continue;
        }

        let java_only = !proj.cross_paths && !proj.auto_scala_library;
        if !java_only && !has_any_supported_scala(proj) {
            if is_empty_aggregate(root, &rel_dir, proj, &no_deps) {
                skipped_aggregates.push(proj.id.clone());
                skipped_projects.insert(proj.id.clone(), "empty aggregate project".to_string());
                continue;
            }
            let declared: Vec<String> = declared_scala_versions(proj);
            let found = if declared.is_empty() { "none".to_string() } else { declared.join(", ") };
            warnings.push(ImportWarning {
                scope: proj.id.clone(),
                message: format!(
                    "skipped sbt project `{}`: no supported Scala version (found {found}; scpm supports Scala 2.12, 2.13, and 3)",
                    proj.id
                ),
                help: None,
            });
            skipped_projects.insert(proj.id.clone(), format!("unsupported Scala version: {found}"));
            continue;
        }

        active.push(CandidateProject { proj, rel_dir });
    }

    // Second pass: iteratively prune empty aggregates and empty non-aggregates (plus duplicate
    // directory owners) using `depended_on_ids` built exclusively from surviving projects.
    let mut seen_bases: HashMap<String, String> = HashMap::new();
    let mut candidates: Vec<CandidateProject<'a>> = Vec::new();
    loop {
        let depended_on_ids: HashSet<&str> = active
            .iter()
            .flat_map(|c| c.proj.dependencies.iter())
            .filter(|d| deps::has_classpath_project_dep(d.configuration.as_deref()))
            .map(|d| d.project.as_str())
            .collect();

        let mut next_active = Vec::with_capacity(active.len());
        let mut pruned_any = false;
        for c in active {
            if is_empty_aggregate(root, &c.rel_dir, c.proj, &depended_on_ids) {
                skipped_aggregates.push(c.proj.id.clone());
                skipped_projects.insert(c.proj.id.clone(), "empty aggregate project".to_string());
                pruned_any = true;
                continue;
            }
            if export.projects.len() > 1 && is_empty_non_aggregate(root, &c.rel_dir, c.proj, &depended_on_ids) {
                warnings.push(ImportWarning {
                    scope: c.proj.id.clone(),
                    message: format!(
                        "skipped empty sbt project `{}` (no sources, resources, `mainClass`, or dependencies)",
                        c.proj.id
                    ),
                    help: None,
                });
                skipped_projects.insert(c.proj.id.clone(), "empty project".to_string());
                pruned_any = true;
                continue;
            }
            next_active.push(c);
        }
        if pruned_any {
            active = next_active;
            continue;
        }

        // Enforce one `scpm.yaml` per directory among surviving non-empty projects.
        seen_bases.clear();
        candidates.clear();
        let mut dropped_dup = false;
        for c in next_active {
            if let Some(first_id) = seen_bases.get(&c.rel_dir) {
                warnings.push(ImportWarning {
                    scope: c.proj.id.clone(),
                    message: format!(
                        "skipped sbt project `{}` because it shares directory `{}` with `{first_id}`",
                        c.proj.id, c.rel_dir
                    ),
                    help: Some("scpm supports one `scpm.yaml` per directory; use `variants:` for cross-builds".into()),
                });
                skipped_projects
                    .insert(c.proj.id.clone(), format!("shares directory `{}` with `{first_id}`", c.rel_dir));
                dropped_dup = true;
                continue;
            }
            seen_bases.insert(c.rel_dir.clone(), c.proj.id.clone());
            candidates.push(c);
        }
        if !dropped_dup {
            break;
        }
        active = std::mem::take(&mut candidates);
    }

    if candidates.is_empty() {
        let msg = if skipped_projects.is_empty() {
            "no importable JVM modules found in the sbt build".to_string()
        } else {
            let mut reasons: Vec<String> =
                skipped_projects.iter().map(|(id, reason)| format!("{id}: {reason}")).collect();
            reasons.sort();
            format!("no importable JVM modules found in the sbt build ({})", reasons.join("; "))
        };
        return Err(ImportError::Usage(msg));
    }

    Ok(ClassifiedProjects { candidates, skipped_aggregates, skipped_projects })
}

fn assign_module_names<'a>(
    root: &Path,
    candidates: Vec<CandidateProject<'a>>,
    warnings: &mut Vec<ImportWarning>,
) -> (Vec<NamedCandidate<'a>>, HashMap<String, String>) {
    let mut used_names: BTreeSet<String> = BTreeSet::new();
    let mut sbt_to_module: HashMap<String, String> = HashMap::new();
    let mut named_candidates: Vec<NamedCandidate<'a>> = Vec::with_capacity(candidates.len());

    for CandidateProject { proj, rel_dir } in candidates {
        let base_name = choose_module_name(proj, &rel_dir, root);
        let mut name = base_name.clone();
        if used_names.contains(&name) {
            let mut idx = 2usize;
            while used_names.contains(&format!("{base_name}-{idx}")) {
                idx += 1;
            }
            name = format!("{base_name}-{idx}");
            warnings.push(ImportWarning {
                scope: proj.id.clone(),
                message: format!("renamed duplicate module `{base_name}` for sbt project `{}` to `{name}`", proj.id),
                help: None,
            });
        }
        used_names.insert(name.clone());
        sbt_to_module.insert(proj.id.clone(), name.clone());
        named_candidates.push(NamedCandidate { proj, rel_dir, name });
    }

    (named_candidates, sbt_to_module)
}

fn collect_raw_modules<'a>(
    root: &Path,
    named_candidates: &[NamedCandidate<'a>],
    sbt_to_module: &HashMap<String, String>,
    skipped_projects: &HashMap<String, String>,
    warnings: &mut Vec<ImportWarning>,
) -> Vec<RawModule<'a>> {
    let mut raw_modules = Vec::with_capacity(named_candidates.len());
    for NamedCandidate { proj, rel_dir, name } in named_candidates {
        let proj = *proj;
        let java_only = !proj.cross_paths && !proj.auto_scala_library;
        let mod_dir_abs = root.join(if rel_dir == "." { "" } else { rel_dir });
        let snapshots =
            normalize_snapshots(proj, java_only, root, &mod_dir_abs, sbt_to_module, skipped_projects, warnings);

        let jvm_options =
            merge_compile_test_list(name, "javaOptions", &proj.compile_java_options, &proj.test_java_options, warnings);
        let env = merge_compile_test_map(name, "envVars", &proj.compile_env_vars, &proj.test_env_vars, warnings);

        if proj.has_unmanaged_jars {
            warnings.push(ImportWarning {
                scope: name.clone(),
                message: format!(
                    "unmanaged JARs found in `{}` (`unmanagedBase`) are not automatically imported",
                    rel_slash_path(root, Path::new(&proj.unmanaged_base))
                ),
                help: Some(
                    "publish local JARs to a Maven repo or declare them via `repositories:` + `dependencies:`".into(),
                ),
            });
        }
        if proj.has_source_generators {
            warnings.push(ImportWarning {
                scope: name.clone(),
                message:
                    "sbt `sourceGenerators` were detected and are not automatically imported (planned `generators:` in Phase 2, #51)"
                        .into(),
                help: Some("run code generation via a `mise` task or check generated sources in until `#51` lands".into()),
            });
        }
        if proj.has_resource_generators {
            warnings.push(ImportWarning {
                scope: name.clone(),
                message: "sbt `resourceGenerators` were detected and are not automatically imported".into(),
                help: None,
            });
        }
        if proj.has_credentials {
            warnings.push(ImportWarning {
                scope: name.clone(),
                message: "sbt `credentials` settings are not imported into YAML for security".into(),
                help: Some(
                    "configure credentials in `~/.config/scpm/config.yaml` or via `env:VAR` in `scpm-workspace.yaml`"
                        .into(),
                ),
            });
        }

        let version_scheme = parse_version_scheme(name, proj.version_scheme.as_deref(), warnings);
        let has_pub_plugin = proj.auto_plugins.iter().any(|p| is_publish_plugin(p));
        let publish = if !proj.publish_skip
            && proj.publish_artifact
            && (proj.has_publish_to || version_scheme.is_some() || has_pub_plugin)
        {
            Some(true)
        } else {
            None
        };

        let semanticdb = proj.semanticdb_enabled
            || snapshots.iter().any(|s| s.had_semanticdb)
            || (proj.auto_plugins.iter().any(|p| is_semanticdb_plugin(p)) && proj.semanticdb_enabled);

        let version = proj.version.as_deref().and_then(|v| {
            let trimmed = v.trim();
            if trimmed.is_empty() || trimmed == "0.1.0-SNAPSHOT" && !has_pub_plugin && publish.is_none() {
                None
            } else {
                Some(Ver(trimmed.to_string()))
            }
        });

        raw_modules.push(RawModule {
            proj,
            rel_dir: rel_dir.clone(),
            name: name.clone(),
            java_only,
            snapshots,
            main_class: proj.main_class.clone().filter(|s| !s.trim().is_empty()),
            jvm_options,
            env,
            organization: proj.organization.clone().filter(|s| !s.trim().is_empty() && s != "default"),
            version,
            publish,
            version_scheme,
            semanticdb,
        });
    }
    raw_modules
}

fn build_workspace_catalog(
    raw_modules: &[RawModule<'_>],
    single_module: bool,
    no_catalog: bool,
    default_scala: Option<&str>,
    warnings: &mut Vec<ImportWarning>,
) -> (IndexMap<String, Ver>, Option<Ver>) {
    let mut catalog: IndexMap<String, Ver> = IndexMap::new();
    let mut toolchain_scala: Option<Ver> = None;
    if single_module {
        return (catalog, toolchain_scala);
    }
    if no_catalog {
        return (catalog, default_scala.map(|s| Ver(s.to_string())));
    }

    if let Some(scala_ver) = default_scala {
        catalog.insert("scala".into(), Ver(scala_ver.to_string()));
        toolchain_scala = Some(Ver("catalog".into()));
    }

    // Count distinct modules using each external coordinate across all snapshots, scopes, and compilerPlugins.
    let mut coord_versions: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for m in raw_modules {
        let mut per_module: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for snap in &m.snapshots {
            for map in snap.all_dep_maps() {
                for (coord, spec) in map {
                    let v = spec.version().as_str();
                    if !v.starts_with("workspace:") && !v.starts_with("catalog") {
                        per_module.entry(coord.clone()).or_default().insert(v.to_string());
                    }
                }
            }
        }
        for (coord, vers) in per_module {
            for v in vers {
                coord_versions.entry(coord.clone()).or_default().push((m.name.clone(), v));
            }
        }
    }

    for (coord, entries) in coord_versions {
        let distinct_modules: BTreeSet<&str> = entries.iter().map(|(m, _)| m.as_str()).collect();
        if distinct_modules.len() < 2 {
            continue;
        }
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for (_, v) in &entries {
            *counts.entry(v.as_str()).or_default() += 1;
        }
        let winner = counts
            .into_iter()
            .max_by(|(va, ca), (vb, cb)| ca.cmp(cb).then_with(|| vb.cmp(va)))
            .map(|(v, _)| v.to_string());
        if let Some(win) = winner {
            let skewed: BTreeSet<String> =
                entries.iter().filter(|(_, v)| v != &win).map(|(m, v)| format!("{m}={v}")).collect();
            if !skewed.is_empty() {
                warnings.push(ImportWarning {
                    scope: "catalog".into(),
                    message: format!(
                        "`{coord}` has multiple versions across modules (catalog pinned `{win}`; kept inline in {})",
                        skewed.into_iter().collect::<Vec<_>>().join(", ")
                    ),
                    help: Some("align these versions in `scpm-workspace.yaml` `catalog:` if they should match".into()),
                });
            }
            catalog.insert(coord, Ver(win));
        }
    }

    (catalog, toolchain_scala)
}

fn finalize_module_plans(
    root: &Path,
    raw_modules: &mut [RawModule<'_>],
    single_module: bool,
    no_catalog: bool,
    catalog: &IndexMap<String, Ver>,
    ws_org: Option<&str>,
    default_scala: Option<&str>,
) -> Vec<ModulePlan> {
    let mut modules = Vec::with_capacity(raw_modules.len());
    for m in raw_modules {
        if !single_module && !no_catalog {
            for snap in &mut m.snapshots {
                for map in snap.all_dep_maps_mut() {
                    for (coord, spec) in map.iter_mut() {
                        if let Some(cat_ver) = catalog.get(coord)
                            && spec.version().as_str() == cat_ver.as_str()
                        {
                            set_dep_version(spec, Ver("catalog".into()));
                        }
                    }
                }
            }
        }

        let dir_name = if m.rel_dir == "." {
            root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
        } else {
            Path::new(&m.rel_dir).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
        };

        let mut file = build_module_file(&m.snapshots, m.java_only, default_scala);
        if m.name != dir_name {
            file.name = Some(m.name.clone());
        }
        if single_module || m.organization.as_deref() != ws_org {
            file.organization = m.organization.clone();
        }
        file.version = m.version.take();
        file.main_class = m.main_class.take();
        file.jvm_options = std::mem::take(&mut m.jvm_options);
        file.env = std::mem::take(&mut m.env);
        file.publish = m.publish;
        file.version_scheme = m.version_scheme;

        let variant_ids: Vec<String> = m
            .snapshots
            .iter()
            .map(|s| match &s.scala {
                Some(sv) => format!("{}@jvm-{}", m.name, sv.binary),
                None => format!("{}@jvm", m.name),
            })
            .collect();

        modules.push(ModulePlan {
            sbt_id: m.proj.id.clone(),
            name: m.name.clone(),
            dir: m.rel_dir.clone(),
            is_single_module: single_module,
            file,
            variant_ids,
        });
    }
    modules
}

#[allow(clippy::too_many_arguments)]
fn build_workspace_plan(
    root: &Path,
    single_module: bool,
    modules: &[ModulePlan],
    organization: Option<String>,
    toolchain_scala: Option<Ver>,
    repositories: Vec<Repository>,
    catalog: IndexMap<String, Ver>,
    overrides: IndexMap<String, Ver>,
    ide_semanticdb: Option<bool>,
) -> WorkspacePlan {
    if single_module {
        WorkspacePlan {
            modules: Vec::new(),
            organization,
            toolchain_scala: None,
            repositories,
            catalog: IndexMap::new(),
            overrides,
            ide_semanticdb,
        }
    } else {
        let non_root_dirs: Vec<String> = modules.iter().filter(|m| m.dir != ".").map(|m| m.dir.clone()).collect();
        let mod_patterns = compute_modules_patterns(root, &non_root_dirs);
        WorkspacePlan {
            modules: mod_patterns,
            organization,
            toolchain_scala,
            repositories,
            catalog,
            overrides,
            ide_semanticdb,
        }
    }
}

fn declared_scala_versions(proj: &SbtProjectExport) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for v in proj
        .snapshots
        .iter()
        .filter_map(|s| s.scala_version.as_deref())
        .chain(proj.cross_scala_versions.iter().map(String::as_str))
        .chain(proj.scala_version.as_deref())
    {
        if !v.trim().is_empty() && seen.insert(v.to_string()) {
            out.push(v.to_string());
        }
    }
    out
}

fn has_any_supported_scala(proj: &SbtProjectExport) -> bool {
    declared_scala_versions(proj).iter().any(|v| ScalaVersion::parse(v).is_ok())
}

fn choose_module_name(proj: &SbtProjectExport, rel_dir: &str, root: &Path) -> String {
    let from_dir = if rel_dir == "." {
        root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "app".into())
    } else {
        Path::new(rel_dir).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| proj.id.clone())
    };
    for raw in [proj.name.as_str(), proj.id.as_str(), from_dir.as_str()] {
        let candidate = sanitize_module_name(raw);
        if valid_module_name(&candidate) {
            return candidate;
        }
    }
    "module".to_string()
}

pub(super) fn sanitize_module_name(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = false;
    for (i, ch) in raw.chars().enumerate() {
        if ch.is_ascii_uppercase() {
            if i > 0 && !prev_sep && !out.ends_with('-') && !out.is_empty() {
                out.push('-');
            }
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if ch.is_ascii_lowercase() || ch.is_ascii_digit() || "._-".contains(ch) {
            out.push(ch);
            prev_sep = "-_.".contains(ch);
        } else if !out.is_empty() && !prev_sep {
            out.push('-');
            prev_sep = true;
        }
    }
    out.trim_matches(|c: char| !c.is_ascii_alphanumeric()).to_string()
}

fn parse_version_scheme(
    proj_name: &str,
    raw: Option<&str>,
    warnings: &mut Vec<ImportWarning>,
) -> Option<VersionScheme> {
    let raw = raw?.trim();
    if raw.is_empty() {
        return None;
    }
    let parsed = scpm_model::version_scheme::parse_scheme(raw);
    if parsed.is_none() {
        warnings.push(ImportWarning {
            scope: proj_name.to_string(),
            message: format!("ignored unrecognized `versionScheme` `{raw}`"),
            help: None,
        });
    }
    parsed
}

fn unanimous_org(orgs: &[Option<&str>]) -> Option<String> {
    let mut uniq: BTreeSet<&str> = BTreeSet::new();
    for o in orgs {
        if let Some(s) = o {
            uniq.insert(*s);
        } else {
            return None;
        }
    }
    if uniq.len() == 1 { uniq.into_iter().next().map(str::to_string) } else { None }
}

fn pick_workspace_scala(module_scalas: &[Vec<String>]) -> Option<String> {
    let mut single_counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut all_counts: BTreeMap<&str, usize> = BTreeMap::new();
    for list in module_scalas {
        for v in list {
            *all_counts.entry(v.as_str()).or_default() += 1;
        }
        if list.len() == 1 {
            *single_counts.entry(list[0].as_str()).or_default() += 1;
        }
    }
    let counts = if !single_counts.is_empty() { single_counts } else { all_counts };
    counts.into_iter().max_by(|(va, ca), (vb, cb)| ca.cmp(cb).then_with(|| va.cmp(vb))).map(|(v, _)| v.to_string())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::import::sbt_export::{SbtModuleDep, SbtVariantSnapshot};

    #[test]
    fn sanitizes_module_names_and_handles_cross_versions() {
        assert_eq!(sanitize_module_name("compileWorker"), "compile-worker");
        assert_eq!(sanitize_module_name("MyApp_2"), "my-app_2");
        let scala3 = ScalaVersion::parse("3.9.0").unwrap();
        let dep = SbtModuleDep {
            organization: "com.lihaoyi".into(),
            name: "ujson".into(),
            revision: "4.0.0".into(),
            cross_version: "for3Use2_13".into(),
            ..Default::default()
        };
        let mut w = Vec::new();
        assert_eq!(
            deps::format_coord("app", &dep, Some(&scala3), true, &mut w).as_deref(),
            Some("com.lihaoyi:ujson_2.13")
        );
        assert!(w.is_empty());
    }

    #[test]
    fn skips_empty_aggregate_with_provided_and_plugin_deps_and_filters_scala_overrides() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("core/src/main/scala")).unwrap();
        fs::write(root.join("core/src/main/scala/Core.scala"), "object Core\n").unwrap();

        let export = SbtBuildExport {
            sbt_version: "1.13.2".into(),
            root_base: root.display().to_string(),
            root_project_id: "root".into(),
            projects: vec![
                SbtProjectExport {
                    id: "root".into(),
                    name: "root".into(),
                    base: root.display().to_string(),
                    is_root: true,
                    aggregate: vec!["core".into()],
                    cross_paths: true,
                    auto_scala_library: true,
                    scala_version: Some("2.13.18".into()),
                    snapshots: vec![SbtVariantSnapshot {
                        scala_version: Some("2.13.18".into()),
                        library_dependencies: vec![
                            SbtModuleDep {
                                organization: "org.typelevel".into(),
                                name: "scalac-compat-annotation".into(),
                                revision: "0.1.4".into(),
                                cross_version: "binary".into(),
                                configurations: Some("provided".into()),
                                ..Default::default()
                            },
                            SbtModuleDep {
                                organization: "org.typelevel".into(),
                                name: "kind-projector".into(),
                                revision: "0.13.4".into(),
                                cross_version: "full".into(),
                                configurations: Some("plugin->default(compile)".into()),
                                ..Default::default()
                            },
                        ],
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                SbtProjectExport {
                    id: "core".into(),
                    name: "core".into(),
                    base: root.join("core").display().to_string(),
                    cross_paths: true,
                    auto_scala_library: true,
                    scala_version: Some("2.13.18".into()),
                    dependency_overrides: vec![
                        SbtModuleDep {
                            organization: "org.scala-lang".into(),
                            name: "scala3-compiler".into(),
                            revision: "2.13.18".into(),
                            cross_version: "binary".into(),
                            ..Default::default()
                        },
                        SbtModuleDep {
                            organization: "org.scala-lang.modules".into(),
                            name: "scala-xml".into(),
                            revision: "2.4.0".into(),
                            cross_version: "binary".into(),
                            ..Default::default()
                        },
                    ],
                    snapshots: vec![SbtVariantSnapshot { scala_version: Some("2.13.18".into()), ..Default::default() }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let plan = plan_import(root, &export, &ImportOptions::default()).unwrap();
        assert_eq!(plan.skipped_aggregates, vec!["root"]);
        assert_eq!(plan.modules.len(), 1);
        assert_eq!(plan.modules[0].name, "core");
        let ws = plan.workspace.unwrap();
        assert!(!ws.overrides.contains_key("org.scala-lang::scala3-compiler"));
        assert_eq!(ws.overrides.get("org.scala-lang.modules::scala-xml").map(|v| v.as_str()), Some("2.4.0"));
    }

    #[test]
    fn skips_non_classpath_project_deps_empty_root_and_empty_unidocs_module() {
        use crate::import::sbt_export::SbtProjectDep;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("core/src/main/scala")).unwrap();
        fs::write(root.join("core/src/main/scala/Core.scala"), "object Core\n").unwrap();
        fs::create_dir_all(root.join("scalafix-internal/src/main/scala")).unwrap();
        fs::write(root.join("scalafix-internal/src/main/scala/Rule.scala"), "object Rule\n").unwrap();
        fs::create_dir_all(root.join("res-only/src/main/resources")).unwrap();
        fs::write(root.join("res-only/src/main/resources/app.conf"), "k = 1\n").unwrap();

        let export = SbtBuildExport {
            sbt_version: "1.10.7".into(),
            root_base: root.display().to_string(),
            root_project_id: "root".into(),
            projects: vec![
                SbtProjectExport {
                    id: "root".into(),
                    name: "root".into(),
                    base: root.display().to_string(),
                    is_root: true,
                    aggregate: vec!["core".into()],
                    dependencies: vec![SbtProjectDep {
                        project: "scalafixInternalRules".into(),
                        configuration: Some("scalafix".into()),
                    }],
                    cross_paths: true,
                    auto_scala_library: true,
                    scala_version: Some("2.13.18".into()),
                    snapshots: vec![SbtVariantSnapshot { scala_version: Some("2.13.18".into()), ..Default::default() }],
                    ..Default::default()
                },
                SbtProjectExport {
                    id: "unidocs".into(),
                    name: "otel4s-docs".into(),
                    base: root.join("docs").display().to_string(),
                    cross_paths: true,
                    auto_scala_library: true,
                    scala_version: Some("2.13.18".into()),
                    snapshots: vec![SbtVariantSnapshot {
                        scala_version: Some("2.13.18".into()),
                        library_dependencies: vec![SbtModuleDep {
                            organization: "org.typelevel".into(),
                            name: "scalac-compat-annotation".into(),
                            revision: "0.1.4".into(),
                            cross_version: "binary".into(),
                            configurations: Some("provided".into()),
                            ..Default::default()
                        }],
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                SbtProjectExport {
                    id: "core".into(),
                    name: "core".into(),
                    base: root.join("core").display().to_string(),
                    cross_paths: true,
                    auto_scala_library: true,
                    scala_version: Some("2.13.18".into()),
                    dependencies: vec![SbtProjectDep {
                        project: "scalafixInternalRules".into(),
                        configuration: Some("scalafix".into()),
                    }],
                    snapshots: vec![SbtVariantSnapshot { scala_version: Some("2.13.18".into()), ..Default::default() }],
                    ..Default::default()
                },
                SbtProjectExport {
                    id: "scalafixInternalRules".into(),
                    name: "scalafix-internal".into(),
                    base: root.join("scalafix-internal").display().to_string(),
                    cross_paths: true,
                    auto_scala_library: true,
                    scala_version: Some("2.13.18".into()),
                    snapshots: vec![SbtVariantSnapshot { scala_version: Some("2.13.18".into()), ..Default::default() }],
                    ..Default::default()
                },
                SbtProjectExport {
                    id: "resOnly".into(),
                    name: "res-only".into(),
                    base: root.join("res-only").display().to_string(),
                    cross_paths: true,
                    auto_scala_library: true,
                    scala_version: Some("2.13.18".into()),
                    snapshots: vec![SbtVariantSnapshot { scala_version: Some("2.13.18".into()), ..Default::default() }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let plan = plan_import(root, &export, &ImportOptions::default()).unwrap();
        assert_eq!(plan.skipped_aggregates, vec!["root"]);
        let names: Vec<&str> = plan.modules.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["core", "scalafix-internal", "res-only"]);
        let core = plan.modules.iter().find(|m| m.name == "core").unwrap();
        assert!(core.file.dependencies.is_empty(), "scalafix dep must not become compile dep: {:?}", core.file);
        assert!(
            plan.warnings.iter().any(|w| w.scope == "unidocs" && w.message.contains("skipped empty sbt project")),
            "{:?}",
            plan.warnings
        );
        assert!(
            plan.warnings
                .iter()
                .any(|w| w.scope == "core" && w.message.contains("unsupported sbt configuration `scalafix`")),
            "{:?}",
            plan.warnings
        );
    }

    #[test]
    fn retains_generator_or_unmanaged_modules_and_ignores_external_resources_and_skipped_dependents() {
        use crate::import::sbt_export::SbtProjectDep;

        let outer = tempfile::tempdir().unwrap();
        let root = outer.path().join("ws");
        let ext_res = outer.path().join("external-res");
        fs::create_dir_all(root.join("core/src/main/scala")).unwrap();
        fs::write(root.join("core/src/main/scala/Core.scala"), "object Core\n").unwrap();
        fs::create_dir_all(&ext_res).unwrap();
        fs::write(ext_res.join("shared.conf"), "x = 1\n").unwrap();

        let export = SbtBuildExport {
            sbt_version: "1.10.7".into(),
            root_base: root.display().to_string(),
            root_project_id: "core".into(),
            projects: vec![
                SbtProjectExport {
                    id: "core".into(),
                    name: "core".into(),
                    base: root.join("core").display().to_string(),
                    cross_paths: true,
                    auto_scala_library: true,
                    scala_version: Some("3.9.0".into()),
                    snapshots: vec![SbtVariantSnapshot { scala_version: Some("3.9.0".into()), ..Default::default() }],
                    ..Default::default()
                },
                SbtProjectExport {
                    id: "jsCaller".into(),
                    name: "js-caller".into(),
                    base: root.join("js-caller").display().to_string(),
                    auto_plugins: vec!["org.scalajs.sbtplugin.ScalaJSPlugin$".into()],
                    dependencies: vec![SbtProjectDep { project: "onlyFromJs".into(), configuration: None }],
                    ..Default::default()
                },
                SbtProjectExport {
                    id: "onlyFromJs".into(),
                    name: "only-from-js".into(),
                    base: root.join("only-from-js").display().to_string(),
                    cross_paths: true,
                    auto_scala_library: true,
                    scala_version: Some("3.9.0".into()),
                    snapshots: vec![SbtVariantSnapshot { scala_version: Some("3.9.0".into()), ..Default::default() }],
                    ..Default::default()
                },
                SbtProjectExport {
                    id: "externalResOnly".into(),
                    name: "external-res-only".into(),
                    base: root.join("external-res-only").display().to_string(),
                    cross_paths: true,
                    auto_scala_library: true,
                    scala_version: Some("3.9.0".into()),
                    snapshots: vec![SbtVariantSnapshot {
                        scala_version: Some("3.9.0".into()),
                        compile_resource_dirs: vec![ext_res.display().to_string()],
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                SbtProjectExport {
                    id: "generatedOnly".into(),
                    name: "generated-only".into(),
                    base: root.join("generated-only").display().to_string(),
                    cross_paths: true,
                    auto_scala_library: true,
                    scala_version: Some("3.9.0".into()),
                    has_source_generators: true,
                    snapshots: vec![SbtVariantSnapshot { scala_version: Some("3.9.0".into()), ..Default::default() }],
                    ..Default::default()
                },
                SbtProjectExport {
                    id: "unmanagedOnly".into(),
                    name: "unmanaged-only".into(),
                    base: root.join("unmanaged-only").display().to_string(),
                    cross_paths: true,
                    auto_scala_library: true,
                    scala_version: Some("3.9.0".into()),
                    has_unmanaged_jars: true,
                    unmanaged_base: root.join("unmanaged-only/lib").display().to_string(),
                    snapshots: vec![SbtVariantSnapshot { scala_version: Some("3.9.0".into()), ..Default::default() }],
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let plan = plan_import(&root, &export, &ImportOptions::default()).unwrap();
        let names: Vec<&str> = plan.modules.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["core", "generated-only", "unmanaged-only"]);
        assert!(
            plan.warnings.iter().any(|w| w.scope == "generated-only" && w.message.contains("sourceGenerators")),
            "{:?}",
            plan.warnings
        );
        assert!(
            plan.warnings.iter().any(|w| w.scope == "unmanaged-only" && w.message.contains("unmanaged JARs")),
            "{:?}",
            plan.warnings
        );
    }
}
