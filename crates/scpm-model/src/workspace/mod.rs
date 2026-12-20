//! Loading a workspace: discover modules, validate files, expand presets, resolve catalogs
//! and compute each module's variants (design §4).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

mod discover;
mod expand;
mod include;
mod settings;
mod validate;

use discover::discover_modules;
use expand::{bom_dependency, load_module};
pub use validate::split_tool_coord;
use validate::{normalize_all_variant_keys, normalize_variant_keys, validate_workspace, validate_workspace_deps};

use indexmap::IndexMap;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_yaml_ng::Value;

use crate::config::{
    GeneratorOutputKind, MODULE_FILE, ModuleFile, ModuleIde, Repository, RunCommand, TestWorkingDir, VersionScheme,
    WORKSPACE_FILE, WORKSPACE_IDE_KEYS, WORKSPACE_ONLY_KEYS, WorkspaceFile, WorkspaceIde,
};
use crate::coord::Coord;
use crate::diag::{Diagnostic, Diagnostics, closest, ser_opt_path, ser_path, ser_paths};
use crate::merge::{has_replace_tags, parse_with_visible_tags, strip_replace_tags, unknown_tags};
use crate::platform::Platform;
use crate::version::ScalaVersion;
use crate::yaml_blocks::{Blocks, parses_to, subset, subset_or_odd};

/// A loaded, fully resolved workspace.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Workspace {
    #[serde(serialize_with = "ser_path")]
    pub root: PathBuf,
    /// `None` for a lone `scpm.yaml` without a workspace file.
    #[serde(serialize_with = "ser_opt_path")]
    pub workspace_file: Option<PathBuf>,
    #[serde(skip)]
    pub config: WorkspaceFile,
    /// Sorted by name.
    pub modules: Vec<Module>,
    /// Warnings emitted while discovering modules (for example, unreadable directories skipped).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Module {
    pub name: String,
    /// Directory relative to the workspace root (`.` for the root module), `/`-separated.
    pub dir: String,
    pub variants: Vec<Variant>,
    /// The variant `scpm ide idea` turns into an IntelliJ module (`ide.primary`, else the first).
    pub ide_primary: String,
}

impl Module {
    /// The variant IDEs that allow one variant per module show (`ide.primary`).
    pub fn primary_variant(&self) -> &Variant {
        self.variants.iter().find(|v| v.id == self.ide_primary).unwrap_or(&self.variants[0])
    }
}

/// One step from the consuming module through a `use` selection to its declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SettingSource {
    #[serde(serialize_with = "ser_path")]
    pub file: PathBuf,
    pub key: String,
}

/// One buildable unit: a module on one platform with one Scala version.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Variant {
    /// `core@jvm-3`, or `core@jvm` for a Java-only module.
    pub id: String,
    pub module: String,
    pub platform: Platform,
    /// `None` for Java-only modules (`scala: none`).
    pub scala: Option<ScalaVersion>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub dependencies: Vec<Dependency>,
    /// Effective selections before member expansion, in declaration order.
    /// Conversions need the selected lists after preset and variant replacement.
    #[serde(skip)]
    pub bundle_selections: IndexMap<Scope, Vec<String>>,
    /// Only imported settings have a provenance chain, ordered consumer to provider.
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub setting_sources: IndexMap<String, Vec<SettingSource>>,
    pub workspace_dependencies: Vec<WorkspaceDependency>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub compiler_plugins: Vec<Dependency>,
    /// BOMs, workspace ones first; a module BOM replaces a workspace BOM with the same key.
    /// Their versions resolve through catalogs like dependencies'; they are never added to a
    /// classpath themselves.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub boms: Vec<Dependency>,
    pub scalac_options: Vec<String>,
    pub javac_options: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub main_class: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub jvm_options: Vec<String>,
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub env: IndexMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub test_parallelism: Option<u32>,
    /// Paths relative to the workspace root.
    #[serde(serialize_with = "ser_paths")]
    pub sources: Vec<PathBuf>,
    #[serde(serialize_with = "ser_paths")]
    pub resources: Vec<PathBuf>,
    #[serde(serialize_with = "ser_paths")]
    pub test_sources: Vec<PathBuf>,
    #[serde(serialize_with = "ser_paths")]
    pub test_resources: Vec<PathBuf>,
    /// `.scpm/out/<variant-id>/`, relative to the workspace root.
    #[serde(serialize_with = "ser_path")]
    pub out_dir: PathBuf,

    pub publish: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_scheme: Option<VersionScheme>,
    pub test_working_dir: TestWorkingDir,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub generators: Vec<Generator>,
}

/// A resolved declarative generator on a variant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Generator {
    pub name: String,
    #[serde(flatten)]
    pub kind: GeneratorKind,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<String>,
    pub output_kind: GeneratorOutputKind,
    /// `.scpm/gen/<module>/<gen>/` (or `.scpm/gen/<module>/@<variant>/<gen>/` when `per_variant`).
    #[serde(serialize_with = "ser_path")]
    pub output_dir: PathBuf,
    pub per_variant: bool,
    pub cache: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub depfile: Option<String>,
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub env: IndexMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum GeneratorKind {
    Run(RunCommand),
    Tool(ResolvedTool),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedTool {
    pub coord: Coord,
    pub version: String,
    pub source: Vec<VersionSource>,
    pub main_class: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub jvm_options: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classifier: Option<String>,
    pub transitive: bool,
    /// Key in `scpm-lock.yaml` `boot:`.
    pub boot_name: String,
}

impl Generator {
    pub fn is_test(&self) -> bool {
        matches!(self.output_kind, GeneratorOutputKind::TestSources | GeneratorOutputKind::TestResources)
    }

    pub fn uses_compile_classpath(&self) -> bool {
        expand::generator_texts(self).iter().any(|t| t.contains("${compileClasspath}"))
    }
}

impl Variant {
    pub fn generated_dirs(&self, kind: GeneratorOutputKind) -> impl Iterator<Item = &PathBuf> {
        self.generators.iter().filter(move |g| g.output_kind == kind).map(|g| &g.output_dir)
    }

    pub fn all_sources(&self) -> Vec<PathBuf> {
        self.sources.iter().chain(self.generated_dirs(GeneratorOutputKind::Sources)).cloned().collect()
    }

    pub fn all_resources(&self) -> Vec<PathBuf> {
        self.resources.iter().chain(self.generated_dirs(GeneratorOutputKind::Resources)).cloned().collect()
    }

    pub fn all_test_sources(&self) -> Vec<PathBuf> {
        self.test_sources.iter().chain(self.generated_dirs(GeneratorOutputKind::TestSources)).cloned().collect()
    }

    pub fn all_test_resources(&self) -> Vec<PathBuf> {
        self.test_resources.iter().chain(self.generated_dirs(GeneratorOutputKind::TestResources)).cloned().collect()
    }

    pub fn has_test_source_generator(&self) -> bool {
        self.generators.iter().any(|g| g.output_kind == GeneratorOutputKind::TestSources)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum Scope {
    Compile,
    Provided,
    Runtime,
    Test,
}

impl Scope {
    /// The manifest key listing dependencies of this scope.
    pub fn key(self) -> &'static str {
        match self {
            Scope::Compile => "dependencies",
            Scope::Provided => "providedDependencies",
            Scope::Runtime => "runtimeDependencies",
            Scope::Test => "testDependencies",
        }
    }
}

/// Which manifest key a dependency belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DepScope {
    Compile,
    Provided,
    Runtime,
    Test,
    Plugin,
}

impl DepScope {
    pub const ALL: [DepScope; 5] =
        [DepScope::Compile, DepScope::Provided, DepScope::Runtime, DepScope::Test, DepScope::Plugin];

    pub fn key(self) -> &'static str {
        match self {
            DepScope::Compile => "dependencies",
            DepScope::Provided => "providedDependencies",
            DepScope::Runtime => "runtimeDependencies",
            DepScope::Test => "testDependencies",
            DepScope::Plugin => "compilerPlugins",
        }
    }

    pub fn entries(self, module: &ModuleFile) -> &IndexMap<String, crate::config::DepSpec> {
        match self {
            Self::Compile => &module.dependencies,
            Self::Provided => &module.provided_dependencies,
            Self::Runtime => &module.runtime_dependencies,
            Self::Test => &module.test_dependencies,
            Self::Plugin => &module.compiler_plugins,
        }
    }

    pub fn from_scope(s: Scope) -> Self {
        match s {
            Scope::Compile => DepScope::Compile,
            Scope::Provided => DepScope::Provided,
            Scope::Runtime => DepScope::Runtime,
            Scope::Test => DepScope::Test,
        }
    }
}

