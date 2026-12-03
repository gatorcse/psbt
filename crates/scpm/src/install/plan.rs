use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::coord::Coord;
use crate::fetch;
use crate::graph::Graph;
use crate::lockfile::{ClasspathEntry, Lockfile};
use crate::platform::Platform;
use crate::repo::Repo;
use crate::resolver::ResolveRequest;
use crate::workspace::{Dependency, Scope, Variant, Workspace};

use super::lock::interval_contains;
use super::{ClasspathKind, InstallError, LockContext, ZINC_VERSION, upstream_by_distance, upstream_variants};

pub(super) fn context_input(ctx: &LockContext) -> serde_json::Value {
    #[derive(Serialize)]
    struct Single<'a> {
        os: &'a str,
        arch: &'a str,
        jdk: &'a str,
    }
    match ctx.systems.as_slice() {
        [one] => {
            let (os, arch) = one.split_once('-').unwrap_or((one.as_str(), ""));
            serde_json::to_value(Single { os, arch, jdk: &ctx.jdk }).expect("context serializes")
        }
        systems => serde_json::json!({ "systems": systems, "jdk": ctx.jdk }),
    }
}

/// Scala version used to drive Zinc for Java-only modules when the workspace has no Scala.
pub const JAVA_ONLY_SCALA: &str = "2.13.18";

/// Default Scala.js 1.x version when `toolchain.scalaJs` is unset.
pub const DEFAULT_SCALA_JS: &str = "1.22.0";

/// Default `scalajs-env-nodejs` version paired with the Scala.js linker/test adapter.
pub const DEFAULT_SCALAJS_ENV_NODEJS: &str = "1.6.0";

/// Default Scala Native 0.5.x version when `toolchain.scalaNative` is unset.
pub const DEFAULT_SCALA_NATIVE: &str = "0.5.12";

/// Effective Scala.js version for the workspace.
pub fn scala_js_version(ws: &Workspace) -> &str {
    ws.config.toolchain.scala_js.as_ref().map(|v| v.as_str()).unwrap_or(DEFAULT_SCALA_JS)
}

/// Effective Scala Native version for the workspace.
pub fn scala_native_version(ws: &Workspace) -> &str {
    ws.config.toolchain.scala_native.as_ref().map(|v| v.as_str()).unwrap_or(DEFAULT_SCALA_NATIVE)
}

/// Boot entry name of the Scala.js linker + Node.js env + test adapter closure.
pub fn scalajs_linker_boot(sjs: &str) -> String {
    format!("scalajs-linker@{sjs}")
}

/// Boot entry name of the Scala.js compiler plugin (needed for Scala 2; Scala 3 uses `-scalajs`).
pub fn scalajs_compiler_boot(scala: &str, sjs: &str) -> String {
    format!("scalajs-compiler@{scala}+{sjs}")
}

/// Boot entry name of the Scala Native tools + test runner closure.
pub fn scalanative_tools_boot(sn: &str) -> String {
    format!("scalanative-tools@{sn}")
}

/// Boot entry name of the Scala Native compiler plugin (`nscplugin`).
pub fn scalanative_plugin_boot(scala: &str, sn: &str) -> String {
    format!("scalanative-plugin@{scala}+{sn}")
}

/// The Scala version that drives Zinc for a variant (Java-only variants borrow one).
pub fn compiler_scala(ws: &Workspace, v: &Variant) -> String {
    v.scala.as_ref().map(|s| s.full.clone()).unwrap_or_else(|| {
        ws.variants()
            .find_map(|o| o.scala.as_ref().map(|s| s.full.clone()))
            .unwrap_or_else(|| JAVA_ONLY_SCALA.to_string())
    })
}

/// Boot entry name of the compiler bridge for a Scala version. The Scala 2 bridge comes from
/// Zinc, so its name carries the Zinc version and a Zinc upgrade re-resolves it.
pub fn bridge_boot(scala: &str) -> String {
    if crate::coord::scala_binary_version(scala) == "3" {
        format!("compiler-bridge@{scala}")
    } else {
        format!("compiler-bridge@{scala}+zinc-{ZINC_VERSION}")
    }
}

/// `temurin:25.0.1` → `25`, `21` → `21`.
pub fn jdk_major(id: &str) -> Option<String> {
    let version = id.rsplit(':').next()?;
    let major: String = version.chars().take_while(char::is_ascii_digit).collect();
    (!major.is_empty()).then_some(major)
}

