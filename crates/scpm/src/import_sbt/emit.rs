//! Translates an extracted [`SbtBuild`] into clean, idiomatic `scpm-workspace.yaml` and
//! `scpm.yaml` files that match scpm's schema and validation rules.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;

use crate::config::{MODULE_FILE, VersionScheme, WORKSPACE_FILE};
use crate::coord::{Coord, CrossKind, scala_binary_version};
use crate::init::DEFAULT_SCALA;
use crate::platform::Platform;
use crate::selector::VariantSelector;
use crate::workspace::{ScalaVersion, Scope, valid_module_name};

use super::extract::{
    CrossType, ExtractedSettings, ParsedDep, ParsedResolver, ProjectDep, SbtBuild, SbtProject, VariantOverlay,
};
use super::{ImportWarning, ImportedModuleSummary};

/// One planned YAML file to write (or display in `--dry-run`).
#[derive(Debug, Clone)]
pub struct EmittedFile {
    /// Relative `/`-separated path from the output root (e.g. `"scpm-workspace.yaml"`, `"modules/core/scpm.yaml"`).
    pub rel_path: String,
    pub content: String,
    pub is_workspace_file: bool,
    pub is_single_module: bool,
}

/// Complete output of the translation phase before writing to disk.
#[derive(Debug, Clone)]
pub struct EmissionPlan {
    pub kind: &'static str,
    pub files: Vec<EmittedFile>,
    pub modules: Vec<ImportedModuleSummary>,
}

/// Resolved module representation ready for YAML emission.
struct ResolvedModule {
    name: String,
    dir: String,
    explicit_name_needed: bool,
    organization: Option<String>,
    version: Option<String>,
    platforms: Vec<Platform>,
    java_only: bool,
    scalas: Vec<ScalaVersion>,
    explicit_scala: bool,
    main_class: Option<String>,
    publish: Option<bool>,
    version_scheme: Option<VersionScheme>,
    scalac_options: Vec<String>,
    javac_options: Vec<String>,
    jvm_options: Vec<String>,
    env: IndexMap<String, String>,
    sources: Option<Vec<String>>,
    resources: Option<Vec<String>>,
    test_sources: Option<Vec<String>>,
    test_resources: Option<Vec<String>>,
    dependencies: IndexMap<String, DepEntry>,
    provided_dependencies: IndexMap<String, DepEntry>,
    runtime_dependencies: IndexMap<String, DepEntry>,
    test_dependencies: IndexMap<String, DepEntry>,
    compiler_plugins: IndexMap<String, DepEntry>,
    variants: IndexMap<String, ResolvedVariant>,
}

#[derive(Debug, Clone, Default)]
struct ResolvedVariant {
    scalac_options: Vec<String>,
    javac_options: Vec<String>,
    jvm_options: Vec<String>,
    env: IndexMap<String, String>,
    sources: Option<Vec<String>>,
    resources: Option<Vec<String>>,
    test_sources: Option<Vec<String>>,
    test_resources: Option<Vec<String>>,
    dependencies: IndexMap<String, DepEntry>,
    provided_dependencies: IndexMap<String, DepEntry>,
    runtime_dependencies: IndexMap<String, DepEntry>,
    test_dependencies: IndexMap<String, DepEntry>,
    compiler_plugins: IndexMap<String, DepEntry>,
}

