//! Version 2 locks retain independent Rustier fetches and share common path records.
//! Only v1 classpaths and artifact digests drive restore. Graphs explain their origin.
mod inventory;
mod read;
mod records;

pub use inventory::{InventoryGraph, inventory};
pub use read::{Index, decode, decode_for_lock};
use records::{Definition, Files, Request};
use rustier::lock::{Environment, LockedFetch};
use scpk_fs::fs_util::sha256_hex;
use scpk_model::lockfile::Lockfile;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Context (variant and classpath, plugins, or a boot entry) → system → evidence.
pub type Captures = BTreeMap<String, BTreeMap<String, LockedFetch>>;
type Lists = BTreeMap<String, Vec<Request>>;
type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid graph fragment: {0}")]
    Invalid(&'static str),
    #[error("graph encoding: {0}")]
    Yaml(#[from] serde_yaml_ng::Error),
    #[error("graph evidence: {0}")]
    Evidence(#[from] serde_json::Error),
}

/// Comparison layouts use the same records, environments and short forms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    Duplicate,
    Whole,
    Shared,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fragment {
    format: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base: Option<String>,
    environments: BTreeMap<String, Environment>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    nodes: BTreeMap<String, Definition>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    common: Lists,
    groups: Vec<Group>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Group {
    // An empty system list means all systems in this fragment.
    contexts: BTreeMap<String, Vec<String>>,
    graph: Graph,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Graph {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    boms: Vec<rustier::lock::Bom>,
    roots: Vec<Request>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    nodes: BTreeMap<String, Definition>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    children: Lists,
    files: Files,
}

fn reference(
    nodes: &mut BTreeMap<String, Definition>,
    seen: &mut BTreeSet<String>,
    definition: Definition,
) -> Result<String> {
    // References are local abbreviations, never artifact identities. Handle
    // prefix collisions and indistinguishable occurrences without merging paths.
    let base = abbreviation(&definition)?;
    let mut id = base.to_owned();
    let mut suffix = 0;
    while seen.contains(&id) || nodes.get(&id).is_some_and(|other| other != &definition) {
        suffix += 1;
        id = format!("{base}.{suffix}");
    }
    seen.insert(id.clone());
    nodes.entry(id.clone()).or_insert(definition);
    Ok(id)
}

impl Graph {
    fn capture(fetch: &LockedFetch, shared: Option<&mut BTreeMap<String, Definition>>) -> Result<Self> {
        let graph = fetch.resolution();
        let selections = graph.selections();
        let mut local = BTreeMap::new();
        let nodes = shared.unwrap_or(&mut local);
        let mut seen = BTreeSet::new();
        let ids = graph
            .nodes()
            .iter()
            .map(|node| reference(nodes, &mut seen, Definition::capture(&selections[node.selection.0], node)))
            .collect::<Result<Vec<_>>>()?;
        let mut boms = Vec::new();
        let mut requests = |list: &[rustier::lock::Edge]| {
            list.iter()
                .map(|edge| {
                    let target = edge.target.0;
                    Request::capture(
                        ids[target].clone(),
                        edge,
                        &selections[graph.nodes()[target].selection.0],
                        &mut boms,
                    )
                })
                .collect()
        };
        let children = ids.iter().zip(graph.nodes()).map(|(id, n)| (id.clone(), requests(&n.children))).collect();
        Ok(Self { roots: requests(graph.roots()), boms, nodes: local, children, files: Files::capture(fetch) })
    }
}

/// Choose by frequency across contexts, breaking ties by the serialized list.
/// Absent nodes don't vote. An explicit empty replacement removes all children.
fn common_lists(graphs: &[(String, String, Graph)]) -> Result<Lists> {
    let mut votes = BTreeMap::<&str, BTreeMap<Vec<u8>, (usize, &Vec<Request>)>>::new();
    for (_, _, graph) in graphs {
        for (id, list) in &graph.children {
            let count = votes.entry(id).or_default().entry(serde_json::to_vec(list)?).or_insert((0, list));
            count.0 += 1;
        }
    }
    Ok(votes
        .into_iter()
        .filter_map(|(id, counts)| {
            let (_, list) = counts.into_values().max_by_key(|(count, _)| *count)?;
            (!list.is_empty()).then(|| (id.to_owned(), list.clone()))
        })
        .collect())
}

fn abbreviation(definition: &Definition) -> Result<String> {
    Ok(sha256_hex(&serde_json::to_vec(definition)?)[..10].to_owned())
}

// A small fixed dictionary derived from v1. Each scheme is a distinct record,
// never an inference from a module name. Ambiguous references stay explicit.
fn dictionary(lock: &Lockfile) -> Result<BTreeMap<String, Definition>> {
    let mut candidates = BTreeMap::new();
    for key in lock.artifacts.keys().filter(|key| !key.contains('@') && key.matches(':').count() == 2) {
        let definitions = std::iter::once(Definition::Jar(key.clone())).chain(
            ["early-semver", "semver-spec", "pvp", "strict", "always"]
                .map(|scheme| Definition::WithScheme([key.clone(), scheme.into()])),
        );
        for definition in definitions {
            candidates.entry(abbreviation(&definition)?).and_modify(|v| *v = None).or_insert(Some(definition));
        }
    }
    Ok(candidates.into_iter().filter_map(|(k, d)| d.map(|v| (k, v))).collect())
}

// Bind to the ordinary lock contents, without recursively hashing the evidence.
fn base_hash(lock: &Lockfile) -> String {
    let mut base = lock.clone();
    base.graphs = None;
    base.lockfile_version = scpk_model::lockfile::LOCKFILE_VERSION;
    sha256_hex(base.to_yaml().as_bytes())
}

pub(crate) fn classpath(id: &str, kind: scpk_model::lockfile::ClasspathKind) -> String {
    format!("{id}:{}", kind.name())
}

pub(crate) fn plugins(id: &str) -> String {
    format!("{id}:plugins")
}
pub(crate) fn boot(name: &str) -> String {
    format!("boot:{name}")
}

/// Standalone YAML with no dependency on an artifact table.
pub fn encode(captures: &Captures, layout: Layout) -> Result<String> {
    pack(captures, layout, None)
}

/// Share ordinary selections with v1. This binds the fragment to that exact
/// canonical lock. It does not establish freshness against a workspace.
pub fn encode_for_lock(captures: &Captures, lock: &Lockfile) -> Result<String> {
    pack(captures, Layout::Shared, Some(lock))
}

fn pack(captures: &Captures, layout: Layout, lock: Option<&Lockfile>) -> Result<String> {
    let mut environments = BTreeMap::new();
    let mut nodes = BTreeMap::new();
    let mut graphs = Vec::new();
    for (context, systems) in captures {
        if context.is_empty() || systems.is_empty() {
            return Err(Error::Invalid("empty context"));
        }
        for (system, fetch) in systems {
            let env = fetch.resolution().environment();
            if system.is_empty() || environments.entry(system.clone()).or_insert_with(|| env.clone()) != env {
                return Err(Error::Invalid("inconsistent system environment"));
            }
            let graph = Graph::capture(fetch, (layout == Layout::Shared).then_some(&mut nodes))?;
            graphs.push((context.clone(), system.clone(), graph));
        }
    }
    let common = if layout == Layout::Shared { common_lists(&graphs)? } else { Lists::new() };
    let mut groups: Vec<Group> = Vec::new();
    let mut by_graph = BTreeMap::new();
    for (context, system, mut graph) in graphs {
        graph.children.retain(|id, list| match common.get(id) {
            Some(base) => list != base,
            None => !list.is_empty(),
        });
        let index = if layout == Layout::Duplicate {
            groups.len()
        } else {
            *by_graph.entry(serde_json::to_vec(&graph)?).or_insert(groups.len())
        };
        if index == groups.len() {
            groups.push(Group { contexts: BTreeMap::new(), graph });
        }
        groups[index].contexts.entry(context).or_default().push(system);
    }
    for group in &mut groups {
        for systems in group.contexts.values_mut() {
            if systems.len() == environments.len() {
                systems.clear();
            }
        }
    }
    let base = if let Some(lock) = lock {
        let known = dictionary(lock)?;
        nodes.retain(|id, d| known.get(id) != Some(d));
        Some(base_hash(lock))
    } else {
        None
    };
    let doc = Fragment { format: 1, base, environments, nodes, common, groups };
    let mut bytes = Vec::new();
    serde_yaml_ng::with::singleton_map_recursive::serialize(&doc, &mut serde_yaml_ng::Serializer::new(&mut bytes))?;
    String::from_utf8(bytes).map_err(|_| Error::Invalid("invalid UTF-8"))
}

#[cfg(test)]
mod tests;
