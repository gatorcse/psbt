//! Source/resource directory resolution, relative path formatting, and module glob discovery.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use scpm_model::diag::slash_path;
use scpm_model::platform::Platform;
use scpm_model::version::ScalaVersion;
use scpm_model::workspace::source_suffixes;

use super::super::ImportWarning;
use super::super::sbt_export::SbtProjectExport;
use super::deps::{has_classpath_project_dep, is_aggregate_injected_config, is_auto_scala_dep, is_internal_sbt_config};

fn has_project_content(root: &Path, rel_dir: &str, proj: &SbtProjectExport, depended_on_ids: &HashSet<&str>) -> bool {
    if proj.main_class.as_ref().is_some_and(|s| !s.trim().is_empty())
        || depended_on_ids.contains(proj.id.as_str())
        || proj.has_unmanaged_jars
        || proj.has_source_generators
        || proj.has_resource_generators
    {
        return true;
    }
    if proj.dependencies.iter().any(|d| has_classpath_project_dep(d.configuration.as_deref())) {
        return true;
    }
    let has_explicit_deps = proj.snapshots.iter().any(|s| {
        s.library_dependencies
            .iter()
            .any(|d| !is_auto_scala_dep(d) && !is_internal_sbt_config(d) && !is_aggregate_injected_config(d))
    });
    if has_explicit_deps {
        return true;
    }
    let root_norm = normalize_lexically(root);
    let mod_dir = if rel_dir == "." { root.to_path_buf() } else { root.join(rel_dir) };
    // Check both reported source/resource dirs (inside `root`, matching `compute_custom_dirs`)
    // and standard src/main + src/test under the project dir.
    let mut source_dirs: Vec<PathBuf> = vec![
        mod_dir.join("src/main/scala"),
        mod_dir.join("src/main/java"),
        mod_dir.join("src/test/scala"),
        mod_dir.join("src/test/java"),
    ];
    let mut resource_dirs: Vec<PathBuf> = vec![mod_dir.join("src/main/resources"), mod_dir.join("src/test/resources")];
    for snap in &proj.snapshots {
        for d in snap.compile_source_dirs.iter().chain(&snap.test_source_dirs) {
            let abs = normalize_lexically(Path::new(d));
            if abs.starts_with(&root_norm) {
                source_dirs.push(abs);
            }
        }
        for d in snap.compile_resource_dirs.iter().chain(&snap.test_resource_dirs) {
            let abs = normalize_lexically(Path::new(d));
            if abs.starts_with(&root_norm) {
                resource_dirs.push(abs);
            }
        }
    }
    source_dirs.into_iter().any(|d| dir_has_source_files(&d))
        || resource_dirs.into_iter().any(|d| dir_has_any_files(&d))
}

pub(super) fn is_empty_aggregate(
    root: &Path,
    rel_dir: &str,
    proj: &SbtProjectExport,
    depended_on_ids: &HashSet<&str>,
) -> bool {
    !proj.aggregate.is_empty() && !has_project_content(root, rel_dir, proj, depended_on_ids)
}

pub(super) fn is_empty_non_aggregate(
    root: &Path,
    rel_dir: &str,
    proj: &SbtProjectExport,
    depended_on_ids: &HashSet<&str>,
) -> bool {
    proj.aggregate.is_empty() && !has_project_content(root, rel_dir, proj, depended_on_ids)
}

fn dir_has_source_files(dir: &Path) -> bool {
    dir_has_matching_file(dir, |path| {
        path.extension().and_then(|e| e.to_str()).is_some_and(|ext| matches!(ext, "scala" | "java" | "sc"))
    })
}

fn dir_has_any_files(dir: &Path) -> bool {
    dir_has_matching_file(dir, |_| true)
}

fn dir_has_matching_file(dir: &Path, pred: impl Fn(&Path) -> bool + Copy) -> bool {
    let Ok(entries) = fs::read_dir(dir) else { return false };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if dir_has_matching_file(&path, pred) {
                return true;
            }
        } else if path.is_file() && pred(&path) {
            return true;
        }
    }
    false
}

pub(super) fn relative_dir(export_root: &Path, actual_root: &Path, target: &Path) -> Option<String> {
    if let Ok(rel) = target.strip_prefix(export_root) {
        return Some(if rel.as_os_str().is_empty() { ".".into() } else { slash_path(rel) });
    }
    if let Ok(rel) = target.strip_prefix(actual_root) {
        return Some(if rel.as_os_str().is_empty() { ".".into() } else { slash_path(rel) });
    }
    None
}