impl ResolvedVariant {
    fn is_empty(&self) -> bool {
        self.scalac_options.is_empty()
            && self.javac_options.is_empty()
            && self.jvm_options.is_empty()
            && self.env.is_empty()
            && self.sources.is_none()
            && self.resources.is_none()
            && self.test_sources.is_none()
            && self.test_resources.is_none()
            && self.dependencies.is_empty()
            && self.provided_dependencies.is_empty()
            && self.runtime_dependencies.is_empty()
            && self.test_dependencies.is_empty()
            && self.compiler_plugins.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DepEntry {
    version: String,
    exclude: Vec<String>,
    classifier: Option<String>,
    transitive: Option<bool>,
}

impl DepEntry {
    fn simple(version: impl Into<String>) -> Self {
        Self { version: version.into(), exclude: Vec::new(), classifier: None, transitive: None }
    }

    fn is_simple(&self) -> bool {
        self.exclude.is_empty() && self.classifier.is_none() && self.transitive.is_none()
    }
}

/// Converts an extracted [`SbtBuild`] into an [`EmissionPlan`].
pub fn build_plan(
    source_dir: &Path,
    output_dir: &Path,
    build: &SbtBuild,
    warnings: &mut Vec<ImportWarning>,
) -> EmissionPlan {
    let subprojects: Vec<&SbtProject> = build.projects.values().filter(|p| p.dir != ".").collect();
    let root_project: Option<&SbtProject> = build.projects.values().find(|p| p.dir == ".");

    if subprojects.is_empty() {
        emit_single_module(source_dir, output_dir, build, root_project, warnings)
    } else {
        emit_workspace(source_dir, build, root_project, &subprojects, warnings)
    }
}

fn emit_single_module(
    source_dir: &Path,
    output_dir: &Path,
    build: &SbtBuild,
    root_project: Option<&SbtProject>,
    warnings: &mut Vec<ImportWarning>,
) -> EmissionPlan {
    let mut combined = build.build_settings.clone();
    let mut module_only = build.root_settings.clone();
    combined.merge_from(&build.root_settings);
    let mut platforms = Vec::new();
    let mut cross_type = None;
    if let Some(rp) = root_project {
        combined.merge_from(&rp.settings);
        module_only.merge_from(&rp.settings);
        platforms = rp.platforms.clone();
        cross_type = rp.cross_type;
    }

    // Apply platforms from top-level `enablePlugins(ScalaJSPlugin)` / `ScalaNativePlugin`
    for &p in &combined.platforms {
        if !platforms.contains(&p) {
            platforms.push(p);
        }
    }

    let source_dir_name = source_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let out_dir_name = output_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let raw_name = combined.name.clone().unwrap_or_else(|| source_dir_name.clone());
    let name = sanitize_module_name(&raw_name, warnings);
    let explicit_name_needed = name != out_dir_name || !valid_module_name(&out_dir_name);

    let (java_only, scalas) =
        resolve_module_scalas(&name, source_dir, &combined, &module_only, &build.build_settings, warnings);

    let mut module = resolve_module_fields(
        &name,
        ".",
        explicit_name_needed,
        &combined,
        None,
        platforms,
        cross_type,
        java_only,
        scalas,
        true,
        warnings,
    );

    let resolvers = collect_resolvers(&combined.resolvers);
    let overrides = collect_overrides(&combined.overrides, warnings);

    // Strip workspace-level fields already emitted in single-module scpm.yaml
    let yaml = render_single_module_yaml(&module, &resolvers, &overrides);
    let summary = module_summary(&module);

    // Clear unused warning check
    let _ = &mut module;

    EmissionPlan {
        kind: "single-module",
        files: vec![EmittedFile {
            rel_path: MODULE_FILE.to_string(),
            content: yaml,
            is_workspace_file: false,
            is_single_module: true,
        }],
        modules: vec![summary],
    }
}

fn emit_workspace(
    source_dir: &Path,
    build: &SbtBuild,
    root_project: Option<&SbtProject>,
    subprojects: &[&SbtProject],
    warnings: &mut Vec<ImportWarning>,
) -> EmissionPlan {
    // Workspace-level defaults come from `ThisBuild` plus top-level root settings if not overridden.
    let mut ws_defaults = build.build_settings.clone();
    if ws_defaults.organization.is_none() {
        ws_defaults.organization = build
            .root_settings
            .organization
            .clone()
            .or_else(|| root_project.and_then(|rp| rp.settings.organization.clone()));
    }
    if ws_defaults.scala_version.is_none() {
        ws_defaults.scala_version = build
            .root_settings
            .scala_version
            .clone()
            .or_else(|| root_project.and_then(|rp| rp.settings.scala_version.clone()));
    }
    if ws_defaults.cross_scala_versions.is_empty() {
        if !build.root_settings.cross_scala_versions.is_empty() {
            ws_defaults.cross_scala_versions = build.root_settings.cross_scala_versions.clone();
        } else if let Some(rp) = root_project
            && !rp.settings.cross_scala_versions.is_empty()
        {
            ws_defaults.cross_scala_versions = rp.settings.cross_scala_versions.clone();
        }
    }

    // Collect all resolvers and dependencyOverrides across workspace + all projects
    let mut all_resolvers = build.build_settings.resolvers.clone();
    all_resolvers.extend(build.root_settings.resolvers.iter().cloned());
    let mut all_overrides = build.build_settings.overrides.clone();
    all_overrides.extend(build.root_settings.overrides.iter().cloned());
    if let Some(rp) = root_project {
        all_resolvers.extend(rp.settings.resolvers.iter().cloned());
        all_overrides.extend(rp.settings.overrides.iter().cloned());
    }
    for sp in subprojects {
        all_resolvers.extend(sp.settings.resolvers.iter().cloned());
        all_overrides.extend(sp.settings.overrides.iter().cloned());
    }

    // Decide whether the root project (dir == ".") should also be emitted as a module.
    let include_root_module = root_project.is_some_and(|rp| {
        let has_src = source_dir.join("src").is_dir();
        let has_deps = !rp.settings.dependencies.is_empty() || rp.settings.main_class.is_some();
        let pure_aggregator = !rp.aggregates.is_empty() && !has_src && !has_deps;
        !pure_aggregator && (has_src || has_deps)
    });

    // Determine workspace toolchain.scala (must be a single exact Scala version)
    let ws_default_scala: Option<ScalaVersion> = ws_defaults
        .scala_version
        .as_deref()
        .and_then(|v| ScalaVersion::parse(v).ok())
        .or_else(|| ws_defaults.cross_scala_versions.first().and_then(|v| ScalaVersion::parse(v).ok()));

    let ws_cross_scalas = resolve_scala_list(&ws_defaults, warnings);

    // Build list of sbt projects to emit as scpm modules
    let mut projects_to_emit: Vec<&SbtProject> = subprojects.to_vec();
    if include_root_module && let Some(rp) = root_project {
        projects_to_emit.insert(0, rp);
    }

    // First pass: assign unique valid scpm module names and map sbt var_name -> scpm module name
    let mut var_to_name: HashMap<String, String> = HashMap::new();
    let mut used_names: HashSet<String> = HashSet::new();
    let mut assigned_names: Vec<(String, bool)> = Vec::new();

    for p in &projects_to_emit {
        let dir_base = if p.dir == "." {
            source_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.var_name.clone())
        } else {
            p.dir.rsplit('/').next().unwrap_or(&p.var_name).to_string()
        };
        let raw_name = p.settings.name.clone().unwrap_or_else(|| dir_base.clone());
        let mut name = sanitize_module_name(&raw_name, warnings);
        if !used_names.insert(name.clone()) {
            let mut idx = 2usize;
            while !used_names.insert(format!("{name}-{idx}")) {
                idx += 1;
            }
            let deduped = format!("{name}-{idx}");
            warnings.push(ImportWarning {
                file: None,
                line: Some(p.line),
                kind: "name-collision",
                message: format!("duplicate module name `{name}` renamed to `{deduped}`"),
            });
            name = deduped;
        }
        let explicit_name = name != dir_base || !valid_module_name(&dir_base);
        var_to_name.insert(p.var_name.clone(), name.clone());
        assigned_names.push((name, explicit_name));
    }

    // Resolve each module
    let mut resolved_modules: Vec<ResolvedModule> = Vec::new();

    for (p, (name, explicit_name)) in projects_to_emit.iter().zip(assigned_names) {
        let mut merged = p.settings.clone();
        // Inherit workspace-level scalacOptions/javacOptions/versionScheme if set on ThisBuild
        if !build.build_settings.scalac_options.is_empty() {
            let mut opts = build.build_settings.scalac_options.clone();
            opts.extend(merged.scalac_options);
            merged.scalac_options = opts;
        }
        if !build.build_settings.javac_options.is_empty() {
            let mut opts = build.build_settings.javac_options.clone();
            opts.extend(merged.javac_options);
            merged.javac_options = opts;
        }
        if merged.version_scheme.is_none() {
            merged.version_scheme = build.build_settings.version_scheme;
        }
        for (sel, ov) in &build.build_settings.variant_overrides {
            let entry = merged.variant_overrides.entry(sel.clone()).or_default();
            let mut opts = ov.scalac_options.clone();
            opts.extend(std::mem::take(&mut entry.scalac_options));
            entry.scalac_options = opts;
            let mut deps = ov.dependencies.clone();
            deps.extend(std::mem::take(&mut entry.dependencies));
            entry.dependencies = deps;
            let mut plugins = ov.compiler_plugins.clone();
            plugins.extend(std::mem::take(&mut entry.compiler_plugins));
            entry.compiler_plugins = plugins;
        }

        let mod_source_dir = join_rel_dir(source_dir, &p.dir);
        let (java_only, scalas) =
            resolve_module_scalas(&name, &mod_source_dir, &merged, &p.settings, &ws_defaults, warnings);
        let explicit_scala = if java_only {
            true
        } else {
            match &ws_default_scala {
                Some(ws_s) => !(scalas.len() == 1 && scalas[0].full == ws_s.full),
                None => true,
            }
        };

        let platforms = p.platforms.clone();

        let mut module = resolve_module_fields(
            &name,
            &p.dir,
            explicit_name,
            &merged,
            ws_defaults.organization.as_deref(),
            platforms,
            p.cross_type,
            java_only,
            scalas,
            explicit_scala,
            warnings,
        );

        // Attach workspace module dependencies from `.dependsOn(...)`
        attach_project_deps(&mut module, &p.depends_on, &var_to_name, &build.project_aliases, warnings);
        resolved_modules.push(module);
    }

    // Lift external dependencies shared with the exact same version across 2+ modules into `catalog:`
    let catalog = extract_shared_catalog(&mut resolved_modules, ws_default_scala.as_ref());

    // Compute `modules:` patterns for `scpm-workspace.yaml`
    let module_patterns = compute_module_patterns(&resolved_modules);
    let resolvers = collect_resolvers(&all_resolvers);
    let overrides = collect_overrides(&all_overrides, warnings);

    let ws_yaml = render_workspace_yaml(
        &module_patterns,
        ws_defaults.organization.as_deref(),
        ws_default_scala.as_ref(),
        !ws_cross_scalas.is_empty(),
        &resolvers,
        &catalog,
        &overrides,
    );

    let mut files = vec![EmittedFile {
        rel_path: WORKSPACE_FILE.to_string(),
        content: ws_yaml,
        is_workspace_file: true,
        is_single_module: false,
    }];
    let mut summaries = Vec::new();

    for m in &resolved_modules {
        let rel_path = if m.dir == "." { MODULE_FILE.to_string() } else { format!("{}/{MODULE_FILE}", m.dir) };
        files.push(EmittedFile {
            rel_path,
            content: render_module_yaml(m),
            is_workspace_file: false,
            is_single_module: false,
        });
        summaries.push(module_summary(m));
    }

    EmissionPlan { kind: "workspace", files, modules: summaries }
}

fn join_rel_dir(base: &Path, dir: &str) -> PathBuf {
    if dir == "." || dir.is_empty() || dir.starts_with('/') || dir.starts_with('\\') {
        return base.to_path_buf();
    }
    let mut p = base.to_path_buf();
    for seg in dir.split('/') {
        if seg == ".." {
            return base.to_path_buf();
        }
        if !seg.is_empty() && seg != "." {
            p.push(seg);
        }
    }
    p
}

#[derive(Default)]
struct SourceLangPresence {
    has_scala: bool,
    has_java: bool,
}

fn scan_module_sources(module_dir: &Path) -> SourceLangPresence {
    let mut presence = SourceLangPresence::default();
    let src_dir = module_dir.join("src");
    if src_dir.is_dir() {
        scan_sources_recursive(&src_dir, &mut presence);
    }
    presence
}

fn scan_sources_recursive(dir: &Path, out: &mut SourceLangPresence) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            scan_sources_recursive(&path, out);
        } else if ft.is_file() {
            match path.extension().and_then(|e| e.to_str()) {
                Some("scala") => out.has_scala = true,
                Some("java") => out.has_java = true,
                _ => {}
            }
        }
        if out.has_scala && out.has_java {
            return;
        }
    }
}

