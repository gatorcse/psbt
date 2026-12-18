use std::collections::{BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};

use indexmap::IndexMap;
use serde_yaml_ng::Value;

use crate::config::{ModuleFile, Repository};
use crate::coord::Coord;
use crate::diag::{Diagnostic, Diagnostics, closest};
use crate::platform::Platform;
use crate::selector::VariantSelector;
use crate::version::VersionSpec;

use super::expand::{check_natives, resolve_scala_versions};
use super::{Ctx, Workspace, module_file};

/// YAML reads unquoted `variants` keys such as `3` or `2.13` as numbers. Integers are turned
/// into strings; floats are rejected because `2.10` would silently become `2.1`.
pub(super) fn normalize_variant_keys(module: &mut Value, prefix: &str) -> Vec<Diagnostic> {
    let mut diags = Vec::new();
    let Some(variants) = module.get_mut("variants") else { return diags };
    // `variants: !replace {...}`: normalize the mapping under the tag.
    let variants = match variants {
        Value::Tagged(tagged) => &mut tagged.value,
        other => other,
    };
    let Value::Mapping(variants) = variants else { return diags };
    for (key, value) in std::mem::take(variants) {
        let key = match key {
            Value::Number(n) if n.is_f64() => {
                diags.push(
                    Diagnostic::new(format!("unquoted variant selector: YAML reads it as the number `{n}`"))
                        .at_key(format!("{prefix}variants.{n}"))
                        .with_help("quote variant selectors, e.g. '2.13'"),
                );
                continue;
            }
            Value::Number(n) => Value::String(n.to_string()),
            other => other,
        };
        if variants.contains_key(&key) {
            let shown = key.as_str().unwrap_or("?");
            diags.push(
                Diagnostic::new(format!("variant selector `{shown}` is written twice"))
                    .at_key(format!("{prefix}variants.{shown}"))
                    .with_help(format!("`{shown}` and '{shown}' are the same selector; merge the two entries")),
            );
            continue;
        }
        variants.insert(key, value);
    }
    diags
}

/// [`normalize_variant_keys`] for a whole file: a module file's own `variants`, and those of
/// each preset in a workspace file.
pub(super) fn normalize_all_variant_keys(file: &mut Value) -> Vec<Diagnostic> {
    let mut diags = normalize_variant_keys(file, "");
    if let Some(Value::Mapping(presets)) = file.get_mut("presets") {
        for (name, preset) in presets.iter_mut() {
            let prefix = format!("presets.{}.", name.as_str().unwrap_or("?"));
            diags.extend(normalize_variant_keys(preset, &prefix));
        }
    }
    diags
}

pub(super) fn not_supported(key: impl Into<String>, what: &str, phase: u8) -> Diagnostic {
    Diagnostic::new(format!("{what} is not supported yet (planned for Phase {phase})"))
        .at_key(key)
        .with_help("remove it for now; see internal-docs/roadmap.md")
}

pub(super) fn unknown_preset(name: &str, known: &[&str]) -> Diagnostic {
    let help = match closest(name, known.iter().copied()) {
        Some(b) => format!("did you mean `{b}`?"),
        _ if known.is_empty() => "no presets are defined (`presets:` in the workspace settings)".to_string(),
        _ => format!("defined presets: {}", known.join(", ")),
    };
    Diagnostic::new(format!("unknown preset `{name}`")).with_help(help)
}

