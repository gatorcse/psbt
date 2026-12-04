//! `scpm why`: explain how an artifact ends up on a variant's classpath.
//!
//! The lock records classpaths, not the dependency graph (which would depend on the order
//! variants were locked in), so `why` asks coursier: it rebuilds the variant's widest
//! resolution request (the test runtime classpath) at the locked versions and asks the resolver
//! sidecar for that request's graph on the system being explained (`graph`, design §5.2.1),
//! computing chains from it.

use std::collections::BTreeSet;

use serde::Serialize;

use crate::cache;
use crate::graph::Graph;
use crate::install::{ClasspathKind, InstallError, classpath_request, specifier_key, upstream_variants};
use crate::lockfile::{ClasspathEntry, Lockfile};
use crate::version::VersionSpec;
use crate::workspace::{Dependency, Variant, Workspace};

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
pub struct WhyPath {
    pub variant: String,
    /// The workspace variant whose direct dependency starts the chain (itself or upstream).
    pub declared_by: String,
    /// Coordinates from the direct dependency to the match, as coursier reports them.
    pub chain: Vec<String>,
    /// Edges in `chain` whose requested version differed from the resolved version.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub evictions: Vec<Eviction>,
}

/// A variant whose classpath holds a matching artifact that coursier found no chain to.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Unexplained {
    pub variant: String,
    pub artifacts: Vec<String>,
}