fn is_explicit_scala_library(dep: &ParsedDep) -> bool {
    let is_scala_lib_name =
        dep.name == "scala-library" || dep.name == "scala3-library" || dep.name.starts_with("scala3-library_");
    is_scala_lib_name && (dep.org == "org.scala-lang" || dep.org.is_empty())
}

fn sanitize_module_name(raw: &str, warnings: &mut Vec<ImportWarning>) -> String {
    if valid_module_name(raw) {
        return raw.to_string();
    }
    let mut name = String::new();
    for c in raw.chars().flat_map(char::to_lowercase) {
        let c = if c.is_ascii_lowercase() || c.is_ascii_digit() || "-_.".contains(c) { c } else { '-' };
        if !(c == '-' && name.ends_with('-')) {
            name.push(c);
        }
    }
    let cleaned = name.trim_start_matches(|c: char| !c.is_ascii_alphanumeric()).trim_end_matches('-');
    let result = if cleaned.is_empty() { "app".to_string() } else { cleaned.to_string() };
    if result != raw {
        warnings.push(ImportWarning {
            file: None,
            line: None,
            kind: "name-sanitized",
            message: format!("sbt project name `{raw}` is not a valid scpm module name; renamed to `{result}`"),
        });
    }
    result
}

fn resolve_scala_list(settings: &ExtractedSettings, warnings: &mut Vec<ImportWarning>) -> Vec<ScalaVersion> {
    let mut raw_list: Vec<&str> = Vec::new();
    if !settings.cross_scala_versions.is_empty() {
        for v in &settings.cross_scala_versions {
            raw_list.push(v.as_str());
        }
        // Include primary scalaVersion if its binary version isn't already represented
        if let Some(primary) = settings.scala_version.as_deref() {
            let p_bin = scala_binary_version(primary);
            if !raw_list.iter().any(|v| scala_binary_version(v) == p_bin) {
                raw_list.insert(0, primary);
            }
        }
    } else if let Some(primary) = settings.scala_version.as_deref() {
        raw_list.push(primary);
    }

    let mut out: Vec<ScalaVersion> = Vec::new();
    for v in raw_list {
        match ScalaVersion::parse(v) {
            Ok(sv) => {
                if let Some(existing) = out.iter_mut().find(|e| e.binary == sv.binary) {
                    if existing.full != sv.full {
                        warnings.push(ImportWarning {
                            file: None,
                            line: None,
                            kind: "scala-version",
                            message: format!(
                                "multiple Scala {} versions found (`{}` and `{}`); keeping `{}` (scpm allows one version per binary series)",
                                sv.binary, existing.full, sv.full, existing.full
                            ),
                        });
                    }
                } else {
                    out.push(sv);
                }
            }
            Err(e) => {
                warnings.push(ImportWarning {
                    file: None,
                    line: None,
                    kind: "scala-version",
                    message: format!("ignoring unsupported Scala version `{v}`: {e}"),
                });
            }
        }
    }
    out
}

fn resolve_module_scalas(
    module_name: &str,
    module_dir: &Path,
    effective: &ExtractedSettings,
    module_own: &ExtractedSettings,
    ws_defaults: &ExtractedSettings,
    warnings: &mut Vec<ImportWarning>,
) -> (bool, Vec<ScalaVersion>) {
    if effective.auto_scala_library.or(ws_defaults.auto_scala_library) == Some(false) {
        let sources = scan_module_sources(module_dir);
        let all_deps = || {
            effective
                .dependencies
                .iter()
                .chain(effective.variant_overrides.values().flat_map(|v| v.dependencies.iter()))
        };
        let has_explicit_scala_lib = all_deps().any(is_explicit_scala_library);
        let has_scala_cross_dep = all_deps().any(|d| d.cross != CrossKind::Java);
        let has_compiler_plugins = !effective.compiler_plugins.is_empty()
            || effective.variant_overrides.values().any(|v| !v.compiler_plugins.is_empty());
        // Check module-level Scala version settings separately from inherited `ThisBuild` defaults
        // so `ThisBuild / scalaVersion` does not defeat `autoScalaLibrary := false` on Java modules.
        let has_explicit_scala_version =
            module_own.scala_version.is_some() || !module_own.cross_scala_versions.is_empty();
        let cross_paths = effective.cross_paths.or(ws_defaults.cross_paths);
        let has_positive_java_evidence = cross_paths == Some(false) || sources.has_java;

        if sources.has_scala {
            warnings.push(ImportWarning {
                file: None,
                line: None,
                kind: "scala-version",
                message: format!(
                    "module `{module_name}` sets `autoScalaLibrary := false` but contains `.scala` sources; keeping Scala enabled instead of emitting `scala: none`"
                ),
            });
        } else if has_explicit_scala_lib {
            warnings.push(ImportWarning {
                file: None,
                line: None,
                kind: "scala-version",
                message: format!(
                    "module `{module_name}` sets `autoScalaLibrary := false` but explicitly depends on `scala-library`/`scala3-library`; keeping Scala enabled instead of emitting `scala: none`"
                ),
            });
        } else if cross_paths == Some(true) || has_scala_cross_dep || has_compiler_plugins || has_explicit_scala_version
        {
            warnings.push(ImportWarning {
                file: None,
                line: None,
                kind: "scala-version",
                message: format!(
                    "module `{module_name}` sets `autoScalaLibrary := false` alongside Scala settings/dependencies; keeping Scala enabled instead of emitting `scala: none`"
                ),
            });
        } else if has_positive_java_evidence {
            return (true, Vec::new());
        } else {
            warnings.push(ImportWarning {
                file: None,
                line: None,
                kind: "scala-version",
                message: format!(
                    "module `{module_name}` sets `autoScalaLibrary := false` without `crossPaths := false` or Java sources; keeping Scala enabled (set `scala: none` manually if this module is Java-only)"
                ),
            });
        }
    }
    let mut scalas = resolve_scala_list(effective, warnings);
    if scalas.is_empty() {
        scalas = resolve_scala_list(ws_defaults, warnings);
    }
    if scalas.is_empty() {
        warnings.push(ImportWarning {
            file: None,
            line: None,
            kind: "scala-version",
            message: format!(
                "no `scalaVersion` found in sbt build; defaulting to `{DEFAULT_SCALA}` (adjust `scala:` if needed)"
            ),
        });
        scalas.push(ScalaVersion::parse(DEFAULT_SCALA).expect("default scala is valid"));
    }
    (false, scalas)
}

