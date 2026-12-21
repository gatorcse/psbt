use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_yaml_ng::Value;

use crate::config::{
    DepSpec, GeneratorDef, GeneratorOutputKind, MODULE_FILE, ModuleFile, OneOrMany, RunCommand, ToolDef, WORKSPACE_FILE,
};
use crate::coord::{Coord, CrossKind};
use crate::diag::{Diagnostic, Diagnostics, slash_path};
use crate::merge::{merge_module, untag_replace};
use crate::platform::Platform;
use crate::selector::VariantSelector;
use crate::version::{ScalaVersion, Ver, VersionSpec};

use super::validate::{
    INSIDE_WORKSPACE, Kind, check_cwd_path, check_depfile_path, check_input_glob, depth_of, is_absolute, leaves_root,
    module_checks, normalize, normalize_variant_keys, split_tool_coord, unknown_preset,
};
use super::{
    Ctx, DeclarationOwner, Dependency, DependencyDeclaration, Generator, GeneratorKind, Module, ResolvedTool, Scope,
    Variant, VersionSource, WorkspaceDependency, from_value, parse_file, source_suffixes, valid_module_name,
    variant_id, workspace_key_help,
};
use super::{SettingSource, settings};

/// Where a module's effective `scala` came from, so errors point at the right file.
#[derive(Debug, Clone, PartialEq)]
enum ScalaOrigin {
    Toolchain,
    Preset(String),
    Module,
}

/// Record the last layer supplying each version at the same point it is merged.
/// Only keys surviving expansion are looked up. A later reintroduction after
/// `!replace` necessarily supplies a new version and overwrites the old origin.
#[derive(Clone, Default)]
struct Effective {
    value: Value,
    /// Only consumers of named settings need ordinary key locations.
    local_settings: Option<HashMap<String, SettingSource>>,
    imports: settings::Values,
    origins: HashMap<&'static str, HashMap<String, DependencyDeclaration>>,
    /// Lists append across overlays. Track each occurrence rather than just the last list.
    bundle_origins: HashMap<&'static str, Vec<DependencyDeclaration>>,
}

impl Effective {
    fn merge(&mut self, mut overlay: Value, file: &Path, owner: &DeclarationOwner, selector: Option<&str>) {
        if let Some(map) = overlay.as_mapping_mut() {
            // Select from the original declarations, never the merged lists.
            map.remove("use");
            if let Some(local) = &mut self.local_settings {
                for &key in crate::config::SETTING_KEYS {
                    // As in merge_module, plain null inherits. A tagged
                    // !replace null explicitly clears the key.
                    if !matches!(map.get(key), None | Some(Value::Null)) {
                        let path = owner.key_path(selector, key).join(".");
                        local.insert(key.into(), SettingSource { file: file.to_owned(), key: path });
                    }
                }
            }
        }
        for scope in [
            "dependencies",
            "providedDependencies",
            "runtimeDependencies",
            "testDependencies",
            "compilerPlugins",
            "boms",
        ] {
            let Some(layer) = overlay.get(scope) else { continue };
            let declaration = DependencyDeclaration {
                file: file.to_owned(),
                owner: owner.clone(),
                selector: selector.map(str::to_owned),
                scope,
            };
            let bundles = layer.get("bundles");
            if matches!(layer, Value::Tagged(_))
                || bundles.is_some_and(|v| !matches!(v, Value::Sequence(_) | Value::Null))
            {
                self.bundle_origins.remove(scope);
            }
            // !replace discards preceding origins, then contributes its own list.
            let bundles = bundles.map(|v| match v {
                Value::Tagged(tag) => &tag.value,
                value => value,
            });
            if let Some(Value::Sequence(names)) = bundles {
                self.bundle_origins
                    .entry(scope)
                    .or_default()
                    .extend(std::iter::repeat_n(declaration.clone(), names.len()));
            }
            let Some(entries) = layer.as_mapping() else { continue };
            for (key, spec) in entries {
                let Some(key) = key.as_str() else { continue };
                let version = spec.get("version").unwrap_or(spec);
                if version.is_null() || version.is_mapping() {
                    continue;
                }
                if !version.is_sequence() {
                    self.origins.entry(scope).or_default().insert(key.to_owned(), declaration.clone());
                }
            }
        }
        merge_module(&mut self.value, overlay);
    }

