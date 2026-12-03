//! Raw configuration files exactly as written: `scpm-workspace.yaml` and `scpm.yaml`.
//!
//! These types only describe syntax and are used to validate files with precise error
//! locations. Presets, catalogs and variants are applied in [`crate::workspace`], which merges
//! the raw YAML values and re-deserializes the result.

use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};

use crate::platform::Platform;
use crate::version::Ver;

/// `boms` is a map like `dependencies`; the earlier `[org:name:version]` list form gets a
/// pointer to the new form rather than serde's generic type error.
fn boms<'de, D: Deserializer<'de>>(d: D) -> Result<IndexMap<String, Ver>, D::Error> {
    struct Boms;
    impl<'de> serde::de::Visitor<'de> for Boms {
        type Value = IndexMap<String, Ver>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a map of BOM coordinates to versions")
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(IndexMap::new())
        }
        fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
            IndexMap::deserialize(serde::de::value::MapAccessDeserializer::new(map))
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, _: A) -> Result<Self::Value, A::Error> {
            Err(A::Error::custom(
                "`boms` is a map of coordinate to version, like `dependencies` \
                 (e.g. `io.netty:netty-bom: 4.1.115.Final` or `com.fasterxml.jackson:jackson-bom: catalog`)",
            ))
        }
    }
    d.deserialize_any(Boms)
}

pub const WORKSPACE_FILE: &str = "scpm-workspace.yaml";
pub const MODULE_FILE: &str = "scpm.yaml";

/// The keys of [`WorkspaceFile`] that a module file doesn't have. A single-module project's
/// `scpm.yaml` may hold all of them except `modules`; the keys both files have (`organization`,
/// `boms`, `tasks`, `$schema`) are the module's there, which for one module means the same.
pub const WORKSPACE_ONLY_KEYS: &[&str] = &[
    "scpm",
    "modules",
    "toolchain",
    "repositories",
    "catalog",
    "catalogs",
    "overrides",
    "presets",
    "pipelines",
    "pipelineBase",
    "policy",
    "versioning",
    "lock",
];

/// The keys of the workspace's `ide` (the module's `ide` has `primary`); a single-module
/// project's `ide` takes both.
pub const WORKSPACE_IDE_KEYS: &[&str] = &["metals", "idea", "semanticdb"];

/// `scpm-workspace.yaml`: workspace-wide settings.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(title = "scpm workspace")]
pub struct WorkspaceFile {
    #[serde(rename = "$schema", default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Pinned scpm version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scpm: Option<Ver>,
    /// Globs of module directories (each containing `scpm.yaml`). `!` excludes.
    #[serde(default)]
    pub modules: Vec<String>,
    /// Default organization (groupId) for modules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    #[serde(default)]
    pub toolchain: Toolchain,
    /// Maven repositories, in resolution order. Defaults to `[central]`.
    #[serde(default)]
    pub repositories: Vec<Repository>,
    /// The default catalog, referenced as `catalog:`.
    #[serde(default)]
    pub catalog: IndexMap<String, Ver>,
    /// Named catalogs, referenced as `catalog:<name>`.
    #[serde(default)]
    pub catalogs: IndexMap<String, IndexMap<String, Ver>>,
    /// BOMs applied to every module: `org:name: <version>`, where the version may be exact, a
    /// range, `catalog` or `catalog:<name>` (looked up by the BOM's coordinate).
    #[serde(default, deserialize_with = "boms")]
    pub boms: IndexMap<String, Ver>,
    /// Forced versions applied workspace-wide.
    #[serde(default)]
    pub overrides: IndexMap<String, Ver>,
    /// Named fragments that modules merge in with `extends:`.
    #[serde(default)]
    pub presets: IndexMap<String, ModuleFile>,
    /// Task defaults inherited by every module.
    #[serde(default)]
    pub tasks: IndexMap<String, TaskDef>,
    #[serde(default)]
    pub pipelines: IndexMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline_base: Option<String>,
    #[serde(default)]
    pub policy: Policy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub versioning: Option<Versioning>,
    #[serde(default)]
    pub lock: LockSettings,
    /// IDE project files that a non-frozen `scpm install` keeps up to date (design §10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ide: Option<WorkspaceIde>,
}