#[allow(clippy::too_many_arguments)]
fn resolve_module_fields(
    name: &str,
    dir: &str,
    explicit_name_needed: bool,
    settings: &ExtractedSettings,
    ws_org: Option<&str>,
    mut platforms: Vec<Platform>,
    cross_type: Option<CrossType>,
    java_only: bool,
    scalas: Vec<ScalaVersion>,
    explicit_scala: bool,
    warnings: &mut Vec<ImportWarning>,
) -> ResolvedModule {
    // Java-only modules can only target JVM
    if java_only && platforms.iter().any(|p| *p != Platform::Jvm) {
        warnings.push(ImportWarning {
            file: None,
            line: None,
            kind: "platform",
            message: format!("module `{name}` sets `autoScalaLibrary := false`; Java-only modules only target `jvm`"),
        });
        platforms.clear();
    }

    // Deduplicate platforms in canonical order
    let effective_platforms: Vec<Platform> = if platforms.is_empty() {
        vec![Platform::Jvm]
    } else {
        platforms.iter().copied().collect::<BTreeSet<_>>().into_iter().collect()
    };

    let mut base_deps = DepBuckets::default();
    let mut compiler_plugins = IndexMap::new();
    let mut variants: IndexMap<String, ResolvedVariant> = IndexMap::new();

    // Concrete `(Platform, Option<scala_binary>)` variants of this module. Version-conflict
    // tracking is keyed per concrete variant so overlapping selectors (e.g. `jvm` and `3` both
    // matching `jvm-3`) share conflict detection and alignment while disjoint variants stay isolated.
    let concrete_variants: Vec<ConcreteVariant> = if scalas.is_empty() {
        effective_platforms.iter().map(|&p| (p, None)).collect()
    } else {
        let mut cvs = Vec::new();
        for &p in &effective_platforms {
            for s in &scalas {
                cvs.push((p, Some(s.binary.clone())));
            }
        }
        cvs
    };
    let mut variant_seen_versions: HashMap<ConcreteVariant, HashMap<String, String>> = HashMap::new();

    for dep in &settings.dependencies {
        insert_dep(
            dep,
            name,
            None,
            &concrete_variants,
            java_only,
            &mut base_deps,
            &mut variants,
            &mut variant_seen_versions,
            warnings,
        );
    }
    for plugin in &settings.compiler_plugins {
        if java_only {
            warnings.push(ImportWarning {
                file: None,
                line: Some(plugin.line),
                kind: "compiler-plugin",
                message: format!("skipping compiler plugin `{}` on Java-only module `{name}`", plugin.coord_string()),
            });
            continue;
        }
        let coord = plugin.coord_string();
        if Coord::parse(&coord).is_ok() {
            compiler_plugins.insert(coord, dep_to_entry(plugin));
        }
    }

    // CrossType.Full source directories (`shared/src/...` + per-platform `<plat>/src/...`)
    let (sources, resources, test_sources, test_resources) =
        if cross_type == Some(CrossType::Full) && effective_platforms.len() > 1 {
            for &p in &effective_platforms {
                let pdir = p.as_str();
                let rv = variants.entry(pdir.to_string()).or_default();
                let mut srcs = vec![format!("{pdir}/src/main/scala")];
                let mut tsrcs = vec![format!("{pdir}/src/test/scala")];
                if p == Platform::Jvm {
                    srcs.push(format!("{pdir}/src/main/java"));
                    tsrcs.push(format!("{pdir}/src/test/java"));
                }
                rv.sources = Some(srcs);
                rv.resources = Some(vec![format!("{pdir}/src/main/resources")]);
                rv.test_sources = Some(tsrcs);
                rv.test_resources = Some(vec![format!("{pdir}/src/test/resources")]);
            }
            (
                Some(vec!["shared/src/main/scala".to_string(), "shared/src/main/java".to_string()]),
                Some(vec!["shared/src/main/resources".to_string()]),
                Some(vec!["shared/src/test/scala".to_string(), "shared/src/test/java".to_string()]),
                Some(vec!["shared/src/test/resources".to_string()]),
            )
        } else {
            (None, None, None, None)
        };

    // Map variant overrides, expanding `"2"` / `"<plat>-2"` and filtering to matching variants
    for (raw_sel, ov) in &settings.variant_overrides {
        let expanded = expand_selector(raw_sel, &scalas);
        for sel in expanded {
            let matched_variants = selector_matching_variants(&sel, &effective_platforms, &scalas);
            if matched_variants.is_empty() {
                continue;
            }
            apply_overlay_to_variant(
                &sel,
                ov,
                name,
                &matched_variants,
                java_only,
                &mut base_deps,
                &mut variants,
                &mut variant_seen_versions,
                warnings,
            );
        }
    }
    variants.retain(|_, v| !v.is_empty());

    // Omit organization on module if it equals workspace organization
    let organization = match (&settings.organization, ws_org) {
        (Some(o), Some(w)) if o == w => None,
        (o, _) => o.clone(),
    };

    // Only emit `platforms:` when non-default (not just `[jvm]`)
    let emitted_platforms = if effective_platforms == [Platform::Jvm] { Vec::new() } else { effective_platforms };

    ResolvedModule {
        name: name.to_string(),
        dir: dir.to_string(),
        explicit_name_needed,
        organization,
        version: settings.version.clone(),
        platforms: emitted_platforms,
        java_only,
        scalas,
        explicit_scala,
        main_class: settings.main_class.clone(),
        publish: settings.publish,
        version_scheme: settings.version_scheme,
        scalac_options: settings.scalac_options.clone(),
        javac_options: settings.javac_options.clone(),
        jvm_options: settings.jvm_options.clone(),
        env: settings.env.clone(),
        sources,
        resources,
        test_sources,
        test_resources,
        dependencies: base_deps.dependencies,
        provided_dependencies: base_deps.provided_dependencies,
        runtime_dependencies: base_deps.runtime_dependencies,
        test_dependencies: base_deps.test_dependencies,
        compiler_plugins,
        variants,
    }
}

type ConcreteVariant = (Platform, Option<String>);

#[derive(Default)]
struct DepBuckets {
    dependencies: IndexMap<String, DepEntry>,
    provided_dependencies: IndexMap<String, DepEntry>,
    runtime_dependencies: IndexMap<String, DepEntry>,
    test_dependencies: IndexMap<String, DepEntry>,
}

impl DepBuckets {
    fn insert(&mut self, scope: Scope, coord: String, entry: DepEntry) {
        let target = match scope {
            Scope::Compile => &mut self.dependencies,
            Scope::Provided => &mut self.provided_dependencies,
            Scope::Runtime => &mut self.runtime_dependencies,
            Scope::Test => &mut self.test_dependencies,
        };
        target.insert(coord, entry);
    }
}

