//! `scpk why`: explain how an artifact ends up on a variant's classpath.
//!
//! Version 2 carries the exact graph of the locked test runtime classpath.
//! Legacy locks use the equivalent resolver query against Maven metadata.

use std::collections::BTreeSet;

use indexmap::IndexSet;
use serde::Serialize;

use crate::InstallError;
use scpk_fs::cache;
use scpk_model::graph::Graph;
use scpk_model::lockfile::{ClasspathEntry, ClasspathKind, ProjectedLock};
use scpk_model::workspace::{Dependency, Variant, VersionSource, Workspace};
use scpk_resolve::install::{classpath_request, collapsed_upstream_variants};
use scpk_resolve::resolver::DependencyGraph;

/// An edge along a [`WhyPath`] whose requested version differed from the resolved version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Eviction {
    /// The module (`org:name`) or workspace variant (`name@platform`) whose dependency edge asked
    /// for a different version.
    pub from: String,
    /// The evicted module (`org:name`).
    pub to: String,
    /// The version `from` requested.
    pub requested: String,
    /// The version selected in the resolved graph.
    pub resolved: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RootRequest {
    pub declared_by: String,
    pub scope: String,
    /// Version before reconciliation, when available from the resolver.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub requested: String,
    pub source: Vec<VersionSource>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WhyPath {
    pub variant: String,
    /// The workspace variant whose direct dependency starts the chain (itself or upstream).
    pub declared_by: String,
    /// Coordinates from the direct dependency to the match, as the resolver reports them.
    pub chain: Vec<String>,
    /// When a bundle participates, include every direct request, even if versions agree.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub root_requests: Vec<RootRequest>,
    /// Edges in `chain` whose requested version differed from the resolved version.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub evictions: Vec<Eviction>,
}

/// A variant whose classpath holds a matching artifact that the resolver found no chain to.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Unexplained {
    pub variant: String,
    pub artifacts: Vec<String>,
}