    fn expand_bundles(
        &self,
        ctx: &Ctx,
        scope: Scope,
        names: &[String],
        is_scala: bool,
        diags: &mut Diagnostics,
    ) -> Vec<Dependency> {
        let mut roots = Vec::new();
        for (index, name) in names.iter().enumerate() {
            let Some(origin) = self.bundle_origins.get(scope.key()).and_then(|entries| entries.get(index)) else {
                diags
                    .push(Diagnostic::new("cannot locate bundle selection").at_key(format!("{}.bundles", scope.key())));
                continue;
            };
            // The raw declaration check reports unknown names once per manifest.
            let Some(members) = ctx.bundles.get(name) else { continue };
            for dep in members {
                if !is_scala && dep.coord.cross != CrossKind::Java {
                    diags.push(Diagnostic::new(format!(
                        "`{}` in bundle `{name}` needs a Scala version, but this module is Java-only (`scala: none`)",
                        dep.coord
                    )).in_file(&origin.file).at_key(format!("{}.bundles", origin.path().join("."))));
                    continue;
                }
                let declaration = DependencyDeclaration {
                    file: dep.declaration.file.clone(),
                    owner: DeclarationOwner::Bundle { name: name.clone(), selection: Box::new(origin.clone()) },
                    selector: None,
                    scope: scope.key(),
                };
                roots.push(Dependency { scope, declaration, ..dep.clone() });
            }
        }
        roots
    }

    fn declaration(&self, scope: &str, key: &str) -> Result<DependencyDeclaration, Diagnostic> {
        self.origins
            .get(scope)
            .and_then(|entries| entries.get(key))
            .cloned()
            .ok_or_else(|| Diagnostic::new(format!("cannot locate dependency declaration `{scope}.{key}`")))
    }
}

/// A `variants` entry; entries repeated under the same selector are merged into the first.
struct VariantEntry {
    key: String,
    selector: VariantSelector,
    overlays: Vec<(DeclarationOwner, Value)>,
    /// Whether the module's own file has this selector (only then is "matches no variant" an
    /// error: presets may carry entries for variants a module doesn't have).
    in_module: bool,
    matched: bool,
}

