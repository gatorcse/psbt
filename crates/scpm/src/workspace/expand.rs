use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use indexmap::IndexMap;
use serde_yaml_ng::Value;

use crate::config::{
    DepSpec, GeneratorDef, GeneratorOutputKind, GeneratorScope, GeneratorTool, MODULE_FILE, ModuleFile, OneOrMany,
    WORKSPACE_FILE,
};
use crate::coord::{Coord, CrossKind};
use crate::diag::{Diagnostic, Diagnostics, slash_path};
use crate::merge::{merge_module, untag_replace};
use crate::platform::Platform;
use crate::selector::VariantSelector;
use crate::version::{Ver, VersionSpec};

use super::validate::{
    INSIDE_WORKSPACE, Kind, depth_of, is_absolute, leaves_root, module_checks, normalize, normalize_variant_keys,
    split_compact_tool, unknown_preset,
};
use super::{
    Ctx, Dependency, GeneratorRun, Module, ResolvedGenerator, ResolvedGeneratorTool, ScalaVersion, Scope, Variant,
    WorkspaceDependency, from_value, parse_file, source_suffixes, valid_module_name, variant_id, workspace_key_help,
};

/// Where a module's effective `scala` came from, so errors point at the right file.
#[derive(Debug, Clone, PartialEq)]
enum ScalaOrigin {
    Toolchain,
    Preset(String),
    Module,
}

/// A `variants` entry; entries repeated under the same selector are merged into the first.
struct VariantEntry {
    key: String,
    selector: VariantSelector,
    overlays: Vec<Value>,
    /// Whether the module's own file has this selector (only then is "matches no variant" an
    /// error: presets may carry entries for variants a module doesn't have).
    in_module: bool,
    matched: bool,
}

/// A module's config during expansion (design §4.4, "Effective variant config").
struct Expansion {
    effective: Value,
    applied: HashSet<String>,
    variants: Vec<VariantEntry>,
    scala_origin: Option<ScalaOrigin>,
}

impl Expansion {
    /// Applies `name` after its own `extends`, depth-first; each preset at most once. Unknown
    /// presets and cycles are reported by [`super::validate::validate_workspace`].
    fn apply_preset(&mut self, ctx: &Ctx, name: &str, stack: &mut Vec<String>) {
        if self.applied.contains(name) || stack.iter().any(|s| s == name) {
            return;
        }
        let (Some(raw), Some(typed)) = (ctx.presets.get(name), ctx.config.presets.get(name)) else { return };
        stack.push(name.to_string());
        for parent in &typed.extends {
            self.apply_preset(ctx, parent, stack);
        }
        stack.pop();
        self.applied.insert(name.to_string());
        let (own, variants) = split_module(raw.clone());
        if own.get("scala").is_some_and(|v| !v.is_null()) {
            self.scala_origin = Some(ScalaOrigin::Preset(name.to_string()));
        }
        merge_module(&mut self.effective, own);
        self.add_variants(variants, false);
    }

    fn add_variants(&mut self, variants: Option<Value>, in_module: bool) {
        // `variants: !replace {...}` drops the entries inherited so far.
        let variants = match variants.map(untag_replace) {
            Some((value, true)) => {
                self.variants.clear();
                value
            }
            Some((value, false)) => value,
            None => return,
        };
        let Value::Mapping(map) = variants else { return };
        for (key, overlay) in map {
            // Invalid selectors are reported where they are written.
            let Some(key) = key.as_str() else { continue };
            let Ok(selector) = VariantSelector::parse(key) else { continue };
            match self.variants.iter_mut().find(|e| e.key == key) {
                Some(entry) => {
                    entry.overlays.push(overlay);
                    entry.in_module |= in_module;
                }
                None => self.variants.push(VariantEntry {
                    key: key.to_string(),
                    selector,
                    overlays: vec![overlay],
                    in_module,
                    matched: false,
                }),
            }
        }
    }
}

/// Splits a module-shaped value into its own settings and its `variants` (dropping `extends`,
/// which is applied separately).
pub(super) fn split_module(mut value: Value) -> (Value, Option<Value>) {
    let Some(map) = value.as_mapping_mut() else { return (value, None) };
    map.remove("extends");
    let variants = map.remove("variants");
    (value, variants)
}