/// The inputs that determine a variant's own resolution (design §5.4, `inputsHash`).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct VariantInputs<'a> {
    id: &'a str,
    platform: Platform,
    scala: Option<&'a str>,
    dependencies: Vec<DependencyInput<'a>>,
    compiler_plugins: Vec<DependencyInput<'a>>,
    boms: Vec<DependencyInput<'a>>,
    workspace_dependencies: Vec<(&'a Scope, &'a str)>,
    /// Locked generator tools (left out when empty so existing locks without generator tools
    /// keep their exact `inputsHash`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    generator_tools: Vec<(&'a str, DependencyInput<'a>)>,
}

/// What a downstream variant's joint resolution consumes from an upstream variant: its compile
/// and runtime dependencies, BOMs and Scala version (never test/provided deps or plugins).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UpstreamInputs<'a> {
    id: &'a str,
    platform: Platform,
    scala: Option<&'a str>,
    dependencies: Vec<DependencyInput<'a>>,
    boms: Vec<DependencyInput<'a>>,
}

#[derive(Serialize)]
struct DependencyInput<'a> {
    scope: Scope,
    coord: String,
    /// The spec as written: it decides how the version is selected (a plain range reuses the
    /// variant's selection, `catalog` the workspace's), even when the effective range is equal;
    /// `catalog:a` and `catalog:b` may also hold the same range but have different locked
    /// selections, so switching between them must re-lock.
    spec: &'a str,
    version: String,
    exclude: &'a [String],
    classifier: Option<&'a str>,
    kind: Option<&'a str>,
    transitive: bool,
    /// `natives:`, left out when absent so hashes are what they were before the key existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    natives: Option<&'a BTreeMap<String, String>>,
}

impl<'a> From<&'a Dependency> for DependencyInput<'a> {
    fn from(d: &'a Dependency) -> Self {
        DependencyInput {
            scope: d.scope,
            coord: d.coord.to_string(),
            spec: &d.spec,
            version: d.version.to_string(),
            exclude: &d.exclude,
            classifier: d.classifier.as_deref(),
            kind: d.kind.as_deref(),
            transitive: d.transitive,
            natives: d.natives.as_ref(),
        }
    }
}

fn variant_inputs(v: &Variant) -> VariantInputs<'_> {
    VariantInputs {
        id: &v.id,
        platform: v.platform,
        scala: v.scala.as_ref().map(|s| s.full.as_str()),
        dependencies: v.dependencies.iter().map(DependencyInput::from).collect(),
        compiler_plugins: v.compiler_plugins.iter().map(DependencyInput::from).collect(),
        boms: v.boms.iter().map(DependencyInput::from).collect(),
        workspace_dependencies: v.workspace_dependencies.iter().map(|d| (&d.scope, d.module.as_str())).collect(),
        generator_tools: v
            .generators
            .iter()
            .filter_map(|(name, g)| g.tool.as_ref().map(|t| (name.as_str(), DependencyInput::from(&t.dependency))))
            .collect(),
    }
}

fn upstream_inputs(v: &Variant) -> UpstreamInputs<'_> {
    UpstreamInputs {
        id: &v.id,
        platform: v.platform,
        scala: v.scala.as_ref().map(|s| s.full.as_str()),
        dependencies: v
            .dependencies
            .iter()
            .filter(|d| matches!(d.scope, Scope::Compile | Scope::Runtime))
            .map(DependencyInput::from)
            .collect(),
        boms: v.boms.iter().map(DependencyInput::from).collect(),
    }
}

/// Each repository's id and URL, and its `groups` when it has any (left out otherwise, so
/// locks written before `groups` existed stay fresh).
pub(super) fn repo_inputs(repos: &[Repo]) -> Vec<serde_json::Value> {
    repos
        .iter()
        .map(|r| match r.groups.as_slice() {
            [] => serde_json::json!([r.id, r.url]),
            groups => serde_json::json!([r.id, r.url, groups]),
        })
        .collect()
}

pub(super) fn sha256_json(doc: &serde_json::Value) -> String {
    let digest = Sha256::digest(serde_json::to_vec(doc).expect("inputs serialize"));
    format!("sha256:{}", fetch::hex(&digest))
}