pub(super) fn validate_workspace(ctx: &Ctx, diags: &mut Diagnostics) {
    let config = ctx.config;
    let mut repository_ids = BTreeSet::new();
    for (index, repository) in config.repositories.iter().enumerate() {
        let id = match repository {
            Repository::Named(name) => name,
            Repository::Full(def) => &def.id,
        };
        let message = if id.trim().is_empty() {
            "repository id must not be blank".to_owned()
        } else if !repository_ids.insert(id) {
            format!("duplicate repository id `{id}`")
        } else {
            continue;
        };
        diags.push(ctx.in_ws(Diagnostic::new(message).at_key(format!("repositories[{index}]"))));
    }
    for (key, version) in &config.overrides {
        if let Err(e) = Coord::parse(key) {
            diags.push(ctx.in_ws(Diagnostic::new(e.to_string()).at_key(format!("overrides.{key}"))));
        }
        match VersionSpec::parse(version.as_str()) {
            Ok(VersionSpec::Exact { .. }) => {}
            Ok(_) => diags.push(
                ctx.in_ws(Diagnostic::new("overrides must be exact versions").at_key(format!("overrides.{key}"))),
            ),
            Err(e) => diags
                .push(ctx.in_ws(Diagnostic::new(e.to_string()).at_key(format!("overrides.{key}")).with_help(e.help()))),
        }
    }
    if config.catalogs.contains_key("default") {
        diags.push(
            ctx.in_ws(
                Diagnostic::new("`default` is reserved for the default catalog")
                    .at_key("catalogs.default")
                    .with_help("put these entries under `catalog:`"),
            ),
        );
    }
    for (name, catalog) in std::iter::once((&String::new(), &config.catalog)).chain(&config.catalogs) {
        for (key, version) in catalog {
            let at = if name.is_empty() { format!("catalog.{key}") } else { format!("catalogs.{name}.{key}") };
            if key != "scala"
                && let Err(e) = Coord::parse(key)
            {
                diags.push(ctx.in_ws(Diagnostic::new(e.to_string()).at_key(at.clone())));
            }
            match VersionSpec::parse(version.as_str()) {
                Ok(VersionSpec::Exact { .. }) => {}
                Ok(_) => diags.push(ctx.in_ws(Diagnostic::new("catalog entries must be exact versions").at_key(at))),
                Err(e) => diags.push(ctx.in_ws(Diagnostic::new(e.to_string()).at_key(at).with_help(e.help()))),
            }
        }
    }
    if let Some(scala) = &config.toolchain.scala
        && let Err(d) = resolve_scala_versions(ctx, std::slice::from_ref(scala))
    {
        diags.push(ctx.in_ws(d.at_key("toolchain.scala")));
    }
    if let Some(jdk) = &config.toolchain.jdk
        && crate::version::jdk_major(jdk).and_then(|m| m.parse::<u32>().ok()).is_none_or(|m| m == 0)
    {
        diags.push(
            ctx.in_ws(
                Diagnostic::new(format!("`{jdk}` is not a valid JDK specification"))
                    .at_key("toolchain.jdk")
                    .with_help("use a major version or distribution:version, e.g. `25` or `temurin:25`"),
            ),
        );
    }
    if let Some(systems) = &config.lock.systems {
        if systems.is_empty() {
            diags.push(ctx.in_ws(Diagnostic::new("`lock.systems` is empty").at_key("lock.systems").with_help(
                format!(
                    "list at least one system ({}), or remove the key for scpm's default set",
                    crate::system::known_names()
                ),
            )));
        }
        for s in systems.iter().filter(|s| crate::system::known(s).is_none()) {
            diags.push(
                ctx.in_ws(
                    Diagnostic::new(format!("unknown system `{s}`"))
                        .at_key("lock.systems")
                        .with_help(format!("known systems: {}", crate::system::known_names())),
                ),
            );
        }
    }
    for (i, n) in config.lock.native_classifiers.iter().flatten().enumerate() {
        let at = format!("lock.nativeClassifiers[{i}]");
        if n.module.split(':').count() != 2 || n.module.split(':').any(str::is_empty) {
            diags.push(ctx.in_ws(Diagnostic::new(format!("expected `org:name`, got `{}`", n.module)).at_key(&at)));
        }
        if let Err(d) = check_natives(&n.natives) {
            diags.push(ctx.in_ws(d.at_key(format!("{at}.natives"))));
        }
    }
    if let Some(jdk) = &config.lock.jdk
        && crate::version::jdk_major(&jdk.0).is_none_or(|m| m != jdk.0)
    {
        diags.push(
            ctx.in_ws(
                Diagnostic::new(format!("`{}` is not a JDK major version", jdk.0))
                    .at_key("lock.jdk")
                    .with_help("e.g. `25`"),
            ),
        );
    }
    let policy = &config.policy;
    let unsupported = [
        (config.scpm.is_some(), "scpm", 3),
        (!config.tasks.is_empty(), "tasks", 3),
        (!config.pipelines.is_empty(), "pipelines", 3),
        (config.pipeline_base.is_some(), "pipelineBase", 3),
        (config.versioning.is_some(), "versioning", 4),
        (policy.minimum_release_age.is_some(), "policy.minimumReleaseAge", 3),
        (!policy.minimum_release_age_exclude.is_empty(), "policy.minimumReleaseAgeExclude", 3),
        (policy.security_bypass.is_some(), "policy.securityBypass", 3),
    ];
    for (used, key, phase) in unsupported {
        if used {
            diags.push(ctx.in_ws(not_supported(key, &format!("`{key}`"), phase)));
        }
    }

    // Every preset is validated once here, whether or not a module uses it.
    let names: Vec<&str> = config.presets.keys().map(String::as_str).collect();
    for (name, preset) in &config.presets {
        let prefix = format!("presets.{name}.");
        for d in module_checks(ctx, preset, &prefix, Kind::Preset, None) {
            diags.push(ctx.in_ws(d));
        }
        let others: Vec<&str> = names.iter().copied().filter(|n| n != name).collect();
        for parent in &preset.extends {
            if !config.presets.contains_key(parent) {
                diags.push(ctx.in_ws(unknown_preset(parent, &others).at_key(format!("{prefix}extends"))));
            }
        }
        if let Some(scala) = &preset.scala
            && let Err(d) = resolve_scala_versions(ctx, &scala.clone().into_vec())
        {
            diags.push(ctx.in_ws(d.at_key(format!("{prefix}scala"))));
        }
    }
    for cycle in preset_cycles(&config.presets) {
        diags.push(ctx.in_ws(
            Diagnostic::new(format!("preset cycle: {}", cycle.join(" → "))).at_key(format!("presets.{}", cycle[0])),
        ));
    }
}