/// Chains omitted because a module exceeded [`crate::resolver::DependencyGraph::MAX_CHAINS`] or
/// [`crate::resolver::DependencyGraph::MAX_STEPS`].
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
    /// Settings of other tools that touch the repositories and that scpm ignored (design §5.9).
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
    format!("{}{via}: {}", p.variant, parts.join(" → "))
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
            crate::resolver::DependencyGraph::MAX_CHAINS,
            crate::resolver::DependencyGraph::MAX_STEPS
        )
    } else if t.omitted > 0 {
        format!(
            "{}: {} more {plural} to {} omitted (showing first {})",
            t.variant,
            t.omitted,
            t.module,
            crate::resolver::DependencyGraph::MAX_CHAINS
        )
    } else {
        format!(
            "{}: search stopped after {} steps for {} (additional chains may have been omitted)",
            t.variant,
            crate::resolver::DependencyGraph::MAX_STEPS,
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
pub fn why(
    ws: &Workspace,
    graph: &Graph,
    lock: &Lockfile,
    pattern: &str,
    selected: &[String],
    system: &str,
) -> Result<WhyReport, InstallError> {
    why_with_resolver(ws, graph, lock, pattern, selected, system, None)
}

/// [`why`] using an optional persistent [`crate::resolver::ResolverSlot`].
pub fn why_with_resolver(
    ws: &Workspace,
    graph: &Graph,
    lock: &Lockfile,
    pattern: &str,
    selected: &[String],
    system: &str,
    resolver: Option<&crate::resolver::ResolverSlot>,
) -> Result<WhyReport, InstallError> {
    let (repos, machine) = crate::install::repositories(ws)?;
    let cache = cache::cache_dir();
    let mut report = WhyReport { warnings: machine.warnings.clone(), ..Default::default() };
    // Started on the first variant that needs it, and stopped at the end (when one-shot).
    let sidecar: std::cell::OnceCell<crate::resolver::Sidecar> = std::cell::OnceCell::new();
    let mut ran_sidecar = false;
    for id in selected {
        let (Some(variant), Some(vlock)) = (ws.variant(id), lock.variants.get(id)) else { continue };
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
        // The variant's widest request, at the versions the lock selected.
        let mut locked_version = |owner: &Variant, dep: &Dependency| -> Result<String, InstallError> {
            let locked = lock
                .variants
                .get(&owner.id)
                .and_then(|l| l.specifiers.get(&specifier_key(owner, dep)))
                .and_then(|s| s.version.clone());
            match (locked, &dep.version) {
                (Some(v), _) => Ok(v),
                (None, VersionSpec::Exact { version }) => Ok(version.clone()),
                (None, _) => Err(InstallError::Stale(vec![owner.id.clone()])),
            }
        };
        let req = classpath_request(ws, graph, variant, ClasspathKind::TestRuntime, &lock.jdk, &mut locked_version)?;
        let modules: BTreeSet<String> =
            found.iter().map(|k| k.split(':').take(2).collect::<Vec<_>>().join(":")).collect();
        let mut owners = vec![id.clone()];
        owners.extend(upstream_variants(graph, id, ClasspathKind::TestRuntime));
        let mut unexplained: Vec<String> = Vec::new();
        ran_sidecar = true;
        let dependency_graph = match resolver {
            Some(slot) => slot.run(machine, &repos, |s| s.graph(&req, system, &lock.jdk, &repos, &cache)),
            None => {
                let s = match sidecar.get() {
                    Some(s) => s,
                    None => {
                        let started = crate::resolver::Sidecar::start(machine, &repos)?;
                        sidecar.get_or_init(|| started)
                    }
                };
                s.graph(&req, system, &lock.jdk, &repos, &cache)
            }
        }
        .map_err(|e| crate::install::with_notice(e.into(), &repos, true))?;
        for module in &modules {
            let result = dependency_graph.chains_to(module);
            if result.chains.is_empty() {
                unexplained.extend(found.iter().filter(|k| module_of(k) == *module).map(|k| k.to_string()));
            }
            for chain in result.chains {
                let root_mod = module_of(&chain[0]);
                let declared_by = declared_by(ws, id, &owners, &root_mod);
                let mut evictions: Vec<Eviction> = Vec::new();
                if let Some(resolved) = version_of(&chain[0]) {
                    for owner in &owners {
                        if let Some(requested) = root_requested_version(ws, lock, id, owner, &root_mod)
                            && !requested.is_empty()
                            && requested != resolved
                        {
                            evictions.push(Eviction {
                                from: owner.clone(),
                                to: root_mod.clone(),
                                requested,
                                resolved: resolved.to_string(),
                            });
                        }
                    }
                }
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
                let path = WhyPath { variant: id.clone(), declared_by, chain, evictions };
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
    if let Some(s) = sidecar.into_inner() {
        s.shutdown();
    }
    if ran_sidecar {
        report.notices.extend(crate::foreign::take_notice(&repos, true));
    }
    Ok(report)
}

/// The first of `owners` (the variant `id`, then its upstream variants) whose declaration of
/// `root` (`org:name`) is part of `id`'s test runtime request: the variant's own in every scope,
/// an upstream variant's only in the scopes it passes downstream (never provided or test).
fn declared_by(ws: &Workspace, id: &str, owners: &[String], root: &str) -> String {
    owners
        .iter()
        .find(|o| {
            let scopes = if o.as_str() == id {
                ClasspathKind::TestRuntime.own_scopes()
            } else {
                ClasspathKind::TestRuntime.upstream_scopes()
            };
            ws.variant(o).is_some_and(|ov| {
                ov.dependencies
                    .iter()
                    .any(|d| scopes.contains(&d.scope) && format!("{}:{}", d.coord.org, artifact_name(ov, d)) == root)
            })
        })
        .map_or(id, String::as_str)
        .to_string()
}

/// The requested version of a direct dependency `root` (`org:name`) declared by `owner` on `id`'s
/// test runtime classpath, from `lock`'s specifiers or the exact manifest version.
fn root_requested_version(ws: &Workspace, lock: &Lockfile, id: &str, owner: &str, root: &str) -> Option<String> {
    let scopes = if owner == id {
        ClasspathKind::TestRuntime.own_scopes()
    } else {
        ClasspathKind::TestRuntime.upstream_scopes()
    };
    let ov = ws.variant(owner)?;
    let dep = ov
        .dependencies
        .iter()
        .find(|d| scopes.contains(&d.scope) && format!("{}:{}", d.coord.org, artifact_name(ov, d)) == root)?;
    lock.variants
        .get(&ov.id)
        .and_then(|l| l.specifiers.get(&specifier_key(ov, dep)))
        .and_then(|s| s.version.clone())
        .or_else(|| match &dep.version {
            VersionSpec::Exact { version } => Some(version.clone()),
            _ => None,
        })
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
        std::fs::write(dir.path().join("scpm-workspace.yaml"), "modules: ['modules/*']\ntoolchain:\n  scala: 3.9.0\n")
            .unwrap();
        for (name, manifest) in [
            ("a", "providedDependencies:\n  g:x: '1.0'\ntestDependencies:\n  g:y: '1.0'\n"),
            ("b", "dependencies:\n  g:x: '1.0'\n  g:y: '1.0'\n"),
            ("c", "dependencies:\n  a: workspace:*\n  b: workspace:*\n"),
        ] {
            std::fs::create_dir_all(dir.path().join("modules").join(name)).unwrap();
            std::fs::write(dir.path().join("modules").join(name).join("scpm.yaml"), manifest).unwrap();
        }
        let ws = crate::workspace::load(dir.path()).unwrap();
        let owners = ["c@jvm-3".to_string(), "a@jvm-3".into(), "b@jvm-3".into()];
        // a's provided and test dependencies never reach c's classpath; b's do.
        assert_eq!(declared_by(&ws, "c@jvm-3", &owners, "g:x"), "b@jvm-3");
        assert_eq!(declared_by(&ws, "c@jvm-3", &owners, "g:y"), "b@jvm-3");
        // A variant's own provided and test dependencies are on its own test classpath.
        assert_eq!(declared_by(&ws, "a@jvm-3", &["a@jvm-3".to_string()], "g:y"), "a@jvm-3");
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
    fn formats_evictions_and_truncation() {
        let p = WhyPath {
            variant: "core@jvm-3".into(),
            declared_by: "util@jvm-3".into(),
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