impl FromStr for DepScope {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "compile" => Ok(DepScope::Compile),
            "provided" => Ok(DepScope::Provided),
            "runtime" => Ok(DepScope::Runtime),
            "test" => Ok(DepScope::Test),
            "plugin" => Ok(DepScope::Plugin),
            other => Err(format!("unknown scope `{other}`")),
        }
    }
}

/// One step in the provenance chain for a dependency's resolved version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum VersionSource {
    /// The applicable BOM supplies this version during resolution.
    Bom { declared: String },
    /// Declared directly on the module/variant (or workspace BOM).
    Inline { declared: String },
    /// Version written on a bundle member, or "catalog" for a coordinate-only list.
    Bundle { name: String, declared: String },
    /// Resolved from a workspace catalog (`default` or a named catalog).
    Catalog { name: String, declared: String },
}

/// The winning declaration of one external root in a variant. A catalog reference
/// still belongs to this declaration, but its version belongs to the catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DependencyDeclaration {
    /// Workspace-relative manifest path.
    pub file: PathBuf,
    pub owner: DeclarationOwner,
    pub selector: Option<String>,
    /// Manifest map key, distinguishing e.g. plugins from provided dependencies.
    pub scope: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeclarationOwner {
    Module,
    Preset(String),
    Workspace,
    /// The workspace owns the member. The consumer owns the bundle selection.
    Bundle {
        name: String,
        selection: Box<DependencyDeclaration>,
    },
}

impl DeclarationOwner {
    fn key_path<'a>(&'a self, selector: Option<&'a str>, key: &'a str) -> Vec<&'a str> {
        if let Self::Bundle { name, .. } = self {
            return vec!["bundles", name];
        }
        let mut keys = Vec::new();
        if let Self::Preset(name) = self {
            keys.extend(["presets", name.as_str()]);
        }
        if let Some(selector) = selector {
            keys.extend(["variants", selector]);
        }
        keys.push(key);
        keys
    }
}

impl DependencyDeclaration {
    /// YAML keys leading to the map containing this dependency's coordinate.
    pub fn path(&self) -> Vec<&str> {
        self.owner.key_path(self.selector.as_deref(), self.scope)
    }
}

/// An external (Maven) dependency.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Dependency {
    pub scope: Scope,
    pub coord: Coord,
    /// The model retains the "bom" marker after resolution. Check
    /// `is_bom_managed()` before treating this string as an exact version.
    pub version: String,
    /// Provenance chain from manifest declaration to concrete version.
    pub source: Vec<VersionSource>,
    #[serde(skip)]
    pub declaration: DependencyDeclaration,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classifier: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub transitive: bool,
    /// `natives:`: system → classifier, replacing the built-in mapping (design §5.4).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub natives: Option<std::collections::BTreeMap<String, String>>,
}

impl Dependency {
    pub fn is_bom_managed(&self) -> bool {
        matches!(self.source.last(), Some(VersionSource::Bom { .. }))
    }

    /// The membership selection is independent of who owns the version.
    pub fn bundle(&self) -> Option<&str> {
        match &self.declaration.owner {
            DeclarationOwner::Bundle { name, .. } => Some(name),
            _ => None,
        }
    }
}

/// A dependency on another module in the workspace (`util: workspace:*` or `util: workspace:test`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceDependency {
    pub scope: Scope,
    pub module: String,
    /// When `true` (`workspace:test` in `testDependencies`), also depends on the target module's
    /// test outputs (`test-classes`, `testResources`) and test/provided dependencies.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub test: bool,
}

/// Unique `(from_module, to_module)` pairs for every `workspace:test` (`test->test`) dependency.
pub fn test_to_test_edges(ws: &Workspace) -> Vec<(String, String)> {
    let mut edges = std::collections::BTreeSet::new();
    for m in &ws.modules {
        for v in &m.variants {
            for dep in &v.workspace_dependencies {
                if dep.test {
                    edges.insert((m.name.clone(), dep.module.clone()));
                }
            }
        }
    }
    edges.into_iter().collect()
}

/// Concise recommendation notice when any module uses `workspace:test`, or `None` when unused
/// or silenced via `SCPM_NO_TESTKIT_NOTICE`.
pub fn test_dep_notice(ws: &Workspace) -> Option<String> {
    if std::env::var_os("SCPM_NO_TESTKIT_NOTICE").is_some_and(|v| !v.is_empty() && v != "0") {
        return None;
    }
    let edges = test_to_test_edges(ws);
    if edges.is_empty() {
        return None;
    }
    let mut by_target: std::collections::BTreeMap<String, Vec<String>> = std::collections::BTreeMap::new();
    for (from, to) in edges {
        by_target.entry(to).or_default().push(from);
    }
    let targets: Vec<String> =
        by_target.iter().map(|(to, froms)| format!("{to} (from {})", froms.join(", "))).collect();
    let cmd = if by_target.len() == 1 {
        let only = by_target.keys().next().expect("non-empty");
        format!("`scpm convert testkit {only}`")
    } else {
        "`scpm convert testkit <module>`".to_string()
    };
    Some(format!(
        "workspace uses test-to-test dependencies (`workspace:test`) on: {}. Extracting shared test helpers into a regular module improves incremental caching and IDE support; run {cmd} to migrate.",
        targets.join("; ")
    ))
}

impl Workspace {
    /// Root-level IDE exclusions must leave every module's generated sources visible.
    pub fn ide_root_excludes(&self) -> &'static [&'static str] {
        if self.variants().any(|v| !v.generators.is_empty()) {
            &[
                ".scpm/out",
                ".scpm/runs",
                ".scpm/logs",
                ".scpm/ide",
                ".scpm/idea-out",
                ".scpm/gen/.staging",
                ".scpm/gen/.stamps",
                ".metals",
                ".bsp",
            ]
        } else {
            &[".scpm", ".metals", ".bsp"]
        }
    }

    pub fn variants(&self) -> impl Iterator<Item = &Variant> {
        self.modules.iter().flat_map(|m| m.variants.iter())
    }

    pub fn variant(&self, id: &str) -> Option<&Variant> {
        self.variants().find(|v| v.id == id)
    }

    /// The file that holds the workspace settings: `scpm-workspace.yaml`, or a single-module
    /// project's `scpm.yaml`.
    pub fn settings_file(&self) -> &'static str {
        if self.workspace_file.is_some() { WORKSPACE_FILE } else { MODULE_FILE }
    }

    pub fn module(&self, name: &str) -> Option<&Module> {
        self.modules.iter().find(|m| m.name == name)
    }

    /// Parse declarations before preset and variant expansion, including pending edits.
    /// Use the loader's single-file split and typed YAML parser so editors see the same
    /// numeric selectors and `!replace` values as a fresh workspace load.
    pub fn parse_module_declarations(&self, path: &Path, text: &str) -> Result<ModuleFile, Diagnostics> {
        let file = rel(&self.root, path);
        let (module, _) = if self.workspace_file.is_none() {
            split_single_text(text.to_owned())?.module.parse(&file)?
        } else {
            parse_text::<ModuleFile>(&file, text).map_err(workspace_key_help)?
        };
        Ok(module)
    }

    /// Working directory for `v`'s tests under `base_root` (`ws.root`, or BSP's `display_root`).
    pub fn test_working_dir_under(&self, base_root: &Path, v: &Variant) -> PathBuf {
        match v.test_working_dir {
            TestWorkingDir::Module => {
                self.module(&v.module).map(|m| base_root.join(&m.dir)).unwrap_or_else(|| base_root.to_path_buf())
            }
            TestWorkingDir::Workspace => base_root.to_path_buf(),
        }
    }

    /// Working directory for `v`'s tests: the module directory or the workspace root.
    pub fn test_working_dir(&self, v: &Variant) -> PathBuf {
        self.test_working_dir_under(&self.root, v)
    }

    /// Repositories in resolution order; `[central]` when none are configured.
    pub fn repositories(&self) -> Vec<Repository> {
        if self.config.repositories.is_empty() {
            vec![Repository::Named("central".into())]
        } else {
            self.config.repositories.clone()
        }
    }
}