/// Loads one module. On failure, also returns the module's name (from `name:` if the file has
/// one, else the directory) so that its dependents aren't reported as depending on an unknown
/// module.
pub(super) fn load_module(ctx: &Ctx, rel_dir: &Path) -> Result<Module, (String, Diagnostics)> {
    expand_module(ctx, rel_dir).map_err(|d| {
        let declared = fs::read_to_string(ctx.root.join(rel_dir).join(MODULE_FILE))
            .ok()
            .and_then(|text| serde_yaml_ng::from_str::<Value>(&text).ok())
            .and_then(|raw| raw.get("name").and_then(Value::as_str).map(str::to_string));
        (declared.unwrap_or_else(|| dir_name(ctx.root, rel_dir)), d)
    })
}

/// The module name implied by its directory.
fn dir_name(root: &Path, rel_dir: &Path) -> String {
    let dir = if rel_dir.as_os_str().is_empty() { root } else { rel_dir };
    dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

pub(super) fn expand_module(ctx: &Ctx, rel_dir: &Path) -> Result<Module, Diagnostics> {
    let file = rel_dir.join(MODULE_FILE);
    let (typed, mut raw): (ModuleFile, Value) = match &ctx.root_module {
        Some(module) if rel_dir.as_os_str().is_empty() => module.parse(&file)?,
        _ => parse_file(ctx.root, &ctx.root.join(&file)).map_err(workspace_key_help)?,
    };
    let mut diags = Diagnostics::default();
    let checks = module_checks(&typed, "", Kind::Module, Some(depth_of(rel_dir)));
    for d in normalize_variant_keys(&mut raw, "").into_iter().chain(checks) {
        diags.push(d.in_file(&file));
    }

    // Resolution order (design §4.4): toolchain defaults → presets → module → variants.
    let mut exp = Expansion {
        effective: Value::Mapping(Default::default()),
        applied: HashSet::new(),
        variants: Vec::new(),
        scala_origin: None,
    };
    if let Some(scala) = &ctx.config.toolchain.scala {
        exp.effective.as_mapping_mut().expect("mapping").insert("scala".into(), Value::String(scala.0.clone()));
        exp.scala_origin = Some(ScalaOrigin::Toolchain);
    }
    let known: Vec<&str> = ctx.presets.keys().map(String::as_str).collect();
    for preset in &typed.extends {
        if ctx.presets.contains_key(preset) {
            exp.apply_preset(ctx, preset, &mut Vec::new());
        } else {
            diags.push(unknown_preset(preset, &known).in_file(&file).at_key("extends"));
        }
    }
    let (own, own_variants) = split_module(raw);
    if own.get("scala").is_some_and(|v| !v.is_null()) {
        exp.scala_origin = Some(ScalaOrigin::Module);
    }
    merge_module(&mut exp.effective, own);
    exp.add_variants(own_variants, true);
    if !diags.is_empty() {
        diags.dedup();
        return Err(diags);
    }

    let base: ModuleFile = from_value(&exp.effective, &file)?;
    let (name, from_dir) = match &base.name {
        Some(n) => (n.clone(), false),
        None => (dir_name(ctx.root, rel_dir), true),
    };
    if !valid_module_name(&name) {
        let rules = "module names use lowercase letters, digits, `-`, `_` and `.`, starting with a letter or digit";
        let d = if from_dir {
            Diagnostic::new(format!("invalid module name `{name}` (taken from the directory name)"))
                .with_help(format!("{rules}; set `name:` to a valid name"))
        } else {
            Diagnostic::new(format!("invalid module name `{name}`")).at_key("name").with_help(rules)
        };
        return Err(d.in_file(&file).into());
    }

    let platforms: Vec<Platform> = if base.platforms.is_empty() {
        vec![Platform::Jvm]
    } else {
        base.platforms.iter().copied().collect::<BTreeSet<_>>().into_iter().collect()
    };
    let Some(specs) = base.scala.clone().map(OneOrMany::into_vec) else {
        let toolchain = match ctx.root_module {
            Some(_) => "`toolchain.scala`".to_string(),
            None => format!("`toolchain.scala` in {WORKSPACE_FILE}"),
        };
        return Err(Diagnostic::new("no Scala version")
            .in_file(&file)
            .with_help(format!("set `scala:` here, {toolchain}, or `scala: none` for a Java-only module"))
            .into());
    };
    let scalas = match resolve_scala_versions(ctx, &specs) {
        Ok(s) => s,
        // Errors in the workspace file are reported there, once.
        Err(d) => {
            return Err(match exp.scala_origin {
                Some(ScalaOrigin::Toolchain) => ctx.in_ws(d.at_key("toolchain.scala")),
                Some(ScalaOrigin::Preset(p)) => ctx.in_ws(d.at_key(format!("presets.{p}.scala"))),
                Some(ScalaOrigin::Module) | None => d.in_file(&file).at_key("scala"),
            }
            .into());
        }
    };
    if scalas == [None] && platforms != [Platform::Jvm] {
        return Err(Diagnostic::new("Java-only modules (`scala: none`) can only target the jvm platform")
            .in_file(&file)
            .at_key("platforms")
            .into());
    }

    let mut variants = Vec::new();
    for &platform in &platforms {
        for scala in &scalas {
            let id = variant_id(&name, platform, scala.as_ref());
            let mut value = exp.effective.clone();
            for entry in &mut exp.variants {
                if entry.selector.matches(platform, scala.as_ref()) {
                    entry.matched = true;
                    for overlay in &entry.overlays {
                        merge_module(&mut value, overlay.clone());
                    }
                }
            }
            match from_value::<ModuleFile>(&value, &file)
                .and_then(|cfg| build_variant(ctx, &name, rel_dir, &file, id, platform, scala.clone(), cfg))
            {
                Ok(v) => variants.push(v),
                Err(d) => diags.0.extend(d.0),
            }
        }
    }
    let mut seen_gen_names: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for v in &variants {
        for gen_name in v.generators.keys() {
            let lower = gen_name.to_ascii_lowercase();
            if let Some(first) = seen_gen_names.get(&lower) {
                if first != gen_name {
                    diags.push(
                        Diagnostic::new(format!(
                            "generator `{gen_name}` collides with `{first}` on case-insensitive filesystems"
                        ))
                        .in_file(&file)
                        .at_key(format!("generators.{gen_name}"))
                        .with_help("use generator names that differ beyond ASCII letter case"),
                    );
                }
            } else {
                seen_gen_names.insert(lower, gen_name.clone());
            }
        }
    }
    reconcile_variant_generators(&name, &mut variants);
    let all_ids: Vec<String> = platforms
        .iter()
        .flat_map(|&p| scalas.iter().map(move |s| (p, s)))
        .map(|(p, s)| variant_id(&name, p, s.as_ref()))
        .collect();
    for entry in exp.variants.iter().filter(|e| e.in_module && !e.matched) {
        diags.push(
            Diagnostic::new(format!("variant selector `{}` matches no variant", entry.key))
                .in_file(&file)
                .at_key(format!("variants.{}", entry.key))
                .with_help(format!("this module's variants: {}", all_ids.join(", "))),
        );
    }
    let mut ide_primary = variants.first().map(|v| v.id.clone()).unwrap_or_default();
    if let Some(selector) = base.ide.as_ref().and_then(|ide| ide.primary.as_deref()) {
        match VariantSelector::parse(selector) {
            Err(e) => {
                let d = Diagnostic::new(format!("invalid variant selector `{selector}`: {e}"))
                    .in_file(&file)
                    .at_key("ide.primary");
                diags.push(match e.help() {
                    Some(help) => d.with_help(help),
                    None => d,
                });
            }
            Ok(sel) => match variants.iter().find(|v| sel.matches(v.platform, v.scala.as_ref())) {
                Some(v) => ide_primary = v.id.clone(),
                None => diags.push(
                    Diagnostic::new(format!("`ide.primary` selector `{selector}` matches no variant"))
                        .in_file(&file)
                        .at_key("ide.primary")
                        .with_help(format!("this module's variants: {}", all_ids.join(", "))),
                ),
            },
        }
    }
    let dir = if rel_dir.as_os_str().is_empty() { ".".to_string() } else { slash_path(rel_dir) };
    diags.dedup();
    diags.into_result(Module { name, dir, variants, ide_primary })
}

/// Resolves a `scala` value (one or more versions, catalog references, or `none`).
pub(super) fn resolve_scala_versions(ctx: &Ctx, specs: &[Ver]) -> Result<Vec<Option<ScalaVersion>>, Diagnostic> {
    if specs.is_empty() {
        return Err(Diagnostic::new("`scala` lists no versions")
            .with_help("list at least one Scala version, or use `scala: none` for a Java-only module"));
    }
    if specs.iter().any(|s| s.as_str() == "none") {
        if specs.len() > 1 {
            return Err(Diagnostic::new("`none` cannot be combined with other Scala versions"));
        }
        return Ok(vec![None]);
    }
    let mut out: Vec<Option<ScalaVersion>> = Vec::new();
    for spec in specs {
        let VersionSpec::Exact { version } = resolve_catalog(ctx, "scala", spec)? else {
            return Err(Diagnostic::new(format!("Scala version `{spec}` must be an exact version, not a range")));
        };
        let sv = ScalaVersion::parse(&version).map_err(Diagnostic::new)?;
        if out.iter().flatten().any(|s| s.binary == sv.binary) {
            return Err(Diagnostic::new(format!("two Scala versions with binary version {}", sv.binary)));
        }
        out.push(Some(sv));
    }
    Ok(out)
}

/// Resolves `catalog:`/`catalog:<name>` for `key`; other specs pass through.
fn resolve_catalog(ctx: &Ctx, key: &str, spec: &Ver) -> Result<VersionSpec, Diagnostic> {
    let parsed = VersionSpec::parse(spec.as_str());
    let VersionSpec::Catalog { catalog } = &parsed else { return Ok(parsed) };
    let table = match catalog {
        None => Some(&ctx.config.catalog),
        Some(name) => ctx.config.catalogs.get(name),
    };
    let Some(table) = table else {
        let known: Vec<_> = ctx.config.catalogs.keys().map(String::as_str).collect();
        return Err(Diagnostic::new(format!("unknown catalog `{}`", catalog.as_deref().unwrap_or_default()))
            .with_help(format!(
                "named catalogs: {}",
                if known.is_empty() { "(none)".into() } else { known.join(", ") }
            )));
    };
    match table.get(key) {
        Some(v) => Ok(VersionSpec::parse(v.as_str())),
        None => {
            let label =
                catalog.as_deref().map(|c| format!("catalog `{c}`")).unwrap_or_else(|| "the default catalog".into());
            let elsewhere: Vec<_> = ctx
                .config
                .catalogs
                .iter()
                .filter(|(_, t)| t.contains_key(key))
                .map(|(n, _)| format!("catalog:{n}"))
                .collect();
            let d = Diagnostic::new(format!("`{key}` is not in {label}"));
            Err(if elsewhere.is_empty() { d } else { d.with_help(format!("found in: {}", elsewhere.join(", "))) })
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_variant(
    ctx: &Ctx,
    name: &str,
    rel_dir: &Path,
    file: &Path,
    id: String,
    platform: Platform,
    scala: Option<ScalaVersion>,
    cfg: ModuleFile,
) -> Result<Variant, Diagnostics> {
    let mut diags = Diagnostics::default();
    let mut dependencies = Vec::new();
    let mut workspace_dependencies = Vec::new();
    // Each external coordinate's first declaration (key path) and its effective version.
    let mut declared: std::collections::HashMap<String, (String, VersionSpec)> = std::collections::HashMap::new();
    let scoped = [
        (Scope::Compile, &cfg.dependencies),
        (Scope::Provided, &cfg.provided_dependencies),
        (Scope::Runtime, &cfg.runtime_dependencies),
        (Scope::Test, &cfg.test_dependencies),
    ];
    for (scope, deps) in scoped {
        for (key, spec) in deps {
            let at = format!("{}.{key}", scope.key());
            let written = VersionSpec::parse(spec.version().as_str());
            if !key.contains(':') {
                match written {
                    _ if key == name => diags.push(
                        Diagnostic::new(format!("module `{name}` cannot depend on itself")).in_file(file).at_key(at),
                    ),
                    VersionSpec::Workspace { range } if range == "*" => match spec {
                        DepSpec::Detailed(d)
                            if !d.exclude.is_empty()
                                || d.classifier.is_some()
                                || d.kind.is_some()
                                || d.transitive.is_some() =>
                        {
                            diags.push(
                                Diagnostic::new(
                                    "`exclude`, `classifier`, `type` and `transitive` apply only to external \
                                     dependencies",
                                )
                                .in_file(file)
                                .at_key(at),
                            )
                        }
                        _ => workspace_dependencies.push(WorkspaceDependency { scope, module: key.clone() }),
                    },
                    VersionSpec::Workspace { range } => diags.push(
                        Diagnostic::new(format!("`workspace:{range}` is not supported; use `workspace:*`"))
                            .in_file(file)
                            .at_key(at),
                    ),
                    _ => diags.push(
                        Diagnostic::new(format!(
                            "`{key}` looks like a workspace module; its version must be `workspace:*`"
                        ))
                        .in_file(file)
                        .at_key(at)
                        .with_help("external dependencies are written `org:name`, `org::name` or `org:::name`"),
                    ),
                }
                continue;
            }
            match external_dependency(ctx, scope, key, spec, scala.is_some()) {
                Ok(d) => {
                    // One version per coordinate: a variant selects and locks each once.
                    let coord = d.coord.to_string();
                    match declared.get(&coord) {
                        Some((first_at, first)) if *first != d.version => diags.push(
                            Diagnostic::new(format!(
                                "`{coord}` is declared with different versions: `{first}` at `{first_at}` and `{}` at `{at}`",
                                d.version
                            ))
                            .in_file(file)
                            .at_key(at)
                            .with_help(
                                "use one version in every scope, e.g. put it in the catalog and write `catalog` in each",
                            ),
                        ),
                        Some(_) => {}
                        None => {
                            declared.insert(coord, (at, d.version.clone()));
                        }
                    }
                    dependencies.push(d);
                }
                Err(d) => diags.push(d.in_file(file).at_key(at)),
            }
        }
    }
    let mut compiler_plugins = Vec::new();
    for (key, spec) in &cfg.compiler_plugins {
        let at = format!("compilerPlugins.{key}");
        if scala.is_none() {
            diags.push(Diagnostic::new("Java-only modules cannot have compiler plugins").in_file(file).at_key(at));
            continue;
        }
        match external_dependency(ctx, Scope::Provided, key, spec, true) {
            Ok(d) => compiler_plugins.push(d),
            Err(d) => diags.push(d.in_file(file).at_key(at)),
        }
    }
    // Invalid BOM coordinates are reported by `module_checks`; catalog lookups here.
    // A Java-only module skips workspace BOMs that need a Scala version (`org::name`): they
    // can't name an artifact for it. Its own such BOMs are errors, like dependencies.
    let mut boms: Vec<Dependency> =
        ctx.boms.iter().filter(|b| scala.is_some() || b.coord.cross == CrossKind::Java).cloned().collect();
    for (key, spec) in &cfg.boms {
        let Ok(coord) = Coord::parse(key) else { continue };
        if scala.is_none() && coord.cross != CrossKind::Java {
            diags.push(
                Diagnostic::new(format!(
                    "`{coord}` needs a Scala version, but this module is Java-only (`scala: none`)"
                ))
                .in_file(file)
                .at_key(format!("boms.{key}"))
                .with_help("use the full artifact name with a single `:`, e.g. `org:name_3`"),
            );
            continue;
        }
        match bom_dependency(ctx, key, spec) {
            Ok(b) => match boms.iter_mut().find(|w| w.coord == b.coord) {
                Some(w) => *w = b,
                None => boms.push(b),
            },
            Err(d) => diags.push(d.in_file(file).at_key(format!("boms.{key}"))),
        }
    }
    // The module's own directories were checked as written; any that leave the workspace here
    // came from a preset, which can't know the module's depth.
    let depth = depth_of(rel_dir);
    let dir_lists = [
        ("sources", &cfg.sources),
        ("resources", &cfg.resources),
        ("testSources", &cfg.test_sources),
        ("testResources", &cfg.test_resources),
    ];
    for (key, list) in dir_lists {
        for dir in list.iter().flatten().filter(|d| !is_absolute(d) && leaves_root(d, depth)) {
            diags.push(
                Diagnostic::new(format!("`{dir}` (from a preset) is outside the workspace for this module"))
                    .in_file(file)
                    .at_key(key)
                    .with_help(INSIDE_WORKSPACE),
            );
        }
    }
    let module_root = rel_dir.to_path_buf();
    let resolve_dirs = |explicit: &Option<Vec<String>>, defaults: &[&str], scope_dir: &str| -> Vec<PathBuf> {
        match explicit {
            Some(list) => list.iter().map(|d| normalize(&module_root.join(d))).collect(),
            None => {
                let mut dirs: Vec<PathBuf> = defaults.iter().map(|d| module_root.join(d)).collect();
                if defaults.iter().any(|d| d.ends_with("scala")) {
                    for suffix in source_suffixes(platform, scala.as_ref()) {
                        let dir = module_root.join(format!("src/{scope_dir}/scala-{suffix}"));
                        if ctx.root.join(&dir).is_dir() {
                            dirs.push(dir);
                        }
                    }
                }
                dirs
            }
        }
    };
    let sources = resolve_dirs(&cfg.sources, &["src/main/scala", "src/main/java"], "main");
    let resources = resolve_dirs(&cfg.resources, &["src/main/resources"], "main");
    let test_sources = resolve_dirs(&cfg.test_sources, &["src/test/scala", "src/test/java"], "test");
    let test_resources = resolve_dirs(&cfg.test_resources, &["src/test/resources"], "test");
    let out_dir = PathBuf::from(".scpm/out").join(&id);
    let mut tasks = ctx.config.tasks.clone();
    tasks.extend(cfg.tasks.clone());
    let variant_suffix = id.split_once('@').map_or(id.as_str(), |(_, s)| s);
    let mut generators = IndexMap::new();
    for (gen_name, def) in &cfg.generators {
        match resolve_generator(ctx, name, variant_suffix, gen_name, def, scala.as_ref()) {
            Ok(resolved) => {
                generators.insert(gen_name.clone(), resolved);
            }
            Err(d) => diags.push(d.in_file(file)),
        }
    }
    let variant = Variant {
        id,
        module: name.to_string(),
        platform,
        scala,
        organization: cfg.organization.clone().or_else(|| ctx.config.organization.clone()),
        version: cfg.version.as_ref().map(|v| v.0.clone()),
        dependencies,
        workspace_dependencies,
        compiler_plugins,
        boms,
        scalac_options: cfg.scalac_options.clone(),
        javac_options: cfg.javac_options.clone(),
        release: cfg.release.as_ref().map(|v| v.0.clone()),
        main_class: cfg.main_class.clone(),
        jvm_options: cfg.jvm_options.clone(),
        env: cfg.env.clone(),
        sources,
        resources,
        test_sources,
        test_resources,
        generated_sources: cfg.generated_sources.iter().map(|d| out_dir.join(d)).collect(),
        out_dir,
        publish: cfg.publish.unwrap_or(false),
        version_scheme: cfg.version_scheme,
        tasks,
        generators,
        js: cfg.js,
        native: cfg.native,
    };
    diags.into_result(variant)
}

fn external_dependency(
    ctx: &Ctx,
    scope: Scope,
    key: &str,
    spec: &DepSpec,
    is_scala: bool,
) -> Result<Dependency, Diagnostic> {
    let coord = Coord::parse(key).map_err(|e| Diagnostic::new(e.to_string()))?;
    if !is_scala && coord.cross != CrossKind::Java {
        return Err(Diagnostic::new(format!(
            "`{coord}` needs a Scala version, but this module is Java-only (`scala: none`)"
        ))
        .with_help("use the full artifact name with a single `:`, e.g. `org:name_3`"));
    }
    let version = resolve_catalog(ctx, key, spec.version())?;
    if let VersionSpec::Workspace { .. } = version {
        return Err(Diagnostic::new("`workspace:` is only for workspace modules (keys without `:`)"));
    }
    let (exclude, classifier, kind, transitive, natives) = match spec {
        DepSpec::Version(_) => (Vec::new(), None, None, true, None),
        DepSpec::Detailed(d) => {
            (d.exclude.clone(), d.classifier.clone(), d.kind.clone(), d.transitive.unwrap_or(true), d.natives.clone())
        }
    };
    for pattern in &exclude {
        if pattern.split(':').count() != 2 {
            return Err(Diagnostic::new(format!("invalid exclusion `{pattern}`; expected `org:name` (`*` allowed)")));
        }
    }
    if let Some(n) = &natives {
        check_natives(n).map_err(|d| Diagnostic { message: format!("natives: {}", d.message), ..d })?;
    }
    Ok(Dependency {
        scope,
        coord,
        spec: spec.version().0.clone(),
        version,
        exclude,
        classifier,
        kind,
        transitive,
        natives,
    })
}

/// A native mapping (`natives:`, `lock.nativeClassifiers`): known systems, and classifiers that
/// can be part of a file name (they become one in the cache and the lock key).
pub(super) fn check_natives(natives: &std::collections::BTreeMap<String, String>) -> Result<(), Diagnostic> {
    for (system, classifier) in natives {
        if crate::system::known(system).is_none() {
            return Err(Diagnostic::new(format!("unknown system `{system}`"))
                .with_help(format!("known systems: {}", crate::system::known_names())));
        }
        if classifier.trim().is_empty() || classifier.contains(['/', '\\', ':', '@']) || classifier.contains("..") {
            return Err(Diagnostic::new(format!("invalid classifier `{classifier}` for {system}")).with_help(
                "a classifier is a plain name such as `linux-x86_64`; leave a system out for no native jar",
            ));
        }
    }
    Ok(())
}

/// A BOM entry (`org:name: <spec>`): its version resolves through catalogs like a dependency's.
pub(super) fn bom_dependency(ctx: &Ctx, key: &str, spec: &Ver) -> Result<Dependency, Diagnostic> {
    let coord = Coord::parse(key).map_err(|e| Diagnostic::new(e.to_string()))?;
    let version = resolve_catalog(ctx, key, spec)?;
    if let VersionSpec::Workspace { .. } = version {
        return Err(Diagnostic::new("a BOM's version cannot be `workspace:`"));
    }
    Ok(Dependency {
        scope: Scope::Compile,
        coord,
        spec: spec.0.clone(),
        version,
        exclude: Vec::new(),
        classifier: None,
        kind: None,
        transitive: false,
        natives: None,
    })
}

const VARIANT_VARS: [&str; 4] = ["${scalaBinaryVersion}", "${scalaVersion}", "${platform}", "${variant}"];

fn has_variant_var(s: &str) -> bool {
    VARIANT_VARS.iter().any(|v| s.contains(v))
}

fn references_variant_var(
    run: Option<&GeneratorRun>,
    args: &[String],
    tool: Option<&ResolvedGeneratorTool>,
    depfile: Option<&str>,
    env: &IndexMap<String, String>,
) -> bool {
    let in_run = match run {
        Some(GeneratorRun::Shell { command }) => has_variant_var(command),
        Some(GeneratorRun::Argv { argv }) => argv.iter().any(|s| has_variant_var(s)),
        None => false,
    };
    let in_tool = tool
        .is_some_and(|t| t.args.iter().any(|s| has_variant_var(s)) || t.jvm_options.iter().any(|s| has_variant_var(s)));
    in_run
        || in_tool
        || args.iter().any(|s| has_variant_var(s))
        || depfile.is_some_and(has_variant_var)
        || env.values().any(|s| has_variant_var(s))
}

fn same_generator_def(a: &ResolvedGenerator, b: &ResolvedGenerator) -> bool {
    a.run == b.run
        && a.tool == b.tool
        && a.args == b.args
        && a.inputs == b.inputs
        && a.upstream_inputs == b.upstream_inputs
        && a.env == b.env
        && a.cache == b.cache
        && a.depfile == b.depfile
        && a.scope == b.scope
        && a.kind == b.kind
}

/// Promotes a module's generator to `per_variant` (separate `.scpm/gen/<module>/<gen>/<variant>/`
/// directories) whenever its resolved definition differs across variants or any variant marks it
/// `per_variant`, so distinct variant definitions never collide on one output directory and a
/// shared directory never overlaps a per-variant subdirectory. Identical non-per-variant
/// definitions across variants keep their shared `.scpm/gen/<module>/<gen>` output directory.
fn reconcile_variant_generators(module_name: &str, variants: &mut [Variant]) {
    let mut needs_per_variant: BTreeSet<String> = BTreeSet::new();
    let mut first_def: std::collections::HashMap<String, ResolvedGenerator> = std::collections::HashMap::new();
    for v in variants.iter() {
        for (gen_name, g) in &v.generators {
            if g.per_variant {
                needs_per_variant.insert(gen_name.clone());
            }
            if let Some(first) = first_def.get(gen_name) {
                if !same_generator_def(first, g) {
                    needs_per_variant.insert(gen_name.clone());
                }
            } else {
                first_def.insert(gen_name.clone(), g.clone());
            }
        }
    }
    if needs_per_variant.is_empty() {
        return;
    }
    for v in variants.iter_mut() {
        let suffix = v.variant_suffix().to_string();
        for (gen_name, g) in v.generators.iter_mut() {
            if needs_per_variant.contains(gen_name) && !g.per_variant {
                g.per_variant = true;
                g.out_dir = PathBuf::from(".scpm").join("gen").join(module_name).join(gen_name).join(&suffix);
            }
        }
    }
}

fn resolve_generator(
    ctx: &Ctx,
    module_name: &str,
    variant_suffix: &str,
    gen_name: &str,
    def: &GeneratorDef,
    scala: Option<&ScalaVersion>,
) -> Result<ResolvedGenerator, Diagnostic> {
    let at = format!("generators.{gen_name}");
    let run = def.run.as_ref().map(|r| match r {
        OneOrMany::One(command) => GeneratorRun::Shell { command: command.clone() },
        OneOrMany::Many(argv) => GeneratorRun::Argv { argv: argv.clone() },
    });
    let tool = match &def.tool {
        Some(tool) => Some(resolve_generator_tool(ctx, tool, scala).map_err(|d| d.at_key(format!("{at}.tool")))?),
        None => None,
    };
    if run.is_none() && tool.is_none() {
        return Err(Diagnostic::new(format!("generator `{gen_name}` must set `run` or `tool`")).at_key(&at));
    }
    if run.is_none()
        && let Some(t) = &tool
        && t.main_class.is_none()
    {
        return Err(Diagnostic::new(format!(
            "generator `{gen_name}` uses `tool` without `run` and has no `mainClass`"
        ))
        .at_key(format!("{at}.tool"))
        .with_help("set `tool.mainClass` to invoke the tool directly, or set `run:` using `${toolClasspath}`"));
    }
    let per_variant = def.per_variant.unwrap_or(false)
        || references_variant_var(run.as_ref(), &def.args, tool.as_ref(), def.depfile.as_deref(), &def.env);
    let mut out_dir = PathBuf::from(".scpm").join("gen").join(module_name).join(gen_name);
    if per_variant {
        out_dir = out_dir.join(variant_suffix);
    }
    Ok(ResolvedGenerator {
        name: gen_name.to_string(),
        run,
        tool,
        args: def.args.clone(),
        inputs: def.inputs.clone(),
        upstream_inputs: def.upstream_inputs.clone(),
        env: def.env.clone(),
        cache: def.cache.unwrap_or(true),
        depfile: def.depfile.clone(),
        per_variant,
        scope: def.scope.unwrap_or(GeneratorScope::Main),
        kind: def.kind.unwrap_or(GeneratorOutputKind::Sources),
        out_dir,
    })
}

fn resolve_generator_tool(
    ctx: &Ctx,
    tool: &GeneratorTool,
    scala: Option<&ScalaVersion>,
) -> Result<ResolvedGeneratorTool, Diagnostic> {
    let (coord_str, ver, main_class, jvm_options, args) = match tool {
        GeneratorTool::Compact(s) => {
            let (c, v) = split_compact_tool(s)?;
            (c.to_string(), Ver(v.to_string()), None, Vec::new(), Vec::new())
        }
        GeneratorTool::Detailed(d) => {
            (d.coord.clone(), d.version.clone(), d.main_class.clone(), d.jvm_options.clone(), d.args.clone())
        }
    };
    let parsed_coord = Coord::parse(&coord_str).map_err(|e| Diagnostic::new(e.to_string()))?;
    if scala.is_none() && parsed_coord.cross != CrossKind::Java {
        return Err(Diagnostic::new(format!(
            "`{parsed_coord}` needs a Scala version, but this module is Java-only (`scala: none`)"
        ))
        .with_help("use the full artifact name with a single `:`, e.g. `org:name_3`"));
    }
    let version = resolve_catalog(ctx, &coord_str, &ver)?;
    if let VersionSpec::Workspace { .. } = version {
        return Err(Diagnostic::new("a generator tool's version cannot be `workspace:`"));
    }
    // Generator tools run on the JVM regardless of the owning variant's platform (`js`/`native`),
    // so resolve any Scala-cross coordinate against `Platform::Jvm`.
    let coord = match (parsed_coord.cross, scala) {
        (CrossKind::Java, _) => parsed_coord,
        (_, Some(s)) => Coord {
            org: parsed_coord.org.clone(),
            name: parsed_coord.artifact_name(&s.full, Platform::Jvm),
            cross: CrossKind::Java,
        },
        (_, None) => unreachable!("checked above"),
    };
    let dependency = Dependency {
        scope: Scope::Provided,
        coord,
        spec: ver.0,
        version,
        exclude: Vec::new(),
        classifier: None,
        kind: None,
        transitive: true,
        natives: None,
    };
    Ok(ResolvedGeneratorTool { dependency, main_class, jvm_options, args })
}
