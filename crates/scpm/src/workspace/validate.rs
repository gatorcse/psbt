use std::collections::{BTreeSet, HashMap};
use std::path::{Component, Path, PathBuf};

use indexmap::IndexMap;
use serde_yaml_ng::Value;

use crate::config::{GeneratorDef, ModuleFile, RunCommand, ToolDef};
use crate::coord::Coord;
use crate::diag::{Diagnostic, Diagnostics, closest};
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
    if let Some(scala_js) = &config.toolchain.scala_js {
        let supported = |v: &str| -> bool {
            let mut parts = v.split(['.', '-']);
            matches!(
                (
                    parts.next().and_then(|p| p.parse::<u32>().ok()),
                    parts.next().and_then(|p| p.parse::<u32>().ok())
                ),
                (Some(1), Some(m)) if m >= 22
            )
        };
        match VersionSpec::parse(scala_js.as_str()) {
            Ok(VersionSpec::Exact { version }) if supported(&version) => {}
            Ok(VersionSpec::Exact { .. }) => diags.push(
                ctx.in_ws(
                    Diagnostic::new(format!("unsupported Scala.js version `{}`", scala_js.as_str()))
                        .at_key("toolchain.scalaJs")
                        .with_help("use a Scala.js 1.22+ version, e.g. `1.23.0`"),
                ),
            ),
            Ok(_) => diags.push(
                ctx.in_ws(
                    Diagnostic::new("`toolchain.scalaJs` must be an exact version")
                        .at_key("toolchain.scalaJs")
                        .with_help("use a Scala.js 1.22+ version, e.g. `1.23.0`"),
                ),
            ),
            Err(e) => {
                diags.push(ctx.in_ws(Diagnostic::new(e.to_string()).at_key("toolchain.scalaJs").with_help(e.help())))
            }
        }
    }
    if let Some(scala_native) = &config.toolchain.scala_native {
        match VersionSpec::parse(scala_native.as_str()) {
            Ok(VersionSpec::Exact { version }) if version.starts_with("0.5.") => {}
            Ok(VersionSpec::Exact { .. }) => diags.push(
                ctx.in_ws(
                    Diagnostic::new(format!("unsupported Scala Native version `{}`", scala_native.as_str()))
                        .at_key("toolchain.scalaNative")
                        .with_help("use a Scala Native 0.5.x version, e.g. `0.5.13`"),
                ),
            ),
            Ok(_) => diags.push(
                ctx.in_ws(
                    Diagnostic::new("`toolchain.scalaNative` must be an exact version")
                        .at_key("toolchain.scalaNative")
                        .with_help("use a Scala Native 0.5.x version, e.g. `0.5.13`"),
                ),
            ),
            Err(e) => diags
                .push(ctx.in_ws(Diagnostic::new(e.to_string()).at_key("toolchain.scalaNative").with_help(e.help()))),
        }
    }
    if let Some(jdk) = &config.toolchain.jdk
        && crate::install::jdk_major(jdk).and_then(|m| m.parse::<u32>().ok()).is_none_or(|m| m == 0)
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
        && crate::install::jdk_major(&jdk.0).is_none_or(|m| m != jdk.0)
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
        for d in module_checks(preset, &prefix, Kind::Preset, None) {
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

/// Checks on a module file, a preset, or a `variants` entry, as written. Keys are prefixed with
/// `prefix` (e.g. `presets.library.`); the caller sets the file. `depth` is the number of
/// directories between the workspace root and the module (unknown for presets).
pub(super) fn module_checks(m: &ModuleFile, prefix: &str, kind: Kind, depth: Option<usize>) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    let at = |key: &str| format!("{prefix}{key}");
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
    // No `platforms` gate: `jvm`, `js`, and `native` are all supported.
    for (gen_name, gen_def) in &m.generators {
        out.extend(generator_checks(gen_name, gen_def, &at(&format!("generators.{gen_name}")), depth));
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
            out.extend(module_checks(entry, &format!("{prefix}variants.{selector}."), Kind::Variant, depth));
        }
    }
    out
}

/// Source and resource directories are relative to the module and may point anywhere inside the
/// workspace (`../shared` is a common sbt layout), but not outside it. With `depth` unknown (a
/// preset), only absolute paths are rejected.
fn check_source_dir(dir: &str, depth: Option<usize>) -> Option<Diagnostic> {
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

pub(super) fn valid_generator_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        && !name.contains("..")
}