pub(super) fn inputs_hash(ws: &Workspace, graph: &Graph, v: &Variant, repos: &[Repo], ctx: &LockContext) -> String {
    // Each classpath's upstream closure separately, in order: an upstream workspace edge that is
    // added, removed or changes scope moves variants between closures without changing their union.
    let upstream: BTreeMap<&str, Vec<UpstreamInputs<'_>>> = ClasspathKind::ALL
        .iter()
        .map(|k| {
            let closure = upstream_variants(graph, &v.id, *k);
            (k.name(), closure.iter().filter_map(|id| ws.variant(id)).map(upstream_inputs).collect())
        })
        .collect();
    let overrides: Vec<String> = ws.config.overrides.iter().map(|(k, v)| format!("{k}:{v}")).collect();
    // Which upstream BOM wins depends on dependency distance, so a topology change that
    // reorders the BOM owners must re-lock even when the upstream set is the same.
    let bom_owners: Vec<Vec<String>> = ClasspathKind::ALL
        .iter()
        .map(|k| {
            upstream_by_distance(graph, &v.id, *k)
                .into_iter()
                .filter(|id| ws.variant(id).is_some_and(|u| !u.boms.is_empty()))
                .collect()
        })
        .collect();
    let mut inputs = serde_json::json!({
        "variant": variant_inputs(v),
        "upstream": upstream,
        "bomOwners": bom_owners,
        "overrides": overrides,
        "repositories": repo_inputs(repos),
        "context": context_input(ctx),
        "minimumReleaseAge": ws.config.policy.minimum_release_age,
        // Rejected as unsupported for now (so always empty), but part of the contract.
        "minimumReleaseAgeExclude": ws.config.policy.minimum_release_age_exclude,
    });
    // The whole workspace list, in every JVM variant's hash; absent, it adds nothing, so hashes
    // stay what they were before the key existed. Built-in mappings are never hashed: the
    // header's `nativeMappings` versions them (design §5.4).
    if v.platform == Platform::Jvm
        && let Some(list) = &ws.config.lock.native_classifiers
    {
        inputs["nativeClassifiers"] = serde_json::to_value(list).expect("serializes");
    }
    match v.platform {
        Platform::Jvm => {}
        Platform::Js => {
            inputs["scalaJs"] = scala_js_version(ws).into();
        }
        Platform::Native => {
            inputs["scalaNative"] = scala_native_version(ws).into();
        }
    }
    sha256_json(&inputs)
}

/// What every boot resolution depends on besides its own root (design §5.4, `bootInputs`).
pub(super) fn boot_inputs_hash(repos: &[Repo], ctx: &LockContext) -> String {
    sha256_json(&serde_json::json!({ "repositories": repo_inputs(repos), "context": context_input(ctx) }))
}

pub(super) fn artifact_name(variant: &Variant, coord: &Coord) -> String {
    match &variant.scala {
        Some(s) => coord.artifact_name(&s.full, variant.platform),
        None => coord.name.clone(),
    }
}

/// Adds a dependency at a chosen version to a request.
pub(super) fn add_dependency(req: &mut ResolveRequest, variant: &Variant, dep: &Dependency, version: &str) {
    let s = cs_dependency(variant, dep, version);
    if dep.transitive { req.dependencies.push(s) } else { req.intransitive.push(s) }
}

/// The coursier dependency string for a dependency at a chosen version.
fn cs_dependency(variant: &Variant, dep: &Dependency, version: &str) -> String {
    let mut s = format!("{}:{}:{version}", dep.coord.org, artifact_name(variant, &dep.coord));
    for ex in &dep.exclude {
        s.push_str(&format!(",exclude={}", ex.replacen(':', "%", 1)));
    }
    // Scala 3 Native libraries compiled on older Scala 3.x transitively pull `_native0.5_2.13`
    // stdlib jars (via `portable-scala-reflect_native0.5_2.13` etc.); exclude them so they don't
    // collide with the `_native0.5_3` stdlib (matching sbt-scala-native's automatic exclusions).
    if variant.platform == Platform::Native
        && let Some(sv) = &variant.scala
        && sv.binary == "3"
    {
        for lib in [
            "nativelib_native0.5_2.13",
            "clib_native0.5_2.13",
            "posixlib_native0.5_2.13",
            "windowslib_native0.5_2.13",
            "javalib_native0.5_2.13",
            "auxlib_native0.5_2.13",
        ] {
            s.push_str(&format!(",exclude=org.scala-native%{lib}"));
        }
        if scala3_uses_native_scala3_scalalib(&sv.full) {
            s.push_str(",exclude=org.scala-native%scalalib_native0.5_2.13");
        }
    }
    if let Some(c) = &dep.classifier {
        s.push_str(&format!(",classifier={c}"));
    }
    if let Some(t) = &dep.kind {
        s.push_str(&format!(",type={t}"));
    }
    s
}

