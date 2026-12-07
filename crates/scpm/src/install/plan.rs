use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::coord::Coord;
use crate::fetch;
use crate::graph::Graph;
use crate::lockfile::{ClasspathEntry, Lockfile};
use crate::platform::{DEFAULT_SCALA_JS, DEFAULT_SCALA_NATIVE, Platform};
use crate::repo::Repo;
use crate::resolver::ResolveRequest;
use crate::workspace::{Dependency, Scope, Variant, Workspace};

use super::lock::interval_contains;
use super::{ClasspathKind, InstallError, LockContext, ZINC_VERSION, upstream_by_distance, upstream_variants};

pub(super) fn context_input(ctx: &LockContext) -> serde_json::Value {
    serde_json::json!({ "systems": ctx.systems, "jdk": ctx.jdk })
}

/// Scala version used to drive Zinc for Java-only modules when the workspace has no Scala.
pub const JAVA_ONLY_SCALA: &str = "2.13.18";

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

/// Whether a Scala version ships the REPL in a separate `scala3-repl_3` artifact (Scala 3.8+).
pub fn scala3_uses_repl_artifact(scala: &str) -> bool {
    let mut parts = scala.split('.');
    let major = parts.next().and_then(|p| p.parse::<u32>().ok());
    let minor = parts.next().and_then(|p| p.split('-').next()).and_then(|p| p.parse::<u32>().ok());
    matches!((major, minor), (Some(3), Some(m)) if m >= 8)
}

/// Boot entry name of the Scala 3 REPL closure (Scala 3.8+).
pub fn repl_boot(scala: &str) -> String {
    format!("scala-repl@{scala}")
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
    #[serde(skip_serializing_if = "Option::is_none")]
    scala_js: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scala_native: Option<&'a str>,
    dependencies: Vec<DependencyInput<'a>>,
    compiler_plugins: Vec<DependencyInput<'a>>,
    boms: Vec<DependencyInput<'a>>,
    workspace_dependencies: Vec<(&'a Scope, &'a str)>,
}

/// What a downstream variant's joint resolution consumes from an upstream variant: its compile
/// and runtime dependencies, BOMs and Scala version (never test/provided deps or plugins).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UpstreamInputs<'a> {
    id: &'a str,
    platform: Platform,
    scala: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scala_js: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scala_native: Option<&'a str>,
    dependencies: Vec<DependencyInput<'a>>,
    boms: Vec<DependencyInput<'a>>,
}

#[derive(Serialize)]
struct DependencyInput<'a> {
    scope: Scope,
    coord: String,
    version: &'a str,
    exclude: &'a [String],
    classifier: Option<&'a str>,
    kind: Option<&'a str>,
    transitive: bool,
    natives: Option<&'a BTreeMap<String, String>>,
}

impl<'a> From<&'a Dependency> for DependencyInput<'a> {
    fn from(d: &'a Dependency) -> Self {
        DependencyInput {
            scope: d.scope,
            coord: d.coord.to_string(),
            version: &d.version,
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
        scala_js: v.scala_js.as_deref(),
        scala_native: v.scala_native.as_deref(),
        dependencies: v.dependencies.iter().map(DependencyInput::from).collect(),
        compiler_plugins: v.compiler_plugins.iter().map(DependencyInput::from).collect(),
        boms: v.boms.iter().map(DependencyInput::from).collect(),
        workspace_dependencies: v.workspace_dependencies.iter().map(|d| (&d.scope, d.module.as_str())).collect(),
    }
}

fn upstream_inputs(v: &Variant) -> UpstreamInputs<'_> {
    UpstreamInputs {
        id: &v.id,
        platform: v.platform,
        scala: v.scala.as_ref().map(|s| s.full.as_str()),
        scala_js: v.scala_js.as_deref(),
        scala_native: v.scala_native.as_deref(),
        dependencies: v
            .dependencies
            .iter()
            .filter(|d| matches!(d.scope, Scope::Compile | Scope::Runtime))
            .map(DependencyInput::from)
            .collect(),
        boms: v.boms.iter().map(DependencyInput::from).collect(),
    }
}

