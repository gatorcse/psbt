//! Cross-version snapshot normalization and `ModuleFile` / variant overlay diffing.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use indexmap::IndexMap;

use scpm_model::config::{DepSpec, ModuleFile, OneOrMany};
use scpm_model::platform::Platform;
use scpm_model::version::{ScalaVersion, Ver, VersionSpec};
use scpm_model::workspace::DepScope;

use super::super::ImportWarning;
use super::super::sbt_export::{SbtProjectExport, SbtVariantSnapshot};
use super::deps::{
    build_dep_spec, format_coord, has_classpath_project_dep, is_auto_scala_dep, is_internal_sbt_config,
    parse_external_dep_scopes, parse_project_dep_scopes,
};
use super::options::{clean_scalac_options, diff_option_lists, extract_javac_release, strip_semanticdb_flags};
use super::sources::{compute_custom_dirs, default_source_dirs};

#[derive(Debug, Clone)]
pub(super) struct NormalizedSnapshot {
    pub scala: Option<ScalaVersion>,
    pub dependencies: IndexMap<String, DepSpec>,
    pub provided_dependencies: IndexMap<String, DepSpec>,
    pub runtime_dependencies: IndexMap<String, DepSpec>,
    pub test_dependencies: IndexMap<String, DepSpec>,
    pub compiler_plugins: IndexMap<String, DepSpec>,
    pub scalac_options: Vec<String>,
    pub javac_options: Vec<String>,
    pub release: Option<Ver>,
    pub sources: Option<Vec<String>>,
    pub resources: Option<Vec<String>>,
    pub test_sources: Option<Vec<String>>,
    pub test_resources: Option<Vec<String>>,
    pub had_semanticdb: bool,
}

impl NormalizedSnapshot {
    pub(super) fn scope_map(&self, scope: DepScope) -> &IndexMap<String, DepSpec> {
        match scope {
            DepScope::Compile => &self.dependencies,
            DepScope::Provided => &self.provided_dependencies,
            DepScope::Runtime => &self.runtime_dependencies,
            DepScope::Test => &self.test_dependencies,
            DepScope::Plugin => &self.compiler_plugins,
        }
    }

    pub(super) fn scope_map_mut(&mut self, scope: DepScope) -> &mut IndexMap<String, DepSpec> {
        match scope {
            DepScope::Compile => &mut self.dependencies,
            DepScope::Provided => &mut self.provided_dependencies,
            DepScope::Runtime => &mut self.runtime_dependencies,
            DepScope::Test => &mut self.test_dependencies,
            DepScope::Plugin => &mut self.compiler_plugins,
        }
    }

    pub(super) fn all_dep_maps(&self) -> [&IndexMap<String, DepSpec>; 5] {
        [
            &self.dependencies,
            &self.provided_dependencies,
            &self.runtime_dependencies,
            &self.test_dependencies,
            &self.compiler_plugins,
        ]
    }

    pub(super) fn all_dep_maps_mut(&mut self) -> [&mut IndexMap<String, DepSpec>; 5] {
        [
            &mut self.dependencies,
            &mut self.provided_dependencies,
            &mut self.runtime_dependencies,
            &mut self.test_dependencies,
            &mut self.compiler_plugins,
        ]
    }
}

fn module_file_scope_mut(file: &mut ModuleFile, scope: DepScope) -> &mut IndexMap<String, DepSpec> {
    match scope {
        DepScope::Compile => &mut file.dependencies,
        DepScope::Provided => &mut file.provided_dependencies,
        DepScope::Runtime => &mut file.runtime_dependencies,
        DepScope::Test => &mut file.test_dependencies,
        DepScope::Plugin => &mut file.compiler_plugins,
    }
}

