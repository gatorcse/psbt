//! In-process Maven dependency resolver powered by `rustier` (design §5.2.1).
//!
//! Sealed from every ambient setting by construction: repositories, credentials, proxies,
//! TLS trust, OS/JDK activation, and cache policy are passed explicitly on every request.

mod dates;
mod engine;
pub(crate) mod maven;
pub use maven::{MavenParts, parts as maven_parts};
mod merge;
pub(crate) mod replay;
mod routing;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rustier::cache::{HostThrottle, SystemClock};
pub use rustier::lock as evidence;
use serde::{Deserialize, Serialize};

use crate::machine::Machine;
use crate::repo::Repo;

/// A dependency after Scala/platform suffix expansion. Exclusions use Maven module names.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RootDependency {
    pub module: String,
    /// Empty for an explicit request for a BOM-managed version.
    pub version: String,
    pub transitive: bool,
    pub classifier: Option<String>,
    pub artifact_type: Option<String>,
    pub exclusions: Vec<String>,
}

impl RootDependency {
    pub fn new(module: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            module: module.into(),
            version: version.into(),
            transitive: true,
            classifier: None,
            artifact_type: None,
            exclusions: Vec::new(),
        }
    }
}

impl ResolveRequest {
    /// Parse plain helper coordinates only at the boot and debugger input boundary.
    pub fn helpers(coordinates: &[String], transitive: bool) -> Result<Self, ResolverError> {
        let mut request = Self::default();
        for coordinate in coordinates {
            let (org, name, version) =
                engine::coordinate_parts(coordinate).map_err(|e| ResolverError::Setup(e.message))?;
            request.roots.push(RootDependency { transitive, ..RootDependency::new(format!("{org}:{name}"), version) });
        }
        Ok(request)
    }
}

/// One resolution request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ResolveRequest {
    pub roots: Vec<RootDependency>,
    pub boms: Vec<String>,
    /// Forced versions, `org:name:version`.
    pub forced: Vec<String>,
    pub jdk_version: Option<String>,
    /// Native mappings (design §5.4).
    pub natives: Vec<scpk_model::natives::NativeSpec>,
}

/// One request's result for every system of the lock (design §5.2.1): a single merged list
/// whose entries name the systems they are on when not on every one, or, when the per-system
/// orders can't be merged, a list per system.
#[derive(Debug, Clone, PartialEq)]
pub enum Resolution {
    Merged(Vec<(ResolvedArtifact, Option<Vec<String>>)>),
    BySystem(BTreeMap<String, Vec<ResolvedArtifact>>),
}

impl Resolution {
    /// Every resolved file, on any system.
    pub fn artifacts(&self) -> Vec<&ResolvedArtifact> {
        match self {
            Resolution::Merged(list) => list.iter().map(|(a, _)| a).collect(),
            Resolution::BySystem(m) => m.values().flatten().collect(),
        }
    }
}

pub type ResolveOutcome = (Resolution, Vec<EvictionInfo>);

/// One request's usual classpath and evictions plus evidence captured before merging systems.
/// Publication positions include optional omissions and duplicates. They are not indexes
/// into the merged classpath. Node and selection IDs are local to each system's graph.
#[derive(Debug, PartialEq)]
pub struct CapturedResolution {
    pub resolution: Resolution,
    pub evictions: Vec<EvictionInfo>,
    pub evidence: BTreeMap<String, evidence::LockedFetch>,
}

/// A resolved artifact, in classpath order.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedArtifact {
    /// `group:artifact:version[:classifier][@type]` (design §5.4).
    pub key: String,
    pub file: PathBuf,
    pub url: String,
}