/// Finds the workspace containing `start` and loads it.
pub fn load(start: &Path) -> Result<Workspace, Diagnostics> {
    load_recording(start, |_, _| {})
}

/// Load as in [`load`], recording the exact manifest text used for expansion. Editors
/// must plan against these bytes, not a second read that may already be a newer version.
pub fn load_recording(start: &Path, mut record: impl FnMut(&Path, &str)) -> Result<Workspace, Diagnostics> {
    let (root, workspace_file) = find_root(start)?;
    load_at(&root, workspace_file, None, &mut |path| {
        let text = fs::read_to_string(path)?;
        record(path, &text);
        Ok(text)
    })
}

/// Expand proposed version edits with the original module list and buffered
/// manifests. The writer checks for layout changes separately before commit.
pub fn reload_from(
    ws: &Workspace,
    mut read: impl FnMut(&Path) -> std::io::Result<String>,
) -> Result<Workspace, Diagnostics> {
    load_at(&ws.root, ws.workspace_file.clone(), Some(&ws.modules), &mut read)
}

/// Walks up from `start` to the nearest `scpm-workspace.yaml`; falls back to the nearest
/// `scpm.yaml` (a single-module project).
pub fn find_root(start: &Path) -> Result<(PathBuf, Option<PathBuf>), Diagnostics> {
    let start = start.canonicalize().map_err(|e| Diagnostic::new(format!("cannot access {}: {e}", start.display())))?;
    let mut nearest_module = None;
    for dir in start.ancestors() {
        if dir.join(WORKSPACE_FILE).is_file() {
            return Ok((dir.to_path_buf(), Some(dir.join(WORKSPACE_FILE))));
        }
        if nearest_module.is_none() && dir.join(MODULE_FILE).is_file() {
            nearest_module = Some(dir.to_path_buf());
        }
    }
    nearest_module.map(|dir| (dir, None)).ok_or_else(|| {
        Diagnostic::new(format!("no {WORKSPACE_FILE} or {MODULE_FILE} found in {} or any parent", start.display()))
            .with_help("run scpm from inside a workspace, or pass -C <dir>")
            .into()
    })
}

fn load_at(
    root: &Path,
    workspace_file: Option<PathBuf>,
    snapshot: Option<&[Module]>,
    read: &mut dyn FnMut(&Path) -> std::io::Result<String>,
) -> Result<Workspace, Diagnostics> {
    let mut diags = Diagnostics::default();
    let (mut config, mut raw, root_module) = match &workspace_file {
        Some(path) => {
            let (config, raw) = parse_file::<WorkspaceFile>(root, path, read).map_err(legacy_ws_help)?;
            (config, raw, None)
        }
        None if snapshot.is_some() || root.join(MODULE_FILE).is_file() => {
            let single = split_single(root, read)?;
            (single.config, single.raw, Some(single.module))
        }
        None => (WorkspaceFile::default(), Value::Mapping(Default::default()), None),
    };
    // Module membership is always declared in the root. Discover it before
    // reading includes so a module cannot also be parsed as workspace settings.
    let ws_file = match &workspace_file {
        Some(p) => Some(rel(root, p)),
        None => root_module.as_ref().map(|_| PathBuf::from(MODULE_FILE)),
    };
    let mut warnings = Vec::new();
    let dirs = match snapshot {
        Some(modules) => modules.iter().map(module_dir).collect(),
        None => discover_modules(root, &config, ws_file.as_deref(), &mut diags, &mut warnings),
    };
    if !config.include.is_empty() {
        include::load(root, &mut config, &mut raw, root_module.as_ref(), &dirs, read)?;
    }
    let mut ctx = Ctx {
        root,
        config: &config,
        presets: IndexMap::new(),
        settings: settings::resolve(&config, ws_file.as_deref(), &mut diags),
        ws_file,
        boms: Vec::new(),
        bundles: IndexMap::new(),
        root_module,
    };
    if let Some(Value::Mapping(m)) = raw.get("presets") {
        for (key, value) in m {
            let Some(name) = key.as_str() else { continue };
            let mut value = value.clone();
            for d in normalize_variant_keys(&mut value, &format!("presets.{name}.")) {
                diags.push(ctx.in_ws(d));
            }
            ctx.presets.insert(name.to_string(), value);
        }
    }
    // Workspace BOMs apply to every module: parse them once.
    for (key, spec) in &config.boms {
        let declaration = DependencyDeclaration {
            file: ctx.setting_path("boms").to_owned(),
            owner: DeclarationOwner::Workspace,
            selector: None,
            scope: "boms",
        };
        match bom_dependency(&ctx, key, spec, declaration) {
            Ok(b) => ctx.boms.push(b),
            Err(e) => diags.push(ctx.in_ws(e.at_key(format!("boms.{key}")))),
        }
    }
    expand::load_bundles(&mut ctx, &mut diags);
    validate_workspace(&ctx, &mut diags);

    let mut modules = Vec::new();
    // Modules that failed to load: dependents get no extra "unknown workspace module" error.
    let mut failed = BTreeSet::new();
    for dir in dirs {
        match load_module(&ctx, &dir, read) {
            Ok(m) => modules.push(m),
            Err((name, d)) => {
                failed.insert(name);
                diags.0.extend(d.0);
            }
        }
    }
    modules.sort_by(|a, b| a.name.cmp(&b.name));
    for pair in modules.windows(2) {
        if pair[0].name == pair[1].name {
            diags.push(
                Diagnostic::new(format!(
                    "module name `{}` is used by both {} and {}",
                    pair[0].name, pair[0].dir, pair[1].dir
                ))
                .with_help("set a unique `name:` in one of the scpm.yaml files"),
            );
        }
    }
    let ws = Workspace { root: root.to_path_buf(), workspace_file, config, modules, warnings };
    validate_workspace_deps(&ws, &failed, &mut diags);
    diags.dedup();
    diags.into_result(ws)
}

pub(super) struct Ctx<'a> {
    pub(super) root: &'a Path,
    pub(super) config: &'a WorkspaceFile,
    /// Raw preset values for merging, with variant keys normalized.
    pub(super) presets: IndexMap<String, Value>,
    settings: settings::Resolved,
    pub(super) ws_file: Option<PathBuf>,
    /// Parsed workspace `boms`.
    pub(super) boms: Vec<Dependency>,
    /// Parsed once, before applying the consuming scope and declaration.
    pub(super) bundles: IndexMap<String, Vec<Dependency>>,
    /// A single-module project's module: its `scpm.yaml` without the workspace keys.
    pub(super) root_module: Option<RootModule>,
}

/// A single-module project's `scpm.yaml`, split into its workspace and module halves.
struct Single {
    config: WorkspaceFile,
    raw: Value,
    module: RootModule,
}

/// The module half of a single-module project's `scpm.yaml`.
pub(super) struct RootModule {
    /// The file with the workspace keys' lines blanked, or (when the file can't be split by
    /// lines) the module keys re-serialized.
    text: String,
    /// The module's part of an `ide` that has keys of both files: as written (with any
    /// `!replace` tag) and plain.
    ide: Option<(Value, Value)>,
    /// Whether line numbers in `text` are the file's.
    positions: bool,
}

impl RootModule {
    pub(super) fn parse(&self, file: &Path) -> Result<(ModuleFile, Value), Diagnostics> {
        let (mut typed, mut raw) =
            parse_text::<ModuleFile>(file, &self.text).map_err(|d| single_file_help(positions(d, self.positions)))?;
        if let Some((written, plain)) = &self.ide {
            typed.ide = Some(ide_part::<ModuleIde>(plain, file).map_err(single_file_help)?);
            if let Value::Mapping(m) = &mut raw {
                m.insert("ide".into(), written.clone());
            }
        }
        Ok((typed, raw))
    }
}

/// Reads a single-module project's `scpm.yaml` (at `root`) as a workspace file holding the
/// workspace keys and a module file holding the rest, keeping line numbers when the file splits
/// cleanly by lines.
fn split_single(root: &Path, read: &mut dyn FnMut(&Path) -> std::io::Result<String>) -> Result<Single, Diagnostics> {
    let path = root.join(MODULE_FILE);
    let text = read(&path).map_err(|e| Diagnostic::new(format!("cannot read file: {e}")).in_file(MODULE_FILE))?;
    split_single_text(text)
}