/// Scala 3.8+ switched its standard library from `scala-library:2.13.x` to `scala-library:3.x`,
/// so Scala Native uses `scalalib_native0.5_3` instead of `scalalib_native0.5_2.13`.
fn scala3_uses_native_scala3_scalalib(full: &str) -> bool {
    let mut parts = full.split(['.', '-']);
    let major = parts.next().and_then(|p| p.parse::<u32>().ok());
    let minor = parts.next().and_then(|p| p.parse::<u32>().ok());
    matches!((major, minor), (Some(3), Some(m)) if m >= 8)
}

/// The Scala library a variant compiles against; it is forced to the variant's version.
pub(super) fn scala_library(variant: &Variant) -> Option<String> {
    let s = variant.scala.as_ref()?;
    Some(if s.binary == "3" {
        format!("org.scala-lang:scala3-library_3:{}", s.full)
    } else {
        format!("org.scala-lang:scala-library:{}", s.full)
    })
}

/// Picks the exact version to request for a dependency declared by a variant.
pub(crate) type VersionOf<'a> = dyn FnMut(&Variant, &Dependency) -> Result<String, InstallError> + 'a;

/// The joint coursier request for one classpath of a variant: its own dependencies in the
/// classpath's scopes plus what its upstream variants contribute (design §5.4).
pub(crate) fn classpath_request(
    ws: &Workspace,
    graph: &Graph,
    v: &Variant,
    kind: ClasspathKind,
    jdk: &str,
    version_of: &mut VersionOf<'_>,
) -> Result<ResolveRequest, InstallError> {
    let mut req = ResolveRequest { jdk_version: Some(jdk.to_string()), ..Default::default() };
    for dep in v.dependencies.iter().filter(|d| kind.own_scopes().contains(&d.scope)) {
        let version = version_of(v, dep)?;
        add_dependency(&mut req, v, dep, &version);
    }
    let upstreams = upstream_variants(graph, &v.id, kind);
    // One version per BOM coordinate (coursier applies the first `--bom` it is given): the
    // variant's own BOM wins, then upstreams by dependency distance (nearest first).
    let mut boms: Vec<String> = Vec::new();
    let mut bom_coords = BTreeSet::new();
    let nearest = upstream_by_distance(graph, &v.id, kind);
    for owner in std::iter::once(v).chain(nearest.iter().map(|id| ws.variant(id).expect("graph ids are variants"))) {
        for bom in &owner.boms {
            if bom_coords.insert(format!("{}:{}", bom.coord.org, artifact_name(owner, &bom.coord))) {
                boms.push(bom_string(owner, bom, &version_of(owner, bom)?));
            }
        }
    }
    for up_id in upstreams {
        let up = ws.variant(&up_id).expect("graph ids are variants");
        for dep in up.dependencies.iter().filter(|d| kind.upstream_scopes().contains(&d.scope)) {
            let version = version_of(up, dep)?;
            add_dependency(&mut req, up, dep, &version);
        }
    }
    let mut forced: Vec<String> = ws
        .config
        .overrides
        .iter()
        .filter_map(|(k, ver)| Coord::parse(k).ok().map(|c| format!("{}:{}:{ver}", c.org, artifact_name(v, &c))))
        .collect();
    if let Some(lib) = scala_library(v) {
        req.dependencies.insert(0, lib.clone());
        forced.push(lib);
    }
    add_platform_stdlib(ws, v, kind, &mut req.dependencies, &mut forced);
    req.boms = boms;
    req.forced = forced;
    req.natives = native_specs(ws, graph, v, kind);
    Ok(req)
}

