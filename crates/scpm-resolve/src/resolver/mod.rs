//! In-process Maven dependency resolver powered by `rustier` (design §5.2.1).
//!
//! Sealed from every ambient setting by construction: repositories, credentials, proxies,
//! TLS trust, OS/JDK activation, and cache policy are passed explicitly on every request.

mod engine;
mod merge;
mod routing;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rustier::cache::{HostThrottle, SystemClock};
use serde::{Deserialize, Serialize};

use crate::machine::Machine;
use crate::repo::Repo;

/// One resolution request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ResolveRequest {
    /// Dependencies in `org:name:version[,exclude=org%x][,classifier=…][,type=…]` syntax.
    pub dependencies: Vec<String>,
    /// Dependencies fetched without their own dependencies (intransitive).
    pub intransitive: Vec<String>,
    pub boms: Vec<String>,
    /// Forced versions, `org:name:version`.
    pub forced: Vec<String>,
    pub jdk_version: Option<String>,
    /// Native mappings (design §5.4).
    pub natives: Vec<scpm_model::natives::NativeSpec>,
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

/// A resolved artifact, in classpath order.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedArtifact {
    /// `group:artifact:version[:classifier][@type]` (design §5.4).
    pub key: String,
    pub file: PathBuf,
    pub url: String,
}

/// A root dependency string's parts: `(org, name, classifier, type)`.
fn dependency_parts(dep: &str) -> (&str, &str, Option<&str>, Option<&str>) {
    let mut params = dep.split(',');
    let mut coord = params.next().unwrap_or_default().split(':');
    let (org, name) = (coord.next().unwrap_or_default(), coord.next().unwrap_or_default());
    let (mut classifier, mut kind) = (None, None);
    for p in params {
        if let Some(c) = p.strip_prefix("classifier=") {
            classifier = Some(c);
        } else if let Some(t) = p.strip_prefix("type=") {
            kind = Some(t);
        }
    }
    (org, name, classifier, kind)
}