fn split_single_text(text: String) -> Result<Single, Diagnostics> {
    let display = PathBuf::from(MODULE_FILE);
    let raw: Value = serde_yaml_ng::from_str(&text).map_err(|e| Diagnostic::from_yaml_syntax(&display, e))?;
    let Value::Mapping(map) = &raw else {
        // Empty, or not a mapping: the module parse says what's wrong, if anything.
        let module = RootModule { text, ide: None, positions: true };
        return Ok(Single { config: WorkspaceFile::default(), raw: Value::Mapping(Default::default()), module });
    };
    if map.contains_key("modules") {
        return Err(Diagnostic::new("a single-module project has no `modules:`")
            .in_file(&display)
            .at_key("modules")
            .with_help(format!(
                "`modules:` belongs in {WORKSPACE_FILE}; run `scpm convert workspace` to turn this project into a workspace"
            ))
            .into());
    }
    let is_ws_ide = |k: &str| WORKSPACE_IDE_KEYS.contains(&k);
    // `ide` may hold keys of both files. Written with keys of one kind it goes to that file
    // whole; with both it is split by value below. A `!replace` tag is looked through.
    // Any other tag stays on the value, so the module parse reports it.
    let ide_tag = match map.get("ide") {
        Some(Value::Tagged(t)) if t.tag == "replace" => Some(t.tag.clone()),
        _ => None,
    };
    let ide_value = map.get("ide").map(|v| match v {
        Value::Tagged(t) if t.tag == "replace" => &t.value,
        v => v,
    });
    let (ide_ws, ide_mixed) = match ide_value {
        Some(Value::Mapping(ide)) if !ide.is_empty() => {
            let ws = ide.keys().filter(|k| k.as_str().is_some_and(is_ws_ide)).count();
            (ws == ide.len(), ws > 0 && ws < ide.len())
        }
        _ => (false, false),
    };
    let is_ws = |k: &str| WORKSPACE_ONLY_KEYS.contains(&k) || (k == "ide" && ide_ws);
    let is_module = |k: &str| !is_ws(k) && !(k == "ide" && ide_mixed);
    // Each half must parse to exactly its keys' values, or the file is split by value instead.
    let by_lines = Blocks::verified(&text, &raw)
        .map(|b| (b.mask(is_ws), b.mask(is_module)))
        .filter(|(ws, module)| parses_to(ws, &subset(&raw, is_ws)) && parses_to(module, &subset(&raw, is_module)));
    let (ws_text, module_text, keep_positions) = match by_lines {
        Some((ws, module)) => (ws, module, true),
        None => {
            let yaml = |v: Value| serde_yaml_ng::to_string(&v).unwrap_or_default();
            // Keys that aren't strings go to the module, whose parse reports them.
            (yaml(subset(&raw, is_ws)), yaml(subset_or_odd(&raw, is_module)), false)
        }
    };
    let (mut config, mut ws_raw) =
        parse_text::<WorkspaceFile>(&display, &ws_text).map_err(|d| positions(d, keep_positions))?;
    let mut module_ide = None;
    if ide_mixed {
        let ide = ide_value.expect("mixed");
        let tagged = |v: Value| match &ide_tag {
            Some(tag) => Value::Tagged(Box::new(serde_yaml_ng::value::TaggedValue { tag: tag.clone(), value: v })),
            None => v,
        };
        let ws_part = subset(ide, is_ws_ide);
        config.ide = Some(ide_part::<WorkspaceIde>(&ws_part, &display)?);
        if let Value::Mapping(m) = &mut ws_raw {
            m.insert("ide".into(), tagged(ws_part));
        }
        let module_part = subset_or_odd(ide, |k| !is_ws_ide(k));
        module_ide = Some((tagged(module_part.clone()), module_part));
    }
    let module = RootModule { text: module_text, ide: module_ide, positions: keep_positions };
    Ok(Single { config, raw: ws_raw, module })
}

/// Deserializes one file's part of a mixed `ide` mapping, with errors at `ide.<key>`.
fn ide_part<T: DeserializeOwned>(part: &Value, file: &Path) -> Result<T, Diagnostics> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Ide<T> {
        ide: T,
    }
    // A number key would deserialize as a field index, not as an unknown key.
    if let Some(odd) = part.as_mapping().and_then(|m| m.keys().find(|k| k.as_str().is_none())) {
        let shown = serde_yaml_ng::to_string(odd).unwrap_or_default();
        return Err(Diagnostic::new(format!("unknown key `{}`", shown.trim()))
            .in_file(file)
            .at_key("ide")
            .with_help(format!("expected one of: primary, {}", WORKSPACE_IDE_KEYS.join(", ")))
            .into());
    }
    let mut m = serde_yaml_ng::Mapping::new();
    m.insert("ide".into(), part.clone());
    from_value::<Ide<T>>(&Value::Mapping(m), file).map(|i| i.ide)
}

/// Says where a workspace key written in a module file of a workspace belongs, and guides
/// users off superseded legacy schema keys (`tasks`, `pipelines`, `pipelineBase`,
/// `generatedSources`).
pub(super) fn workspace_key_help(mut diags: Diagnostics) -> Diagnostics {
    for d in &mut diags.0 {
        // Only at the top level: `lock` under a generator is wrong in either file.
        let key = d.message.strip_prefix("unknown key `").and_then(|m| m.strip_suffix('`'));
        if let Some(key) = key {
            if d.key.is_none() && WORKSPACE_ONLY_KEYS.contains(&key) {
                d.help = Some(format!("`{key}` is a workspace setting: it belongs in {WORKSPACE_FILE}"));
            } else if d.key.as_deref().is_none_or(|k| k.starts_with("variants.") || k.starts_with("presets."))
                && let Some(hint) = legacy_key_help(key)
            {
                d.help = Some(hint.to_string());
            }
        }
    }
    diags
}

pub(super) fn legacy_key_help(key: &str) -> Option<&'static str> {
    match key {
        "tasks" | "pipelines" | "pipelineBase" => Some(
            "repo-wide tasks and pipelines are delegated to `mise`; use `generators:` for module-level code generation",
        ),
        "generatedSources" => Some("use `generators:` instead; scpm manages generated directories under `.scpm/gen/`"),
        _ => None,
    }
}

fn legacy_ws_help(mut diags: Diagnostics) -> Diagnostics {
    for d in &mut diags.0 {
        let key = d.message.strip_prefix("unknown key `").and_then(|m| m.strip_suffix('`'));
        if let Some(hint) = key.filter(|_| d.key.is_none()).and_then(legacy_key_help) {
            d.help = Some(hint.to_string());
        }
    }
    diags
}

/// In a single-module `scpm.yaml`, an unknown top-level (or `ide`) key may be a misspelt
/// workspace key: suggest among both files' keys.
fn single_file_help(mut diags: Diagnostics) -> Diagnostics {
    for d in &mut diags.0 {
        let Some(word) = d.message.strip_prefix("unknown key `").and_then(|m| m.strip_suffix('`')) else { continue };
        if d.key.as_deref().is_none_or(|k| k.starts_with("variants."))
            && let Some(hint) = legacy_key_help(word)
        {
            d.help = Some(hint.to_string());
            continue;
        }
        let extra: &[&str] = match d.key.as_deref() {
            None => WORKSPACE_ONLY_KEYS,
            Some("ide") => WORKSPACE_IDE_KEYS,
            Some(_) => continue,
        };
        let Some(listed) = d.help.as_deref().and_then(|h| h.strip_prefix("expected one of: ")) else { continue };
        let mut all: Vec<&str> = listed.split(", ").collect();
        for k in extra.iter().filter(|k| **k != "modules") {
            if !all.contains(k) {
                all.push(k);
            }
        }
        d.help = Some(match closest(word, all.iter().copied()) {
            Some(c) => format!("did you mean `{c}`?"),
            None => format!("expected one of: {}", all.join(", ")),
        });
    }
    diags
}

/// Drops the line numbers of `diags` unless they are the file's own.
fn positions(mut diags: Diagnostics, keep: bool) -> Diagnostics {
    if !keep {
        for d in &mut diags.0 {
            (d.line, d.column) = (None, None);
        }
    }
    diags
}