/// `ide` in the workspace file: which IDE files a non-frozen `scpm install` regenerates.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkspaceIde {
    /// Regenerate `.metals/mbt.json` (Metals v2) after every non-frozen install. Without it,
    /// the file is regenerated only when it already exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metals: Option<bool>,
    /// Regenerate the IntelliJ project files (`scpm idea`) after every non-frozen install.
    /// Without it, they are regenerated only when scpm generated them before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idea: Option<bool>,
    /// Compile Scala sources with SemanticDB output (in each classes directory, under
    /// `META-INF/semanticdb`), which Metals v1 needs over BSP for references, rename,
    /// implementations and code lenses. `scpm compile` and `scpm bsp` both apply it, so they
    /// share build outputs. Scala 3 uses the compiler's own `-Xsemanticdb`; Scala 2 the locked
    /// `semanticdb-scalac` compiler plugin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semanticdb: Option<bool>,
}

/// `ide` in a module file or a preset.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModuleIde {
    /// The variant `scpm idea` turns into this module's IntelliJ module, as a variant selector
    /// (`2.13`, `jvm-3`, …). IntelliJ modules can't share a content root, so a cross-built
    /// module gets one IntelliJ module. Default: the first variant (the first Scala version
    /// listed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LockSettings {
    /// The systems (OS and CPU architecture pairs, e.g. `linux-x86_64`, `macos-aarch64`) every
    /// classpath is locked for; each machine uses its own. Unset: scpm's default set, which the
    /// lock's header then records. More than one system needs the resolver sidecar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1))]
    pub systems: Option<Vec<String>>,
    /// The JDK major version POM profiles are activated for when locking. Default: the project
    /// JDK's major version (`toolchain.jdk`), else 25.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jdk: Option<Ver>,
    /// Native mappings for modules that arrive only transitively: each replaces scpm's built-in
    /// mapping for its module (`natives: {}` turns it off). Direct dependencies use `natives:`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_classifiers: Option<Vec<NativeClassifiers>>,
}

/// `{module: org:name, natives: {<system>: <classifier>}}`.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NativeClassifiers {
    pub module: String,
    pub natives: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Toolchain {
    /// JDK, e.g. `temurin:25`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jdk: Option<String>,
    /// Default Scala version (or `catalog:`/`catalog:<name>`, looked up under the key `scala`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scala: Option<Ver>,
    /// Scala.js 1.x version used for `js` variants (default `1.22.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scala_js: Option<Ver>,
    /// Scala Native 0.5.x version used for `native` variants (default `0.5.12`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scala_native: Option<Ver>,
}

/// A repository: a well-known name (`central`) or a full definition.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum Repository {
    Named(String),
    Full(RepositoryDef),
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryDef {
    pub id: String,
    pub url: String,
    /// Omit to use coursier's credentials (`COURSIER_CREDENTIALS`, `credentials.properties`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credentials: Option<Credentials>,
    /// Send credentials to this `http://` repository although plain HTTP exposes them on the
    /// network. Without it, credentials only ever go over HTTPS. They are then sent to exactly
    /// this URL's scheme, host and port.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_insecure_credentials: bool,
    /// Group-id prefixes (`com.acme` covers `com.acme` and `com.acme.*`) served only by this
    /// repository and any other that lists the same longest prefix: those artifacts are
    /// restored from nowhere else, and nothing else is restored from here. Without it, the
    /// repository serves every group no repository claims.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1))]
    pub groups: Option<Vec<String>>,
}

/// `env:VAR` (bearer token) or `{user: env:U, password: env:P}` (basic auth).
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum Credentials {
    Bearer(String),
    Basic { user: String, password: String },
}

impl<'de> Deserialize<'de> for Credentials {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Basic {
            user: String,
            password: String,
        }
        let value = serde_yaml_ng::Value::deserialize(d)?;
        match value {
            serde_yaml_ng::Value::String(s) => Ok(Credentials::Bearer(s)),
            other => {
                let b: Basic = serde_yaml_ng::from_value(other).map_err(D::Error::custom)?;
                Ok(Credentials::Basic { user: b.user, password: b.password })
            }
        }
    }
}