/// Adds automatic platform standard libraries (and test bridges for test scopes) for Scala.js
/// and Scala Native variants.
fn add_platform_stdlib(
    ws: &Workspace,
    v: &Variant,
    kind: ClasspathKind,
    dependencies: &mut Vec<String>,
    forced: &mut Vec<String>,
) {
    let Some(s) = &v.scala else { return };
    let is_test = matches!(kind, ClasspathKind::TestCompile | ClasspathKind::TestRuntime);
    fn add_and_force(dependencies: &mut Vec<String>, forced: &mut Vec<String>, coord: String) {
        dependencies.push(coord.clone());
        forced.push(coord);
    }
    match v.platform {
        Platform::Jvm => {}
        Platform::Js => {
            let sjs = scala_js_version(ws);
            // Scala 3 Scala.js shares the `_2.13` scalajs-library and test-bridge artifacts.
            let sjs_bin = if s.binary == "2.12" { "2.12" } else { "2.13" };
            if s.binary == "3" {
                add_and_force(dependencies, forced, format!("org.scala-lang:scala3-library_sjs1_3:{}", s.full));
            }
            add_and_force(dependencies, forced, format!("org.scala-js:scalajs-library_{sjs_bin}:{sjs}"));
            forced.push(format!("org.scala-js:scalajs-javalib:{sjs}"));
            if is_test {
                add_and_force(dependencies, forced, format!("org.scala-js:scalajs-test-bridge_{sjs_bin}:{sjs}"));
            }
        }
        Platform::Native => {
            let sn = scala_native_version(ws);
            let bin = &s.binary;
            if bin == "3" {
                add_and_force(dependencies, forced, format!("org.scala-native:scala3lib_native0.5_3:{}+{sn}", s.full));
                if scala3_uses_native_scala3_scalalib(&s.full) {
                    forced.push(format!("org.scala-native:scalalib_native0.5_3:{}+{sn}", s.full));
                }
            } else {
                add_and_force(
                    dependencies,
                    forced,
                    format!("org.scala-native:scalalib_native0.5_{bin}:{}+{sn}", s.full),
                );
            }
            add_and_force(dependencies, forced, format!("org.scala-native:javalib_native0.5_{bin}:{sn}"));
            add_and_force(dependencies, forced, format!("org.scala-native:nativelib_native0.5_{bin}:{sn}"));
            if is_test {
                add_and_force(dependencies, forced, format!("org.scala-native:test-interface_native0.5_{bin}:{sn}"));
            }
        }
    }
}