impl Ctx<'_> {
    fn setting_path(&self, key: &str) -> &Path {
        self.config.delegated_file(key).map(Path::new).or(self.ws_file.as_deref()).expect("setting has a manifest")
    }

    /// Point diagnostics at the owner of the offending key.
    pub(super) fn in_ws(&self, d: Diagnostic) -> Diagnostic {
        if let Some(file) = d.key.as_deref().and_then(|key| self.config.diagnostic_file(key)) {
            return d.in_file(file);
        }
        match &self.ws_file {
            Some(f) => d.in_file(f.clone()),
            None => d,
        }
    }
}

/// Parses a YAML file into `T` (for validation with positions) and into a raw value (for merging).
pub(super) fn parse_file<T: DeserializeOwned>(
    root: &Path,
    path: &Path,
    read: &mut dyn FnMut(&Path) -> std::io::Result<String>,
) -> Result<(T, Value), Diagnostics> {
    let display = rel(root, path);
    let text = read(path).map_err(|e| Diagnostic::new(format!("cannot read file: {e}")).in_file(display.clone()))?;
    parse_text(&display, &text)
}

/// [`parse_file`] for a text already read; `display` names the file in errors.
fn parse_text<T: DeserializeOwned>(display: &Path, text: &str) -> Result<(T, Value), Diagnostics> {
    let display = display.to_path_buf();
    let text = text.to_string();
    let raw: Value = serde_yaml_ng::from_str(&text).map_err(|e| Diagnostic::from_yaml_syntax(&display, e))?;
    let raw = if raw.is_null() { Value::Mapping(Default::default()) } else { raw };
    let mut diags = Diagnostics::default();
    // The plain parse drops `!!` tags, so look for tags in a parse that keeps them.
    let visible = if text.contains("!!") { parse_with_visible_tags(&text) } else { None };
    unknown_tags(visible.as_ref().unwrap_or(&raw), "", &mut |key, tag| {
        let help = if tag == "!!replace" {
            "write `!replace` with a single `!`"
        } else {
            "the only supported tag is `!replace`"
        };
        let d = Diagnostic::new(format!("unknown YAML tag `{tag}`")).in_file(display.clone()).with_help(help);
        diags.push(if key.is_empty() { d } else { d.at_key(key) });
    });
    if !diags.is_empty() {
        return Err(diags);
    }
    let de = serde_yaml_ng::Deserializer::from_str(&text);
    let typed = match serde_path_to_error::deserialize::<_, T>(de) {
        Ok(typed) => typed,
        // `!replace` on a scalar (`release: !replace '17'`) reads as an enum in the typed parse;
        // validate the untagged value instead. If that fails too, report the fallback's error
        // (the original one may just be the `!replace` scalar), borrowing the original error's
        // position when both point at the same key.
        Err(e) if has_replace_tags(&raw) => {
            let mut untagged = strip_replace_tags(raw.clone());
            // The text parse reads an unquoted `variants` key (`3:`) as a string; a `Value`
            // holds a number, so normalize the copy first.
            let key_diags = normalize_all_variant_keys(&mut untagged);
            if !key_diags.is_empty() {
                return Err(Diagnostics(key_diags.into_iter().map(|d| d.in_file(display.clone())).collect()));
            }
            match serde_path_to_error::deserialize::<_, T>(untagged) {
                Ok(typed) => typed,
                Err(fallback) => {
                    let original = Diagnostic::from_yaml(&display, e);
                    let mut d = Diagnostic::from_value_error(&display, fallback);
                    if d.key == original.key {
                        (d.line, d.column) = (original.line, original.column);
                    }
                    return Err(d.into());
                }
            }
        }
        Err(e) => return Err(Diagnostic::from_yaml(&display, e).into()),
    };
    Ok((typed, raw))
}

pub(super) fn rel(root: &Path, path: &Path) -> PathBuf {
    path.strip_prefix(root).map(Path::to_path_buf).unwrap_or_else(|_| path.to_path_buf())
}

/// The module files the workspace's `modules` globs match right now (absolute paths, sorted),
/// whether or not they were loaded: a long-running process (`scpm bsp`) compares this list to
/// notice modules that were added or removed.
pub fn module_files(ws: &Workspace) -> Vec<PathBuf> {
    let ws_file = ws.workspace_file.as_ref().map(|p| rel(&ws.root, p));
    discover_modules(&ws.root, &ws.config, ws_file.as_deref(), &mut Diagnostics::default(), &mut Vec::new())
        .into_iter()
        .map(|dir| ws.root.join(dir).join(MODULE_FILE))
        .collect()
}

pub(super) fn from_value<T: DeserializeOwned>(value: &Value, file: &Path) -> Result<T, Diagnostics> {
    serde_path_to_error::deserialize(value.clone()).map_err(|e| Diagnostic::from_value_error(file, e).into())
}

pub fn valid_module_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "-_.".contains(c))
}

pub fn variant_id(module: &str, platform: Platform, scala: Option<&ScalaVersion>) -> String {
    match scala {
        Some(s) => format!("{module}@{platform}-{}", s.binary),
        None => format!("{module}@{platform}"),
    }
}

/// `scala-3`, `scala-2.13`, `scala-jvm`, … in the order sbt uses.
pub fn source_suffixes(platform: Platform, scala: Option<&ScalaVersion>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(s) = scala {
        let major = s.full.split('.').next().unwrap_or_default().to_string();
        out.push(major.clone());
        if s.binary != major {
            out.push(s.binary.clone());
        }
    }
    out.push(platform.as_str().to_string());
    out
}

fn module_dir(module: &Module) -> PathBuf {
    if module.dir == "." { PathBuf::new() } else { PathBuf::from(&module.dir) }
}

pub fn module_file(module: &Module) -> PathBuf {
    module_dir(module).join(MODULE_FILE)
}

#[cfg(test)]
mod tests {
    use super::discover::literal_prefix;
    use super::validate::{is_absolute, leaves_root};
    use super::*;
    use crate::diag::slash_path;

    #[test]
    fn parses_dep_scope_from_str() {
        assert_eq!("compile".parse::<DepScope>().unwrap(), DepScope::Compile);
        assert_eq!("provided".parse::<DepScope>().unwrap(), DepScope::Provided);
        assert_eq!("runtime".parse::<DepScope>().unwrap(), DepScope::Runtime);
        assert_eq!("test".parse::<DepScope>().unwrap(), DepScope::Test);
        assert_eq!("plugin".parse::<DepScope>().unwrap(), DepScope::Plugin);
        let err = "bogus".parse::<DepScope>().unwrap_err();
        assert_eq!(err, "unknown scope `bogus`");
    }

    #[test]
    fn module_globs_walk_their_literal_prefix() {
        let prefix = |p: &str| literal_prefix(p).map(|p| slash_path(&p));
        assert_eq!(prefix("modules/*"), Some("modules".into()));
        assert_eq!(prefix("libs/core/**"), Some("libs/core".into()));
        assert_eq!(prefix("modules/a"), Some("modules/a".into()));
        assert_eq!(prefix("*"), Some("".into()));
        assert_eq!(prefix("**/x"), Some("".into()));
        assert_eq!(prefix("mod{a,b}/*"), Some("".into()));
        assert_eq!(prefix("../x/*"), None);
    }