/// Chains omitted because a module exceeded [`scpk_resolve::resolver::DependencyGraph::MAX_CHAINS`] or
/// [`scpk_resolve::resolver::DependencyGraph::MAX_STEPS`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Truncated {
    pub variant: String,
    pub module: String,
    pub omitted: usize,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub step_limit_hit: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct WhyReport {
    pub paths: Vec<WhyPath>,
    pub unexplained: Vec<Unexplained>,
    /// Modules whose chains were truncated by the chain or step limit.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub truncated: Vec<Truncated>,
    /// Settings of other tools that touch the repositories and that scpk ignored (design §5.9).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
    /// Problems with the machine settings (design §5.9), e.g. a user config others can read.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Formats one [`WhyPath`] for human-readable output, annotating evicted edges with
/// `(requested <req>, got <got>)`.
pub fn format_path(p: &WhyPath) -> String {
    let via = if p.declared_by == p.variant { String::new() } else { format!(" (via {})", p.declared_by) };
    let mut parts = Vec::with_capacity(p.chain.len());
    for (i, coord) in p.chain.iter().enumerate() {
        if i == 0 {
            let root_mod = module_of(coord);
            let root_evs: Vec<&Eviction> =
                p.evictions.iter().filter(|e| e.to == root_mod && !e.from.contains(':')).collect();
            if root_evs.is_empty() {
                parts.push(coord.clone());
            } else {
                let notes: Vec<String> = root_evs
                    .iter()
                    .map(|ev| {
                        if ev.from == p.declared_by {
                            format!("requested {}, got {}", ev.requested, ev.resolved)
                        } else {
                            format!("{} requested {}, got {}", ev.from, ev.requested, ev.resolved)
                        }
                    })
                    .collect();
                parts.push(format!("{coord} ({})", notes.join("; ")));
            }
        } else if let Some(ev) =
            p.evictions.iter().find(|e| e.from == module_of(&p.chain[i - 1]) && e.to == module_of(coord))
        {
            parts.push(format!("{coord} (requested {}, got {})", ev.requested, ev.resolved));
        } else {
            parts.push(coord.clone());
        }
    }
    let mut text = format!("{}{via}: {}", p.variant, parts.join(" → "));
    for r in &p.root_requests {
        let bundle = match r.source.first() {
            Some(VersionSource::Bundle { name, .. }) => format!(" via bundle {name}"),
            _ => String::new(),
        };
        let owner = match r.source.last() {
            Some(VersionSource::Catalog { name, .. }) => format!(" from catalog {name}"),
            Some(VersionSource::Bom { .. }) if !r.requested.is_empty() => " from BOM".into(),
            _ => String::new(),
        };
        let version = if r.requested.is_empty() { "a BOM-managed version" } else { &r.requested };
        text.push_str(&format!("\n  {} {}{bundle} requested {version}{owner}", r.declared_by, r.scope));
    }
    text
}

/// Formats one [`Truncated`] entry for human-readable output.
pub fn format_truncated(t: &Truncated) -> String {
    let plural = if t.omitted == 1 { "chain" } else { "chains" };
    if t.omitted > 0 && t.step_limit_hit {
        format!(
            "{}: at least {} more {plural} to {} omitted (reached {} chains / {} steps limit)",
            t.variant,
            t.omitted,
            t.module,
            scpk_resolve::resolver::DependencyGraph::MAX_CHAINS,
            scpk_resolve::resolver::DependencyGraph::MAX_STEPS
        )
    } else if t.omitted > 0 {
        format!(
            "{}: {} more {plural} to {} omitted (showing first {})",
            t.variant,
            t.omitted,
            t.module,
            scpk_resolve::resolver::DependencyGraph::MAX_CHAINS
        )
    } else {
        format!(
            "{}: search stopped after {} steps for {} (additional chains may have been omitted)",
            t.variant,
            scpk_resolve::resolver::DependencyGraph::MAX_STEPS,
            t.module
        )
    }
}

/// Does `key` (`g:a:v[...]`) match `pattern` (`org:name`, `org::name`, or an artifact name)?
fn matches(key: &str, pattern: &str) -> bool {
    let mut parts = key.split(':');
    let (Some(group), Some(artifact)) = (parts.next(), parts.next()) else { return false };
    let name_matches = |name: &str| artifact == name || artifact.starts_with(&format!("{name}_"));
    match pattern.split_once(':') {
        Some((org, name)) => group == org && name_matches(name.trim_start_matches(':')),
        None => name_matches(pattern),
    }
}

fn artifact_name(variant: &Variant, dep: &Dependency) -> String {
    match &variant.scala {
        Some(s) => dep.coord.artifact_name(&s.full, variant.platform),
        None => dep.coord.name.clone(),
    }
}

/// Explains `pattern` on `selected` variants' test runtime classpaths in `lock`, which is
/// `system`'s projection.
pub(super) fn why(
    ws: &Workspace,
    graph: &Graph,
    lock: &ProjectedLock,
    graphs: Option<&scpk_resolve::lock_graph::Index>,
    pattern: &str,
    selected: &[String],
    prior_notice: bool,
) -> Result<WhyReport, InstallError> {
    let system = lock.system();
    let mut report = WhyReport::default();
    let mut legacy = None;
    for id in selected {
        let (Some(variant), Some(vlock)) = (ws.variant(id), lock.variant(id)) else { continue };
        let found: Vec<&str> = ClasspathKind::TestRuntime
            .entries(vlock)
            .iter()
            .filter_map(|e| match e {
                ClasspathEntry::Artifact(k) if matches(k, pattern) => Some(k.as_str()),
                _ => None,
            })
            .collect();
        if found.is_empty() {
            continue;
        }

        let modules: BTreeSet<String> =
            found.iter().map(|k| k.split(':').take(2).collect::<Vec<_>>().join(":")).collect();
        let mut owners: Vec<(String, bool)> = vec![(id.clone(), true)];
        owners.extend(collapsed_upstream_variants(graph, id, ClasspathKind::TestRuntime));
        let mut unexplained: Vec<String> = Vec::new();
        let dependency_graph = if let Some(index) = graphs {
            index.test_runtime(id, system).map_err(scpk_resolve::install::InstallError::from)?
        } else {
            let req = classpath_request(ws, graph, variant, ClasspathKind::TestRuntime, lock.jdk());
            if legacy.is_none() {
                let (repos, machine) = scpk_resolve::install::repositories(ws)?;
                report.warnings.extend(machine.warnings.iter().cloned());
                legacy = Some((repos, machine, cache::cache_dir()));
            }
            let (repos, machine, cache) = legacy.as_ref().expect("initialized above");
            let resolver = scpk_resolve::resolver::ResolverContext::new(machine, repos, cache);
            resolver.graph(&req, system, lock.jdk()).map_err(|e| {
                if prior_notice { e.into() } else { scpk_resolve::install::with_notice(e.into(), repos, true) }
            })?
        };
        for module in &modules {
            let result = dependency_graph.chains_to(module);
            if result.chains.is_empty() {
                unexplained.extend(found.iter().filter(|k| module_of(k) == *module).map(|k| k.to_string()));
            }
            for chain in result.chains {
                let root_mod = module_of(&chain[0]);
                let roots = root_requests(ws, id, &owners, &root_mod, &dependency_graph);
                let declared_by = roots.first().map_or(id, |r| &r.declared_by).clone();
                let mut evictions: Vec<Eviction> = Vec::new();
                if let Some(resolved) = version_of(&chain[0]) {
                    let mut seen = IndexSet::new();
                    for r in &roots {
                        if r.requested.is_empty()
                            || r.requested == resolved
                            || !seen.insert((&r.declared_by, &r.requested))
                        {
                            continue;
                        }
                        evictions.push(Eviction {
                            from: r.declared_by.clone(),
                            to: root_mod.clone(),
                            requested: r.requested.clone(),
                            resolved: resolved.to_string(),
                        });
                    }
                }
                let root_requests =
                    if roots.iter().any(|r| matches!(r.source.first(), Some(VersionSource::Bundle { .. }))) {
                        roots
                    } else {
                        Vec::new()
                    };
                evictions.extend(chain.windows(2).filter_map(|w| {
                    let from = module_of(&w[0]);
                    let to = module_of(&w[1]);
                    dependency_graph.eviction(&from, &to).map(|(requested, resolved)| Eviction {
                        from,
                        to,
                        requested: requested.to_string(),
                        resolved: resolved.to_string(),
                    })
                }));
                let path = WhyPath { variant: id.clone(), declared_by, chain, root_requests, evictions };
                if !report.paths.contains(&path) {
                    report.paths.push(path);
                }
            }
            if result.omitted > 0 || result.step_limit_hit {
                report.truncated.push(Truncated {
                    variant: id.clone(),
                    module: module.clone(),
                    omitted: result.omitted,
                    step_limit_hit: result.step_limit_hit,
                });
            }
        }
        if !unexplained.is_empty() {
            report.unexplained.push(Unexplained { variant: id.clone(), artifacts: unexplained });
        }
    }
    // Contacting the repositories: an ignored setting of another tool may be why it went wrong.
    if let Some((repos, _, _)) = legacy
        && !prior_notice
    {
        report.notices.extend(scpk_resolve::foreign::notice_for(&repos, true));
    }
    Ok(report)
}

/// Direct roots in scope order, including upstream test requests only for
/// test edges. Each occurrence is retained separately from Maven reconciliation.
fn root_requests(
    ws: &Workspace,
    id: &str,
    owners: &[(String, bool)],
    root: &str,
    graph: &DependencyGraph,
) -> Vec<RootRequest> {
    let mut result = Vec::new();
    for (owner, include_test) in owners {
        let scopes = if owner == id || *include_test {
            ClasspathKind::TestRuntime.own_scopes()
        } else {
            ClasspathKind::TestRuntime.upstream_scopes()
        };
        let Some(v) = ws.variant(owner) else { continue };
        for dep in &v.dependencies {
            if scopes.contains(&dep.scope) && format!("{}:{}", dep.coord.org, artifact_name(v, dep)) == root {
                result.push(RootRequest {
                    declared_by: owner.clone(),
                    scope: dep.scope.key().into(),
                    requested: graph.requested_version(root, dep).to_string(),
                    source: dep.source.clone(),
                });
            }
        }
    }
    result
}

/// `org:name` of a key or coordinate (`org:name:version…`).
fn module_of(key: &str) -> String {
    key.split(':').take(2).collect::<Vec<_>>().join(":")
}

/// `version` of a coordinate (`org:name:version…`).
fn version_of(key: &str) -> Option<&str> {
    key.split(':').nth(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attribution_follows_the_scopes_on_the_classpath() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("scpk-workspace.yaml"), "modules: ['modules/*']\ntoolchain:\n  scala: 3.9.0\n")
            .unwrap();
        for (name, manifest) in [
            ("a", "providedDependencies:\n  g:x: '1.0'\ntestDependencies:\n  g:y: '1.0'\n"),
            ("b", "dependencies:\n  g:x: '1.0'\n  g:y: '1.0'\n"),
            ("c", "dependencies:\n  a: workspace:*\n  b: workspace:*\n"),
        ] {
            std::fs::create_dir_all(dir.path().join("modules").join(name)).unwrap();
            std::fs::write(dir.path().join("modules").join(name).join("scpk.yaml"), manifest).unwrap();
        }
        let ws = scpk_model::workspace::load(dir.path()).unwrap();
        let declared_by = |ws: &Workspace, id: &str, owners: &[(String, bool)], root: &str| {
            root_requests(ws, id, owners, root, &DependencyGraph::default())[0].declared_by.clone()
        };
        let owners = [("c@jvm-3".to_string(), true), ("a@jvm-3".into(), false), ("b@jvm-3".into(), false)];
        // a's provided and test dependencies never reach c's classpath with `workspace:*`; b's do.
        assert_eq!(declared_by(&ws, "c@jvm-3", &owners, "g:x"), "b@jvm-3");
        assert_eq!(declared_by(&ws, "c@jvm-3", &owners, "g:y"), "b@jvm-3");
        // With `workspace:test`, a's provided and test dependencies reach c's test classpath.
        let test_owners = [("c@jvm-3".to_string(), true), ("a@jvm-3".into(), true)];
        assert_eq!(declared_by(&ws, "c@jvm-3", &test_owners, "g:x"), "a@jvm-3");
        assert_eq!(declared_by(&ws, "c@jvm-3", &test_owners, "g:y"), "a@jvm-3");
        // A variant's own provided and test dependencies are on its own test classpath.
        assert_eq!(declared_by(&ws, "a@jvm-3", &[("a@jvm-3".to_string(), true)], "g:y"), "a@jvm-3");
    }

    #[test]
    fn pattern_matching() {
        let key = "org.typelevel:cats-kernel_3:2.13.0";
        assert!(matches(key, "org.typelevel::cats-kernel"));
        assert!(matches(key, "org.typelevel:cats-kernel_3"));
        assert!(matches(key, "cats-kernel"));
        assert!(!matches(key, "cats"));
        assert!(!matches(key, "org.other::cats-kernel"));
    }

    #[test]
    fn formats_bom_bundle_requests_even_without_an_exact_resolver_match() {
        let mut path = WhyPath {
            variant: "app@jvm".into(),
            declared_by: "app@jvm".into(),
            chain: vec!["g:x:2.0".into()],
            root_requests: vec![RootRequest {
                declared_by: "app@jvm".into(),
                scope: "dependencies".into(),
                requested: String::new(),
                source: vec![
                    VersionSource::Bundle { name: "tools".into(), declared: "bom".into() },
                    VersionSource::Bom { declared: "bom".into() },
                ],
            }],
            evictions: vec![],
        };
        assert!(format_path(&path).ends_with("via bundle tools requested a BOM-managed version"));
        path.root_requests[0].requested = "1.0".into();
        assert!(format_path(&path).ends_with("via bundle tools requested 1.0 from BOM"));
    }

    #[test]
    fn formats_evictions_and_truncation() {
        let p = WhyPath {
            variant: "core@jvm-3".into(),
            declared_by: "util@jvm-3".into(),
            root_requests: vec![],
            chain: vec![
                "io.circe:circe-core_3:0.14.14".into(),
                "org.typelevel:cats-core_3:2.13.0".into(),
                "org.typelevel:cats-kernel_3:2.13.0".into(),
            ],
            evictions: vec![Eviction {
                from: "io.circe:circe-core_3".into(),
                to: "org.typelevel:cats-core_3".into(),
                requested: "2.9.0".into(),
                resolved: "2.13.0".into(),
            }],
        };
        assert_eq!(
            format_path(&p),
            "core@jvm-3 (via util@jvm-3): io.circe:circe-core_3:0.14.14 → org.typelevel:cats-core_3:2.13.0 (requested 2.9.0, got 2.13.0) → org.typelevel:cats-kernel_3:2.13.0"
        );
        let direct = WhyPath {
            variant: "app@jvm".into(),
            declared_by: "app@jvm".into(),
            root_requests: vec![],
            chain: vec!["org.fix:base:1.0".into()],
            evictions: vec![Eviction {
                from: "app@jvm".into(),
                to: "org.fix:base".into(),
                requested: "0.1".into(),
                resolved: "1.0".into(),
            }],
        };
        assert_eq!(format_path(&direct), "app@jvm: org.fix:base:1.0 (requested 0.1, got 1.0)");
        let upstream = WhyPath {
            variant: "app@jvm".into(),
            declared_by: "app@jvm".into(),
            root_requests: vec![],
            chain: vec!["org.fix:base:2.0".into()],
            evictions: vec![Eviction {
                from: "util@jvm".into(),
                to: "org.fix:base".into(),
                requested: "1.0".into(),
                resolved: "2.0".into(),
            }],
        };
        assert_eq!(format_path(&upstream), "app@jvm: org.fix:base:2.0 (util@jvm requested 1.0, got 2.0)");
        let t1 = Truncated { variant: "a@jvm".into(), module: "g:x".into(), omitted: 12, step_limit_hit: false };
        assert!(format_truncated(&t1).contains("12 more chains to g:x omitted"), "{}", format_truncated(&t1));
        let t2 = Truncated { variant: "a@jvm".into(), module: "g:x".into(), omitted: 1, step_limit_hit: true };
        assert!(format_truncated(&t2).contains("at least 1 more chain to g:x omitted"), "{}", format_truncated(&t2));
        let t3 = Truncated { variant: "a@jvm".into(), module: "g:x".into(), omitted: 0, step_limit_hit: true };
        assert!(format_truncated(&t3).contains("100000 steps"), "{}", format_truncated(&t3));
    }
}
