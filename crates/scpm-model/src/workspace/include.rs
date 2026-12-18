//! Root delegation is a partition of the workspace declarations. Parse each
//! document independently to retain source locations and exact version text.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path};

use indexmap::IndexMap;
use serde_yaml_ng::Value;

use super::{Diagnostic, Diagnostics, MODULE_FILE, RootModule, WORKSPACE_FILE, Workspace, WorkspaceFile, parse_file};
use crate::config::{NAMED_SETTINGS, WHOLE_SETTINGS};
use crate::diag::slash_path;

impl WorkspaceFile {
    /// An exact key, a whole named entry, or its containing map.
    pub fn delegated_file(&self, key: &str) -> Option<&str> {
        let top = key.split_once('.').map_or(key, |(top, _)| top);
        self.include.iter().find_map(|(file, keys)| keys.iter().any(|k| k == key || k == top).then_some(file.as_str()))
    }

    pub(super) fn diagnostic_file(&self, path: &str) -> Option<&str> {
        let mut parts = path.split(['.', '[']);
        let top = parts.next()?;
        if let Some(name) = parts.next() {
            self.delegated_file(&format!("{top}.{name}"))
        } else {
            self.delegated_file(top)
        }
    }
}

impl Workspace {
    /// Workspace-relative manifest for a whole key or a complete named entry.
    pub fn setting_file(&self, key: &str) -> &str {
        self.config.delegated_file(key).unwrap_or_else(|| self.settings_file())
    }

    /// Recheck the path policy before a transaction reads or writes its inputs.
    pub fn validate_includes(&self) -> Result<(), Diagnostics> {
        for file in self.config.include.keys() {
            checked_path(&self.root, file, self.settings_file())?;
        }
        Ok(())
    }
}

fn checked_path(root: &Path, file: &str, manifest: &str) -> Result<String, Diagnostic> {
    let err = |reason: &str| {
        Diagnostic::new(format!("cannot include {file:?}: {reason}")).in_file(manifest).at_key("include")
    };
    let mut current = root.to_owned();
    if file.is_empty() || file.contains([':', '\\', '*', '?', '[', ']']) || file.ends_with('/') {
        return Err(err("expected a relative local file path without globs"));
    }
    for part in Path::new(file).components() {
        match part {
            Component::CurDir => continue,
            Component::Normal(name) => current.push(name),
            _ => return Err(err("expected a relative path inside the workspace without '..'")),
        }
        let meta = fs::symlink_metadata(&current).map_err(|e| err(&e.to_string()))?;
        if meta.is_symlink() {
            return Err(err("symlink traversal is not allowed"));
        }
        if !meta.is_dir() && !meta.is_file() {
            return Err(err("expected a regular file"));
        }
    }
    if !current.is_file() {
        return Err(err("expected a regular file"));
    }
    let rel = current.strip_prefix(root).expect("only normal components were appended");
    if rel == Path::new(manifest) || rel == Path::new("scpm-lock.yaml") {
        return Err(err("a manifest or lockfile cannot also be an included file"));
    }
    Ok(slash_path(rel))
}

fn named(key: &str) -> bool {
    NAMED_SETTINGS.contains(&key)
}

fn check_key(key: &str) -> Result<(), &'static str> {
    if key.trim().is_empty() || key.contains(['*', '?', '[', ']']) {
        return Err("expected an explicit workspace key");
    }
    match key.split_once('.') {
        Some((top, name)) if named(top) && !name.trim().is_empty() && !name.contains('.') => Ok(()),
        Some(_) => Err("only whole workspace keys or complete named entries can be delegated"),
        None if matches!(key, "$schema" | "scpm" | "modules" | "include") => Err("must stay in the root manifest"),
        None if named(key) || WHOLE_SETTINGS.contains(&key) => Ok(()),
        None => Err("unknown workspace setting"),
    }
}

