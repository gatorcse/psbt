//! Offline, occurrence-specific topology for inventory consumers. Keep the
//! context identifiers and the lock's compression details private to scpk.
use std::collections::{BTreeMap, BTreeSet};

use rustier::lock::{LockedFetch, LockedPublication, Outcome};
use scpk_model::lockfile::{ClasspathKind, LockError, Lockfile};
use serde::Serialize;

use super::Index;

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct InventoryGraph {
    pub contexts: Vec<Context>,
    /// Zero-based indices in this graph's nodes, in request order.
    pub roots: Vec<usize>,
    pub nodes: Vec<Occurrence>,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct Context {
    pub variant: String,
    pub classpath: &'static str,
    pub systems: Vec<String>,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct Occurrence {
    /// Null for a POM-only node or an ambiguous publication.
    pub artifact: Option<String>,
    /// Indices refer to occurrences, not module identities. Cycles are possible.
    pub children: Vec<usize>,
}

pub(super) fn publications(fetch: &LockedFetch) -> impl Iterator<Item = (&LockedPublication, String)> {
    let selected = fetch.resolution().selections();
    fetch.publications().iter().filter(|p| p.outcome == Outcome::Found).map(|p| {
        let s = &selected[p.selection.0];
        let key = crate::resolver::maven::key(
            &s.module.organization,
            &s.module.name,
            &s.version,
            Some(&p.publication.classifier),
            &p.publication.extension,
        );
        (p, key)
    })
}

impl InventoryGraph {
    fn from_fetch(fetch: &LockedFetch) -> Self {
        let graph = fetch.resolution();
        let mut files = vec![Vec::new(); graph.selections().len()];
        for (p, key) in publications(fetch) {
            // A native sibling is an additional file, not a dependency edge.
            if p.parent.is_none() {
                files[p.selection.0].push((&p.publication, key));
            }
        }
        let nodes = graph
            .nodes()
            .iter()
            .map(|node| {
                let spec = &node.publication;
                let classifier = match (spec.ty.as_str(), spec.classifier.as_str()) {
                    ("test-jar", "") => "tests",
                    (_, c) => c,
                };
                let extension = if !spec.extension.is_empty() {
                    spec.extension.as_str()
                } else {
                    match spec.ty.as_str() {
                        "" | "jar" | "bundle" | "test-jar" => "jar",
                        ty => ty,
                    }
                };
                let mut matches = files[node.selection.0]
                    .iter()
                    .filter(|(p, _)| {
                        p.classifier == classifier
                            && p.extension == extension
                            && (spec.name.is_empty() || spec.name == p.name)
                    })
                    .map(|(_, key)| key);
                let artifact = matches.next().filter(|key| matches.all(|other| other == *key)).cloned();
                Occurrence { artifact, children: node.children.iter().map(|e| e.target.0).collect() }
            })
            .collect();
        Self { contexts: Vec::new(), roots: graph.roots().iter().map(|e| e.target.0).collect(), nodes }
    }
}

/// Validate the entire lock, exporting only selected application and plugin
/// contexts. Each group has identical nodes across all its contexts and systems.
pub fn inventory(lock: &Lockfile, selected: &BTreeSet<String>) -> Result<Option<Vec<InventoryGraph>>, LockError> {
    if lock.graphs.is_none() {
        return Ok(None);
    }
    let mut names = BTreeMap::new();
    for id in selected {
        for kind in ClasspathKind::ALL {
            names.insert(super::classpath(id, kind), (id, kind.name()));
        }
        names.insert(super::plugins(id), (id, "plugins"));
    }
    let mut groups = BTreeMap::new();
    Index::inspect(lock, |index, name, system, fetch| {
        let Some(&(id, classpath)) = names.get(name) else { return };
        let graph = groups.entry(index).or_insert_with(|| InventoryGraph::from_fetch(fetch));
        // The reader visits all systems for one context together.
        if let Some(last) = graph.contexts.last_mut()
            && last.variant == *id
            && last.classpath == classpath
        {
            last.systems.push(system.to_owned());
        } else {
            graph.contexts.push(Context { variant: id.clone(), classpath, systems: vec![system.to_owned()] });
        }
    })?;
    Ok(Some(groups.into_values().collect()))
}