/// Mapped modules on the host system's locked classpaths whose native jar for the host isn't
/// there, read from the lock alone: for each variant the sidecar locked against this table
/// (`fullContext`, and the header's `nativeMappings` equal to the table's version), each main
/// jar whose mapping (built-in, or the manifest's override) names a classifier for the host.
pub(super) fn host_native_warnings(
    ws: &Workspace,
    graph: &Graph,
    lock: &Lockfile,
    host: &str,
    table: &crate::natives::Table,
) -> Vec<String> {
    if lock.native_mappings != Some(table.version) || !lock.systems.iter().any(|s| s == host) {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (id, vlock) in lock.variants.iter().filter(|(_, l)| l.full_context) {
        let Some(v) = ws.variant(id) else { continue };
        for kind in ClasspathKind::ALL {
            let specs = native_specs(ws, graph, v, kind);
            let entries = kind.classpath(vlock).project(host);
            let keys: BTreeSet<&str> = entries
                .iter()
                .filter_map(|e| match e {
                    ClasspathEntry::Artifact(k) => Some(k.as_str()),
                    ClasspathEntry::Module { .. } => None,
                })
                .collect();
            for key in keys.iter().filter(|k| k.split(':').count() == 3 && !k.contains('@')) {
                let mut parts = key.split(':');
                let (Some(g), Some(a), Some(ver)) = (parts.next(), parts.next(), parts.next()) else { continue };
                let module = format!("{g}:{a}");
                let classifier = specs
                    .iter()
                    .filter(|s| s.module == module)
                    .filter(|s| s.versions.as_deref().is_none_or(|i| interval_contains(i, ver)))
                    .find_map(|s| s.natives.get(host));
                if let Some(c) = classifier
                    && !keys.contains(format!("{key}:{c}").as_str())
                {
                    let w = format!(
                        "{key} has no native jar for {host} (`{c}`) in {}: the repository didn't serve it when \
                         {id} was locked, so {id} runs without it here\n  help: once the repository (or the mirror \
                         you reach it through) serves it, remove {id} from {} and run `scpm install`",
                        crate::lockfile::LOCK_FILE,
                        crate::lockfile::LOCK_FILE,
                    );
                    if !out.contains(&w) {
                        out.push(w);
                    }
                }
            }
        }
    }
    out
}

/// The native mappings for one classpath of a JVM variant (design §5.4): its dependencies'
/// `natives:` (the variant's own, then upstream ones), then `lock.nativeClassifiers`, each
/// replacing the built-in mapping for its module.
fn native_specs(ws: &Workspace, graph: &Graph, v: &Variant, kind: ClasspathKind) -> Vec<crate::natives::NativeSpec> {
    if v.platform != Platform::Jvm {
        return Vec::new();
    }
    let mut overrides: Vec<(String, BTreeMap<String, String>)> = Vec::new();
    let mut add = |owner: &Variant, dep: &Dependency| {
        if let Some(natives) = &dep.natives {
            overrides.push((format!("{}:{}", dep.coord.org, artifact_name(owner, &dep.coord)), natives.clone()));
        }
    };
    for dep in v.dependencies.iter().filter(|d| kind.own_scopes().contains(&d.scope)) {
        add(v, dep);
    }
    for up in upstream_variants(graph, &v.id, kind).iter().filter_map(|id| ws.variant(id)) {
        for dep in up.dependencies.iter().filter(|d| kind.upstream_scopes().contains(&d.scope)) {
            add(up, dep);
        }
    }
    for n in ws.config.lock.native_classifiers.iter().flatten() {
        overrides.push((n.module.clone(), n.natives.clone()));
    }
    crate::natives::specs(&crate::natives::BUILT_IN, &overrides)
}

/// A boot closure (design §5.4): its lock name, root dependencies, and whether they are fetched transitively.
pub(super) struct BootRoot {
    pub(super) name: String,
    pub(super) roots: Vec<String>,
    pub(super) transitive: bool,
}

/// Boot closures (compiler and bridge) for a Scala version. The Scala 2 bridge comes from Zinc,
/// so its name carries the Zinc version and a Zinc upgrade re-resolves it.
pub(super) fn boot_roots(full: &str) -> Vec<BootRoot> {
    let binary = crate::coord::scala_binary_version(full);
    let root = |name: String, root: String, transitive: bool| BootRoot { name, roots: vec![root], transitive };
    if binary == "3" {
        vec![
            root(format!("scala-compiler@{full}"), format!("org.scala-lang:scala3-compiler_3:{full}"), true),
            root(bridge_boot(full), format!("org.scala-lang:scala3-sbt-bridge:{full}"), false),
        ]
    } else {
        vec![
            root(format!("scala-compiler@{full}"), format!("org.scala-lang:scala-compiler:{full}"), true),
            root(bridge_boot(full), format!("org.scala-sbt:compiler-bridge_{binary}:{ZINC_VERSION}"), false),
        ]
    }
}

/// The newest scalameta release that publishes `semanticdb-scalac` for a Scala 2 version (the
/// plugin is published per full Scala version, each release for a window of them), from Maven
/// Central as of 2026-11. `None` for versions without a 4.x plugin, and for versions newer
/// than this table.
pub fn semanticdb_version(scala: &str) -> Option<&'static str> {
    let parts: Vec<u32> = scala.split(['.', '-']).take(3).filter_map(|p| p.parse().ok()).collect();
    let [2, minor, patch] = parts[..] else { return None };
    Some(match (minor, patch) {
        (13, 0) => "4.6.0",
        (13, 1..=7) => "4.8.4",
        (13, 8) => "4.8.10",
        (13, 9) => "4.9.0",
        (13, 10) => "4.9.3",
        (13, 11) => "4.9.9",
        (13, 12) => "4.12.3",
        (13, 13) => "4.13.10",
        (13, 14) => "4.14.1",
        (13, 15..=18) => "4.17.4",
        (12, 4..=6) => "4.1.9",
        (12, 7) => "4.2.3",
        (12, 8) => "4.5.13",
        (12, 9..=14) => "4.8.4",
        (12, 15) => "4.9.0",
        (12, 16) => "4.9.9",
        (12, 17) => "4.14.2",
        (12, 18..=21) => "4.17.4",
        _ => return None,
    })
}

/// Whether the workspace asks for SemanticDB output (`ide.semanticdb`).
pub fn semanticdb_enabled(ws: &Workspace) -> bool {
    ws.config.ide.as_ref().and_then(|i| i.semanticdb).unwrap_or(false)
}

/// Boot entry name of the SemanticDB compiler plugin for a Scala 2 version (`None` if no
/// plugin is published for it).
pub fn semanticdb_boot(scala: &str) -> Option<String> {
    semanticdb_version(scala).map(|v| format!("semanticdb@{scala}+{v}"))
}