/// Cycles in presets' `extends`, each reported once (a coloured depth-first search).
fn preset_cycles(presets: &IndexMap<String, ModuleFile>) -> Vec<Vec<String>> {
    #[derive(Clone, Copy, PartialEq)]
    enum Colour {
        InProgress,
        Done,
    }
    fn visit<'a>(
        name: &'a str,
        presets: &'a IndexMap<String, ModuleFile>,
        colour: &mut HashMap<&'a str, Colour>,
        stack: &mut Vec<&'a str>,
        cycles: &mut Vec<Vec<String>>,
    ) {
        colour.insert(name, Colour::InProgress);
        stack.push(name);
        for parent in &presets[name].extends {
            let Some((parent, _)) = presets.get_key_value(parent) else { continue };
            match colour.get(parent.as_str()) {
                None => visit(parent, presets, colour, stack, cycles),
                Some(Colour::InProgress) => {
                    let start = stack.iter().position(|s| *s == parent).expect("in-progress presets are on the stack");
                    let mut cycle: Vec<String> = stack[start..].iter().map(|s| s.to_string()).collect();
                    cycle.push(parent.clone());
                    cycles.push(cycle);
                }
                Some(Colour::Done) => {}
            }
        }
        stack.pop();
        colour.insert(name, Colour::Done);
    }
    let mut colour = HashMap::new();
    let mut cycles = Vec::new();
    for name in presets.keys() {
        if !colour.contains_key(name.as_str()) {
            visit(name, presets, &mut colour, &mut Vec::new(), &mut cycles);
        }
    }
    cycles
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Module,
    Preset,
    Variant,
}