/// Artifact types kept: defaults plus whatever the roots declare, so `sources`/`javadoc`
/// classifiers and types such as `exe` or `aar` are not dropped.
pub(crate) fn artifact_types(req: &ResolveRequest) -> Vec<String> {
    let mut types: Vec<String> = ["jar", "bundle", "test-jar"].map(String::from).to_vec();
    for dep in &req.roots {
        let (classifier, kind) = (dep.classifier.as_deref(), dep.artifact_type.as_deref());
        let implied = match classifier {
            Some("sources") => Some("src"),
            Some("javadoc") => Some("doc"),
            _ => None,
        };
        for t in [kind, implied].into_iter().flatten() {
            if t != "pom" && !types.iter().any(|x| x == t) {
                types.push(t.to_string());
            }
        }
    }
    types
}

#[derive(Clone, Debug, thiserror::Error)]
pub enum ResolverError {
    #[error("{0}")]
    Setup(String),
    #[error("{0}")]
    Failed(String),
}

/// An eviction reported by the resolver, including `info.versionScheme`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EvictionInfo {
    pub module: String,
    #[serde(default)]
    pub from: Option<String>,
    pub requested: String,
    pub selected: String,
    #[serde(default)]
    pub version_scheme: Option<String>,
    #[serde(default = "default_true")]
    pub compatible: bool,
    #[serde(default)]
    pub forced: bool,
}

fn default_true() -> bool {
    true
}

/// What [`ResolverContext::sources`] got: sources jars by module, and modules whose request failed for
/// another reason than there being none.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SourcesFetch {
    pub found: BTreeMap<String, PathBuf>,
    pub failed: BTreeMap<String, String>,
}

/// Selected versions are per module. Explanations must also distinguish the
/// paths on which that module has different exclusions or transitivity.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DependencyGraph {
    pub nodes: Vec<GraphNode>,
    contexts: Vec<PathNode>,
    managed: Vec<ManagedRequest>,
}

#[derive(Debug, Clone, PartialEq)]
struct ManagedRequest {
    module: String,
    classifier: String,
    kind: String,
    version: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct PathNode {
    module: String,
    root: bool,
    // Index into this graph's contexts and the version requested on this edge.
    parents: Vec<(usize, String)>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphNode {
    pub module: String,
    pub version: String,
    #[serde(default)]
    pub version_scheme: Option<String>,
}

/// The result of walking chains to a module in [`DependencyGraph::chains_to`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Chains {
    /// Up to [`DependencyGraph::MAX_CHAINS`] chains from a root (or parentless module) to the
    /// target, as `org:name:version` at the selected versions, root first.
    pub chains: Vec<Vec<String>>,
    /// Number of additional chains found beyond [`DependencyGraph::MAX_CHAINS`] before the walk
    /// finished (or hit [`DependencyGraph::MAX_STEPS`]).
    pub omitted: usize,
    /// True when the walk stopped because [`DependencyGraph::MAX_STEPS`] was exhausted, so
    /// additional uncounted chains may exist.
    pub step_limit_hit: bool,
}

pub(crate) fn matches_system(system: &str, env: &evidence::Environment) -> bool {
    engine::os_info(system).is_ok_and(|os| os == env.os)
}

impl DependencyGraph {
    /// Restore occurrence-specific parents in the same shape as a live graph query.
    pub(crate) fn from_locked(graph: &evidence::LockedResolution) -> Self {
        let nodes: Vec<_> = graph
            .selections()
            .iter()
            .map(|s| GraphNode {
                module: format!("{}:{}", s.module.organization, s.module.name),
                version: s.version.clone(),
                version_scheme: s.version_scheme.clone(),
            })
            .collect();
        let mut contexts: Vec<_> = graph
            .nodes()
            .iter()
            .map(|n| PathNode { module: nodes[n.selection.0].module.clone(), ..Default::default() })
            .collect();
        let mut managed = Vec::new();
        for edge in graph.roots() {
            let context = &mut contexts[edge.target.0];
            context.root = true;
            if edge.declared_version.is_empty() && edge.management.is_some() {
                let spec = &graph.nodes()[edge.target.0].publication;
                managed.push(ManagedRequest {
                    module: context.module.clone(),
                    classifier: spec.classifier.clone(),
                    kind: if spec.ty.is_empty() { "jar".into() } else { spec.ty.clone() },
                    version: edge.requested_version.clone(),
                });
            }
        }
        for (parent, node) in graph.nodes().iter().enumerate() {
            for edge in &node.children {
                let entry = (parent, edge.requested_version.clone());
                let parents = &mut contexts[edge.target.0].parents;
                if !parents.contains(&entry) {
                    parents.push(entry);
                }
            }
        }
        Self::ordered(nodes, contexts, managed)
    }