/// Splits `<coord>[:<version>]` into `(coord_str, Option<version_str>)`.
/// Accepts `org:name`, `org::name`, `org:::name` with optional trailing `:<ver>` (including
/// `:catalog` and `:catalog:<name>`).
pub(super) fn split_tool_coord(raw: &str) -> Result<(&str, Option<&str>), Diagnostic> {
    if let Some(idx) = raw.rfind(":catalog:") {
        let prefix = &raw[..idx];
        if Coord::parse(prefix).is_ok() {
            return Ok((prefix, Some(&raw[idx + 1..])));
        }
    }
    if let Some(prefix) = raw.strip_suffix(":catalog")
        && Coord::parse(prefix).is_ok()
    {
        return Ok((prefix, Some("catalog")));
    }
    if Coord::parse(raw).is_ok() {
        return Ok((raw, None));
    }
    if let Some((prefix, ver)) = raw.rsplit_once(':')
        && Coord::parse(prefix).is_ok()
    {
        if ver.is_empty() {
            return Err(Diagnostic::new(format!("empty version in tool coordinate `{raw}`")));
        }
        return Ok((prefix, Some(ver)));
    }
    Coord::parse(raw).map(|_| (raw, None)).map_err(|e| Diagnostic::new(e.to_string()))
}

pub(super) fn check_input_glob(raw: &str, depth: Option<usize>) -> Option<Diagnostic> {
    let pat = raw.strip_prefix('!').unwrap_or(raw);
    if pat.trim().is_empty() {
        return Some(Diagnostic::new("generator input glob cannot be empty"));
    }
    if is_absolute(pat) {
        return Some(
            Diagnostic::new(format!("`{raw}` is an absolute path"))
                .with_help("generator inputs are relative to the module directory"),
        );
    }
    let has_glob_after_parent = {
        let mut seen_glob = false;
        let mut parent_after_glob = false;
        for c in Path::new(pat).components() {
            match c {
                Component::ParentDir if seen_glob => {
                    parent_after_glob = true;
                    break;
                }
                Component::Normal(seg) => {
                    let s = seg.to_string_lossy();
                    if s.contains(['*', '?', '[', ']', '{', '}']) {
                        seen_glob = true;
                    }
                }
                _ => {}
            }
        }
        parent_after_glob
    };
    if has_glob_after_parent {
        return Some(
            Diagnostic::new(format!("`{raw}` uses `..` after a glob wildcard"))
                .with_help("put any `..` segments at the start of the input glob before wildcards"),
        );
    }
    if depth.is_some_and(|d| leaves_root(pat, d)) {
        return Some(
            Diagnostic::new(format!("`{raw}` is outside the workspace"))
                .with_help("generator inputs must stay inside the workspace root"),
        );
    }
    if let Err(e) = globset::GlobBuilder::new(pat).literal_separator(true).build() {
        return Some(Diagnostic::new(format!("invalid generator input glob `{raw}`: {e}")));
    }
    None
}

fn check_placeholder_path(raw: &str, depth: Option<usize>, kind: &str, allow_bare_dir: bool) -> Option<Diagnostic> {
    if raw.trim().is_empty() {
        return Some(Diagnostic::new(format!("`{kind}` cannot be empty")));
    }
    for base in ["${outDir}", "${moduleDir}", "${workspaceRoot}"] {
        if raw == base {
            return if allow_bare_dir {
                None
            } else {
                Some(Diagnostic::new(format!("`{kind}` must name a file, not `{base}`")))
            };
        }
        if let Some(suffix) = raw.strip_prefix(base) {
            let Some(rest) = suffix.strip_prefix('/').or_else(|| suffix.strip_prefix('\\')) else {
                return Some(Diagnostic::new(format!("`{kind}` `{raw}` must put `/` after `{base}`")));
            };
            if rest.is_empty() {
                return if allow_bare_dir {
                    None
                } else {
                    Some(Diagnostic::new(format!("`{kind}` must name a file, not `{raw}`")))
                };
            }
            if is_absolute(rest) {
                return Some(Diagnostic::new(format!("`{kind}` `{raw}` is outside the workspace")));
            }
            let escapes = match base {
                "${moduleDir}" => depth.is_some_and(|d| leaves_root(rest, d)),
                _ => leaves_root(rest, 0),
            };
            if escapes {
                return Some(Diagnostic::new(format!("`{kind}` `{raw}` is outside `{base}`")));
            }
            return None;
        }
    }
    check_source_dir(raw, depth)
}