pub(super) fn check_test_parallelism(value: Option<u32>) -> Option<Diagnostic> {
    value.is_some_and(|n| n == 0 || n > i32::MAX as u32).then(|| {
        Diagnostic::new(format!("`testParallelism` must be between 1 and {}", i32::MAX))
            .with_help("use `1` for sequential suites or a higher integer for concurrent suites")
    })
}

/// Checks on a module file, a preset, or a `variants` entry, as written. Keys are prefixed with
/// `prefix` (e.g. `presets.library.`); the caller sets the file. `depth` is the number of
/// directories between the workspace root and the module (unknown for presets).
pub(super) fn module_checks(
    ctx: &Ctx,
    m: &ModuleFile,
    prefix: &str,
    kind: Kind,
    depth: Option<usize>,
) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    let at = |key: &str| format!("{prefix}{key}");
    for section in super::DepScope::ALL {
        let scope = section.key();
        for (key, spec) in section.entries(m) {
            let crate::config::DepSpec::Bundles(names) = spec else { continue };
            let location = at(&format!("{scope}.{key}"));
            if key != "bundles" || scope == "compilerPlugins" {
                out.push(Diagnostic::new("only `bundles` in a dependency scope accepts a list").at_key(location));
            } else {
                for name in names {
                    if !ctx.config.bundles.contains_key(name) {
                        out.push(Diagnostic::new(format!("unknown bundle `{name}`")).at_key(&location));
                    }
                }
            }
        }
    }
    if depth.is_none() && !m.uses.is_empty() {
        out.push(
            Diagnostic::new("presets cannot select settings. Put `use` on the consuming module or variant")
                .at_key(at("use")),
        );
    }
    if kind == Kind::Preset && m.name.is_some() {
        out.push(Diagnostic::new("presets cannot set `name`").at_key(at("name")));
    }
    if kind == Kind::Variant {
        let forbidden = [
            ("name", m.name.is_some()),
            ("extends", !m.extends.is_empty()),
            ("platforms", !m.platforms.is_empty()),
            ("scala", m.scala.is_some()),
            ("variants", !m.variants.is_empty()),
            ("ide", m.ide.is_some()),
        ];
        for (key, set) in forbidden {
            if set {
                out.push(
                    Diagnostic::new(format!("`{key}` cannot be set in a variant override"))
                        .at_key(prefix.trim_end_matches('.')),
                );
            }
        }
    }
    if let Some(p) = m.platforms.iter().find(|p| **p != Platform::Jvm) {
        out.push(not_supported(at("platforms"), &format!("the `{p}` platform"), 2));
    }
    if !m.tasks.is_empty() {
        out.push(not_supported(at("tasks"), "`tasks`", 3));
    }
    if !m.generated_sources.is_empty() {
        out.push(not_supported(at("generatedSources"), "`generatedSources`", 3));
    }
    if let Some(d) = check_test_parallelism(m.test_parallelism) {
        out.push(d.at_key(at("testParallelism")));
    }
    for key in m.boms.keys() {
        if let Err(e) = Coord::parse(key) {
            out.push(Diagnostic::new(e.to_string()).at_key(at(&format!("boms.{key}"))));
        }
    }
    let dirs = [
        ("sources", &m.sources),
        ("resources", &m.resources),
        ("testSources", &m.test_sources),
        ("testResources", &m.test_resources),
    ];
    for (key, list) in dirs {
        for (i, dir) in list.iter().flatten().enumerate() {
            if let Some(d) = check_source_dir(dir, depth) {
                out.push(d.at_key(at(&format!("{key}[{i}]"))));
            }
        }
    }
    if kind != Kind::Variant {
        for (selector, entry) in &m.variants {
            if let Err(e) = VariantSelector::parse(selector) {
                let d = Diagnostic::new(format!("invalid variant selector `{selector}`: {e}"))
                    .at_key(at(&format!("variants.{selector}")));
                out.push(match e.help() {
                    Some(help) => d.with_help(help),
                    None => d,
                });
            }
            out.extend(module_checks(ctx, entry, &format!("{prefix}variants.{selector}."), Kind::Variant, depth));
        }
    }
    out
}