pub(super) fn default_source_dirs(
    mod_dir: &Path,
    scope_dir: &str,
    platform: Platform,
    scala: Option<&ScalaVersion>,
) -> Vec<PathBuf> {
    let mut dirs = vec![mod_dir.join(format!("src/{scope_dir}/scala")), mod_dir.join(format!("src/{scope_dir}/java"))];
    for suffix in source_suffixes(platform, scala) {
        let d = mod_dir.join(format!("src/{scope_dir}/scala-{suffix}"));
        if d.is_dir() {
            dirs.push(d);
        }
    }
    dirs
}

pub(super) fn compute_custom_dirs(
    proj_id: &str,
    field: &str,
    root: &Path,
    mod_dir_abs: &Path,
    actual: &[String],
    defaults: &[PathBuf],
    warnings: &mut Vec<ImportWarning>,
) -> Option<Vec<String>> {
    if actual.is_empty() {
        return None;
    }
    let default_set: BTreeSet<PathBuf> = defaults.iter().map(|p| normalize_lexically(p)).collect();
    let mut extra_present = false;
    let mut resolved = Vec::new();

    for raw in actual {
        let abs = normalize_lexically(Path::new(raw));
        if !abs.starts_with(root) {
            warnings.push(ImportWarning {
                scope: proj_id.to_string(),
                message: format!("dropped `{field}` directory `{raw}` because it is outside the workspace root"),
                help: None,
            });
            continue;
        }
        let is_default = default_set.contains(&abs);
        if !is_default {
            if !abs.exists() {
                // Skip non-existent custom dirs that sbt plugins never populated.
                continue;
            }
            extra_present = true;
        } else if !abs.exists() {
            // Keep default entry only if we end up emitting an explicit list and it exists.
            continue;
        }
        if let Some(rel) = relative_from_module(mod_dir_abs, &abs) {
            resolved.push(rel);
        }
    }

    if !extra_present {
        return None;
    }
    // Deduplicate preserving order.
    let mut seen = BTreeSet::new();
    resolved.retain(|p| seen.insert(p.clone()));
    Some(resolved)
}

fn relative_from_module(from: &Path, to: &Path) -> Option<String> {
    if let Ok(rel) = to.strip_prefix(from) {
        return Some(if rel.as_os_str().is_empty() { ".".into() } else { slash_path(rel) });
    }
    let from_norm = normalize_lexically(from);
    let to_norm = normalize_lexically(to);
    let from_c: Vec<_> = from_norm.components().collect();
    let to_c: Vec<_> = to_norm.components().collect();
    let common = from_c.iter().zip(to_c.iter()).take_while(|(a, b)| a == b).count();
    if common == 0 {
        return None;
    }
    let mut parts = Vec::new();
    for _ in common..from_c.len() {
        parts.push("..".to_string());
    }
    for c in &to_c[common..] {
        if let Component::Normal(s) = c {
            parts.push(s.to_string_lossy().into_owned());
        }
    }
    if parts.is_empty() { Some(".".into()) } else { Some(parts.join("/")) }
}

fn normalize_lexically(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

pub(super) fn compute_modules_patterns(root: &Path, non_root_dirs: &[String]) -> Vec<String> {
    if non_root_dirs.is_empty() {
        return Vec::new();
    }
    let mut parents: BTreeSet<String> = BTreeSet::new();
    let mut direct_under_parent = true;
    for dir in non_root_dirs {
        let p = Path::new(dir);
        let parent = p.parent().and_then(|x| x.to_str()).unwrap_or("");
        if parent.is_empty() || parent.contains('/') {
            direct_under_parent = false;
            break;
        }
        parents.insert(parent.to_string());
    }
    if direct_under_parent && parents.len() == 1 {
        let parent = parents.into_iter().next().unwrap();
        let expected: BTreeSet<String> = non_root_dirs.iter().cloned().collect();
        let parent_abs = root.join(&parent);
        let extra_scpm_dir = fs::read_dir(&parent_abs).ok().is_some_and(|entries| {
            entries.flatten().any(|e| {
                let p = e.path();
                if p.is_dir() && p.join("scpm.yaml").is_file() {
                    let rel = format!("{parent}/{}", e.file_name().to_string_lossy());
                    !expected.contains(&rel)
                } else {
                    false
                }
            })
        });
        if !extra_scpm_dir {
            return vec![format!("{parent}/*")];
        }
    }
    let mut sorted: Vec<String> = non_root_dirs.to_vec();
    sorted.sort();
    sorted.dedup();
    sorted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_modules_glob_for_parent_dir() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(
            compute_modules_patterns(tmp.path(), &["modules/core".into(), "modules/app".into()]),
            vec!["modules/*"]
        );
        assert_eq!(compute_modules_patterns(tmp.path(), &["core".into(), "app".into()]), vec!["app", "core"]);
    }
}