    fn ordered(nodes: Vec<GraphNode>, mut contexts: Vec<PathNode>, managed: Vec<ManagedRequest>) -> Self {
        let roots: Vec<_> = contexts.iter().map(|n| n.root).collect();
        for node in &mut contexts {
            node.parents.sort_by_key(|(id, _)| !roots[*id]);
        }
        Self { nodes, contexts, managed }
    }

    /// The direct request after BOM management, before reconciliation and overrides.
    pub fn requested_version<'a>(&'a self, module: &str, dep: &'a scpk_model::workspace::Dependency) -> &'a str {
        if !dep.is_bom_managed() {
            return &dep.version;
        }
        self.managed
            .iter()
            .find(|request| {
                request.module == module
                    && request.classifier == dep.classifier.as_deref().unwrap_or_default()
                    && request.kind == dep.kind.as_deref().unwrap_or("jar")
            })
            .map_or("", |request| request.version.as_str())
    }

    /// The most chains [`Self::chains_to`] returns: a module many paths reach is explained by
    /// the first of them.
    pub const MAX_CHAINS: usize = 50;

    /// The most modules [`Self::chains_to`] visits for one module, whatever it found by then.
    pub const MAX_STEPS: usize = 100_000;

    /// Returns `(requested, resolved)` if `from` asked for a different version of `to` than the
    /// resolved graph selected.
    pub fn eviction(&self, from: &str, to: &str) -> Option<(&str, &str)> {
        let resolved = self.nodes.iter().find(|n| n.module == to)?.version.as_str();
        let mut evicted: Option<&str> = None;
        for node in self.contexts.iter().filter(|node| node.module == to) {
            for (parent, requested) in &node.parents {
                if self.contexts[*parent].module == from && !requested.is_empty() {
                    if requested == resolved {
                        return None;
                    }
                    evicted.get_or_insert(requested);
                }
            }
        }
        evicted.map(|req| (req, resolved))
    }