    #[test]
    fn bundle_occurrences_preserve_scope_selector_and_merge_origin() {
        let (_, ws) = single(
            "scala: [3.3.4, 2.13.16]
bundles:
  base:
    g::x: 1.0.0
  extra:
    g::x: 1.1.0
  other:
    g::x: 1.2.0
presets:
  p:
    dependencies:
      bundles: [base]
extends: [p]
dependencies:
  bundles: [extra]
variants:
  3:
    dependencies:
      bundles: [other]
    providedDependencies:
      bundles: [base]
    runtimeDependencies:
      bundles: [extra]
    testDependencies:
      bundles: [other]
  '2.13':
    dependencies:
      bundles: !replace [other]
",
        );
        let ws = ws.unwrap();
        let deps = &ws.variant("app@jvm-3").unwrap().dependencies;
        assert_eq!(
            deps.iter().map(|d| d.bundle().unwrap()).collect::<Vec<_>>(),
            ["base", "extra", "other", "base", "extra", "other"]
        );
        fn selected_by(dep: &Dependency) -> &DependencyDeclaration {
            let DeclarationOwner::Bundle { selection, .. } = &dep.declaration.owner else { panic!() };
            selection
        }
        assert_eq!(deps[0].declaration.path(), ["bundles", "base"]);
        assert_eq!(selected_by(&deps[0]).owner, DeclarationOwner::Preset("p".into()));
        assert_eq!(selected_by(&deps[0]).path(), ["presets", "p", "dependencies"]);
        assert_eq!(selected_by(&deps[1]).owner, DeclarationOwner::Module);
        assert!(selected_by(&deps[1]).selector.is_none());
        assert_eq!(selected_by(&deps[2]).selector.as_deref(), Some("3"));
        assert_eq!([deps[3].scope, deps[4].scope, deps[5].scope], [Scope::Provided, Scope::Runtime, Scope::Test]);
        let deps = &ws.variant("app@jvm-2.13").unwrap().dependencies;
        assert_eq!(deps.len(), 1);
        assert_eq!(deps[0].bundle(), Some("other"));
        assert_eq!(selected_by(&deps[0]).selector.as_deref(), Some("2.13"));
    }