/// Each repository's id, URL, `exclusiveGroups`, and `alsoServes`.
pub(super) fn repo_inputs(repos: &[Repo]) -> Vec<serde_json::Value> {
    repos.iter().map(|r| serde_json::json!([&r.id, &r.url, &r.exclusive_groups, &r.also_serves])).collect()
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
    let native_classifiers =
        (v.platform == Platform::Jvm).then_some(&ws.config.lock.native_classifiers).and_then(|o| o.as_deref());
    let inputs = serde_json::json!({
        "variant": variant_inputs(v),
        "upstream": upstream,
        "bomOwners": bom_owners,
        "overrides": overrides,
        "repositories": repo_inputs(repos),
        "context": context_input(ctx),
        "minimumReleaseAge": ws.config.policy.minimum_release_age,
        // Rejected as unsupported for now (so always empty), but part of the contract.
        "minimumReleaseAgeExclude": ws.config.policy.minimum_release_age_exclude,
        "versionConflicts": ws.config.policy.version_conflicts,
        "nativeClassifiers": native_classifiers,
    });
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

/// Adds a dependency to a request.
pub(super) fn add_dependency(req: &mut ResolveRequest, variant: &Variant, dep: &Dependency) {
    let s = cs_dependency(variant, dep);
    if dep.transitive { req.dependencies.push(s) } else { req.intransitive.push(s) }
}

/// The coursier dependency string for a dependency.
fn cs_dependency(variant: &Variant, dep: &Dependency) -> String {
    let mut s = format!("{}:{}:{}", dep.coord.org, artifact_name(variant, &dep.coord), dep.version);
    for ex in &dep.exclude {
        s.push_str(&format!(",exclude={}", ex.replacen(':', "%", 1)));
    }
    if let Some(c) = &dep.classifier {
        s.push_str(&format!(",classifier={c}"));
    }
    if let Some(t) = &dep.kind {
        s.push_str(&format!(",type={t}"));
    }
    s
}

/// Platform standard library and test runtime artifacts forced to the variant's Scala / platform
/// toolchain versions.
pub(super) fn platform_libraries(variant: &Variant, kind: ClasspathKind) -> Vec<String> {
    let Some(s) = variant.scala.as_ref() else { return Vec::new() };
    let is_test = matches!(kind, ClasspathKind::TestCompile | ClasspathKind::TestRuntime);
    let mut libs = Vec::new();
    match variant.platform {
        Platform::Jvm => {
            if s.binary == "3" {
                libs.push(format!("org.scala-lang:scala3-library_3:{}", s.full));
            } else {
                libs.push(format!("org.scala-lang:scala-library:{}", s.full));
            }
        }
        Platform::Js => {
            let sjs = variant.scala_js.as_deref().unwrap_or(DEFAULT_SCALA_JS);
            if s.binary == "3" {
                libs.push(format!("org.scala-lang:scala3-library_sjs1_3:{}", s.full));
                libs.push(format!("org.scala-js:scalajs-library_2.13:{sjs}"));
            } else {
                libs.push(format!("org.scala-js:scalajs-library_{}:{sjs}", s.binary));
                libs.push(format!("org.scala-js:scalajs-scalalib_{}:{}+{sjs}", s.binary, s.full));
                libs.push(format!("org.scala-lang:scala-library:{}", s.full));
            }
            if is_test {
                let bridge_bin = if s.binary == "2.12" { "2.12" } else { "2.13" };
                libs.push(format!("org.scala-js:scalajs-test-bridge_{bridge_bin}:{sjs}"));
            }
        }
        Platform::Native => {
            let sn = variant.scala_native.as_deref().unwrap_or(DEFAULT_SCALA_NATIVE);
            if s.binary == "3" {
                libs.push(format!("org.scala-native:scala3lib_native0.5_3:{}+{sn}", s.full));
                libs.push(format!("org.scala-native:javalib_native0.5_3:{sn}"));
            } else {
                libs.push(format!("org.scala-native:scalalib_native0.5_{}:{}+{sn}", s.binary, s.full));
                libs.push(format!("org.scala-native:javalib_native0.5_{}:{sn}", s.binary));
                libs.push(format!("org.scala-lang:scala-library:{}", s.full));
            }
            if is_test {
                libs.push(format!("org.scala-native:test-interface_native0.5_{}:{sn}", s.binary));
            }
        }
    }
    libs
}

/// Platform compiler plugin resolved intransitively unless already declared in `compilerPlugins`.
fn platform_plugin_intransitive(v: &Variant) -> Option<String> {
    let s = v.scala.as_ref()?;
    match v.platform {
        Platform::Jvm => None,
        Platform::Js => {
            if s.binary == "3" {
                // Scala 3 compiles JS IR via the built-in `-scalajs` compiler flag.
                return None;
            }
            let explicit =
                v.compiler_plugins.iter().any(|p| p.coord.org == "org.scala-js" && p.coord.name == "scalajs-compiler");
            if explicit {
                return None;
            }
            let sjs = v.scala_js.as_deref().unwrap_or(DEFAULT_SCALA_JS);
            Some(format!("org.scala-js:scalajs-compiler_{}:{sjs}", s.full))
        }
        Platform::Native => {
            let explicit =
                v.compiler_plugins.iter().any(|p| p.coord.org == "org.scala-native" && p.coord.name == "nscplugin");
            if explicit {
                return None;
            }
            let sn = v.scala_native.as_deref().unwrap_or(DEFAULT_SCALA_NATIVE);
            Some(format!("org.scala-native:nscplugin_{}:{sn}", s.full))
        }
    }
}

pub(super) fn needs_plugin_resolve(v: &Variant) -> bool {
    !v.compiler_plugins.is_empty() || platform_plugin_intransitive(v).is_some()
}

fn workspace_forced_overrides(ws: &Workspace, v: &Variant) -> Vec<String> {
    ws.config
        .overrides
        .iter()
        .filter_map(|(k, ver)| Coord::parse(k).ok().map(|c| format!("{}:{}:{ver}", c.org, artifact_name(v, &c))))
        .collect()
}

pub(crate) fn plugin_request(ws: &Workspace, v: &Variant, jdk: &str) -> ResolveRequest {
    let mut req = ResolveRequest { jdk_version: Some(jdk.to_string()), ..Default::default() };
    for p in &v.compiler_plugins {
        add_dependency(&mut req, v, p);
    }
    if let Some(platform_plugin) = platform_plugin_intransitive(v) {
        req.intransitive.push(platform_plugin);
    }
    let mut seen = BTreeSet::new();
    for bom in &v.boms {
        if seen.insert(format!("{}:{}", bom.coord.org, artifact_name(v, &bom.coord))) {
            req.boms.push(bom_string(v, bom));
        }
    }
    req.forced = workspace_forced_overrides(ws, v);
    req
}

/// The joint coursier request for one classpath of a variant: its own dependencies in the
/// classpath's scopes plus what its upstream variants contribute (design §5.4).
pub(crate) fn classpath_request(
    ws: &Workspace,
    graph: &Graph,
    v: &Variant,
    kind: ClasspathKind,
    jdk: &str,
) -> ResolveRequest {
    let mut req = ResolveRequest { jdk_version: Some(jdk.to_string()), ..Default::default() };
    for dep in v.dependencies.iter().filter(|d| kind.own_scopes().contains(&d.scope)) {
        add_dependency(&mut req, v, dep);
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
                boms.push(bom_string(owner, bom));
            }
        }
    }
    for up_id in upstreams {
        let up = ws.variant(&up_id).expect("graph ids are variants");
        for dep in up.dependencies.iter().filter(|d| kind.upstream_scopes().contains(&d.scope)) {
            add_dependency(&mut req, up, dep);
        }
    }
    let mut forced = workspace_forced_overrides(ws, v);
    let platform_libs = platform_libraries(v, kind);
    if !platform_libs.is_empty() {
        for lib in platform_libs.iter().rev() {
            req.dependencies.insert(0, lib.clone());
        }
        forced.extend(platform_libs);
    }
    req.boms = boms;
    req.forced = forced;
    req.natives = native_specs(ws, graph, v, kind);
    req
}