/// Source and resource directories are relative to the module and may point anywhere inside the
/// workspace (`../shared` is a common sbt layout), but not outside it. With `depth` unknown (a
/// preset), only absolute paths are rejected.
pub(super) fn check_source_dir(dir: &str, depth: Option<usize>) -> Option<Diagnostic> {
    if is_absolute(dir) {
        return Some(
            Diagnostic::new(format!("`{dir}` is an absolute path"))
                .with_help("source and resource directories are relative to the module directory"),
        );
    }
    depth
        .filter(|&d| leaves_root(dir, d))
        .map(|_| Diagnostic::new(format!("`{dir}` is outside the workspace")).with_help(INSIDE_WORKSPACE))
}

pub(super) const INSIDE_WORKSPACE: &str =
    "source and resource directories are relative to the module and may point anywhere inside the workspace root";

/// Absolute on any OS, so a config is valid or invalid everywhere: a leading `/` or `\`, or a
/// drive letter (`C:`, `C:/…`, `C:\…`).
pub(super) fn is_absolute(dir: &str) -> bool {
    let path = Path::new(dir);
    let drive = matches!(dir.as_bytes(), [letter, b':', rest @ ..]
        if letter.is_ascii_alphabetic() && matches!(rest.first(), None | Some(b'/' | b'\\')));
    drive
        || path.has_root()
        || dir.starts_with(['/', '\\'])
        || matches!(path.components().next(), Some(Component::Prefix(_)))
}

/// Whether the relative path `dir`, taken from a module `depth` directories below the workspace
/// root, climbs out of the root with `..`.
pub(super) fn leaves_root(dir: &str, mut depth: usize) -> bool {
    for component in Path::new(dir).components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => match depth.checked_sub(1) {
                Some(d) => depth = d,
                None => return true,
            },
            Component::RootDir | Component::Prefix(_) => return true,
        }
    }
    false
}

/// Resolves `.` and `..` lexically (`modules/a/../shared` → `modules/shared`), matching how
/// [`leaves_root`] checks paths.
pub(super) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if matches!(out.components().next_back(), Some(Component::Normal(_))) => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    if out.as_os_str().is_empty() { PathBuf::from(".") } else { out }
}

/// Directories between the workspace root and `rel_dir`.
pub(super) fn depth_of(rel_dir: &Path) -> usize {
    rel_dir.components().filter(|c| matches!(c, Component::Normal(_))).count()
}

/// Reports dependencies on modules that don't exist. `failed` holds the names of modules that
/// exist but failed to load; their errors are reported already.
pub(super) fn validate_workspace_deps(ws: &Workspace, failed: &BTreeSet<String>, diags: &mut Diagnostics) {
    let names: Vec<_> = ws.modules.iter().map(|m| m.name.as_str()).chain(failed.iter().map(String::as_str)).collect();
    for module in &ws.modules {
        for variant in &module.variants {
            for dep in &variant.workspace_dependencies {
                if ws.module(&dep.module).is_none() && !failed.contains(&dep.module) {
                    let mut d = Diagnostic::new(format!("unknown workspace module `{}`", dep.module))
                        .in_file(module_file(module))
                        .at_key(format!("{}.{}", dep.scope.key(), dep.module));
                    let others = names.iter().copied().filter(|n| *n != module.name);
                    if let Some(b) = closest(&dep.module, others) {
                        d = d.with_help(format!("did you mean `{b}`?"));
                    }
                    diags.push(d);
                }
            }
        }
    }
}