/// The SemanticDB plugin closures (`ide.semanticdb`): one per Scala 2 version of a Scala
/// variant (Scala 3 compilers write SemanticDB themselves). A Scala 2 version without a
/// published plugin is an error naming it, rather than a resolution failure.
pub(super) fn semanticdb_roots(ws: &Workspace) -> Result<Vec<BootRoot>, InstallError> {
    if !semanticdb_enabled(ws) {
        return Ok(Vec::new());
    }
    let versions: BTreeSet<&str> =
        ws.variants().filter_map(|v| v.scala.as_ref()).filter(|s| s.binary != "3").map(|s| s.full.as_str()).collect();
    versions
        .into_iter()
        .map(|full| {
            let version = semanticdb_version(full).ok_or_else(|| {
                InstallError::Unsupported(format!(
                    "`ide.semanticdb` needs the semanticdb-scalac plugin, which scpm knows for Scala 2.12.4–2.12.21 and 2.13.0–2.13.18, not Scala {full}\n  help: use a supported Scala version or turn `ide.semanticdb` off"
                ))
            })?;
            Ok(BootRoot {
                name: format!("semanticdb@{full}+{version}"),
                roots: vec![format!("org.scalameta:semanticdb-scalac_{full}:{version}")],
                transitive: false,
            })
        })
        .collect()
}

/// Boot entry name for a JVM helper: keyed by a hash of its dependency list, so changing the
/// list (a new scpm version) re-locks it.
pub fn helper_boot_name(helper: &str, deps: &str) -> String {
    let digest = Sha256::digest(deps.as_bytes());
    format!("{helper}@{}", &fetch::hex(&digest)[..12])
}

/// The compile worker's boot entry name.
pub fn worker_boot() -> String {
    helper_boot_name("worker", crate::worker::COMPILE_WORKER_DEPS)
}

/// The test runner's boot entry name.
pub fn test_runner_boot() -> String {
    helper_boot_name("test-runner", crate::worker::TEST_RUNNER_DEPS)
}

pub(super) fn helper_roots() -> Vec<BootRoot> {
    let lines = |text: &str| -> Vec<String> {
        text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(str::to_string).collect()
    };
    vec![
        BootRoot { name: worker_boot(), roots: lines(crate::worker::COMPILE_WORKER_DEPS), transitive: true },
        BootRoot { name: test_runner_boot(), roots: lines(crate::worker::TEST_RUNNER_DEPS), transitive: true },
    ]
}

/// Whether `sjs` (e.g. `1.22.0`) publishes Scala 3 (`_3`) linker/test-adapter artifacts.
/// Scala.js 1.22+ publishes `_3` for sbt 2; older 1.x versions (including 1.21.0) publish `_2.13`.
fn sjs_uses_scala3_tools(sjs: &str) -> bool {
    let mut parts = sjs.split(['.', '-']);
    let major = parts.next().and_then(|p| p.parse::<u32>().ok());
    let minor = parts.next().and_then(|p| p.parse::<u32>().ok());
    matches!((major, minor), (Some(maj), Some(min)) if maj > 1 || (maj == 1 && min >= 22))
}

/// Platform toolchain boot closures (Scala.js linker + Scala 2 compiler plugin; Scala Native
/// tools + compiler plugin), added only when the workspace actually has JS or Native variants.
pub(super) fn platform_boot_roots(ws: &Workspace) -> Vec<BootRoot> {
    let mut out = Vec::new();
    let has_js = ws.variants().any(|v| v.platform == Platform::Js);
    if has_js {
        let sjs = scala_js_version(ws);
        let suffix = if sjs_uses_scala3_tools(sjs) { "3" } else { "2.13" };
        out.push(BootRoot {
            name: scalajs_linker_boot(sjs),
            roots: vec![
                format!("org.scala-js:scalajs-linker_{suffix}:{sjs}"),
                format!("org.scala-js:scalajs-env-nodejs_{suffix}:{DEFAULT_SCALAJS_ENV_NODEJS}"),
                format!("org.scala-js:scalajs-sbt-test-adapter_{suffix}:{sjs}"),
            ],
            transitive: true,
        });
        let js_scala2: BTreeSet<&str> = ws
            .variants()
            .filter(|v| v.platform == Platform::Js)
            .filter_map(|v| v.scala.as_ref())
            .filter(|s| s.binary != "3")
            .map(|s| s.full.as_str())
            .collect();
        for full in js_scala2 {
            out.push(BootRoot {
                name: scalajs_compiler_boot(full, sjs),
                roots: vec![format!("org.scala-js:scalajs-compiler_{full}:{sjs}")],
                transitive: false,
            });
        }
    }
    let has_native = ws.variants().any(|v| v.platform == Platform::Native);
    if has_native {
        let sn = scala_native_version(ws);
        out.push(BootRoot {
            name: scalanative_tools_boot(sn),
            roots: vec![format!("org.scala-native:tools_3:{sn}"), format!("org.scala-native:test-runner_3:{sn}")],
            transitive: true,
        });
        let native_scalas: BTreeSet<&str> = ws
            .variants()
            .filter(|v| v.platform == Platform::Native)
            .filter_map(|v| v.scala.as_ref())
            .map(|s| s.full.as_str())
            .collect();
        for full in native_scalas {
            out.push(BootRoot {
                name: scalanative_plugin_boot(full, sn),
                roots: vec![format!("org.scala-native:nscplugin_{full}:{sn}")],
                transitive: false,
            });
        }
    }
    out
}