/// Mapped modules on the host system's locked classpaths whose native jar for the host isn't
/// there, read from the lock alone: for each variant locked against this table (the header's
/// `nativeMappings` equal to the table's version), each main jar whose mapping (built-in, or
/// the manifest's override) names a classifier for the host.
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
    for (id, vlock) in &lock.variants {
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

/// Notes for re-locked JVM variants that declare a native `classifier:` already covered by a
/// built-in native mapping (design §5.4, issue #63): suggests removing the hand-declared
/// classifier so scpm selects the right native jar per system.
pub(super) fn hand_declared_native_notes(
    ws: &Workspace,
    stale: &[String],
    table: &crate::natives::Table,
) -> Vec<String> {
    let ws_overridden: BTreeSet<&str> =
        ws.config.lock.native_classifiers.iter().flatten().map(|n| n.module.as_str()).collect();
    let mut out = Vec::new();
    for id in stale {
        let Some(v) = ws.variant(id) else { continue };
        if v.platform != Platform::Jvm {
            continue;
        }
        let variant_overridden: BTreeSet<String> = v
            .dependencies
            .iter()
            .filter(|d| d.natives.is_some())
            .map(|d| format!("{}:{}", d.coord.org, artifact_name(v, &d.coord)))
            .collect();
        for dep in &v.dependencies {
            let Some(classifier) = dep.classifier.as_deref() else { continue };
            let module = format!("{}:{}", dep.coord.org, artifact_name(v, &dep.coord));
            if ws_overridden.contains(module.as_str()) || variant_overridden.contains(&module) {
                continue;
            }
            if let Some(mapping) = crate::natives::covered_by(table, &module, &dep.version, classifier) {
                let covered = mapping.iter().map(|(s, c)| format!("{s}: {c}")).collect::<Vec<_>>().join(", ");
                let note = format!(
                    "{id}: `{module}` declares `classifier: {classifier}`, which scpm's built-in native mapping for \
                     `{module}` covers ({covered}); you can remove the hand-declared `classifier` so scpm selects \
                     the native jar per system"
                );
                if !out.contains(&note) {
                    out.push(note);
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

/// Boot closures (compiler, bridge, and for Scala 3.8+, the separate REPL) for a Scala version.
/// The Scala 2 bridge comes from Zinc, so its name carries the Zinc version and a Zinc upgrade
/// re-resolves it.
pub(super) fn boot_roots(full: &str) -> Vec<BootRoot> {
    let binary = crate::coord::scala_binary_version(full);
    let root = |name: String, root: String, transitive: bool| BootRoot { name, roots: vec![root], transitive };
    if binary == "3" {
        let mut roots = vec![
            root(format!("scala-compiler@{full}"), format!("org.scala-lang:scala3-compiler_3:{full}"), true),
            root(bridge_boot(full), format!("org.scala-lang:scala3-sbt-bridge:{full}"), false),
        ];
        if scala3_uses_repl_artifact(full) {
            roots.push(root(repl_boot(full), format!("org.scala-lang:scala3-repl_3:{full}"), true));
        }
        roots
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

fn scalajs_linker_roots(scala_js: &str) -> Vec<String> {
    vec![
        format!("org.scala-js:scalajs-linker_3:{scala_js}"),
        format!("org.scala-js:scalajs-sbt-test-adapter_3:{scala_js}"),
        "org.scala-js:scalajs-env-nodejs_3:1.7.0".to_string(),
    ]
}

fn scalanative_tools_roots(scala_native: &str) -> Vec<String> {
    vec![format!("org.scala-native:tools_3:{scala_native}"), format!("org.scala-native:test-runner_3:{scala_native}")]
}

/// Boot entry name of the Scala.js linker + NodeJSEnv + sbt test adapter closure.
pub fn scalajs_linker_boot(scala_js: &str) -> String {
    helper_boot_name(&format!("scalajs-linker@{scala_js}"), &scalajs_linker_roots(scala_js).join("\n"))
}

/// Boot entry name of the Scala Native build tools + test runner closure.
pub fn scalanative_tools_boot(scala_native: &str) -> String {
    helper_boot_name(&format!("scalanative-tools@{scala_native}"), &scalanative_tools_roots(scala_native).join("\n"))
}

/// Platform linker/test-adapter closures needed by JS and Native variants in the workspace.
pub(super) fn platform_boot_roots(ws: &Workspace) -> Vec<BootRoot> {
    let mut sjs_versions = BTreeSet::new();
    let mut sn_versions = BTreeSet::new();
    for v in ws.variants() {
        if let Some(sjs) = &v.scala_js {
            sjs_versions.insert(sjs.as_str());
        }
        if let Some(sn) = &v.scala_native {
            sn_versions.insert(sn.as_str());
        }
    }
    let mut out = Vec::new();
    for sjs in sjs_versions {
        out.push(BootRoot { name: scalajs_linker_boot(sjs), roots: scalajs_linker_roots(sjs), transitive: true });
    }
    for sn in sn_versions {
        out.push(BootRoot { name: scalanative_tools_boot(sn), roots: scalanative_tools_roots(sn), transitive: true });
    }
    out
}

pub(super) fn tool_roots(ws: &Workspace) -> Vec<BootRoot> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for v in ws.variants() {
        for g in &v.generators {
            if let crate::workspace::GeneratorKind::Tool(tool) = &g.kind
                && seen.insert(tool.boot_name.clone())
            {
                let mut s = format!("{}:{}:{}", tool.coord.org, artifact_name(v, &tool.coord), tool.version);
                for ex in &tool.exclude {
                    s.push_str(&format!(",exclude={}", ex.replacen(':', "%", 1)));
                }
                if let Some(c) = &tool.classifier {
                    s.push_str(&format!(",classifier={c}"));
                }
                out.push(BootRoot { name: tool.boot_name.clone(), roots: vec![s], transitive: tool.transitive });
            }
        }
    }
    out
}

pub(super) fn bom_string(v: &Variant, bom: &Dependency) -> String {
    format!("{}:{}:{}", bom.coord.org, artifact_name(v, &bom.coord), bom.version)
}