pub(super) fn check_depfile_path(depfile: &str, depth: Option<usize>) -> Option<Diagnostic> {
    check_placeholder_path(depfile, depth, "depfile", false)
}

pub(super) fn check_cwd_path(cwd: &str, depth: Option<usize>) -> Option<Diagnostic> {
    check_placeholder_path(cwd, depth, "cwd", true)
}

fn check_tool_raw(tool: &ToolDef, prefix: &str) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    let at = |k: &str| format!("{prefix}.tool.{k}");
    if let Some(coord) = &tool.coord {
        match split_tool_coord(coord) {
            Ok((_, Some(_))) if tool.version.is_some() => {
                out.push(
                    Diagnostic::new("tool specifies both a version in `coord` and a separate `version`")
                        .at_key(at("version"))
                        .with_help("remove the version from `coord`, or remove `version:`"),
                );
            }
            Ok(_) => {}
            Err(d) => out.push(d.at_key(at("coord"))),
        }
    }
    if let Some(main) = &tool.main_class
        && (main.trim().is_empty() || main.chars().any(char::is_whitespace) || main.contains(['/', '\\', ':']))
    {
        out.push(Diagnostic::new(format!("invalid `mainClass` `{main}`")).at_key(at("mainClass")));
    }
    for pattern in &tool.exclude {
        if pattern.split(':').count() != 2 {
            out.push(
                Diagnostic::new(format!("invalid exclusion `{pattern}`; expected `org:name` (`*` allowed)"))
                    .at_key(at("exclude")),
            );
        }
    }
    if let Some(c) = &tool.classifier
        && (c.trim().is_empty() || c.contains([',', '/', '\\', ':', '@']) || c.contains(".."))
    {
        out.push(Diagnostic::new(format!("invalid classifier `{c}`")).at_key(at("classifier")));
    }
    out
}

fn generator_checks(name: &str, g: &GeneratorDef, prefix: &str, depth: Option<usize>) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    let at = |k: &str| format!("{prefix}.{k}");
    if !valid_generator_name(name) {
        out.push(
            Diagnostic::new(format!("invalid generator name `{name}`"))
                .at_key(prefix)
                .with_help("generator names start with a letter or digit and use only ASCII letters, digits, `-`, `_` and `.` (no `..`)"),
        );
    }
    if g.run.is_some() && g.tool.is_some() {
        out.push(Diagnostic::new("a generator cannot set both `run` and `tool`").at_key(prefix));
    }
    if g.run.is_some() && !g.args.is_empty() {
        out.push(
            Diagnostic::new("`args` applies only to `tool` generators")
                .at_key(at("args"))
                .with_help("put command arguments inside `run`"),
        );
    }
    if let Some(run) = &g.run {
        match run {
            RunCommand::Shell(s) if s.trim().is_empty() => {
                out.push(Diagnostic::new("`run` command cannot be empty").at_key(at("run")));
            }
            RunCommand::Argv(argv) if argv.is_empty() || argv[0].trim().is_empty() => {
                out.push(Diagnostic::new("`run` argument list cannot be empty").at_key(at("run")));
            }
            _ => {}
        }
    }
    if let Some(tool) = &g.tool {
        out.extend(check_tool_raw(tool, prefix));
    }
    for (i, pat) in g.inputs.iter().enumerate() {
        if let Some(d) = check_input_glob(pat, depth) {
            out.push(d.at_key(at(&format!("inputs[{i}]"))));
        }
    }
    if let Some(cwd) = &g.cwd
        && let Some(d) = check_cwd_path(cwd, depth)
    {
        out.push(d.at_key(at("cwd")));
    }
    if let Some(depfile) = &g.depfile
        && let Some(d) = check_depfile_path(depfile, depth)
    {
        out.push(d.at_key(at("depfile")));
    }
    out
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