    /// Every chain from a root (or a module nothing depends on) down to `module` (`org:name`),
    /// as `org:name:version` at the selected versions, root first. Cycles are cut; at most
    /// [`Self::MAX_CHAINS`] chains are kept, and any additional chains found within
    /// [`Self::MAX_STEPS`] are counted in [`Chains::omitted`].
    pub fn chains_to(&self, module: &str) -> Chains {
        let version: BTreeMap<&str, &str> =
            self.nodes.iter().map(|n| (n.module.as_str(), n.version.as_str())).collect();
        let coord = |m: &str| format!("{m}:{}", version.get(m).copied().unwrap_or("?"));
        let mut out = Chains::default();
        #[allow(clippy::too_many_arguments)]
        fn walk<'a>(
            at: usize,
            suffix: usize,
            chains: &mut BTreeMap<(usize, &'a str), (usize, bool)>,
            path: &mut Vec<&'a str>,
            graph: &'a DependencyGraph,
            out: &mut Chains,
            coord: &dyn Fn(&str) -> String,
            budget: &mut usize,
        ) {
            if *budget == 0 {
                out.step_limit_hit = true;
                return;
            }
            *budget -= 1;
            let node = &graph.contexts[at];
            path.push(&node.module);
            // Intern each visible suffix once, even across different exclusion
            // contexts. Count each chain once beyond the display cap as well.
            let next_id = chains.len() + 1;
            let (id, counted) = chains.entry((suffix, &node.module)).or_insert((next_id, false));
            let id = *id;
            if (node.root || node.parents.is_empty()) && !*counted {
                *counted = true;
                if out.chains.len() < DependencyGraph::MAX_CHAINS {
                    out.chains.push(path.iter().rev().map(|m| coord(m)).collect());
                } else {
                    out.omitted += 1;
                }
            }
            for &(up, _) in &node.parents {
                if path.contains(&graph.contexts[up].module.as_str()) {
                    continue;
                }
                walk(up, id, chains, path, graph, out, coord, budget);
                if out.step_limit_hit {
                    break;
                }
            }
            path.pop();
        }
        if version.contains_key(module) {
            let mut budget = Self::MAX_STEPS;
            let mut chains = BTreeMap::new();
            for (id, node) in self.contexts.iter().enumerate() {
                if node.module == module {
                    walk(id, 0, &mut chains, &mut Vec::new(), self, &mut out, &coord, &mut budget);
                    if out.step_limit_hit {
                        break;
                    }
                }
            }
        }
        out
    }
}

/// Process-wide in-process `rustier` resolver sharing one async runtime and host throttle.
#[derive(Debug)]
struct Resolver {
    runtime: tokio::runtime::Runtime,
    throttle: Arc<HostThrottle>,
}

impl Resolver {
    /// Returns the process-wide resolver instance.
    fn shared() -> &'static Self {
        static SHARED: OnceLock<Resolver> = OnceLock::new();
        SHARED.get_or_init(|| {
            let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
            let throttle = Arc::new(HostThrottle::new(
                Duration::from_secs(1),
                Some(Duration::from_secs(60)),
                2.0,
                Some(Duration::from_secs(30)),
                Arc::new(SystemClock),
            ));
            Self { runtime, throttle }
        })
    }
}

/// Keep the first eligible repository listing each exact spelling. A
/// missing POM at that source must not borrow another repository's date.
pub struct VersionListing {
    module: String,
    pub versions: Vec<String>,
    sources: std::collections::HashMap<String, rustier::routing::SourceId>,
}

/// Reuse one connection pool for the entire command. Version discovery
/// refreshes metadata but POM dates can use the normal cache TTL.
pub struct PomDates<'a> {
    ctx: ResolverContext<'a>,
    resolver: std::cell::OnceCell<Result<dates::DateResolver, ResolverError>>,
}

impl<'a> PomDates<'a> {
    pub fn new(ctx: ResolverContext<'a>) -> Self {
        Self { ctx, resolver: std::cell::OnceCell::new() }
    }

    /// Probe one candidate across its consumers, preserving caller order.
    pub fn lookup(
        &self,
        listings: &[&VersionListing],
        version: &str,
    ) -> Result<Vec<Option<std::time::SystemTime>>, ResolverError> {
        use futures_util::{StreamExt, TryStreamExt, stream};
        if listings.is_empty() {
            return Ok(Vec::new());
        }
        let shared = Resolver::shared();
        let resolver = self
            .resolver
            .get_or_init(|| {
                let spec = self.ctx.spec(false);
                let normal = engine::resolver_for(&spec, &shared.throttle)?;
                dates::DateResolver::new(normal, &spec, &shared.throttle)
            })
            .as_ref()
            .map_err(Clone::clone)?;
        shared.runtime.block_on(
            stream::iter(listings)
                .map(|listing| async move {
                    let source = listing
                        .sources
                        .get(version)
                        .ok_or_else(|| ResolverError::Failed(format!("{}:{version} was not listed", listing.module)))?;
                    engine::pom_date(resolver, &listing.module, version, source.clone()).await
                })
                .buffered(8)
                .try_collect(),
        )
    }
}

/// Inputs shared by operations on one ordered repository set. The runtime and
/// host throttle remain process-wide. Refresh is specific to a version query.
#[derive(Clone, Copy)]
pub struct ResolverContext<'a> {
    pub machine: &'a Machine,
    pub repos: &'a [Repo],
    pub cache: &'a Path,
}

impl<'a> ResolverContext<'a> {
    pub fn new(machine: &'a Machine, repos: &'a [Repo], cache: &'a Path) -> Self {
        Self { machine, repos, cache }
    }