pub(super) fn normalize_snapshots(
    proj: &SbtProjectExport,
    java_only: bool,
    root: &Path,
    mod_dir_abs: &Path,
    sbt_to_module: &HashMap<String, String>,
    skipped_projects: &HashMap<String, String>,
    warnings: &mut Vec<ImportWarning>,
) -> Vec<NormalizedSnapshot> {
    let raw_snaps: Vec<&SbtVariantSnapshot> =
        if proj.snapshots.is_empty() { Vec::new() } else { proj.snapshots.iter().collect() };

    // Filter out unsupported Scala versions and deduplicate same binary version.
    let mut selected: Vec<(Option<ScalaVersion>, &SbtVariantSnapshot)> = Vec::new();
    if java_only {
        if let Some(first) = raw_snaps.first() {
            selected.push((None, *first));
        }
    } else {
        let mut by_binary: IndexMap<String, Vec<(ScalaVersion, &SbtVariantSnapshot)>> = IndexMap::new();
        for snap in raw_snaps {
            let Some(ver) = snap.scala_version.as_deref() else { continue };
            match ScalaVersion::parse(ver) {
                Ok(sv) => {
                    by_binary.entry(sv.binary.clone()).or_default().push((sv, snap));
                }
                Err(e) => {
                    warnings.push(ImportWarning {
                        scope: proj.id.clone(),
                        message: format!("skipped Scala version `{ver}`: {e}"),
                        help: None,
                    });
                }
            }
        }
        for (bin, mut list) in by_binary {
            if list.len() > 1 {
                let picked_idx = proj
                    .scala_version
                    .as_deref()
                    .and_then(|cur| list.iter().position(|(sv, _)| sv.full == cur))
                    .unwrap_or(list.len() - 1);
                let picked = list.swap_remove(picked_idx);
                let dropped: Vec<String> = list.into_iter().map(|(sv, _)| sv.full).collect();
                warnings.push(ImportWarning {
                    scope: proj.id.clone(),
                    message: format!(
                        "multiple Scala {bin}.x versions ({}) were collapsed to `{}` (scpm allows one version per binary series)",
                        dropped.join(", "),
                        picked.0.full
                    ),
                    help: None,
                });
                selected.push((Some(picked.0), picked.1));
            } else if let Some((sv, snap)) = list.pop() {
                selected.push((Some(sv), snap));
            }
        }
    }

    if selected.is_empty() {
        // Fallback so every surviving module has at least one variant.
        let fallback_scala =
            if java_only { None } else { proj.scala_version.as_deref().and_then(|v| ScalaVersion::parse(v).ok()) };
        let empty = SbtVariantSnapshot::default();
        return vec![convert_one_snapshot(
            proj,
            fallback_scala,
            &empty,
            root,
            mod_dir_abs,
            sbt_to_module,
            skipped_projects,
            warnings,
        )];
    }

    selected
        .into_iter()
        .map(|(sv, snap)| {
            convert_one_snapshot(proj, sv, snap, root, mod_dir_abs, sbt_to_module, skipped_projects, warnings)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn convert_one_snapshot(
    proj: &SbtProjectExport,
    scala: Option<ScalaVersion>,
    snap: &SbtVariantSnapshot,
    root: &Path,
    mod_dir_abs: &Path,
    sbt_to_module: &HashMap<String, String>,
    skipped_projects: &HashMap<String, String>,
    warnings: &mut Vec<ImportWarning>,
) -> NormalizedSnapshot {
    let mut out = NormalizedSnapshot {
        scala,
        dependencies: IndexMap::new(),
        provided_dependencies: IndexMap::new(),
        runtime_dependencies: IndexMap::new(),
        test_dependencies: IndexMap::new(),
        compiler_plugins: IndexMap::new(),
        scalac_options: Vec::new(),
        javac_options: Vec::new(),
        release: None,
        sources: None,
        resources: None,
        test_sources: None,
        test_resources: None,
        had_semanticdb: false,
    };

    collect_project_deps(proj, sbt_to_module, skipped_projects, &mut out, warnings);
    out.had_semanticdb |= collect_external_deps(proj, snap, &mut out, warnings);

    // Options and release target lifting.
    if !snap.test_scalac_options.is_empty() && snap.test_scalac_options != snap.scalac_options {
        warnings.push(ImportWarning {
            scope: proj.id.clone(),
            message:
                "`Test / scalacOptions` differs from `Compile / scalacOptions`; scpm applies `scalacOptions` to both"
                    .into(),
            help: None,
        });
    }
    if !snap.test_javac_options.is_empty() && snap.test_javac_options != snap.javac_options {
        warnings.push(ImportWarning {
            scope: proj.id.clone(),
            message: "`Test / javacOptions` differs from `Compile / javacOptions`; scpm applies `javacOptions` to both"
                .into(),
            help: None,
        });
    }

    let (cleaned_scalac, scalac_release, scalac_semdb) = clean_scalac_options(&proj.id, &snap.scalac_options, warnings);
    out.had_semanticdb |= scalac_semdb;
    let (cleaned_javac, javac_release) = extract_javac_release(&snap.javac_options);

    let (scalac_options, javac_options, release) = match (scalac_release, javac_release) {
        (Some(sr), Some(jr)) if sr != jr => {
            warnings.push(ImportWarning {
                scope: proj.id.clone(),
                message: format!(
                    "`scalacOptions` release (`{sr}`) differs from `javacOptions` `--release` (`{jr}`); kept raw compiler flags"
                ),
                help: None,
            });
            (strip_semanticdb_flags(&snap.scalac_options), snap.javac_options.clone(), None)
        }
        (Some(r), _) | (_, Some(r)) => (cleaned_scalac, cleaned_javac, Some(Ver(r))),
        (None, None) => (cleaned_scalac, cleaned_javac, None),
    };
    out.scalac_options = scalac_options;
    out.javac_options = javac_options;
    out.release = release;

    // Source and resource directories.
    let platform = Platform::Jvm;
    let scala_ref = out.scala.as_ref();
    out.sources = compute_custom_dirs(
        &proj.id,
        "sources",
        root,
        mod_dir_abs,
        &snap.compile_source_dirs,
        &default_source_dirs(mod_dir_abs, "main", platform, scala_ref),
        warnings,
    );
    out.resources = compute_custom_dirs(
        &proj.id,
        "resources",
        root,
        mod_dir_abs,
        &snap.compile_resource_dirs,
        &[mod_dir_abs.join("src/main/resources")],
        warnings,
    );
    out.test_sources = compute_custom_dirs(
        &proj.id,
        "testSources",
        root,
        mod_dir_abs,
        &snap.test_source_dirs,
        &default_source_dirs(mod_dir_abs, "test", platform, scala_ref),
        warnings,
    );
    out.test_resources = compute_custom_dirs(
        &proj.id,
        "testResources",
        root,
        mod_dir_abs,
        &snap.test_resource_dirs,
        &[mod_dir_abs.join("src/test/resources")],
        warnings,
    );

    out
}

fn collect_project_deps(
    proj: &SbtProjectExport,
    sbt_to_module: &HashMap<String, String>,
    skipped_projects: &HashMap<String, String>,
    out: &mut NormalizedSnapshot,
    warnings: &mut Vec<ImportWarning>,
) {
    for dep in &proj.dependencies {
        if let Some(target_mod) = sbt_to_module.get(&dep.project) {
            let scopes =
                parse_project_dep_scopes(&proj.id, &dep.project, target_mod, dep.configuration.as_deref(), warnings);
            for (sc, target_test) in scopes {
                let spec = if target_test { "workspace:test" } else { "workspace:*" };
                out.scope_map_mut(DepScope::from_scope(sc))
                    .insert(target_mod.clone(), DepSpec::Version(Ver(spec.into())));
            }
        } else if !has_classpath_project_dep(dep.configuration.as_deref()) {
            let _ =
                parse_project_dep_scopes(&proj.id, &dep.project, &dep.project, dep.configuration.as_deref(), warnings);
        } else if let Some(reason) = skipped_projects.get(&dep.project) {
            warnings.push(ImportWarning {
                scope: proj.id.clone(),
                message: format!("dropped dependency on skipped project `{}` ({reason})", dep.project),
                help: None,
            });
        } else {
            warnings.push(ImportWarning {
                scope: proj.id.clone(),
                message: format!("dropped dependency on unknown sbt project `{}`", dep.project),
                help: None,
            });
        }
    }
}

fn collect_external_deps(
    proj: &SbtProjectExport,
    snap: &SbtVariantSnapshot,
    out: &mut NormalizedSnapshot,
    warnings: &mut Vec<ImportWarning>,
) -> bool {
    // Track first declared version per coordinate so conflicting versions across scopes don't fail load.
    let mut seen_coords: HashMap<String, (DepScope, String)> = HashMap::new();
    let mut had_semanticdb = false;

    for dep in &snap.library_dependencies {
        if is_internal_sbt_config(dep) {
            continue;
        }
        if proj.auto_scala_library && is_auto_scala_dep(dep) {
            continue;
        }
        if dep.organization == "org.scalameta" && dep.name == "semanticdb-scalac" {
            had_semanticdb = true;
            continue;
        }

        let Some(scopes) = parse_external_dep_scopes(&proj.id, dep, warnings) else { continue };
        let Some(coord_str) = format_coord(&proj.id, dep, out.scala.as_ref(), out.scala.is_some(), warnings) else {
            continue;
        };
        let rev = dep.revision.trim();
        match VersionSpec::parse(rev) {
            Ok(VersionSpec::Exact { .. }) => {}
            _ => {
                warnings.push(ImportWarning {
                    scope: proj.id.clone(),
                    message: format!(
                        "skipped `{coord_str}` with non-exact version `{rev}` (scpm requires exact versions)"
                    ),
                    help: Some("pin an exact version in `scpm.yaml` or `scpm-workspace.yaml` `catalog:`".into()),
                });
                continue;
            }
        }

        let spec = build_dep_spec(dep, rev);
        for sc in scopes {
            if sc != DepScope::Plugin {
                if let Some((prev_scope, prev_ver)) = seen_coords.get(&coord_str) {
                    if prev_ver != rev {
                        warnings.push(ImportWarning {
                            scope: proj.id.clone(),
                            message: format!(
                                "`{coord_str}` has conflicting versions `{prev_ver}` ({prev_scope:?}) and `{rev}` ({sc:?}); kept `{prev_ver}`"
                            ),
                            help: None,
                        });
                        continue;
                    }
                } else {
                    seen_coords.insert(coord_str.clone(), (sc, rev.to_string()));
                }
            }

            out.scope_map_mut(sc).insert(coord_str.clone(), spec.clone());
        }
    }

    had_semanticdb
}

pub(super) fn build_module_file(
    snapshots: &[NormalizedSnapshot],
    java_only: bool,
    ws_default_scala: Option<&str>,
) -> ModuleFile {
    let mut file = ModuleFile::default();
    if java_only {
        file.scala = Some(OneOrMany::One(Ver("none".into())));
    } else {
        let versions: Vec<String> =
            snapshots.iter().filter_map(|s| s.scala.as_ref().map(|sv| sv.full.clone())).collect();
        if versions.len() == 1 {
            if ws_default_scala != Some(versions[0].as_str()) {
                file.scala = Some(OneOrMany::One(Ver(versions[0].clone())));
            }
        } else if !versions.is_empty() {
            file.scala = Some(OneOrMany::Many(versions.into_iter().map(Ver).collect()));
        }
    }

    if snapshots.len() == 1 {
        let s = &snapshots[0];
        file.dependencies = s.dependencies.clone();
        file.provided_dependencies = s.provided_dependencies.clone();
        file.runtime_dependencies = s.runtime_dependencies.clone();
        file.test_dependencies = s.test_dependencies.clone();
        file.compiler_plugins = s.compiler_plugins.clone();
        file.scalac_options = s.scalac_options.clone();
        file.javac_options = s.javac_options.clone();
        file.release = s.release.clone();
        file.sources = s.sources.clone();
        file.resources = s.resources.clone();
        file.test_sources = s.test_sources.clone();
        file.test_resources = s.test_resources.clone();
        return file;
    }

    // Multi-variant diffing across Scala versions.
    let mut overlays: Vec<(String, ModuleFile)> = snapshots
        .iter()
        .map(|s| {
            let sel = s.scala.as_ref().map(|sv| sv.binary.clone()).unwrap_or_else(|| "jvm".into());
            (sel, ModuleFile::default())
        })
        .collect();

    for scope in DepScope::ALL {
        diff_dep_scope(snapshots, scope, &mut file, &mut overlays);
    }

    // Diff scalacOptions & javacOptions keeping multi-token flag pairs together.
    let (base_scalac, per_scalac) =
        diff_option_lists(&snapshots.iter().map(|s| s.scalac_options.as_slice()).collect::<Vec<_>>());
    file.scalac_options = base_scalac;
    for (v_idx, specific) in per_scalac.into_iter().enumerate() {
        overlays[v_idx].1.scalac_options = specific;
    }

    let (base_javac, per_javac) =
        diff_option_lists(&snapshots.iter().map(|s| s.javac_options.as_slice()).collect::<Vec<_>>());
    file.javac_options = base_javac;
    for (v_idx, specific) in per_javac.into_iter().enumerate() {
        overlays[v_idx].1.javac_options = specific;
    }

    // Diff release.
    let first_rel = &snapshots[0].release;
    if snapshots.iter().all(|s| &s.release == first_rel) {
        file.release = first_rel.clone();
    } else {
        for (v_idx, s) in snapshots.iter().enumerate() {
            overlays[v_idx].1.release = s.release.clone();
        }
    }

    // Diff sources/resources.
    diff_opt_vec(&snapshots.iter().map(|s| &s.sources).collect::<Vec<_>>(), &mut file.sources, |v_idx, val| {
        overlays[v_idx].1.sources = val
    });
    diff_opt_vec(&snapshots.iter().map(|s| &s.resources).collect::<Vec<_>>(), &mut file.resources, |v_idx, val| {
        overlays[v_idx].1.resources = val
    });
    diff_opt_vec(
        &snapshots.iter().map(|s| &s.test_sources).collect::<Vec<_>>(),
        &mut file.test_sources,
        |v_idx, val| overlays[v_idx].1.test_sources = val,
    );
    diff_opt_vec(
        &snapshots.iter().map(|s| &s.test_resources).collect::<Vec<_>>(),
        &mut file.test_resources,
        |v_idx, val| overlays[v_idx].1.test_resources = val,
    );

    for (sel, overlay) in overlays {
        if !is_empty_module_overlay(&overlay) {
            file.variants.insert(sel, overlay);
        }
    }

    file
}

fn diff_dep_scope(
    snapshots: &[NormalizedSnapshot],
    scope: DepScope,
    base_file: &mut ModuleFile,
    overlays: &mut [(String, ModuleFile)],
) {
    let snaps_maps: Vec<&IndexMap<String, DepSpec>> = snapshots.iter().map(|s| s.scope_map(scope)).collect();
    let mut all_keys = Vec::new();
    let mut seen = BTreeSet::new();
    for m in &snaps_maps {
        for k in m.keys() {
            if seen.insert(k.clone()) {
                all_keys.push(k.clone());
            }
        }
    }
    for key in all_keys {
        let first = snaps_maps[0].get(&key);
        let all_equal = first.is_some() && snaps_maps.iter().all(|m| m.get(&key) == first);
        if all_equal {
            module_file_scope_mut(base_file, scope).insert(key, first.unwrap().clone());
        } else {
            for (v_idx, m) in snaps_maps.iter().enumerate() {
                if let Some(val) = m.get(&key) {
                    module_file_scope_mut(&mut overlays[v_idx].1, scope).insert(key.clone(), val.clone());
                }
            }
        }
    }
}

fn diff_opt_vec(
    snaps: &[&Option<Vec<String>>],
    base_out: &mut Option<Vec<String>>,
    mut set_overlay: impl FnMut(usize, Option<Vec<String>>),
) {
    let first = snaps[0];
    if snaps.iter().all(|s| *s == first) {
        *base_out = first.clone();
    } else {
        for (i, s) in snaps.iter().enumerate() {
            set_overlay(i, (*s).clone());
        }
    }
}

fn is_empty_module_overlay(m: &ModuleFile) -> bool {
    m.dependencies.is_empty()
        && m.provided_dependencies.is_empty()
        && m.runtime_dependencies.is_empty()
        && m.test_dependencies.is_empty()
        && m.compiler_plugins.is_empty()
        && m.scalac_options.is_empty()
        && m.javac_options.is_empty()
        && m.release.is_none()
        && m.sources.is_none()
        && m.resources.is_none()
        && m.test_sources.is_none()
        && m.test_resources.is_none()
}