/// Artifact types kept: defaults plus whatever the roots declare, so `sources`/`javadoc`
/// classifiers and types such as `exe` or `aar` are not dropped.
pub(crate) fn artifact_types(req: &ResolveRequest) -> Vec<String> {
    let mut types: Vec<String> = ["jar", "bundle", "test-jar"].map(String::from).to_vec();
    for dep in req.dependencies.iter().chain(&req.intransitive) {
        let (_, _, classifier, kind) = dependency_parts(dep);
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

#[derive(Debug, thiserror::Error)]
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

/// What [`Resolver::sources`] got: sources jars by module, and modules whose request failed for
/// another reason than there being none.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SourcesFetch {
    pub found: BTreeMap<String, PathBuf>,
    pub failed: BTreeMap<String, String>,
}

/// A request's dependency graph on one system: its roots (`org:name`), each module's selected
/// version, and every kept edge with the version it asked for.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct DependencyGraph {
    #[serde(default)]
    pub roots: Vec<String>,
    #[serde(default)]
    pub nodes: Vec<GraphNode>,
    #[serde(default)]
    pub edges: Vec<GraphEdge>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphNode {
    pub module: String,
    pub version: String,
    #[serde(default)]
    pub version_scheme: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct GraphEdge {
    pub from: String,
    pub to: String,
    pub requested: String,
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

impl DependencyGraph {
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
        for e in &self.edges {
            if e.from == from && e.to == to && !e.requested.is_empty() {
                if e.requested == resolved {
                    return None;
                }
                if evicted.is_none() {
                    evicted = Some(e.requested.as_str());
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
        let mut parents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for e in &self.edges {
            let list = parents.entry(e.to.as_str()).or_default();
            if !list.contains(&e.from.as_str()) {
                list.push(e.from.as_str());
            }
        }
        let coord = |m: &str| format!("{m}:{}", version.get(m).copied().unwrap_or("?"));
        let mut out = Chains::default();
        #[allow(clippy::too_many_arguments)]
        fn walk<'a>(
            at: &'a str,
            path: &mut Vec<&'a str>,
            graph: &DependencyGraph,
            parents: &BTreeMap<&'a str, Vec<&'a str>>,
            out: &mut Chains,
            coord: &dyn Fn(&str) -> String,
            budget: &mut usize,
        ) {
            if *budget == 0 {
                out.step_limit_hit = true;
                return;
            }
            *budget -= 1;
            path.push(at);
            let all = parents.get(at).map(Vec::as_slice).unwrap_or_default();
            if graph.roots.iter().any(|r| r == at) || all.is_empty() {
                if out.chains.len() < DependencyGraph::MAX_CHAINS {
                    let chain: Vec<String> = path.iter().rev().map(|m| coord(m)).collect();
                    if !out.chains.contains(&chain) {
                        out.chains.push(chain);
                    }
                } else {
                    out.omitted += 1;
                }
            }
            let mut ups: Vec<&str> = all.iter().copied().filter(|p| !path.contains(p)).collect();
            ups.sort_by_key(|p| !graph.roots.iter().any(|r| r == p));
            for up in ups {
                walk(up, path, graph, parents, out, coord, budget);
                if out.step_limit_hit {
                    break;
                }
            }
            path.pop();
        }
        if version.contains_key(module) {
            let mut budget = Self::MAX_STEPS;
            walk(module, &mut Vec::new(), self, &parents, &mut out, &coord, &mut budget);
        }
        out
    }
}

/// Process-wide in-process `rustier` resolver sharing one async runtime and host throttle.
#[derive(Debug)]
pub struct Resolver {
    runtime: tokio::runtime::Runtime,
    throttle: Arc<HostThrottle>,
}

impl Resolver {
    /// Returns the process-wide resolver instance.
    pub fn shared() -> &'static Self {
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

    /// Resolves every request concurrently, returning each request's resolution together with any
    /// dependency evictions observed.
    pub fn resolve_detailed(
        &self,
        machine: &Machine,
        requests: &[&ResolveRequest],
        systems: &[String],
        jdk: &str,
        repos: &[Repo],
        cache: &Path,
    ) -> Result<Vec<Result<ResolveOutcome, String>>, ResolverError> {
        let spec = engine::CacheSpec {
            cache_dir: cache,
            repositories: repos,
            machine,
            ttl: None,
            refresh: false,
            offline: false,
        };
        let results = self.runtime.block_on(engine::resolve_raw(&spec, &self.throttle, requests, systems, jdk))?;
        Ok(results.into_iter().map(engine::RequestResult::into_resolution).collect())
    }

    /// Resolves every request concurrently.
    pub fn resolve(
        &self,
        machine: &Machine,
        requests: &[&ResolveRequest],
        systems: &[String],
        jdk: &str,
        repos: &[Repo],
        cache: &Path,
    ) -> Result<Vec<Result<Resolution, String>>, ResolverError> {
        let detailed = self.resolve_detailed(machine, requests, systems, jdk, repos, cache)?;
        Ok(detailed.into_iter().map(|r| r.map(|(res, _)| res)).collect())
    }

    /// The versions of `org:name` in the repositories its group may come from, ascending.
    pub fn list_versions(
        &self,
        machine: &Machine,
        module: &str,
        repos: &[Repo],
        cache: &Path,
    ) -> Result<Vec<String>, ResolverError> {
        self.list_versions_with_refresh(machine, module, repos, cache, false)
    }

    /// Like [`Self::list_versions`], optionally forcing a metadata refresh (`refresh: true`).
    pub fn list_versions_with_refresh(
        &self,
        machine: &Machine,
        module: &str,
        repos: &[Repo],
        cache: &Path,
        refresh: bool,
    ) -> Result<Vec<String>, ResolverError> {
        let spec =
            engine::CacheSpec { cache_dir: cache, repositories: repos, machine, ttl: None, refresh, offline: false };
        self.runtime.block_on(engine::list_versions(&spec, &self.throttle, module))
    }

    /// The dependency graph of `req` on one system (design §5.2.1, `graph`): metadata only.
    pub fn graph(
        &self,
        machine: &Machine,
        req: &ResolveRequest,
        system: &str,
        jdk: &str,
        repos: &[Repo],
        cache: &Path,
    ) -> Result<DependencyGraph, ResolverError> {
        let spec = engine::CacheSpec {
            cache_dir: cache,
            repositories: repos,
            machine,
            ttl: None,
            refresh: false,
            offline: false,
        };
        self.runtime.block_on(engine::graph(&spec, &self.throttle, req, system, jdk))
    }

    /// Sources jars of `modules` (`org:name:version`) for `system`: one intransitive request per
    /// module for its `sources` classifier.
    pub fn sources(
        &self,
        machine: &Machine,
        modules: &[String],
        system: &str,
        jdk: &str,
        repos: &[Repo],
        cache: &Path,
    ) -> Result<SourcesFetch, ResolverError> {
        let spec = engine::CacheSpec {
            cache_dir: cache,
            repositories: repos,
            machine,
            ttl: None,
            refresh: false,
            offline: false,
        };
        self.runtime.block_on(engine::sources(&spec, &self.throttle, modules, system, jdk))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use crate::repo;

    use super::*;

    #[test]
    fn why_chains_come_from_the_graph() {
        let node = |m: &str, v: &str| GraphNode { module: m.into(), version: v.into(), version_scheme: None };
        let edge = |f: &str, t: &str, r: &str| GraphEdge { from: f.into(), to: t.into(), requested: r.into() };
        let g = DependencyGraph {
            roots: vec!["g:a".into(), "g:b".into()],
            nodes: vec![node("g:a", "1"), node("g:b", "1"), node("g:c", "2"), node("g:d", "3")],
            edges: vec![
                edge("g:a", "g:c", "2"),
                edge("g:b", "g:c", "1"),
                edge("g:b", "g:a", "1"),
                edge("g:c", "g:d", "3"),
                edge("g:d", "g:c", "2"),
            ],
        };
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
        let wide_edges: Vec<GraphEdge> = wide_roots.iter().map(|r| edge(r, "g:leaf", "1")).collect();
        let wide = DependencyGraph { roots: wide_roots, nodes: wide_nodes, edges: wide_edges };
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
        let layered = DependencyGraph { roots: vec!["g:r".into()], nodes, edges };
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
            dependencies: vec![
                "org.slf4j:slf4j-api:2.0.17,classifier=sources".into(),
                "com.google.protobuf:protoc:3.25.1,classifier=linux-x86_64,type=exe".into(),
                "g:bom:1,type=pom".into(),
            ],
            intransitive: vec!["g:a:1,classifier=javadoc".into()],
            ..Default::default()
        };
        assert_eq!(artifact_types(&req), ["jar", "bundle", "test-jar", "src", "exe", "doc"]);
        assert_eq!(dependency_parts("g:a:1,exclude=x%y,classifier=c,type=t"), ("g", "a", Some("c"), Some("t")));
    }
}