/// Install-before-run (design §5.4): installs (frozen when asked or in CI), then reads the lock
pub(super) fn bom_string(v: &Variant, bom: &Dependency, version: &str) -> String {
    format!("{}:{}:{version}", bom.coord.org, artifact_name(v, &bom.coord))
}

fn generator_tool_artifact_name(v: &Variant, coord: &Coord) -> String {
    match &v.scala {
        Some(s) => coord.artifact_name(&s.full, Platform::Jvm),
        None => coord.name.clone(),
    }
}

/// Boot entry name for a generator `tool:` dependency (`generator-tool@<org>:<artifact>@<version>`).
pub fn generator_tool_boot_name(v: &Variant, dep: &Dependency, version: &str) -> String {
    format!("generator-tool@{}:{}@{version}", dep.coord.org, generator_tool_artifact_name(v, &dep.coord))
}

/// Coursier root dependency string for a generator `tool:` dependency at `version`.
pub fn generator_tool_root(v: &Variant, dep: &Dependency, version: &str) -> String {
    format!("{}:{}:{version}", dep.coord.org, generator_tool_artifact_name(v, &dep.coord))
}

/// Specifier key for a generator `tool:` dependency in `VariantLock.specifiers`.
pub fn generator_tool_specifier_key(gen_name: &str, dep: &Dependency) -> String {
    format!("generator:{gen_name}:{}", dep.coord)
}

/// Everything in a variant whose version is selected and locked: dependencies, compiler plugins,
/// BOMs, and generator tools.
pub(super) fn versioned(v: &Variant) -> impl Iterator<Item = &Dependency> {
    v.dependencies
        .iter()
        .chain(&v.compiler_plugins)
        .chain(&v.boms)
        .chain(v.generators.values().filter_map(|g| g.tool.as_ref().map(|t| &t.dependency)))
}

/// The key of `dep`'s entry in its variant's lock `specifiers`: the coordinate, `bom:<coordinate>`
/// for a BOM, or `generator:<name>:<coordinate>` for a generator tool, so they never collide.
pub(crate) fn specifier_key(owner: &Variant, dep: &Dependency) -> String {
    if owner.boms.iter().any(|b| std::ptr::eq(b, dep)) {
        return format!("bom:{}", dep.coord);
    }
    if let Some((gen_name, _)) =
        owner.generators.iter().find(|(_, g)| g.tool.as_ref().is_some_and(|t| std::ptr::eq(&t.dependency, dep)))
    {
        return generator_tool_specifier_key(gen_name, dep);
    }
    dep.coord.to_string()
}

#[cfg(test)]
mod tests {
    use super::sjs_uses_scala3_tools;

    #[test]
    fn scalajs_scala3_tools_threshold_is_1_22() {
        assert!(!sjs_uses_scala3_tools("1.18.2"));
        assert!(!sjs_uses_scala3_tools("1.20.2"));
        assert!(!sjs_uses_scala3_tools("1.21.0"));
        assert!(!sjs_uses_scala3_tools("1.21.1"));
        assert!(sjs_uses_scala3_tools("1.22.0"));
        assert!(sjs_uses_scala3_tools("1.22.1"));
        assert!(sjs_uses_scala3_tools("1.23.0-RC1"));
        assert!(sjs_uses_scala3_tools("2.0.0"));
    }
}