/// A module's config during expansion (design §4.4, "Effective variant config").
struct Expansion {
    effective: Effective,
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
        let owner = DeclarationOwner::Preset(name.to_owned());
        self.effective.merge(own, ctx.setting_path(&format!("presets.{name}")), &owner, None);
        self.add_variants(variants, owner);
    }

    fn add_variants(&mut self, variants: Option<Value>, owner: DeclarationOwner) {
        let in_module = owner == DeclarationOwner::Module;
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
                    entry.overlays.push((owner.clone(), overlay));
                    entry.in_module |= in_module;
                }
                None => self.variants.push(VariantEntry {
                    key: key.to_string(),
                    selector,
                    overlays: vec![(owner.clone(), overlay)],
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
pub(super) fn load_module(
    ctx: &Ctx,
    rel_dir: &Path,
    read: &mut dyn FnMut(&Path) -> std::io::Result<String>,
) -> Result<Module, (String, Diagnostics)> {
    expand_module(ctx, rel_dir, read).map_err(|d| {
        let declared = read(&ctx.root.join(rel_dir).join(MODULE_FILE))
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

fn expand_module(
    ctx: &Ctx,
    rel_dir: &Path,
    read: &mut dyn FnMut(&Path) -> std::io::Result<String>,
) -> Result<Module, Diagnostics> {
    let file = rel_dir.join(MODULE_FILE);
    let (typed, mut raw): (ModuleFile, Value) = match &ctx.root_module {
        Some(module) if rel_dir.as_os_str().is_empty() => module.parse(&file)?,
        _ => parse_file(ctx.root, &ctx.root.join(&file), read).map_err(workspace_key_help)?,
    };
    let mut diags = Diagnostics::default();
    let checks = module_checks(ctx, &typed, "", Kind::Module, Some(depth_of(rel_dir)));
    for d in normalize_variant_keys(&mut raw, "").into_iter().chain(checks) {
        diags.push(d.in_file(&file));
    }

    // Resolution order (design §4.4): toolchain defaults → presets → module → variants.
    let mut exp = Expansion {
        effective: Effective {
            value: Value::Mapping(Default::default()),
            local_settings: (!typed.uses.is_empty() || typed.variants.values().any(|v| !v.uses.is_empty()))
                .then(HashMap::new),
            ..Default::default()
        },
        applied: HashSet::new(),
        variants: Vec::new(),
        scala_origin: None,
    };
    if let Some(scala) = &ctx.config.toolchain.scala {
        exp.effective.value.as_mapping_mut().expect("mapping").insert("scala".into(), Value::String(scala.0.clone()));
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
    exp.effective.merge(own, &file, &DeclarationOwner::Module, None);
    exp.add_variants(own_variants, DeclarationOwner::Module);
    if let Err(d) = settings::select(&ctx.settings, &typed.uses, &file, "", &mut exp.effective.imports) {
        diags.push(d);
    }
    if !diags.is_empty() {
        diags.dedup();
        return Err(diags);
    }

    let base: ModuleFile = from_value(&exp.effective.value, &file)?;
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
        let toolchain = match ctx.config.delegated_file("toolchain") {
            Some(file) => format!("`toolchain.scala` in {file}"),
            None if ctx.root_module.is_some() => "`toolchain.scala`".to_string(),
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
            let mut effective = exp.effective.clone();
            for entry in &mut exp.variants {
                if entry.selector.matches(platform, scala.as_ref()) {
                    entry.matched = true;
                    if let Some(variant) = typed.variants.get(&entry.key)
                        && !variant.uses.is_empty()
                        && let Err(d) = settings::select(
                            &ctx.settings,
                            &variant.uses,
                            &file,
                            &format!("variants.{}.", entry.key),
                            &mut effective.imports,
                        )
                    {
                        diags.push(d);
                    }
                    for (owner, overlay) in &entry.overlays {
                        let source = match owner {
                            DeclarationOwner::Preset(name) => ctx.setting_path(&format!("presets.{name}")),
                            _ => &file,
                        };
                        effective.merge(overlay.clone(), source, owner, Some(&entry.key));
                    }
                }
            }
            // Apply imports after every matching selector has contributed its
            // declarations, so no overlay can shadow or append to a selection.
            for (key, imported) in &effective.imports {
                if let Some(local) = effective.local_settings.as_ref().and_then(|map| map.get(key)) {
                    diags.push(settings::conflict(key, local, &imported.source));
                    continue;
                }
                effective
                    .value
                    .as_mapping_mut()
                    .expect("module mapping")
                    .insert(key.as_str().into(), (*imported.value).clone());
            }
            match from_value::<ModuleFile>(&effective.value, &file)
                .and_then(|cfg| build_variant(ctx, &name, rel_dir, &file, id, platform, scala.clone(), cfg, &effective))
            {
                Ok(v) => variants.push(v),
                Err(d) => diags.0.extend(d.0),
            }
        }
    }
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
    if variants.len() > 1 {
        check_module_scoped_generators(&variants, &platforms, &scalas, &file, &mut diags);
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
        let version = match resolve_catalog(ctx, "scala", spec)? {
            (VersionSpec::Exact { version }, _) => version,
            _ => {
                return Err(Diagnostic::new(format!("Scala version `{spec}` must be an exact version")));
            }
        };
        let sv = ScalaVersion::parse(&version).map_err(Diagnostic::new)?;
        if out.iter().flatten().any(|s| s.binary == sv.binary) {
            return Err(Diagnostic::new(format!("two Scala versions with binary version {}", sv.binary)));
        }
        out.push(Some(sv));
    }
    Ok(out)
}

/// Resolves `catalog:`/`catalog:<name>` for `key` and returns its provenance chain; other specs
/// pass through with their inline declaration step.
fn resolve_catalog(ctx: &Ctx, key: &str, spec: &Ver) -> Result<(VersionSpec, Vec<VersionSource>), Diagnostic> {
    let mut source = vec![VersionSource::Inline { declared: spec.as_str().to_string() }];
    let parsed = VersionSpec::parse(spec.as_str()).map_err(|e| Diagnostic::new(e.to_string()).with_help(e.help()))?;
    let VersionSpec::Catalog { catalog } = &parsed else { return Ok((parsed, source)) };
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
    let name = catalog.as_deref().unwrap_or("default").to_string();
    match table.get(key) {
        Some(v) => {
            let resolved =
                VersionSpec::parse(v.as_str()).map_err(|e| Diagnostic::new(e.to_string()).with_help(e.help()))?;
            source.push(VersionSource::Catalog { name, declared: v.as_str().to_string() });
            Ok((resolved, source))
        }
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
    effective: &Effective,
) -> Result<Variant, Diagnostics> {
    let mut diags = Diagnostics::default();
    let mut dependencies = Vec::new();
    let mut workspace_dependencies = Vec::new();
    let mut bundle_selections = indexmap::IndexMap::new();
    let scoped = [
        (Scope::Compile, &cfg.dependencies),
        (Scope::Provided, &cfg.provided_dependencies),
        (Scope::Runtime, &cfg.runtime_dependencies),
        (Scope::Test, &cfg.test_dependencies),
    ];
    for (scope, deps) in scoped {
        for (key, spec) in deps {
            let at = format!("{}.{key}", scope.key());
            let Some(version) = spec.version() else {
                if let DepSpec::Bundles(names) = spec {
                    bundle_selections.insert(scope, names.clone());
                    dependencies.extend(effective.expand_bundles(ctx, scope, names, scala.is_some(), &mut diags));
                }
                continue;
            };
            let written = VersionSpec::parse(version.as_str());
            if !key.contains(':') {
                match written {
                    _ if key == name => diags.push(
                        Diagnostic::new(format!("module `{name}` cannot depend on itself")).in_file(file).at_key(at),
                    ),
                    Ok(VersionSpec::Workspace { range }) if range == "*" || range == "test" => {
                        let target_test = range == "test";
                        if target_test && scope != Scope::Test {
                            diags.push(
                                Diagnostic::new("`workspace:test` is only allowed in `testDependencies`")
                                    .in_file(file)
                                    .at_key(at)
                                    .with_help(
                                        "use `workspace:*` for main outputs, or move the dependency to \
                                         `testDependencies`",
                                    ),
                            );
                        } else {
                            match spec {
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
                                _ => workspace_dependencies.push(WorkspaceDependency {
                                    scope,
                                    module: key.clone(),
                                    test: target_test,
                                }),
                            }
                        }
                    }
                    Ok(VersionSpec::Workspace { range }) => diags.push(
                        Diagnostic::new(format!(
                            "`workspace:{range}` is not supported; use `workspace:*` (or `workspace:test` in `testDependencies`)"
                        ))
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
            match effective
                .declaration(scope.key(), key)
                .and_then(|decl| external_dependency(ctx, scope, key, spec, scala.is_some(), decl))
            {
                Ok(d) => dependencies.push(d),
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
        match effective
            .declaration("compilerPlugins", key)
            .and_then(|decl| external_dependency(ctx, Scope::Provided, key, spec, true, decl))
        {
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
        match effective.declaration("boms", key).and_then(|decl| bom_dependency(ctx, key, spec, decl)) {
            Ok(b) => match boms.iter_mut().find(|w| w.coord == b.coord) {
                Some(w) => *w = b,
                None => boms.push(b),
            },
            Err(d) => diags.push(d.in_file(file).at_key(format!("boms.{key}"))),
        }
    }
    if boms.is_empty() {
        for dep in dependencies.iter().filter(|d| d.is_bom_managed()) {
            let mut path = dep.declaration.path();
            let key = dep.coord.to_string();
            path.push(&key);
            diags.push(
                Diagnostic::new(format!(
                    "{} requests a BOM-managed version but {id} imports no applicable BOM",
                    dep.coord
                ))
                .in_file(&dep.declaration.file)
                .at_key(path.join("."))
                .with_help("import a BOM under 'boms' in the module or workspace, or specify an exact version"),
            );
        }
    }
    let setting_sources: indexmap::IndexMap<_, _> =
        effective.imports.iter().map(|(key, value)| (key.clone(), value.chain(key, &ctx.settings))).collect();
    // Presets and shared settings only know their path depth at the consumer.
    let depth = depth_of(rel_dir);
    let dir_lists = [
        ("sources", &cfg.sources),
        ("resources", &cfg.resources),
        ("testSources", &cfg.test_sources),
        ("testResources", &cfg.test_resources),
    ];
    for (key, list) in dir_lists {
        for dir in list.iter().flatten().filter(|d| !is_absolute(d) && leaves_root(d, depth)) {
            if let Some(source) = setting_sources.get(key).and_then(|chain| chain.last()) {
                diags.push(
                    Diagnostic::new(format!("`{dir}` is outside the workspace for {id}"))
                        .in_file(&source.file)
                        .at_key(&source.key)
                        .with_help(INSIDE_WORKSPACE),
                );
                continue;
            }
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
    let out_dir = crate::out_layout::OutLayout::relative_variant_dir(&id);
    let effective_org = cfg.organization.clone().or_else(|| ctx.config.organization.clone());
    let effective_version = cfg.version.as_ref().map(|v| v.0.clone());
    let generators = resolve_generators(
        ctx,
        name,
        &id,
        platform,
        scala.as_ref(),
        effective_org.as_deref(),
        effective_version.as_deref(),
        depth,
        file,
        &cfg.generators,
        &mut diags,
    );
    let variant = Variant {
        setting_sources,
        id,
        module: name.to_string(),
        platform,
        scala,
        organization: effective_org,
        version: effective_version,
        dependencies,
        bundle_selections,
        workspace_dependencies,
        compiler_plugins,
        boms,
        scalac_options: cfg.scalac_options.clone(),
        javac_options: cfg.javac_options.clone(),
        release: cfg.release.as_ref().map(|v| v.0.clone()),
        main_class: cfg.main_class.clone(),
        jvm_options: cfg.jvm_options.clone(),
        env: cfg.env.clone(),
        test_parallelism: cfg.test_parallelism,
        sources,
        resources,
        test_sources,
        test_resources,
        generators,
        out_dir,
        publish: cfg.publish.unwrap_or(false),
        version_scheme: cfg.version_scheme,
        test_working_dir: cfg.test_working_dir.or(ctx.config.test_working_dir).unwrap_or_default(),
    };
    diags.into_result(variant)
}

/// Check even unused bundles once in their defining manifest. Workspace roots
/// are templates; the consuming dependency map supplies scope and selection.
pub(super) fn load_bundles(ctx: &mut Ctx, diags: &mut Diagnostics) {
    for (name, bundle) in &ctx.config.bundles {
        let mut members = Vec::new();
        if name.trim().is_empty() {
            diags.push(ctx.in_ws(Diagnostic::new("bundle names cannot be empty").at_key("bundles")));
        }
        for (key, declared) in bundle.members() {
            let declaration = DependencyDeclaration {
                file: ctx.setting_path(&format!("bundles.{name}")).to_owned(),
                owner: DeclarationOwner::Workspace,
                selector: None,
                scope: "bundles",
            };
            let spec = DepSpec::Version(Ver(declared.into()));
            match external_dependency(ctx, Scope::Compile, key, &spec, true, declaration) {
                Ok(mut dep) => {
                    let selection = VersionSource::Bundle { name: name.clone(), declared: declared.into() };
                    if let Some(step @ VersionSource::Inline { .. }) = dep.source.first_mut() {
                        *step = selection;
                    } else {
                        dep.source.insert(0, selection);
                    }
                    members.push(dep);
                }
                Err(d) => diags.push(ctx.in_ws(d.at_key(format!("bundles.{name}.{key}")))),
            }
        }
        ctx.bundles.insert(name.clone(), members);
    }
}

fn external_dependency(
    ctx: &Ctx,
    scope: Scope,
    key: &str,
    spec: &DepSpec,
    is_scala: bool,
    declaration: DependencyDeclaration,
) -> Result<Dependency, Diagnostic> {
    let coord = Coord::parse(key).map_err(|e| Diagnostic::new(e.to_string()))?;
    if !is_scala && coord.cross != CrossKind::Java {
        return Err(Diagnostic::new(format!(
            "`{coord}` needs a Scala version, but this module is Java-only (`scala: none`)"
        ))
        .with_help("use the full artifact name with a single `:`, e.g. `org:name_3`"));
    }
    let version = spec.version().ok_or_else(|| Diagnostic::new("expected a dependency version"))?;
    let (resolved, mut source) = resolve_catalog(ctx, key, version)?;
    let version = match resolved {
        VersionSpec::Bom => {
            if declaration.scope == "compilerPlugins" {
                return Err(Diagnostic::new("compiler plugins cannot use a BOM-managed version"));
            }
            source = vec![VersionSource::Bom { declared: version.as_str().to_owned() }];
            resolved.to_string()
        }
        VersionSpec::Exact { version } => version,
        VersionSpec::Workspace { .. } => {
            return Err(Diagnostic::new("`workspace:` is only for workspace modules (keys without `:`)"));
        }
        VersionSpec::Catalog { .. } => {
            return Err(Diagnostic::new("catalog entries must be exact versions"));
        }
    };
    let (exclude, classifier, kind, transitive, natives) = match spec {
        DepSpec::Version(_) => (Vec::new(), None, None, true, None),
        DepSpec::Bundles(_) => return Err(Diagnostic::new("expected a dependency version")),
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
    Ok(Dependency { scope, coord, version, source, declaration, exclude, classifier, kind, transitive, natives })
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
pub(super) fn bom_dependency(
    ctx: &Ctx,
    key: &str,
    spec: &Ver,
    declaration: DependencyDeclaration,
) -> Result<Dependency, Diagnostic> {
    let coord = Coord::parse(key).map_err(|e| Diagnostic::new(e.to_string()))?;
    let (resolved, source) = resolve_catalog(ctx, key, spec)?;
    let version = match resolved {
        VersionSpec::Bom => return Err(Diagnostic::new("a BOM import requires an exact version or catalog reference")),
        VersionSpec::Exact { version } => version,
        VersionSpec::Workspace { .. } => {
            return Err(Diagnostic::new("a BOM's version cannot be `workspace:`"));
        }
        VersionSpec::Catalog { .. } => {
            return Err(Diagnostic::new("catalog entries must be exact versions"));
        }
    };
    Ok(Dependency {
        scope: Scope::Compile,
        coord,
        version,
        source,
        declaration,
        exclude: Vec::new(),
        classifier: None,
        kind: None,
        transitive: false,
        natives: None,
    })
}

pub(super) fn generator_texts(g: &Generator) -> Vec<&str> {
    let mut texts = Vec::new();
    match &g.kind {
        GeneratorKind::Run(RunCommand::Shell(s)) => texts.push(s.as_str()),
        GeneratorKind::Run(RunCommand::Argv(v)) => texts.extend(v.iter().map(String::as_str)),
        GeneratorKind::Tool(tool) => texts.extend(tool.jvm_options.iter().map(String::as_str)),
    }
    texts.extend(g.args.iter().map(String::as_str));
    texts.extend(g.env.values().map(String::as_str));
    if let Some(d) = &g.depfile {
        texts.push(d.as_str());
    }
    if let Some(c) = &g.cwd {
        texts.push(c.as_str());
    }
    texts
}

#[allow(clippy::too_many_arguments)]
fn resolve_generators(
    ctx: &Ctx,
    module_name: &str,
    variant_id: &str,
    platform: Platform,
    scala: Option<&ScalaVersion>,
    organization: Option<&str>,
    version: Option<&str>,
    depth: usize,
    file: &Path,
    defs: &indexmap::IndexMap<String, GeneratorDef>,
    diags: &mut Diagnostics,
) -> Vec<Generator> {
    let mut out = Vec::new();
    let variant_suffix = variant_id.strip_prefix(&format!("{module_name}@")).unwrap_or(variant_id);
    for (gen_name, def) in defs {
        let prefix = format!("generators.{gen_name}");
        let mut ok = true;
        if def.run.is_none() && def.tool.is_none() {
            diags.push(
                Diagnostic::new(format!("generator `{gen_name}` must specify either `run` or `tool`"))
                    .in_file(file)
                    .at_key(&prefix),
            );
            ok = false;
        }
        if def.run.is_some() && def.tool.is_some() {
            ok = false;
        }
        if def.tool.is_none() && !def.args.is_empty() {
            diags.push(
                Diagnostic::new("`args` applies only to `tool` generators")
                    .in_file(file)
                    .at_key(format!("{prefix}.args")),
            );
            ok = false;
        }
        for (i, pat) in def.inputs.iter().enumerate() {
            if let Some(d) = check_input_glob(pat, Some(depth)) {
                diags.push(d.in_file(file).at_key(format!("{prefix}.inputs[{i}]")));
                ok = false;
            }
        }
        if let Some(cwd) = &def.cwd
            && let Some(d) = check_cwd_path(cwd, Some(depth))
        {
            if check_cwd_path(cwd, None).is_none() {
                diags.push(d.in_file(file).at_key(format!("{prefix}.cwd")));
            }
            ok = false;
        }
        if let Some(depfile) = &def.depfile
            && let Some(d) = check_depfile_path(depfile, Some(depth))
        {
            diags.push(d.in_file(file).at_key(format!("{prefix}.depfile")));
            ok = false;
        }

        let kind = match (&def.run, &def.tool) {
            (Some(run), None) => Some(GeneratorKind::Run(run.clone())),
            (None, Some(tool)) => match resolve_tool(ctx, platform, scala, tool) {
                Ok(t) => Some(GeneratorKind::Tool(t)),
                Err((sub_key, d)) => {
                    diags.push(d.in_file(file).at_key(format!("{prefix}.tool.{sub_key}")));
                    ok = false;
                    None
                }
            },
            _ => None,
        };
        if !ok {
            continue;
        }
        let Some(kind) = kind else { continue };
        let per_variant = def.per_variant.unwrap_or(false);
        let output_dir = if per_variant {
            PathBuf::from(".scpk/gen").join(module_name).join(format!("@{variant_suffix}")).join(gen_name)
        } else {
            PathBuf::from(".scpk/gen").join(module_name).join(gen_name)
        };
        let generator = Generator {
            name: gen_name.clone(),
            kind,
            args: def.args.clone(),
            inputs: def.inputs.clone(),
            output_kind: def.output_kind.unwrap_or(GeneratorOutputKind::Sources),
            output_dir,
            per_variant,
            cache: def.cache.unwrap_or(true),
            depfile: def.depfile.clone(),
            env: def.env.clone(),
            cwd: def.cwd.clone(),
        };
        for text in generator_texts(&generator) {
            if text.contains("${depfile}") && generator.depfile.is_none() {
                diags.push(
                    Diagnostic::new("`${depfile}` placeholder used, but `depfile:` is not set")
                        .in_file(file)
                        .at_key(&prefix),
                );
            }
            if (text.contains("${scalaVersion}") || text.contains("${scalaBinaryVersion}")) && scala.is_none() {
                diags.push(
                    Diagnostic::new("`${scalaVersion}` / `${scalaBinaryVersion}` cannot be used in a Java-only module (`scala: none`)")
                        .in_file(file)
                        .at_key(&prefix),
                );
            }
            if text.contains("${organization}") && organization.is_none() {
                diags.push(
                    Diagnostic::new("`${organization}` placeholder used, but `organization:` is not set")
                        .in_file(file)
                        .at_key(&prefix)
                        .with_help("set `organization:` in scpk.yaml or scpk-workspace.yaml"),
                );
            }
            if text.contains("${version}") && version.is_none() {
                diags.push(
                    Diagnostic::new("`${version}` placeholder used, but `version:` is not set")
                        .in_file(file)
                        .at_key(&prefix)
                        .with_help("set `version:` in scpk.yaml"),
                );
            }
        }
        out.push(generator);
    }
    out
}

fn resolve_tool(
    ctx: &Ctx,
    platform: Platform,
    scala: Option<&ScalaVersion>,
    tool: &ToolDef,
) -> Result<ResolvedTool, (&'static str, Diagnostic)> {
    let Some(raw_coord) = tool.coord.as_deref() else {
        return Err(("coord", Diagnostic::new("`tool.coord` is required")));
    };
    let (coord_str, embedded_ver) = split_tool_coord(raw_coord).map_err(|d| ("coord", d))?;
    let coord = Coord::parse(coord_str).map_err(|e| ("coord", Diagnostic::new(e.to_string())))?;
    if scala.is_none() && coord.cross != CrossKind::Java {
        return Err((
            "coord",
            Diagnostic::new(format!("`{coord}` needs a Scala version, but this module is Java-only (`scala: none`)"))
                .with_help("use the full artifact name with a single `:`, e.g. `org:name_3`"),
        ));
    }
    let ver_owned: Ver;
    let ver_spec = match (&tool.version, embedded_ver) {
        (Some(_), Some(_)) => {
            return Err((
                "version",
                Diagnostic::new("tool specifies both a version in `coord` and a separate `version`"),
            ));
        }
        (Some(v), None) => v,
        (None, Some(v)) => {
            ver_owned = Ver(v.to_string());
            &ver_owned
        }
        (None, None) => {
            return Err((
                "version",
                Diagnostic::new("`tool.version` is required (or append `:<version>` to `tool.coord`)"),
            ));
        }
    };
    let (resolved, source) = resolve_catalog(ctx, coord_str, ver_spec).map_err(|d| ("version", d))?;
    let version = match resolved {
        VersionSpec::Exact { version } => version,
        VersionSpec::Workspace { .. } => {
            return Err(("version", Diagnostic::new("a generator `tool` cannot use `workspace:`")));
        }
        VersionSpec::Catalog { .. } | VersionSpec::Bom => {
            return Err((
                "version",
                Diagnostic::new("a generator tool requires an exact version or catalog reference"),
            ));
        }
    };
    let Some(main_class) = tool.main_class.as_deref() else {
        return Err(("mainClass", Diagnostic::new("`tool.mainClass` is required")));
    };
    if main_class.trim().is_empty() || main_class.chars().any(char::is_whitespace) {
        return Err(("mainClass", Diagnostic::new(format!("invalid `mainClass` `{main_class}`"))));
    }
    let transitive = tool.transitive.unwrap_or(true);
    let artifact = match scala {
        Some(s) => coord.artifact_name(&s.full, platform),
        None => coord.name.clone(),
    };
    let mut boot_name = format!("tool@{}:{artifact}:{version}", coord.org);
    if !tool.exclude.is_empty() || tool.classifier.is_some() || !transitive {
        use sha2::{Digest, Sha256};
        let doc = serde_json::json!({
            "exclude": &tool.exclude,
            "classifier": &tool.classifier,
            "transitive": transitive,
        });
        let digest = Sha256::digest(serde_json::to_vec(&doc).expect("tool options serialize"));
        boot_name.push('@');
        boot_name.push_str(&scpk_fs::fs_util::hex(&digest)[..12]);
    }
    Ok(ResolvedTool {
        coord,
        version,
        source,
        main_class: main_class.to_string(),
        jvm_options: tool.jvm_options.clone(),
        exclude: tool.exclude.clone(),
        classifier: tool.classifier.clone(),
        transitive,
        boot_name,
    })
}

fn check_module_scoped_generators(
    variants: &[Variant],
    platforms: &[Platform],
    scalas: &[Option<ScalaVersion>],
    file: &Path,
    diags: &mut Diagnostics,
) {
    let mut names: BTreeSet<&str> = BTreeSet::new();
    for v in variants {
        for g in &v.generators {
            if !g.per_variant {
                names.insert(g.name.as_str());
            }
        }
    }
    let multi_platform = platforms.len() > 1;
    let multi_scala = scalas.len() > 1;
    let multi_org = variants.iter().map(|v| v.organization.as_deref()).collect::<BTreeSet<_>>().len() > 1;
    let multi_ver = variants.iter().map(|v| v.version.as_deref()).collect::<BTreeSet<_>>().len() > 1;
    for name in names {
        let first = variants.iter().find_map(|v| v.generators.iter().find(|g| g.name == name));
        let Some(first) = first else { continue };
        let differs = variants.iter().any(|v| v.generators.iter().find(|g| g.name == name) != Some(first));
        if differs {
            diags.push(
                Diagnostic::new(format!(
                    "generator `{name}` differs across variants of `{}` while `perVariant` is false",
                    variants[0].module
                ))
                .in_file(file)
                .at_key(format!("generators.{name}"))
                .with_help("set `perVariant: true` so each variant gets its own generated output directory"),
            );
            continue;
        }
        let uses_variant_var = generator_texts(first).iter().any(|t| {
            t.contains("${variant}")
                || t.contains("${compileClasspath}")
                || t.contains("${upstreamResourceDirs}")
                || (multi_platform && t.contains("${platform}"))
                || (multi_scala && (t.contains("${scalaVersion}") || t.contains("${scalaBinaryVersion}")))
                || (multi_org && t.contains("${organization}"))
                || (multi_ver && t.contains("${version}"))
        });
        if uses_variant_var {
            diags.push(
                Diagnostic::new(format!(
                    "generator `{name}` uses variant-specific placeholders across multiple variants while `perVariant` is false"
                ))
                .in_file(file)
                .at_key(format!("generators.{name}"))
                .with_help("set `perVariant: true` so each variant generates into its own output directory"),
            );
        }
    }
}