    fn spec(&self, refresh: bool) -> engine::CacheSpec<'a> {
        engine::CacheSpec {
            cache_dir: self.cache,
            repositories: self.repos,
            machine: self.machine,
            ttl: None,
            refresh,
            offline: false,
        }
    }

    /// Resolves every request concurrently, returning each request's resolution together with any
    /// dependency evictions observed.
    pub fn resolve_detailed(
        &self,
        requests: &[&ResolveRequest],
        systems: &[String],
        jdk: &str,
    ) -> Result<Vec<Result<ResolveOutcome, String>>, ResolverError> {
        let results = self.resolve_batch(requests, systems, jdk, false, None)?;
        Ok(results.into_iter().map(|r| r.map(|c| (c.resolution, c.evictions))).collect())
    }

    /// Like [`Self::resolve_detailed`], but capture each system's graph and ordered publication
    /// outcomes from the very same fetch. A capture failure fails that request as a whole.
    /// No additional resolution, digest verification or lockfile write is performed.
    pub fn resolve_with_evidence(
        &self,
        requests: &[&ResolveRequest],
        systems: &[String],
        jdk: &str,
    ) -> Result<Vec<Result<CapturedResolution, String>>, ResolverError> {
        self.resolve_batch(requests, systems, jdk, true, None)
    }

    pub(crate) fn resolve_batch(
        &self,
        requests: &[&ResolveRequest],
        systems: &[String],
        jdk: &str,
        capture: bool,
        age: Option<scpk_model::release_age::ReleaseAge>,
    ) -> Result<Vec<Result<CapturedResolution, String>>, ResolverError> {
        let shared = Resolver::shared();
        let results = shared.runtime.block_on(engine::resolve_raw(
            &self.spec(false),
            &shared.throttle,
            requests,
            systems,
            jdk,
            if capture { engine::Capture::Fetch } else { engine::Capture::Skip },
            age,
        ))?;
        Ok(results
            .into_iter()
            .map(|r| r.map_err(|e| e.describe()).and_then(engine::RequestResult::into_resolution))
            .collect())
    }

    /// Resolves every request concurrently.
    pub fn resolve(
        &self,
        requests: &[&ResolveRequest],
        systems: &[String],
        jdk: &str,
    ) -> Result<Vec<Result<Resolution, String>>, ResolverError> {
        let detailed = self.resolve_detailed(requests, systems, jdk)?;
        Ok(detailed.into_iter().map(|r| r.map(|(res, _)| res)).collect())
    }

    /// The versions of `org:name` in the repositories its group may come from, ascending.
    pub fn list_versions(&self, module: &str) -> Result<Vec<String>, ResolverError> {
        self.list_versions_with_refresh(module, false)
    }

    /// Like [`Self::list_versions`], optionally forcing a metadata refresh (`refresh: true`).
    pub fn list_versions_with_refresh(&self, module: &str, refresh: bool) -> Result<Vec<String>, ResolverError> {
        Ok(self.version_listing(module, refresh)?.versions)
    }

    pub fn version_listing(&self, module: &str, refresh: bool) -> Result<VersionListing, ResolverError> {
        let shared = Resolver::shared();
        shared.runtime.block_on(engine::list_versions(&self.spec(refresh), &shared.throttle, module))
    }

    /// The dependency graph of one request on one system, using metadata only.
    pub fn graph(&self, req: &ResolveRequest, system: &str, jdk: &str) -> Result<DependencyGraph, ResolverError> {
        let shared = Resolver::shared();
        shared.runtime.block_on(engine::graph(&self.spec(false), &shared.throttle, req, system, jdk))
    }

    /// Sources jars of `modules` (`org:name:version`) for `system`: one intransitive request per
    /// module for its `sources` classifier.
    pub fn sources(&self, modules: &[String], system: &str, jdk: &str) -> Result<SourcesFetch, ResolverError> {
        let shared = Resolver::shared();
        shared.runtime.block_on(engine::sources(&self.spec(false), &shared.throttle, modules, system, jdk))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use crate::repo;

    use super::*;

    #[test]
    fn request_identity_keeps_root_order_and_publication_details() {
        let root = RootDependency {
            exclusions: vec!["g:excluded".into(), "x:other".into()],
            artifact_type: Some("zip".into()),
            classifier: Some("docs".into()),
            ..RootDependency::new("g:lib_3", "1")
        };
        let req = ResolveRequest { roots: vec![root, RootDependency::new("g:b", "2")], ..Default::default() };
        let mut distinct = std::collections::HashSet::from([req.clone()]);
        assert!(!distinct.insert(req.clone()));
        for change in [
            (|r: &mut ResolveRequest| r.roots.reverse()) as fn(&mut ResolveRequest),
            |r| r.roots[0].exclusions.truncate(1),
            |r| r.roots[0].classifier = None,
            |r| r.roots[0].artifact_type = None,
            |r| r.roots[0].transitive = false,
        ] {
            let mut changed = req.clone();
            change(&mut changed);
            assert!(distinct.insert(changed));
        }
    }

    #[test]
    fn why_chains_come_from_the_graph() {
        let node = |m: &str, v: &str| GraphNode { module: m.into(), version: v.into(), version_scheme: None };
        fn graph(roots: Vec<String>, nodes: Vec<GraphNode>, edges: Vec<(String, String, String)>) -> DependencyGraph {
            let mut contexts: Vec<_> = nodes
                .iter()
                .map(|n| PathNode { module: n.module.clone(), root: roots.contains(&n.module), parents: Vec::new() })
                .collect();
            let id = |name: &str| nodes.iter().position(|n| n.module == name).unwrap();
            for (from, to, requested) in edges {
                contexts[id(&to)].parents.push((id(&from), requested));
            }
            DependencyGraph { nodes, contexts, ..Default::default() }
        }
        let edge = |f: &str, t: &str, r: &str| (f.to_string(), t.to_string(), r.to_string());
        let g = graph(
            vec!["g:a".into(), "g:b".into()],
            vec![node("g:a", "1"), node("g:b", "1"), node("g:c", "2"), node("g:d", "3")],
            vec![
                edge("g:a", "g:c", "2"),
                edge("g:b", "g:c", "1"),
                edge("g:b", "g:a", "1"),
                edge("g:c", "g:d", "3"),
                edge("g:d", "g:c", "2"),
            ],
        );
        assert_eq!(
            g.chains_to("g:d"),
            Chains {
                chains: vec![
                    vec!["g:a:1".into(), "g:c:2".into(), "g:d:3".into()],
                    vec!["g:b:1".into(), "g:a:1".into(), "g:c:2".into(), "g:d:3".into()],
                    vec!["g:b:1".into(), "g:c:2".into(), "g:d:3".into()],
                ],
                omitted: 0,
                step_limit_hit: false,
            }
        );
        assert_eq!(g.eviction("g:b", "g:c"), Some(("1", "2")));
        assert_eq!(g.eviction("g:a", "g:c"), None);
        assert_eq!(
            g.chains_to("g:c").chains,
            vec![vec!["g:a:1", "g:c:2"], vec!["g:b:1", "g:a:1", "g:c:2"], vec!["g:b:1", "g:c:2"]]
        );
        let wide_roots: Vec<String> = (0..65).map(|i| format!("g:r{i:02}")).collect();
        let mut wide_nodes: Vec<GraphNode> = wide_roots.iter().map(|r| node(r, "1")).collect();
        wide_nodes.push(node("g:leaf", "1"));
        let wide_edges: Vec<_> = wide_roots.iter().map(|r| edge(r, "g:leaf", "1")).collect();
        let mut wide = graph(wide_roots, wide_nodes, wide_edges);
        // The same visible chains can arise from another effective request.
        wide.contexts.push(wide.contexts.last().unwrap().clone());
        let wide_res = wide.chains_to("g:leaf");
        assert_eq!(wide_res.chains.len(), DependencyGraph::MAX_CHAINS);
        assert_eq!(wide_res.omitted, 15);
        assert!(!wide_res.step_limit_hit);

        let mut nodes = vec![node("g:r", "1"), node("g:t", "1")];
        let mut edges = vec![edge("g:r", "g:t", "1")];
        let mut previous = vec!["g:t".to_string()];
        for layer in 0..30 {
            let here = vec![format!("g:l{layer}a"), format!("g:l{layer}b")];
            for n in &here {
                nodes.push(node(n, "1"));
                for p in &previous {
                    edges.push(edge(p, n, "1"));
                }
            }
            previous = here;
        }
        for p in &previous {
            edges.push(edge(p, "g:t", "1"));
        }
        let layered = graph(vec!["g:r".into()], nodes, edges);
        let started = std::time::Instant::now();
        let layered_res = layered.chains_to("g:t");
        assert_eq!(layered_res.chains, vec![vec!["g:r:1", "g:t:1"]]);
        assert!(layered_res.step_limit_hit, "step budget should be reported: {layered_res:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(10), "{:?}", started.elapsed());
        assert_eq!(g.chains_to("g:b").chains, vec![vec!["g:b:1"]]);
        assert!(g.chains_to("g:missing").chains.is_empty());
    }

    #[test]
    fn the_shared_no_proxy_fixture() {
        let fixture: Value = serde_json::from_str(include_str!("fixtures/no-proxy.json")).unwrap();
        for case in fixture["cases"].as_array().unwrap() {
            let p = crate::machine::ProxySettings {
                https: None,
                http: None,
                no_proxy: case["noProxy"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().into()).collect(),
                ignored_no_proxy: Vec::new(),
                errors: BTreeMap::new(),
                source: "test".into(),
            };
            for (host, direct) in case["expect"].as_object().unwrap() {
                assert_eq!(p.bypasses(host), direct.as_bool().unwrap(), "{host}");
            }
        }
    }

    #[test]
    fn the_shared_groups_fixture() {
        let fixture: Value = serde_json::from_str(include_str!("fixtures/groups.json")).unwrap();
        for case in fixture["cases"].as_array().unwrap() {
            let repos: Vec<Repo> = case["repositories"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| Repo {
                    id: r["id"].as_str().unwrap().into(),
                    url: format!("https://{}.example/", r["id"].as_str().unwrap()),
                    exclusive_groups: r["exclusiveGroups"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|g| g.as_str().unwrap().into())
                        .collect(),
                    also_serves: r["alsoServes"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|g| g.as_str().unwrap().into())
                        .collect(),
                    ..Default::default()
                })
                .collect();
            for (group, ids) in case["expect"].as_object().unwrap() {
                let got: Vec<&str> = repo::allowed_repos(&repos, group).iter().map(|r| r.id.as_str()).collect();
                let want: Vec<&str> = ids.as_array().unwrap().iter().map(|i| i.as_str().unwrap()).collect();
                assert_eq!(got, want, "{group}");
            }
        }
    }

    #[test]
    fn artifact_types_follow_the_roots() {
        let req = ResolveRequest {
            roots: vec![
                RootDependency {
                    classifier: Some("sources".into()),
                    ..RootDependency::new("org.slf4j:slf4j-api", "2.0.17")
                },
                RootDependency {
                    classifier: Some("linux-x86_64".into()),
                    artifact_type: Some("exe".into()),
                    ..RootDependency::new("com.google.protobuf:protoc", "3.25.1")
                },
                RootDependency { artifact_type: Some("pom".into()), ..RootDependency::new("g:bom", "1") },
                RootDependency {
                    transitive: false,
                    classifier: Some("javadoc".into()),
                    ..RootDependency::new("g:a", "1")
                },
            ],
            ..Default::default()
        };
        assert_eq!(artifact_types(&req), ["jar", "bundle", "test-jar", "src", "exe", "doc"]);
    }
}