fn insert_into_variant(rv: &mut ResolvedVariant, scope: Scope, coord: String, entry: DepEntry) {
    let target = match scope {
        Scope::Compile => &mut rv.dependencies,
        Scope::Provided => &mut rv.provided_dependencies,
        Scope::Runtime => &mut rv.runtime_dependencies,
        Scope::Test => &mut rv.test_dependencies,
    };
    target.insert(coord, entry);
}

fn concrete_selector((plat, scala): &ConcreteVariant) -> String {
    match scala {
        Some(bin) => format!("{}-{bin}", plat.as_str()),
        None => plat.as_str().to_string(),
    }
}

fn jvm_selector_for(current_selector: Option<&str>) -> String {
    match current_selector {
        None => "jvm".to_string(),
        Some(sel) if sel == "jvm" || sel.starts_with("jvm-") => sel.to_string(),
        Some(sel) => format!("jvm-{sel}"),
    }
}

fn expand_selector(raw: &str, scalas: &[ScalaVersion]) -> Vec<String> {
    if raw == "2" {
        let mut out = Vec::new();
        for s in scalas {
            if s.binary.starts_with("2.") && !out.contains(&s.binary) {
                out.push(s.binary.clone());
            }
        }
        out
    } else if let Some(prefix) = raw.strip_suffix("-2") {
        let mut out = Vec::new();
        for s in scalas {
            if s.binary.starts_with("2.") {
                let sel = format!("{prefix}-{}", s.binary);
                if !out.contains(&sel) {
                    out.push(sel);
                }
            }
        }
        out
    } else {
        vec![raw.to_string()]
    }
}

fn selector_matching_variants(selector: &str, platforms: &[Platform], scalas: &[ScalaVersion]) -> Vec<ConcreteVariant> {
    let Ok(parsed) = VariantSelector::parse(selector) else {
        return Vec::new();
    };
    let mut matched = Vec::new();
    for &p in platforms {
        if scalas.is_empty() {
            if parsed.matches(p, None) {
                matched.push((p, None));
            }
        } else {
            for s in scalas {
                if parsed.matches(p, Some(s)) {
                    matched.push((p, Some(s.binary.clone())));
                }
            }
        }
    }
    matched
}