impl<'de> Deserialize<'de> for Repository {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let value = serde_yaml_ng::Value::deserialize(d)?;
        match value {
            serde_yaml_ng::Value::String(s) => Ok(Repository::Named(s)),
            other => serde_yaml_ng::from_value(other).map(Repository::Full).map_err(D::Error::custom),
        }
    }
}

/// A task definition, pnpm style.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskDef {
    /// Shell command, or `builtin:<name> [args]`. Omitted for built-in tasks like `compile`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    /// `^task` = that task in each upstream module; `task` = same module.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depends_on: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<Vec<String>>,
    /// Declared outputs make the task cacheable; `[]` means "no files".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outputs: Option<Vec<String>>,
    /// Environment variables that are part of the cache key.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency_group: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Policy {
    /// Refuse to lock versions younger than this, e.g. `1d`, `12h`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum_release_age: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub minimum_release_age_exclude: Vec<ReleaseAgeExclude>,
    /// `advisory-fixed` (default) or `off`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub security_bypass: Option<String>,
    /// `error` (default), `warn`, or `off` (skips the check): evictions that violate `info.versionScheme` (checks the winning/selected revision's `info.versionScheme` first and falls back to the evicted revision's scheme when the selected revision declares none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_conflicts: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum ReleaseAgeExclude {
    Pattern(String),
    Entry {
        coord: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires: Option<String>,
    },
}

