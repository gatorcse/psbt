//! Explicit composition. A selection copies a complete value and records every
//! provider. It never enters the recursive preset merge.
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use indexmap::IndexMap;
use serde_yaml_ng::Value;

use super::{Diagnostic, Diagnostics, SettingSource, WorkspaceFile, validate};
use crate::config::{SETTING_KEYS, SettingsUse};
use crate::diag::slash_path;

#[derive(Default)]
pub(super) struct Resolved {
    groups: IndexMap<String, Values>,
    // Avoid cascading "unknown settings" errors for consumers of invalid groups.
    invalid: HashSet<String>,
}

pub(super) type Values = IndexMap<String, Provided>;

#[derive(Clone)]
pub(super) struct Provided {
    pub value: Arc<Value>,
    pub source: SettingSource,
    parent: Option<String>,
}

impl Provided {
    /// Keep a single link per definition. Materialize the full chain only for
    /// consumers, without copying every prefix in a deep settings graph.
    pub fn chain(&self, key: &str, resolved: &Resolved) -> Vec<SettingSource> {
        let mut chain = Vec::new();
        let mut current = self;
        loop {
            chain.push(current.source.clone());
            let Some(parent) = &current.parent else { break };
            current = &resolved.groups[parent][key];
        }
        chain
    }
}

fn site(file: &Path, key: String) -> SettingSource {
    SettingSource { file: file.to_owned(), key }
}

fn location(source: &SettingSource) -> String {
    format!("{} ({})", slash_path(&source.file), source.key)
}

pub(super) fn conflict(key: &str, first: &SettingSource, next: &SettingSource) -> Diagnostic {
    Diagnostic::new(format!("multiple providers for `{key}`. Also declared in {}", location(first)))
        .in_file(&next.file)
        .at_key(&next.key)
}

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && !name.contains(['/', '\\', '*', '?', '[', ']', ':', '.'])
}

pub(super) fn select(
    resolved: &Resolved,
    uses: &SettingsUse,
    file: &Path,
    prefix: &str,
    into: &mut Values,
) -> Result<(), Diagnostic> {
    for (name, keys) in uses {
        let path = format!("{prefix}use.{name}");
        let error = |message: String| Diagnostic::new(message).in_file(file).at_key(&path);
        if resolved.invalid.contains(name) {
            continue;
        }
        if !valid_name(name) {
            return Err(error(format!("expected a settings name, got `{name}`")));
        }
        let available = resolved.groups.get(name).ok_or_else(|| error(format!("unknown settings `{name}`")))?;
        if keys.is_empty() {
            return Err(error(format!("select at least one key from `{name}`")));
        }
        for (index, key) in keys.iter().enumerate() {
            if !SETTING_KEYS.contains(&key.as_str()) {
                return Err(error(format!("`{key}` is not a shareable setting")));
            }
            let provider =
                available.get(key).ok_or_else(|| error(format!("settings `{name}` do not provide `{key}`")))?;
            let here = site(file, format!("{path}[{index}]"));
            if let Some(previous) = into.get(key) {
                if keys[..index].contains(key) {
                    return Err(
                        error(format!("`{key}` is listed twice in the selection from `{name}`")).at_key(here.key)
                    );
                }
                return Err(conflict(key, &previous.source, &here));
            }
            into.insert(
                key.clone(),
                Provided { value: provider.value.clone(), source: here, parent: Some(name.clone()) },
            );
        }
    }
    Ok(())
}

/// Resolve each definition once, including unused ones. The explicit stack
/// keeps the loader independent of the depth of the composition graph.
pub(super) fn resolve(config: &WorkspaceFile, manifest: Option<&Path>, diags: &mut Diagnostics) -> Resolved {
    let mut resolved = Resolved::default();
    for start in config.settings.keys() {
        if resolved.groups.contains_key(start) || resolved.invalid.contains(start) {
            continue;
        }
        let mut visiting = HashSet::from([start.as_str()]);
        if let Err(d) = resolve_branch(config, manifest, start, &mut visiting, &mut resolved) {
            diags.push(d);
        }
        // Every unfinished group on this branch depends on the failed definition.
        resolved.invalid.extend(visiting.into_iter().map(str::to_owned));
    }
    resolved
}

fn resolve_branch<'a>(
    config: &'a WorkspaceFile,
    manifest: Option<&Path>,
    start: &'a str,
    visiting: &mut HashSet<&'a str>,
    resolved: &mut Resolved,
) -> Result<(), Diagnostic> {
    let mut stack = vec![(start, 0)];
    while let Some(&(name, index)) = stack.last() {
        let key = format!("settings.{name}");
        let file = config.delegated_file(&key).map(Path::new).or(manifest).expect("settings have a manifest");
        let fragment = &config.settings[name];
        let error = |msg: String| Diagnostic::new(msg).in_file(file).at_key(&key);
        if !valid_name(name) {
            return Err(error(format!("invalid settings name `{name}`")));
        }
        if let Some((parent, _)) = fragment.uses.get_index(index) {
            stack.last_mut().unwrap().1 += 1;
            if resolved.invalid.contains(parent) {
                // Its diagnostic was already reported on an earlier branch.
                return Ok(());
            }
            if resolved.groups.contains_key(parent) {
                continue;
            }
            let at = format!("{key}.use.{parent}");
            if !config.settings.contains_key(parent) {
                return Err(error(format!("unknown settings `{parent}`")).at_key(at));
            }
            if !visiting.insert(parent) {
                let mut cycle: Vec<_> = stack.iter().map(|(n, _)| *n).skip_while(|n| *n != parent).collect();
                cycle.push(parent);
                return Err(error(format!("settings cycle: {}", cycle.join(" → "))).at_key(at));
            }
            stack.push((parent, 0));
            continue;
        }

        if let Some(d) = validate::check_test_parallelism(fragment.test_parallelism) {
            return Err(d.in_file(file).at_key(format!("{key}.testParallelism")));
        }
        for (field, list) in [
            ("sources", &fragment.sources),
            ("resources", &fragment.resources),
            ("testSources", &fragment.test_sources),
            ("testResources", &fragment.test_resources),
        ] {
            for (i, dir) in list.iter().flatten().enumerate() {
                if let Some(d) = validate::check_source_dir(dir, None) {
                    return Err(d.in_file(file).at_key(format!("{key}.{field}[{i}]")));
                }
            }
        }
        let mut values = Values::new();
        let local = serde_yaml_ng::to_value(fragment).map_err(|e| error(e.to_string()))?;
        for field in SETTING_KEYS {
            if let Some(value) = local.get(*field) {
                let source = site(file, format!("{key}.{field}"));
                values.insert((*field).into(), Provided { value: Arc::new(value.clone()), source, parent: None });
            }
        }
        select(resolved, &fragment.uses, file, &format!("{key}."), &mut values)?;
        resolved.groups.insert(name.to_owned(), values);
        stack.pop();
        visiting.remove(name);
    }
    Ok(())
}