#[allow(clippy::too_many_arguments)]
fn insert_dep(
    dep: &ParsedDep,
    module_name: &str,
    current_selector: Option<&str>,
    target_variants: &[ConcreteVariant],
    java_only: bool,
    base_deps: &mut DepBuckets,
    variants: &mut IndexMap<String, ResolvedVariant>,
    seen_versions: &mut HashMap<ConcreteVariant, HashMap<String, String>>,
    warnings: &mut Vec<ImportWarning>,
) {
    if java_only && dep.cross != CrossKind::Java {
        warnings.push(ImportWarning {
            file: None,
            line: Some(dep.line),
            kind: "dependency",
            message: format!(
                "skipping Scala cross-version dependency `{}` on Java-only module (`scala: none`)",
                dep.coord_string()
            ),
        });
        return;
    }

    // Handle Scala-only `%%` dependencies on modules/selectors that include non-JVM platforms.
    // When `Platform::Jvm` is also targeted, emit under the matching JVM variant selector
    // (`jvm` / `jvm-<scala>`) while warning about the non-JVM platforms that cannot represent `%%`.
    let mut redirected_selector: Option<String> = None;
    let mut redirected_variants: Vec<ConcreteVariant> = Vec::new();
    if dep.cross == CrossKind::Binary && !dep.platform_cross {
        let non_jvm: Vec<&str> = target_variants
            .iter()
            .map(|(p, _)| *p)
            .filter(|p| *p != Platform::Jvm)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|p| p.as_str())
            .collect();
        if !non_jvm.is_empty() {
            let jvm_variants: Vec<ConcreteVariant> =
                target_variants.iter().filter(|(p, _)| *p == Platform::Jvm).cloned().collect();
            if jvm_variants.is_empty() {
                warnings.push(ImportWarning {
                    file: None,
                    line: Some(dep.line),
                    kind: "dependency",
                    message: format!(
                        "skipping Scala-only `%%` dependency `{}` on module `{module_name}` targeting non-JVM platform(s) [{}]; scpm's `::` adds platform suffixes on non-JVM platforms (use `%%%` for cross-platform dependencies, move JVM-only deps to `variants.jvm`, or specify an explicit `org:name_<scalaBin>` coordinate)",
                        dep.coord_string(),
                        non_jvm.join(", ")
                    ),
                });
                return;
            }
            let jvm_sel = jvm_selector_for(current_selector);
            warnings.push(ImportWarning {
                file: None,
                line: Some(dep.line),
                kind: "dependency",
                message: format!(
                    "Scala-only `%%` dependency `{}` on module `{module_name}` cannot be represented on non-JVM platform(s) [{}]; emitted under `variants.{jvm_sel}` for JVM only (use `%%%` for cross-platform dependencies, or specify an explicit `org:name_<scalaBin>` coordinate for non-JVM platforms)",
                    dep.coord_string(),
                    non_jvm.join(", ")
                ),
            });
            redirected_selector = Some(jvm_sel);
            redirected_variants = jvm_variants;
        }
    }

    let eff_selector: Option<&str> = redirected_selector.as_deref().or(current_selector);
    let eff_variants: &[ConcreteVariant] =
        if redirected_selector.is_some() { &redirected_variants } else { target_variants };

    let coord = dep.coord_string();
    if let Err(e) = Coord::parse(&coord) {
        warnings.push(ImportWarning {
            file: None,
            line: Some(dep.line),
            kind: "dependency",
            message: format!("skipping invalid dependency coordinate `{coord}`: {e}"),
        });
        return;
    }

    let mut prior_versions: Vec<String> = Vec::new();
    for cv in eff_variants {
        if let Some(prev) = seen_versions.get(cv).and_then(|m| m.get(&coord))
            && !prior_versions.contains(prev)
        {
            prior_versions.push(prev.clone());
        }
    }

    if prior_versions.len() > 1 {
        // Overlapping concrete variants already disagree on `coord`'s version (e.g., `2.13` vs `3`);
        // emit per concrete variant so each variant aligns to its own version without conflicts.
        for cv in eff_variants {
            let mut entry = dep_to_entry(dep);
            if let Some(prev) = seen_versions.get(cv).and_then(|m| m.get(&coord)).cloned() {
                if prev != entry.version {
                    warnings.push(ImportWarning {
                        file: None,
                        line: Some(dep.line),
                        kind: "dependency",
                        message: format!(
                            "`{coord}` declared with conflicting versions `{prev}` and `{}` across scopes; aligning to `{prev}` (scpm requires one version per coordinate)",
                            entry.version
                        ),
                    });
                    entry.version = prev;
                }
            } else {
                seen_versions.entry(cv.clone()).or_default().insert(coord.clone(), entry.version.clone());
            }
            let sel = concrete_selector(cv);
            insert_into_variant(variants.entry(sel).or_default(), dep.scope, coord.clone(), entry);
        }
        return;
    }

    let mut entry = dep_to_entry(dep);
    if let Some(prev) = prior_versions.first()
        && *prev != entry.version
    {
        warnings.push(ImportWarning {
            file: None,
            line: Some(dep.line),
            kind: "dependency",
            message: format!(
                "`{coord}` declared with conflicting versions `{prev}` and `{}` across scopes; aligning to `{prev}` (scpm requires one version per coordinate)",
                entry.version
            ),
        });
        entry.version = prev.clone();
    }
    for cv in eff_variants {
        seen_versions.entry(cv.clone()).or_default().insert(coord.clone(), entry.version.clone());
    }

    match eff_selector {
        None => base_deps.insert(dep.scope, coord, entry),
        Some(sel) => insert_into_variant(variants.entry(sel.to_string()).or_default(), dep.scope, coord, entry),
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_overlay_to_variant(
    selector: &str,
    ov: &VariantOverlay,
    module_name: &str,
    target_variants: &[ConcreteVariant],
    java_only: bool,
    base_deps: &mut DepBuckets,
    variants: &mut IndexMap<String, ResolvedVariant>,
    seen_versions: &mut HashMap<ConcreteVariant, HashMap<String, String>>,
    warnings: &mut Vec<ImportWarning>,
) {
    {
        let rv = variants.entry(selector.to_string()).or_default();
        rv.scalac_options.extend(ov.scalac_options.iter().cloned());
        rv.javac_options.extend(ov.javac_options.iter().cloned());
        rv.jvm_options.extend(ov.jvm_options.iter().cloned());
        for (k, v) in &ov.env {
            rv.env.insert(k.clone(), v.clone());
        }
        for plugin in &ov.compiler_plugins {
            if !java_only {
                let coord = plugin.coord_string();
                if Coord::parse(&coord).is_ok() {
                    rv.compiler_plugins.insert(coord, dep_to_entry(plugin));
                }
            }
        }
    }
    for dep in &ov.dependencies {
        insert_dep(
            dep,
            module_name,
            Some(selector),
            target_variants,
            java_only,
            base_deps,
            variants,
            seen_versions,
            warnings,
        );
    }
}

fn dep_to_entry(dep: &ParsedDep) -> DepEntry {
    DepEntry {
        version: dep.version.clone(),
        exclude: dep.exclude.clone(),
        classifier: dep.classifier.clone(),
        transitive: dep.transitive,
    }
}

fn attach_project_deps(
    module: &mut ResolvedModule,
    deps: &[ProjectDep],
    var_to_name: &HashMap<String, String>,
    aliases: &HashMap<String, String>,
    warnings: &mut Vec<ImportWarning>,
) {
    for d in deps {
        let canonical_var = aliases.get(&d.target_var).map(String::as_str).unwrap_or(d.target_var.as_str());
        let Some(target_name) = var_to_name.get(canonical_var) else {
            warnings.push(ImportWarning {
                file: None,
                line: Some(d.line),
                kind: "project-dependency",
                message: format!(
                    "module `{}` depends on unknown sbt project `{}`; add the workspace dependency manually if needed",
                    module.name, d.target_var
                ),
            });
            continue;
        };
        if target_name == &module.name {
            continue;
        }
        if d.has_test_to_test {
            warnings.push(ImportWarning {
                file: None,
                line: Some(d.line),
                kind: "scope-mapping",
                message: format!(
                    "`{}` depends on `{target_name}` with `test->test`; scpm maps this to `{target_name}: workspace:*` (extract shared test helpers into a dedicated module if test classes are shared)",
                    module.name
                ),
            });
        }
        let target_map = match d.scope {
            Scope::Compile => &mut module.dependencies,
            Scope::Provided => &mut module.provided_dependencies,
            Scope::Runtime => &mut module.runtime_dependencies,
            Scope::Test => &mut module.test_dependencies,
        };
        target_map.insert(target_name.clone(), DepEntry::simple("workspace:*"));
    }
}

/// Finds exact external dependency versions shared identically by 2+ modules and moves them into `catalog:`.
fn extract_shared_catalog(
    modules: &mut [ResolvedModule],
    ws_default_scala: Option<&ScalaVersion>,
) -> IndexMap<String, String> {
    let mut coord_versions: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for m in modules.iter() {
        let mut module_coords: BTreeSet<(&str, &str)> = BTreeSet::new();
        for map in [&m.dependencies, &m.provided_dependencies, &m.runtime_dependencies, &m.test_dependencies] {
            for (k, v) in map {
                if k.contains(':') && v.version != "workspace:*" {
                    module_coords.insert((k.as_str(), v.version.as_str()));
                }
            }
        }
        for (coord, ver) in module_coords {
            coord_versions.entry(coord.to_string()).or_default().push(ver.to_string());
        }
    }

    let mut catalog = IndexMap::new();
    let mut lifted = HashSet::new();
    for (coord, versions) in coord_versions {
        if versions.len() >= 2 && versions.iter().all(|v| v == &versions[0]) {
            catalog.insert(coord.clone(), versions[0].clone());
            lifted.insert(coord);
        }
    }

    if !lifted.is_empty() {
        // Also put `scala` in catalog if we have a workspace default scala and a catalog anyway
        if let Some(s) = ws_default_scala {
            let mut next = IndexMap::new();
            next.insert("scala".to_string(), s.full.clone());
            next.extend(catalog);
            catalog = next;
        }
        for m in modules.iter_mut() {
            for map in [
                &mut m.dependencies,
                &mut m.provided_dependencies,
                &mut m.runtime_dependencies,
                &mut m.test_dependencies,
            ] {
                for (k, v) in map.iter_mut() {
                    if lifted.contains(k) {
                        v.version = "catalog".to_string();
                    }
                }
            }
        }
    }

    catalog
}

fn collect_resolvers(raw: &[ParsedResolver]) -> Vec<ParsedResolver> {
    let mut deduped: Vec<ParsedResolver> = Vec::new();
    let mut has_custom = false;
    let mut has_central = false;
    for r in raw {
        if r.url.is_none() {
            // Built-in Maven Central
            has_central = true;
            if !deduped.iter().any(|x| x.url.is_none()) {
                deduped.push(ParsedResolver { id: "central".into(), url: None });
            }
        } else {
            has_custom = true;
            if !deduped.iter().any(|x| x.url == r.url) {
                let mut item = r.clone();
                // Reserve `"central"` for the built-in Maven Central resolver.
                if item.id == "central" || deduped.iter().any(|x| x.id == item.id) {
                    let base = item.id.clone();
                    let mut n = 2;
                    while deduped.iter().any(|x| x.id == format!("{base}-{n}")) {
                        n += 1;
                    }
                    item.id = format!("{base}-{n}");
                }
                deduped.push(item);
            }
        }
    }
    if !has_custom {
        return Vec::new();
    }
    // sbt implicitly includes Maven Central; scpm replaces defaults when `repositories:` is set.
    if !has_central {
        deduped.insert(0, ParsedResolver { id: "central".into(), url: None });
    }
    deduped
}

fn collect_overrides(raw: &[ParsedDep], warnings: &mut Vec<ImportWarning>) -> IndexMap<String, String> {
    let mut out = IndexMap::new();
    for dep in raw {
        let coord = dep.coord_string();
        if let Err(e) = Coord::parse(&coord) {
            warnings.push(ImportWarning {
                file: None,
                line: Some(dep.line),
                kind: "override",
                message: format!("skipping invalid override coordinate `{coord}`: {e}"),
            });
            continue;
        }
        out.insert(coord, dep.version.clone());
    }
    out
}

fn compute_module_patterns(modules: &[ResolvedModule]) -> Vec<String> {
    let mut parent_counts: IndexMap<String, usize> = IndexMap::new();
    let mut top_level: Vec<String> = Vec::new();

    for m in modules {
        if m.dir == "." {
            continue;
        }
        if let Some((parent, _)) = m.dir.rsplit_once('/') {
            *parent_counts.entry(parent.to_string()).or_insert(0) += 1;
        } else {
            top_level.push(m.dir.clone());
        }
    }

    let mut patterns = Vec::new();
    let mut covered_parents = HashSet::new();
    for (parent, count) in &parent_counts {
        if *count >= 2 {
            patterns.push(format!("{parent}/*"));
            covered_parents.insert(parent.clone());
        }
    }
    for m in modules {
        if m.dir == "." {
            continue;
        }
        if let Some((parent, _)) = m.dir.rsplit_once('/') {
            if !covered_parents.contains(parent) {
                patterns.push(m.dir.clone());
            }
        } else if !patterns.contains(&m.dir) {
            patterns.push(m.dir.clone());
        }
    }
    let _ = top_level;
    patterns
}

fn module_summary(m: &ResolvedModule) -> ImportedModuleSummary {
    let scala = if m.java_only { vec!["none".to_string()] } else { m.scalas.iter().map(|s| s.full.clone()).collect() };
    let platforms = if m.platforms.is_empty() {
        vec!["jvm".to_string()]
    } else {
        m.platforms.iter().map(|p| p.as_str().to_string()).collect()
    };
    ImportedModuleSummary { name: m.name.clone(), dir: m.dir.clone(), scala, platforms }
}

// ---------------------------------------------------------------------------
// YAML Rendering
// ---------------------------------------------------------------------------

fn render_workspace_yaml(
    patterns: &[String],
    organization: Option<&str>,
    default_scala: Option<&ScalaVersion>,
    _has_cross: bool,
    resolvers: &[ParsedResolver],
    catalog: &IndexMap<String, String>,
    overrides: &IndexMap<String, String>,
) -> String {
    let mut out = String::from("# Generated by `scpm import sbt`\n");
    out.push_str("modules:\n");
    for p in patterns {
        out.push_str(&format!("  - {}\n", yaml_str(p)));
    }

    if let Some(org) = organization {
        out.push('\n');
        out.push_str(&format!("organization: {}\n", yaml_str(org)));
    }

    if let Some(scala) = default_scala {
        out.push('\n');
        let scala_val = if catalog.contains_key("scala") { "catalog".to_string() } else { yaml_str(&scala.full) };
        out.push_str(&format!("toolchain:\n  scala: {scala_val}\n"));
    }

    if !resolvers.is_empty() {
        out.push('\n');
        render_repositories(&mut out, resolvers);
    }

    if !catalog.is_empty() {
        out.push('\n');
        out.push_str("catalog:\n");
        for (k, v) in catalog {
            out.push_str(&format!("  {}: {}\n", yaml_key(k), yaml_str(v)));
        }
    }

    if !overrides.is_empty() {
        out.push('\n');
        out.push_str("overrides:\n");
        for (k, v) in overrides {
            out.push_str(&format!("  {}: {}\n", yaml_key(k), yaml_str(v)));
        }
    }

    out
}

fn render_single_module_yaml(
    m: &ResolvedModule,
    resolvers: &[ParsedResolver],
    overrides: &IndexMap<String, String>,
) -> String {
    let mut out = String::from("# Generated by `scpm import sbt`\n");
    render_module_body(&mut out, m);
    if !resolvers.is_empty() {
        out.push('\n');
        render_repositories(&mut out, resolvers);
    }
    if !overrides.is_empty() {
        out.push('\n');
        out.push_str("overrides:\n");
        for (k, v) in overrides {
            out.push_str(&format!("  {}: {}\n", yaml_key(k), yaml_str(v)));
        }
    }
    out
}

fn render_module_yaml(m: &ResolvedModule) -> String {
    let mut out = String::new();
    render_module_body(&mut out, m);
    if out.is_empty() {
        out.push_str("# Module inherits settings from scpm-workspace.yaml\n");
    }
    out
}

fn render_module_body(out: &mut String, m: &ResolvedModule) {
    let mut wrote_header = false;
    if m.explicit_name_needed {
        out.push_str(&format!("name: '{}'\n", m.name.replace('\'', "''")));
        wrote_header = true;
    }
    if let Some(org) = &m.organization {
        out.push_str(&format!("organization: {}\n", yaml_str(org)));
        wrote_header = true;
    }
    if let Some(ver) = &m.version {
        out.push_str(&format!("version: {}\n", yaml_str(ver)));
        wrote_header = true;
    }
    if !m.platforms.is_empty() {
        let list: Vec<&str> = m.platforms.iter().map(|p| p.as_str()).collect();
        out.push_str(&format!("platforms: [{}]\n", list.join(", ")));
        wrote_header = true;
    }
    if m.explicit_scala {
        if m.java_only {
            out.push_str("scala: none\n");
        } else if m.scalas.len() == 1 {
            out.push_str(&format!("scala: {}\n", yaml_str(&m.scalas[0].full)));
        } else if m.scalas.len() > 1 {
            let list: Vec<String> = m.scalas.iter().map(|s| yaml_str(&s.full)).collect();
            out.push_str(&format!("scala: [{}]\n", list.join(", ")));
        }
        wrote_header = true;
    }
    if let Some(mc) = &m.main_class {
        out.push_str(&format!("mainClass: {}\n", yaml_str(mc)));
        wrote_header = true;
    }
    if let Some(pub_flag) = m.publish {
        out.push_str(&format!("publish: {pub_flag}\n"));
        wrote_header = true;
    }
    if let Some(vs) = m.version_scheme {
        let s = match vs {
            VersionScheme::EarlySemver => "early-semver",
            VersionScheme::SemverSpec => "semver-spec",
            VersionScheme::Pvp => "pvp",
            VersionScheme::Strict => "strict",
            VersionScheme::Always => "always",
        };
        out.push_str(&format!("versionScheme: {s}\n"));
        wrote_header = true;
    }

    let mut need_blank = wrote_header;
    let sep = |out: &mut String, need_blank: &mut bool| {
        if *need_blank {
            out.push('\n');
        }
        *need_blank = true;
    };

    if !m.scalac_options.is_empty() {
        sep(out, &mut need_blank);
        render_string_list(out, "scalacOptions", &m.scalac_options, 0);
    }
    if !m.javac_options.is_empty() {
        sep(out, &mut need_blank);
        render_string_list(out, "javacOptions", &m.javac_options, 0);
    }
    if !m.jvm_options.is_empty() {
        sep(out, &mut need_blank);
        render_string_list(out, "jvmOptions", &m.jvm_options, 0);
    }
    if !m.env.is_empty() {
        sep(out, &mut need_blank);
        render_string_map(out, "env", &m.env, 0);
    }
    if let Some(dirs) = &m.sources {
        sep(out, &mut need_blank);
        render_string_list(out, "sources", dirs, 0);
    }
    if let Some(dirs) = &m.resources {
        render_string_list(out, "resources", dirs, 0);
    }
    if let Some(dirs) = &m.test_sources {
        render_string_list(out, "testSources", dirs, 0);
    }
    if let Some(dirs) = &m.test_resources {
        render_string_list(out, "testResources", dirs, 0);
    }

    for (key, map) in [
        ("dependencies", &m.dependencies),
        ("providedDependencies", &m.provided_dependencies),
        ("runtimeDependencies", &m.runtime_dependencies),
        ("testDependencies", &m.test_dependencies),
        ("compilerPlugins", &m.compiler_plugins),
    ] {
        if !map.is_empty() {
            sep(out, &mut need_blank);
            render_dep_map(out, key, map, 0);
        }
    }

    if !m.variants.is_empty() {
        sep(out, &mut need_blank);
        out.push_str("variants:\n");
        for (sel, v) in &m.variants {
            // Always single-quote selectors so numeric/float keys like '2.13' and '3' are strings.
            out.push_str(&format!("  '{}':\n", sel.replace('\'', "''")));
            if !v.scalac_options.is_empty() {
                render_string_list(out, "scalacOptions", &v.scalac_options, 4);
            }
            if !v.javac_options.is_empty() {
                render_string_list(out, "javacOptions", &v.javac_options, 4);
            }
            if !v.jvm_options.is_empty() {
                render_string_list(out, "jvmOptions", &v.jvm_options, 4);
            }
            if !v.env.is_empty() {
                render_string_map(out, "env", &v.env, 4);
            }
            if let Some(dirs) = &v.sources {
                render_string_list(out, "sources", dirs, 4);
            }
            if let Some(dirs) = &v.resources {
                render_string_list(out, "resources", dirs, 4);
            }
            if let Some(dirs) = &v.test_sources {
                render_string_list(out, "testSources", dirs, 4);
            }
            if let Some(dirs) = &v.test_resources {
                render_string_list(out, "testResources", dirs, 4);
            }
            for (key, map) in [
                ("dependencies", &v.dependencies),
                ("providedDependencies", &v.provided_dependencies),
                ("runtimeDependencies", &v.runtime_dependencies),
                ("testDependencies", &v.test_dependencies),
                ("compilerPlugins", &v.compiler_plugins),
            ] {
                if !map.is_empty() {
                    render_dep_map(out, key, map, 4);
                }
            }
        }
    }
}

fn render_repositories(out: &mut String, resolvers: &[ParsedResolver]) {
    out.push_str("repositories:\n");
    for r in resolvers {
        match &r.url {
            None => out.push_str(&format!("  - {}\n", r.id)),
            Some(url) => {
                out.push_str(&format!("  - id: {}\n", yaml_str(&r.id)));
                out.push_str(&format!("    url: {}\n", yaml_str(url)));
            }
        }
    }
}

fn render_string_list(out: &mut String, key: &str, items: &[String], indent: usize) {
    let pad = " ".repeat(indent);
    out.push_str(&format!("{pad}{key}:\n"));
    for item in items {
        out.push_str(&format!("{pad}  - {}\n", yaml_str(item)));
    }
}

fn render_string_map(out: &mut String, key: &str, map: &IndexMap<String, String>, indent: usize) {
    let pad = " ".repeat(indent);
    out.push_str(&format!("{pad}{key}:\n"));
    for (k, v) in map {
        out.push_str(&format!("{pad}  {}: {}\n", yaml_key(k), yaml_str(v)));
    }
}

fn render_dep_map(out: &mut String, key: &str, deps: &IndexMap<String, DepEntry>, indent: usize) {
    let pad = " ".repeat(indent);
    out.push_str(&format!("{pad}{key}:\n"));
    for (coord, entry) in deps {
        if entry.is_simple() {
            out.push_str(&format!("{pad}  {}: {}\n", yaml_key(coord), yaml_str(&entry.version)));
        } else {
            out.push_str(&format!("{pad}  {}:\n", yaml_key(coord)));
            out.push_str(&format!("{pad}    version: {}\n", yaml_str(&entry.version)));
            if !entry.exclude.is_empty() {
                let list: Vec<String> = entry.exclude.iter().map(|e| yaml_str(e)).collect();
                out.push_str(&format!("{pad}    exclude: [{}]\n", list.join(", ")));
            }
            if let Some(c) = &entry.classifier {
                out.push_str(&format!("{pad}    classifier: {}\n", yaml_str(c)));
            }
            if let Some(t) = entry.transitive {
                out.push_str(&format!("{pad}    transitive: {t}\n"));
            }
        }
    }
}

/// Formats a YAML mapping key safely (unquoted for plain coordinates like `org.typelevel::cats-core`).
fn yaml_key(s: &str) -> String {
    if is_safe_yaml_key(s) { s.to_string() } else { quote_yaml(s) }
}

fn is_safe_yaml_key(s: &str) -> bool {
    if s.is_empty() || is_yaml_reserved(s) || s.parse::<f64>().is_ok() {
        return false;
    }
    let first = s.chars().next().expect("non-empty");
    if !(first.is_ascii_alphanumeric() || first == '_') {
        return false;
    }
    if s.ends_with(':') || s.contains(": ") || s.contains(" #") {
        return false;
    }
    s.chars().all(|c| c.is_ascii_alphanumeric() || "._-:".contains(c))
}

/// Formats a YAML scalar string safely, quoting whenever YAML 1.2 could misinterpret it.
fn yaml_str(s: &str) -> String {
    if is_safe_plain_scalar(s) { s.to_string() } else { quote_yaml(s) }
}

fn is_safe_plain_scalar(s: &str) -> bool {
    if s.is_empty() || is_yaml_reserved(s) {
        return false;
    }
    // Numbers / floats (e.g. `1.0`, `3.0`, `17`) could be parsed as numeric; quote if purely numeric/float
    if s.parse::<f64>().is_ok() {
        return false;
    }
    let first = s.chars().next().expect("non-empty");
    // Leading indicators in YAML (note: `-deprecation` is safe in YAML if second char isn't space,
    // wait: `-foo` is a valid plain scalar in YAML 1.2, EXCEPT `- ` or `---`, and `:foo` or `*foo` etc. are not!)
    if matches!(
        first,
        '!' | '&'
            | '*'
            | '?'
            | ':'
            | '@'
            | '`'
            | '|'
            | '>'
            | '\''
            | '"'
            | '%'
            | '['
            | ']'
            | '{'
            | '}'
            | ','
            | '#'
            | ' '
    ) {
        return false;
    }
    if s == "-" || s.starts_with("- ") || s.starts_with("---") || s.starts_with("...") {
        return false;
    }
    if s.ends_with(' ') || s.ends_with(':') {
        return false;
    }
    if s.contains(": ") || s.contains(" #") || s.contains('\n') || s.contains('\r') || s.contains('\t') {
        return false;
    }
    if s.chars().any(|c| matches!(c, '[' | ']' | '{' | '}' | ',' | '"' | '\'' | '\\')) {
        return false;
    }
    true
}

fn is_yaml_reserved(s: &str) -> bool {
    matches!(
        s.to_ascii_lowercase().as_str(),
        "true" | "false" | "null" | "~" | "yes" | "no" | "on" | "off" | ".nan" | ".inf" | "-.inf" | "+.inf"
    )
}

fn quote_yaml(s: &str) -> String {
    if s.contains('\n') || s.contains('\r') || s.contains('\t') {
        // Double-quoted JSON-escaped string handles control characters cleanly
        serde_json::to_string(s).unwrap_or_else(|_| format!("'{}'", s.replace('\'', "''")))
    } else {
        format!("'{}'", s.replace('\'', "''"))
    }
}