impl<'de> Deserialize<'de> for ReleaseAgeExclude {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Entry {
            coord: String,
            #[serde(default)]
            reason: Option<String>,
            #[serde(default)]
            expires: Option<String>,
        }
        let value = serde_yaml_ng::Value::deserialize(d)?;
        match value {
            serde_yaml_ng::Value::String(s) => Ok(ReleaseAgeExclude::Pattern(s)),
            other => {
                let e: Entry = serde_yaml_ng::from_value(other).map_err(D::Error::custom)?;
                Ok(ReleaseAgeExclude::Entry { coord: e.coord, reason: e.reason, expires: e.expires })
            }
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Versioning {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changes: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fixed: Vec<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignore: Vec<String>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub lanes: IndexMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bump: Option<String>,
}

/// `scpm.yaml`: one module. Also the shape of presets and of `variants` overrides.
#[derive(Debug, Clone, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[schemars(title = "scpm module")]
pub struct ModuleFile {
    #[serde(rename = "$schema", default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Module name; defaults to the directory name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub organization: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<Ver>,
    /// Presets to merge in, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extends: Vec<String>,
    /// Defaults to `[jvm]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub platforms: Vec<Platform>,
    /// Scala version(s). A list cross-builds. `none` marks a Java-only module.
    /// Defaults to `toolchain.scala`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scala: Option<OneOrMany<Ver>>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub dependencies: IndexMap<String, DepSpec>,
    /// Compile-only (Maven `provided`).
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub provided_dependencies: IndexMap<String, DepSpec>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub runtime_dependencies: IndexMap<String, DepSpec>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub test_dependencies: IndexMap<String, DepSpec>,
    /// Compiler plugins (`org:::name` for full-cross Scala 2 plugins); added as `-Xplugin`.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub compiler_plugins: IndexMap<String, DepSpec>,
    /// BOMs: `org:name: <version>` (exact, a range, `catalog` or `catalog:<name>`).
    #[serde(default, deserialize_with = "boms", skip_serializing_if = "IndexMap::is_empty")]
    pub boms: IndexMap<String, Ver>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scalac_options: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub javac_options: Vec<String>,
    /// Java release target, e.g. `17`. Defaults to the project JDK's major version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<Ver>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_class: Option<String>,
    /// JVM options for forked `run` and `test` JVMs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jvm_options: Vec<String>,
    /// Environment variables for forked `run` and `test` JVMs.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub env: IndexMap<String, String>,
    /// Source directories relative to the module. Default `src/main/scala`, `src/main/java`
    /// plus version- and platform-specific `src/main/scala-<x>` directories that exist.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sources: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_sources: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_resources: Option<Vec<String>>,
    /// Directories under `${outDir}` (`.scpm/out/<variant>/`) written by tasks and compiled
    /// with the main sources.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub generated_sources: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publish: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_scheme: Option<VersionScheme>,
    /// Overrides for variants matching a selector such as `2.13`, `js` or `js-2.13`.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub variants: IndexMap<String, ModuleFile>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub tasks: IndexMap<String, TaskDef>,
    /// Declarative per-module code generators.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub generators: IndexMap<String, GeneratorDef>,
    /// IDE settings (not allowed in `variants` overrides).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ide: Option<ModuleIde>,
    /// Scala.js linker settings (used by `js` variants).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub js: Option<JsConfig>,
    /// Scala Native linker settings (used by `native` variants).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<NativeConfig>,
}

/// Scala.js linker configuration (`js:` in a module manifest, preset, or variant override).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct JsConfig {
    /// JavaScript module kind: `none` (default), `commonjs`, or `esmodule`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module_kind: Option<JsModuleKind>,
    /// Link optimization mode: `fast` (default) or `full`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<JsLinkMode>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum JsModuleKind {
    #[default]
    None,
    Commonjs,
    Esmodule,
}

impl JsModuleKind {
    pub fn as_str(self) -> &'static str {
        match self {
            JsModuleKind::None => "none",
            JsModuleKind::Commonjs => "commonjs",
            JsModuleKind::Esmodule => "esmodule",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum JsLinkMode {
    #[default]
    Fast,
    Full,
}

impl JsLinkMode {
    pub fn is_full(self) -> bool {
        matches!(self, JsLinkMode::Full)
    }
}

/// Scala Native linker configuration (`native:` in a module manifest, preset, or variant override).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativeConfig {
    /// Link mode: `debug` (default), `release-fast`, `release-full`, or `release-size`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<NativeMode>,
    /// Garbage collector: `immix` (default), `commix`, `boehm`, or `none`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gc: Option<NativeGc>,
    /// Link-time optimization: `none` (default), `thin`, or `full`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lto: Option<NativeLto>,
    /// Extra options passed to clang/clang++ when compiling native sources.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub compile_options: Vec<String>,
    /// Extra options passed to clang++ when linking the native binary.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linking_options: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum NativeMode {
    #[default]
    Debug,
    ReleaseFast,
    ReleaseFull,
    ReleaseSize,
}

impl NativeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            NativeMode::Debug => "debug",
            NativeMode::ReleaseFast => "release-fast",
            NativeMode::ReleaseFull => "release-full",
            NativeMode::ReleaseSize => "release-size",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum NativeGc {
    #[default]
    Immix,
    Commix,
    Boehm,
    None,
}

impl NativeGc {
    pub fn as_str(self) -> &'static str {
        match self {
            NativeGc::Immix => "immix",
            NativeGc::Commix => "commix",
            NativeGc::Boehm => "boehm",
            NativeGc::None => "none",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum NativeLto {
    #[default]
    None,
    Thin,
    Full,
}

impl NativeLto {
    pub fn as_str(self) -> &'static str {
        match self {
            NativeLto::None => "none",
            NativeLto::Thin => "thin",
            NativeLto::Full => "full",
        }
    }
}

/// A declarative per-module code generator (`generators.<name>`).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GeneratorDef {
    /// External command to execute: a shell string (`sh -c` / `cmd /C`) or an explicit argv list.
    /// Mutually usable with `tool` (which exposes `${toolClasspath}`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<OneOrMany<String>>,
    /// Locked Maven/Coursier tool dependency (`"org:name:version"` or `{coord, version, mainClass, jvmOptions, args}`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<GeneratorTool>,
    /// Extra arguments passed to `tool` (or appended to an argv `run` list).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Input file globs relative to the module directory (e.g. `src/main/protobuf/**/*.proto`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<String>,
    /// Optional input globs matched in upstream workspace dependency module directories.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upstream_inputs: Vec<String>,
    /// Optional environment variables passed to the generator and included in the cache hash.
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub env: IndexMap<String, String>,
    /// Whether to skip execution when inputs and config are unchanged (default `true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<bool>,
    /// Optional Make `.d` depfile or JSON manifest written by the generator listing extra input files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depfile: Option<String>,
    /// Scope outputs per variant (`.scpm/gen/<module>/<gen>/<variant>/`) instead of per module.
    /// Automatically enabled when command, args, env, or depfile reference `${scalaBinaryVersion}`,
    /// `${scalaVersion}`, `${platform}`, or `${variant}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_variant: Option<bool>,
    /// Which compilation scope consumes the generated files (`main` by default, or `test`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<GeneratorScope>,
    /// Whether generated files are compiled sources (`sources`, default) or runtime resources (`resources`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<GeneratorOutputKind>,
}

/// Which compilation scope consumes a generator's outputs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum GeneratorScope {
    #[default]
    Main,
    Test,
}

/// Whether a generator produces compiled source files or resources.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum GeneratorOutputKind {
    #[default]
    Sources,
    Resources,
}