pub(super) fn load(
    root: &Path,
    config: &mut WorkspaceFile,
    raw: &mut Value,
    module: Option<&RootModule>,
    dirs: &[std::path::PathBuf],
    read: &mut dyn FnMut(&Path) -> std::io::Result<String>,
) -> Result<(), Diagnostics> {
    let manifest = if module.is_some() { MODULE_FILE } else { WORKSPACE_FILE };
    let invalid = |msg: String| Diagnostic::new(msg).in_file(manifest).at_key("include");
    // The single-file split leaves shared fields such as boms in the module half.
    let local = module
        .map(|m| serde_yaml_ng::from_str::<Value>(&m.text))
        .transpose()
        .map_err(|e| Diagnostic::from_yaml_syntax(Path::new(manifest), e))?;
    let mut owners = BTreeMap::<String, String>::new();
    let mut files = IndexMap::new();
    for (file, keys) in std::mem::take(&mut config.include) {
        let file = checked_path(root, &file, manifest)?;
        if keys.is_empty() || files.contains_key(&file) {
            return Err(invalid(format!("include {file:?} must appear once with a nonempty list of settings")).into());
        }
        for key in &keys {
            check_key(key).map_err(|reason| invalid(format!("{key:?} in {file}: {reason}")))?;
            let (top, name) = key.split_once('.').map_or((key.as_str(), None), |(t, n)| (t, Some(n)));
            // split_single_text already separated module-only ide.primary.
            if [Some(&*raw), local.as_ref().filter(|_| top != "ide")]
                .into_iter()
                .flatten()
                .any(|doc| doc.get(top).is_some_and(|v| name.is_none_or(|n| v.get(n).is_some())))
            {
                return Err(invalid(format!("{key:?} is defined inline in {manifest} and delegated to {file}")).into());
            }
            if let Some((other, owner)) = owners.iter().find(|(other, _)| {
                other.as_str() == key
                    || other.as_str() == top
                    || (name.is_none() && other.split('.').next() == Some(top))
            }) {
                return Err(invalid(format!(
                    "overlapping include owners for {other:?} in {owner} and {key:?} in {file}"
                ))
                .into());
            }
            owners.insert(key.clone(), file.clone());
        }
        files.insert(file, keys);
    }
    for dir in dirs {
        let path = dir.join(MODULE_FILE);
        if files.contains_key(&slash_path(&path)) {
            return Err(Diagnostic::new("a module manifest cannot also be an included file").in_file(path).into());
        }
    }
    for (file, keys) in &files {
        let (mut part, doc) = parse_file::<WorkspaceFile>(root, &root.join(file), read)?;
        validate_document(&doc, file, manifest, keys)?;
        for key in doc.as_mapping().expect("validated include mapping").keys() {
            assign(config, &mut part, key.as_str().expect("validated setting name"));
        }
        // Only presets need the original YAML tags for the module merge.
        if let Some(presets) = doc.get("presets").and_then(Value::as_mapping) {
            let target = raw
                .as_mapping_mut()
                .expect("validated workspace mapping")
                .entry("presets".into())
                .or_insert_with(|| Value::Mapping(Default::default()));
            let target = target
                .as_mapping_mut()
                .ok_or_else(|| Diagnostic::new("presets must be a mapping").in_file(manifest).at_key("presets"))?;
            for (name, value) in presets {
                target.insert(name.clone(), value.clone());
            }
        }
    }
    config.include = files;
    Ok(())
}

/// Every declaration must match exactly one request from the root.
fn validate_document(doc: &Value, file: &str, manifest: &str, keys: &[String]) -> Result<(), Diagnostic> {
    let invalid = |key: &str, reason: &str| Diagnostic::new(format!("{key:?} {reason}")).in_file(file).at_key(key);
    let unowned = |key: &str| invalid(key, &format!("is not delegated by {manifest}"));
    let entries = doc.as_mapping().ok_or_else(|| invalid("document", "must be a mapping"))?;
    let mut missing = keys.iter().map(String::as_str).collect::<BTreeSet<_>>();
    for (top, value) in entries {
        let top = top.as_str().ok_or_else(|| invalid("key", "must be a string"))?;
        if top == "include" {
            return Err(invalid(top, "recursive includes are not allowed"));
        }
        if missing.remove(top) {
            continue;
        }
        let Some(map) = value.as_mapping().filter(|map| named(top) && !map.is_empty()) else {
            return Err(unowned(top));
        };
        for name in map.keys() {
            let name = name.as_str().ok_or_else(|| invalid(top, "requires a string entry name"))?;
            let key = format!("{top}.{name}");
            if !missing.remove(key.as_str()) {
                return Err(unowned(&key));
            }
        }
    }
    if let Some(key) = missing.first() {
        return Err(invalid(key, &format!("is missing but was delegated by {manifest}")));
    }
    Ok(())
}

/// Move already-parsed values without round-tripping YAML scalars or applying
/// preset merge semantics. Named entries have been checked for disjointness.
fn assign(dst: &mut WorkspaceFile, src: &mut WorkspaceFile, key: &str) {
    match key {
        "catalogs" => dst.catalogs.append(&mut src.catalogs),
        "bundles" => dst.bundles.append(&mut src.bundles),
        "presets" => dst.presets.append(&mut src.presets),
        "settings" => dst.settings.append(&mut src.settings),
        "tasks" => dst.tasks.append(&mut src.tasks),
        "pipelines" => dst.pipelines.append(&mut src.pipelines),
        "organization" => dst.organization = src.organization.take(),
        "toolchain" => dst.toolchain = std::mem::take(&mut src.toolchain),
        "repositories" => dst.repositories = std::mem::take(&mut src.repositories),
        "catalog" => dst.catalog = std::mem::take(&mut src.catalog),
        "boms" => dst.boms = std::mem::take(&mut src.boms),
        "overrides" => dst.overrides = std::mem::take(&mut src.overrides),
        "pipelineBase" => dst.pipeline_base = src.pipeline_base.take(),
        "policy" => dst.policy = std::mem::take(&mut src.policy),
        "versioning" => dst.versioning = src.versioning.take(),
        "testWorkingDir" => dst.test_working_dir = src.test_working_dir.take(),
        "lock" => dst.lock = std::mem::take(&mut src.lock),
        "ide" => dst.ide = src.ide.take(),
        _ => unreachable!("workspace parser and root-only checks validated the key"),
    }
}