    #[test]
    fn bundled_catalog_declarations_distinguish_member_and_selection_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join(WORKSPACE_FILE), "modules: [app]\ncatalog:\n  g:x: 1.0.0\nbundles:\n  shared: [g:x]\n")
            .unwrap();
        fs::create_dir(root.join("app")).unwrap();
        fs::write(
            root.join("app").join(MODULE_FILE),
            "scala: none\nvariants:\n  jvm:\n    testDependencies:\n      bundles: [shared]\n",
        )
        .unwrap();
        let ws = load(root).unwrap();
        let dep = &ws.variant("app@jvm").unwrap().dependencies[0];
        let member = &dep.declaration;
        assert_eq!(member.file, Path::new(WORKSPACE_FILE));
        assert_eq!(member.path(), ["bundles", "shared"]);
        assert_eq!(member.scope, "testDependencies");
        let DeclarationOwner::Bundle { selection, .. } = &member.owner else { panic!() };
        assert_eq!(selection.owner, DeclarationOwner::Module);
        assert_eq!(selection.file, Path::new("app").join(MODULE_FILE));
        assert_eq!(selection.path(), ["variants", "jvm", "testDependencies"]);
        assert!(matches!(dep.source.last(), Some(VersionSource::Catalog { name, .. }) if name == "default"));
    }

    #[test]
    fn bundle_errors_name_the_manifest_and_offending_declaration() {
        for (fragment, key) in [
            ("dependencies:\n  bundles: [missing]", "dependencies.bundles"),
            ("presets:\n  p:\n    dependencies:\n      bundles: [missing]", "presets.p.dependencies.bundles"),
            ("bundles:\n  bad:\n    bundles: [other]", "bundles.bad.bundles"),
            ("bundles:\n  bad:\n    g:x: 2.10", "bundles.bad.g:x"),
            ("bundles:\n  bad: [g:missing]\ncatalogs:\n  other:\n    g:missing: 1.0.0", "bundles.bad.g:missing"),
            ("bundles:\n  bad:\n    g:x: catalog:missing", "bundles.bad.g:x"),
            ("bundles:\n  bad:\n    g:x: workspace:*", "bundles.bad.g:x"),
            ("bundles:\n  bad:\n    g:x: '1.+'", "bundles.bad.g:x"),
            ("bundles:\n  bad:\n    sibling: 1.0.0", "bundles.bad.sibling"),
            ("compilerPlugins:\n  bundles: [bad]", "compilerPlugins.bundles"),
            ("dependencies:\n  g:x: [bad]", "dependencies.g:x"),
            ("bundles:\n  bad:\n    g::x: 1.0.0\ndependencies:\n  bundles: [bad]", "dependencies.bundles"),
        ] {
            let (_, result) = single(&format!("scala: none\n{fragment}\n"));
            let err = result.unwrap_err().to_string();
            assert!(err.contains(key) && err.contains("scpm.yaml"), "{fragment}: {err}");
        }
    }

    fn single(yaml: &str) -> (tempfile::TempDir, Result<Workspace, Diagnostics>) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("app");
        fs::create_dir(&root).unwrap();
        fs::write(root.join(MODULE_FILE), yaml).unwrap();
        let ws = load(&root);
        (tmp, ws)
    }

    #[test]
    fn a_single_module_project_holds_workspace_settings_too() {
        let (_tmp, ws) = single(
            "# The app.\n\
             scala: catalog\n\
             mainClass: app.Main\n\
             \n\
             # Versions.\n\
             catalog:\n  scala: 3.9.0\n  org.typelevel::cats-core: 2.13.0\n\
             repositories:\n- central\n\
             lock: {jdk: 21}\n\
             ide: {metals: true, primary: '3'}\n\
             dependencies:\n  org.typelevel::cats-core: catalog\n",
        );
        let ws = ws.unwrap();
        assert_eq!(ws.workspace_file, None);
        assert_eq!(ws.config.catalog.len(), 2);
        assert_eq!(ws.config.repositories.len(), 1);
        assert_eq!(ws.config.ide.as_ref().and_then(|i| i.metals), Some(true));
        let [m] = &ws.modules[..] else { panic!("{:?}", ws.modules) };
        assert_eq!((m.name.as_str(), m.dir.as_str(), m.ide_primary.as_str()), ("app", ".", "app@jvm-3"));
        let v = &m.variants[0];
        assert_eq!(v.scala.as_ref().unwrap().full, "3.9.0");
        assert_eq!(v.dependencies[0].version.to_string(), "2.13.0");
    }

    #[test]
    fn errors_in_a_single_module_file_keep_their_line_numbers() {
        // Line 4 is a workspace key, line 6 a module key.
        let (_tmp, ws) = single("scala: 3.9.0\n\ncatalog:\n  x: [1]\n\nmainClass: [2]\n");
        let d = &ws.unwrap_err().0[0];
        assert_eq!((d.file.as_deref(), d.line), (Some(Path::new(MODULE_FILE)), Some(4)), "{d:?}");
        let (_tmp, ws) = single("scala: 3.9.0\n\ncatalog:\n  a:b: 1.0.0\n\nmainClass: [2]\n");
        let d = &ws.unwrap_err().0[0];
        assert_eq!(
            (d.file.as_deref(), d.line, d.key.as_deref()),
            (Some(Path::new(MODULE_FILE)), Some(6), Some("mainClass"))
        );
        // A mixed `ide` is split by value: the error names the key, without a line.
        let (_tmp, ws) = single("scala: 3.9.0\nide: {metals: 1, primary: '3'}\n");
        let d = &ws.unwrap_err().0[0];
        assert_eq!(d.key.as_deref(), Some("ide.metals"), "{d:?}");
        let (_tmp, ws) = single("scala: 3.9.0\nide: {primary: '3', bogus: true}\n");
        assert!(ws.unwrap_err().to_string().contains("bogus"));
    }

    #[test]
    fn a_single_module_file_that_does_not_split_by_lines_still_loads() {
        // The anchor is in a workspace block and the alias in a module block.
        let (_tmp, ws) = single("catalog: {scala: &v 3.9.0}\nscala: *v\n");
        let ws = ws.unwrap();
        assert_eq!(ws.modules[0].variants[0].scala.as_ref().unwrap().full, "3.9.0");
        let (_tmp, ws) = single("catalog: {scala: &v 3.9.0}\nscala: *v\nmainClass: [1]\n");
        let d = &ws.unwrap_err().0[0];
        assert_eq!((d.key.as_deref(), d.line), (Some("mainClass"), None), "no line numbers to trust: {d:?}");
    }

    #[test]
    fn a_single_module_file_reports_odd_keys_and_keeps_kept_scalars() {
        // A key that isn't a string (a forgotten `variants:`) is still an unknown key.
        for yaml in
            ["scala: 3.9.0\n3:\n  scalacOptions: [-x]\n", "scala: 3.9.0\nide: {metals: true, primary: '3', 1: x}\n"]
        {
            let (_tmp, ws) = single(yaml);
            assert!(ws.unwrap_err().to_string().contains("unknown key"), "{yaml}");
        }
        // A keep-chomped scalar keeps exactly its own trailing newlines.
        let (_tmp, ws) = single("scala: 3.9.0\nmainClass: |+\n  app.Main\ncatalog:\n  a:b: 1.0.0\n");
        assert_eq!(ws.unwrap().modules[0].variants[0].main_class.as_deref(), Some("app.Main\n"));
        // `!replace` on a mixed `ide`.
        let (_tmp, ws) = single("scala: 3.9.0\nide: !replace {metals: true, primary: '3'}\n");
        let ws = ws.unwrap();
        assert_eq!(ws.config.ide.and_then(|i| i.metals), Some(true));
        assert_eq!(ws.modules[0].ide_primary, "app@jvm-3");
        let (_tmp, ws) = single("scala: 3.9.0\nide: !replace {metals: true}\n");
        assert_eq!(ws.unwrap().config.ide.and_then(|i| i.metals), Some(true));
        // Any other tag on a mixed `ide` is reported, as anywhere else.
        let (_tmp, ws) = single("scala: 3.9.0\nide: !foo {metals: true, primary: '3'}\n");
        assert!(ws.unwrap_err().to_string().contains("unknown YAML tag"));
        let (_tmp, ws) = single("scala: 3.9.0\nide: {metals: true, primary: '3', 1: x}\n");
        let err = ws.unwrap_err().to_string();
        assert_eq!(err.matches("semanticdb").count(), 1, "{err}");
    }

    #[test]
    fn repository_ids_are_nonblank_and_unique_including_builtin_names() {
        for (id, expected) in
            [("central", "duplicate repository id `central`"), ("  ", "repository id must not be blank")]
        {
            let (_tmp, ws) = single(&format!(
                "scala: 3.9.0\nrepositories: [central, {{id: '{id}', url: 'https://repo.example/'}}]\n"
            ));
            let err = ws.unwrap_err().to_string();
            assert!(err.contains(expected) && err.contains("repositories[1]"), "{err}");
        }
    }

    #[test]
    fn single_module_typos_are_matched_against_both_files_keys() {
        for (yaml, expect) in [
            ("scala: 3.9.0\nrepositores: [central]\n", "did you mean `repositories`?"),
            ("scala: 3.9.0\ncatalgo: {}\n", "did you mean `catalog`?"),
            ("scala: 3.9.0\nide: {semanticDB: true, primary: '3'}\n", "did you mean `semanticdb`?"),
            ("scala: 3.9.0\nide: {semanticDB: true}\n", "did you mean `semanticdb`?"),
        ] {
            let (_tmp, ws) = single(yaml);
            let err = ws.unwrap_err().to_string();
            assert!(err.contains(expect), "{yaml}: {err}");
        }
    }

    #[test]
    fn a_single_module_file_has_no_modules_and_module_files_have_no_workspace_keys() {
        let (_tmp, ws) = single("scala: 3.9.0\nmodules: [lib]\n");
        let err = ws.unwrap_err().to_string();
        assert!(err.contains("no `modules:`") && err.contains("scpm convert workspace"), "{err}");

        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join(WORKSPACE_FILE), "modules: [lib]\ntoolchain: {scala: 3.9.0}\n").unwrap();
        fs::create_dir(tmp.path().join("lib")).unwrap();
        fs::write(tmp.path().join("lib").join(MODULE_FILE), "catalog: {a: 1}\n").unwrap();
        let err = load(tmp.path()).unwrap_err().to_string();
        assert!(err.contains("unknown key `catalog`") && err.contains("belongs in scpm-workspace.yaml"), "{err}");
        // Nested, the usual help stays: `lock` isn't valid under a generator in either file.
        fs::write(tmp.path().join("lib").join(MODULE_FILE), "generators:\n  g:\n    lock: x\n").unwrap();
        let err = load(tmp.path()).unwrap_err().to_string();
        assert!(err.contains("unknown key `lock`") && !err.contains("belongs in"), "{err}");
    }

    #[test]
    fn source_dirs_stay_inside_the_workspace() {
        for ok in ["src/main/scala", "./gen", "a/../b"] {
            assert!(!leaves_root(ok, 0), "{ok}");
        }
        assert!(!leaves_root("../shared", 1));
        assert!(!leaves_root("../../shared/src", 2));
        for bad in ["../shared", "a/../../b"] {
            assert!(leaves_root(bad, 0), "{bad}");
        }
        assert!(leaves_root("../../x", 1));
        for abs in ["/abs", "\\\\server\\share", "C:/src", "c:\\src", "D:"] {
            assert!(is_absolute(abs), "{abs}");
        }
        for rel in ["src", "C", "ab:/x", "1:/x"] {
            assert!(!is_absolute(rel), "{rel}");
        }
    }

    #[cfg(unix)]
    struct RestorePermissions(Vec<PathBuf>);

    #[cfg(unix)]
    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            for p in self.0.iter().rev() {
                let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o755));
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_nested_directories_are_skipped_with_a_warning() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() == 0 } {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join(WORKSPACE_FILE), "toolchain: {scala: '3.9.0'}\nmodules: ['modules/*']\n").unwrap();
        fs::create_dir_all(root.join("modules/a/src/private")).unwrap();
        fs::write(root.join("modules/a/scpm.yaml"), "{}\n").unwrap();
        fs::create_dir_all(root.join("modules/b/c")).unwrap();
        fs::write(root.join("modules/b/c/scpm.yaml"), "{}\n").unwrap();
        fs::create_dir_all(root.join("elsewhere/secret")).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere/secret"), root.join("modules/linked_secret")).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere/missing"), root.join("modules/dangling")).unwrap();

        let locked_a = root.join("modules/a/src/private");
        let locked_b = root.join("modules/b");
        let locked_elsewhere = root.join("elsewhere/secret");
        let _guard = RestorePermissions(vec![locked_a.clone(), locked_b.clone(), locked_elsewhere.clone()]);
        for p in [&locked_a, &locked_b, &locked_elsewhere] {
            fs::set_permissions(p, fs::Permissions::from_mode(0o000)).unwrap();
        }
        if fs::read_dir(&locked_b).is_ok() {
            return;
        }

        let ws = load(root).unwrap();
        assert_eq!(ws.modules.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["a"]);
        assert!(ws.warnings.iter().any(|w| w.contains("modules/a/src/private")), "{:?}", ws.warnings);
        assert!(ws.warnings.iter().any(|w| w.contains("modules/b")), "{:?}", ws.warnings);
        assert!(ws.warnings.iter().any(|w| w.contains("modules/linked_secret")), "{:?}", ws.warnings);
        assert!(!ws.warnings.iter().any(|w| w.contains("dangling")), "{:?}", ws.warnings);

        // Excluded literal entry whose descendants are still included warns on unreadable walk.
        fs::write(
            root.join(WORKSPACE_FILE),
            "toolchain: {scala: '3.9.0'}\nmodules: ['modules/**', 'modules/b', '!modules/b']\n",
        )
        .unwrap();
        let ws = load(root).unwrap();
        assert_eq!(ws.modules.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["a"]);
        assert!(ws.warnings.iter().any(|w| w.contains("modules/b")), "{:?}", ws.warnings);

        // `modules/**` with a fully excluded unreadable subtree omits its warning.
        fs::write(
            root.join(WORKSPACE_FILE),
            "toolchain: {scala: '3.9.0'}\nmodules: ['modules/**', '!modules/b', '!modules/b/**']\n",
        )
        .unwrap();
        let ws = load(root).unwrap();
        assert_eq!(ws.modules.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["a"]);
        assert!(!ws.warnings.iter().any(|w| w.contains("modules/b")), "{:?}", ws.warnings);
        assert!(ws.warnings.iter().any(|w| w.contains("modules/a/src/private")), "{:?}", ws.warnings);

        // A single-module project with an unreadable subdirectory loads cleanly without warnings.
        let single_tmp = tempfile::tempdir().unwrap();
        let sroot = single_tmp.path().join("app");
        fs::create_dir_all(sroot.join("src/private")).unwrap();
        fs::write(sroot.join(MODULE_FILE), "scala: 3.9.0\n").unwrap();
        let s_locked = sroot.join("src/private");
        let _s_guard = RestorePermissions(vec![s_locked.clone()]);
        fs::set_permissions(&s_locked, fs::Permissions::from_mode(0o000)).unwrap();
        let sws = load(&sroot).unwrap();
        assert_eq!(sws.modules.len(), 1);
        assert!(sws.warnings.is_empty(), "{:?}", sws.warnings);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_direct_modules_entry_is_an_error() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() == 0 } {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("modules/a")).unwrap();
        fs::write(root.join("modules/a/scpm.yaml"), "{}\n").unwrap();
        fs::create_dir_all(root.join("modules/secret/nested")).unwrap();
        fs::write(root.join("modules/secret/scpm.yaml"), "{}\n").unwrap();
        fs::create_dir_all(root.join("modules/locked_manifest")).unwrap();
        fs::write(root.join("modules/locked_manifest/scpm.yaml"), "{}\n").unwrap();
        fs::create_dir_all(root.join("elsewhere/missing_target")).unwrap();
        fs::remove_dir(root.join("elsewhere/missing_target")).unwrap();
        std::os::unix::fs::symlink(root.join("elsewhere/missing_target"), root.join("modules/dangling")).unwrap();

        let locked = root.join("modules/secret");
        let locked_file = root.join("modules/locked_manifest/scpm.yaml");
        let _guard = RestorePermissions(vec![locked.clone(), locked_file.clone()]);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        fs::set_permissions(&locked_file, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&locked).is_ok() {
            return;
        }

        // Direct literal entry fails with a clear error naming it.
        fs::write(root.join(WORKSPACE_FILE), "toolchain: {scala: '3.9.0'}\nmodules: ['modules/a', 'modules/secret']\n")
            .unwrap();
        let err = load(root).unwrap_err().to_string();
        assert!(err.contains("modules/secret"), "{err}");

        // Direct literal entry combined with a glob still fails on the direct entry.
        fs::write(root.join(WORKSPACE_FILE), "toolchain: {scala: '3.9.0'}\nmodules: ['modules/*', 'modules/secret']\n")
            .unwrap();
        let err = load(root).unwrap_err().to_string();
        assert!(err.contains("modules/secret"), "{err}");

        // Direct literal entry under an unreadable parent fails clearly too.
        fs::write(root.join(WORKSPACE_FILE), "toolchain: {scala: '3.9.0'}\nmodules: ['modules/secret/nested']\n")
            .unwrap();
        let err = load(root).unwrap_err().to_string();
        assert!(err.contains("modules/secret/nested"), "{err}");

        // Readable directory with unreadable manifest fails naming the manifest.
        fs::write(root.join(WORKSPACE_FILE), "toolchain: {scala: '3.9.0'}\nmodules: ['modules/locked_manifest']\n")
            .unwrap();
        let err = load(root).unwrap_err().to_string();
        assert!(err.contains("modules/locked_manifest/scpm.yaml"), "{err}");

        // Missing literal directory and dangling symlink literal entry are not errors.
        fs::write(
            root.join(WORKSPACE_FILE),
            "toolchain: {scala: '3.9.0'}\nmodules: ['modules/a', 'modules/missing', 'modules/dangling']\n",
        )
        .unwrap();
        let ws = load(root).unwrap();
        assert_eq!(ws.modules.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["a"]);
        assert!(ws.warnings.is_empty(), "{:?}", ws.warnings);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_loop_into_a_nested_module_does_not_duplicate_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join(WORKSPACE_FILE), "toolchain: {scala: '3.9.0'}\nmodules: ['modules/**']\n").unwrap();
        fs::create_dir_all(root.join("modules/a/sub")).unwrap();
        fs::write(root.join("modules/a/scpm.yaml"), "name: a\n").unwrap();
        std::os::unix::fs::symlink(root.join("modules/a"), root.join("modules/a/sub/back")).unwrap();

        let ws = load(root).unwrap();
        assert_eq!(ws.modules.iter().map(|m| m.dir.as_str()).collect::<Vec<_>>(), ["modules/a"]);
        assert!(ws.warnings.is_empty(), "{:?}", ws.warnings);

        // Multi-hop symlink loop through an external directory back to a nested subdirectory.
        let tmp2 = tempfile::tempdir().unwrap();
        let root2 = tmp2.path();
        fs::write(root2.join(WORKSPACE_FILE), "toolchain: {scala: '3.9.0'}\nmodules: ['modules/a/**']\n").unwrap();
        fs::create_dir_all(root2.join("modules/a/sub")).unwrap();
        fs::write(root2.join("modules/a/sub/scpm.yaml"), "name: sub\n").unwrap();
        fs::create_dir_all(root2.join("elsewhere/b")).unwrap();
        std::os::unix::fs::symlink(root2.join("elsewhere/b"), root2.join("modules/a/sub/out")).unwrap();
        std::os::unix::fs::symlink(root2.join("modules/a/sub"), root2.join("elsewhere/b/back")).unwrap();

        let ws2 = load(root2).unwrap();
        assert_eq!(ws2.modules.iter().map(|m| m.dir.as_str()).collect::<Vec<_>>(), ["modules/a/sub"]);
        assert!(ws2.warnings.is_empty(), "{:?}", ws2.warnings);
    }

    #[test]
    fn workspace_test_dep_allowed_in_test_scope_only() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join(WORKSPACE_FILE), "toolchain: {scala: '3.9.0'}\nmodules: ['modules/*']\n").unwrap();
        fs::create_dir_all(root.join("modules/core")).unwrap();
        fs::write(root.join("modules/core/scpm.yaml"), "").unwrap();
        fs::create_dir_all(root.join("modules/app")).unwrap();
        fs::write(
            root.join("modules/app/scpm.yaml"),
            "dependencies:\n  core: workspace:*\ntestDependencies:\n  core: workspace:test\n",
        )
        .unwrap();

        let ws = load(root).unwrap();
        assert_eq!(test_to_test_edges(&ws), vec![("app".into(), "core".into())]);
        let notice = test_dep_notice(&ws).unwrap();
        assert!(notice.contains("scpm convert testkit core"), "{notice}");

        for scope_key in ["dependencies", "providedDependencies", "runtimeDependencies"] {
            fs::write(root.join("modules/app/scpm.yaml"), format!("{scope_key}:\n  core: workspace:test\n")).unwrap();
            let err = load(root).unwrap_err().to_string();
            assert!(err.contains("`workspace:test` is only allowed in `testDependencies`"), "{scope_key}: {err}");
        }
    }

    #[test]
    fn test_working_dir_defaults_to_module_and_inherits_with_overrides() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(
            root.join(WORKSPACE_FILE),
            "toolchain: {scala: '3.9.0'}\ntestWorkingDir: workspace\nmodules: ['modules/*']\n",
        )
        .unwrap();
        fs::create_dir_all(root.join("modules/inherited")).unwrap();
        fs::write(root.join("modules/inherited/scpm.yaml"), "").unwrap();
        fs::create_dir_all(root.join("modules/overridden")).unwrap();
        fs::write(root.join("modules/overridden/scpm.yaml"), "testWorkingDir: module\n").unwrap();

        let ws = load(root).unwrap();
        let inherited = ws.variant("inherited@jvm-3").unwrap();
        let overridden = ws.variant("overridden@jvm-3").unwrap();
        assert_eq!(inherited.test_working_dir, TestWorkingDir::Workspace);
        assert_eq!(overridden.test_working_dir, TestWorkingDir::Module);
        assert_eq!(ws.test_working_dir(inherited), ws.root);
        assert_eq!(ws.test_working_dir(overridden), ws.root.join("modules/overridden"));

        // Without workspace setting, default is `module` unless module sets `workspace`.
        fs::write(root.join(WORKSPACE_FILE), "toolchain: {scala: '3.9.0'}\nmodules: ['modules/*']\n").unwrap();
        fs::write(root.join("modules/overridden/scpm.yaml"), "testWorkingDir: workspace\n").unwrap();
        let ws2 = load(root).unwrap();
        let def_v = ws2.variant("inherited@jvm-3").unwrap();
        let ws_v = ws2.variant("overridden@jvm-3").unwrap();
        assert_eq!(def_v.test_working_dir, TestWorkingDir::Module);
        assert_eq!(ws_v.test_working_dir, TestWorkingDir::Workspace);
        assert_eq!(ws2.test_working_dir(def_v), ws2.root.join("modules/inherited"));
        assert_eq!(ws2.test_working_dir(ws_v), ws2.root);
    }
}