/// A locked Maven/Coursier tool for a generator: compact `"org:name:version"` or detailed object.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum GeneratorTool {
    /// Shorthand `org:name:version` (or `org::name:version`, `org:name:catalog`, `org:name:catalog:<name>`).
    Compact(String),
    /// Detailed tool specification.
    Detailed(GeneratorToolDef),
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GeneratorToolDef {
    /// Maven/Scala coordinate (`org:name`, `org::name`, or `org:::name`).
    pub coord: String,
    /// Exact version, semver range, `catalog`, or `catalog:<name>`.
    pub version: Ver,
    /// Main class to invoke with the project JDK (optional when `run:` is provided).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub main_class: Option<String>,
    /// JVM options for launching `tool` directly.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jvm_options: Vec<String>,
    /// Arguments passed to `tool` directly (before `GeneratorDef.args`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
}

impl<'de> Deserialize<'de> for GeneratorTool {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let value = serde_yaml_ng::Value::deserialize(d)?;
        match value {
            serde_yaml_ng::Value::String(s) => Ok(GeneratorTool::Compact(s)),
            other => serde_yaml_ng::from_value(other).map(GeneratorTool::Detailed).map_err(D::Error::custom),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum VersionScheme {
    EarlySemver,
    SemverSpec,
    Pvp,
    Strict,
    Always,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum OneOrMany<T> {
    One(T),
    Many(Vec<T>),
}

impl<T> OneOrMany<T> {
    pub fn into_vec(self) -> Vec<T> {
        match self {
            OneOrMany::One(t) => vec![t],
            OneOrMany::Many(v) => v,
        }
    }
}

impl<'de, T: serde::de::DeserializeOwned> Deserialize<'de> for OneOrMany<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let value = serde_yaml_ng::Value::deserialize(d)?;
        match value {
            serde_yaml_ng::Value::Sequence(_) => serde_yaml_ng::from_value(value).map(OneOrMany::Many),
            other => serde_yaml_ng::from_value(other).map(OneOrMany::One),
        }
        .map_err(D::Error::custom)
    }
}

/// A dependency's value: a version spec string, or a detailed object.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum DepSpec {
    Version(Ver),
    Detailed(DepDetails),
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DepDetails {
    pub version: Ver,
    /// `org:name` patterns; `*` allowed in either part.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classifier: Option<String>,
    /// Artifact type, default `jar`.
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Default `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transitive: Option<bool>,
    /// System → classifier of this module's native jar (e.g. `linux-x86_64: linux-x86_64`),
    /// replacing scpm's built-in mapping for it (and, in a preset or variant overlay, the whole
    /// inherited map); systems not listed get no native jar, and `{}`
    /// turns the mapping off. Needs the resolver sidecar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub natives: Option<std::collections::BTreeMap<String, String>>,
}

impl DepSpec {
    pub fn version(&self) -> &Ver {
        match self {
            DepSpec::Version(v) => v,
            DepSpec::Detailed(d) => &d.version,
        }
    }
}

impl<'de> Deserialize<'de> for DepSpec {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let value = serde_yaml_ng::Value::deserialize(d)?;
        match value {
            serde_yaml_ng::Value::Mapping(_) => serde_yaml_ng::from_value(value).map(DepSpec::Detailed),
            other => serde_yaml_ng::from_value(other).map(DepSpec::Version),
        }
        .map_err(D::Error::custom)
    }
}

/// The JSON Schema of a single-module project's `scpm.yaml`: the module file's keys, the
/// workspace-only keys except `modules`, and an `ide` with the keys of both.
pub fn single_module_schema() -> schemars::Schema {
    let mut schema = serde_json::to_value(schemars::schema_for!(ModuleFile)).expect("schema");
    let workspace = serde_json::to_value(schemars::schema_for!(WorkspaceFile)).expect("schema");
    schema["title"] = "scpm single-module project".into();
    schema["description"] =
        "A single-module project's `scpm.yaml`: the module's keys and the workspace's, except `modules`.".into();
    for key in WORKSPACE_ONLY_KEYS.iter().filter(|k| **k != "modules") {
        schema["properties"][*key] = workspace["properties"][*key].clone();
    }
    let defs = schema["$defs"].as_object_mut().expect("module schema has $defs");
    for (name, def) in workspace["$defs"].as_object().expect("workspace schema has $defs") {
        defs.entry(name.clone()).or_insert_with(|| def.clone());
    }
    let mut ide = defs["ModuleIde"].clone();
    for (key, prop) in defs["WorkspaceIde"]["properties"].as_object().expect("WorkspaceIde properties") {
        ide["properties"][key] = prop.clone();
    }
    ide["description"] =
        "IDE settings: the workspace's (`metals`, `idea`, `semanticdb`) and the module's (`primary`).".into();
    defs.insert("SingleModuleIde".into(), ide);
    schema["properties"]["ide"]["anyOf"][0]["$ref"] = "#/$defs/SingleModuleIde".into();
    // `variants` overrides are module files: point them at the module file's definition (the
    // workspace schema's, for presets), not at this schema's root with its workspace keys.
    assert!(schema["$defs"].get("ModuleFile").is_some(), "the workspace schema defines ModuleFile");
    schema["properties"]["variants"]["additionalProperties"]["$ref"] = "#/$defs/ModuleFile".into();
    // A `Schema` again, which prints its keywords in the usual order.
    schemars::Schema::try_from(schema).expect("an object")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_single_module_schema_has_both_files_keys() {
        let schema = serde_json::to_value(single_module_schema()).unwrap();
        let props = schema["properties"].as_object().unwrap();
        for key in ["name", "dependencies", "catalog", "repositories", "toolchain", "lock", "presets"] {
            assert!(props.contains_key(key), "{key}");
        }
        assert!(!props.contains_key("modules"));
        assert_eq!(props["ide"]["anyOf"][0]["$ref"], "#/$defs/SingleModuleIde");
        let ide = &schema["$defs"]["SingleModuleIde"]["properties"];
        assert_eq!(ide.as_object().unwrap().len(), 4);
        assert_eq!(schema["properties"]["variants"]["additionalProperties"]["$ref"], "#/$defs/ModuleFile");
        assert!(!schema.to_string().contains("\"$ref\":\"#\""), "nothing refers to the root");
        // Every reference resolves.
        let text = schema.to_string();
        for part in text.split("\"#/$defs/").skip(1) {
            let name = &part[..part.find('"').unwrap()];
            assert!(schema["$defs"].get(name).is_some(), "{name}");
        }
    }

    fn properties<T: JsonSchema>() -> Vec<String> {
        let schema = serde_json::to_value(schemars::schema_for!(T)).unwrap();
        schema["properties"].as_object().unwrap().keys().cloned().collect()
    }

    #[test]
    fn the_workspace_only_keys_match_the_schemas() {
        let module = properties::<ModuleFile>();
        let mut only: Vec<String> =
            properties::<WorkspaceFile>().into_iter().filter(|k| !module.contains(k) && k != "ide").collect();
        let mut listed: Vec<String> = WORKSPACE_ONLY_KEYS.iter().map(|k| k.to_string()).collect();
        only.sort();
        listed.sort();
        assert_eq!(only, listed);
        let mut ide = properties::<WorkspaceIde>();
        ide.sort();
        let mut listed: Vec<String> = WORKSPACE_IDE_KEYS.iter().map(|k| k.to_string()).collect();
        listed.sort();
        assert_eq!(ide, listed);
        assert_eq!(properties::<ModuleIde>(), ["primary"], "the ide keys of the two files don't overlap");
    }
}
