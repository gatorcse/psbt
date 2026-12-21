use std::collections::{BTreeMap, BTreeSet};

use rustier::lock::{
    Coordinate, Edge, Environment, FORMAT_VERSION, LockedFetch, LockedPublication, ModuleId, Node, NodeId, Selection,
};
use serde::Serialize;

use super::records::Request;
use super::{Captures, Error, Fragment, Graph, Result, dictionary};
use scpm_fs::fs_util::sha256_hex;
use scpm_model::lockfile::Lockfile;

/// Expand entirely in memory. Rustier checks the reconstructed record, including
/// selection decisions, management, reachability and publication references.
pub fn decode(yaml: &str) -> Result<Captures> {
    unpack(yaml, None)
}

/// Refuse a graph saved with different classpaths, inputs or artifact identities.
pub fn decode_for_lock(yaml: &str, lock: &Lockfile) -> Result<Captures> {
    unpack(yaml, Some(lock))
}

fn unpack(yaml: &str, lock: Option<&Lockfile>) -> Result<Captures> {
    let mut doc: Fragment =
        serde_yaml_ng::with::singleton_map_recursive::deserialize(serde_yaml_ng::Deserializer::from_str(yaml))?;
    if doc.format != 1 {
        return Err(Error::Invalid("unsupported graph format"));
    }
    if doc.base != lock.map(|l| sha256_hex(l.to_yaml().as_bytes())) {
        return Err(Error::Invalid("missing or different base lock"));
    }
    if let Some(lock) = lock {
        let mut known = dictionary(lock)?;
        let requests = doc
            .common
            .values()
            .flatten()
            .chain(doc.groups.iter().flat_map(|g| g.graph.roots.iter().chain(g.graph.children.values().flatten())));
        for edge in requests {
            let id = edge.target();
            if let Some(definition) = known.remove(id) {
                doc.nodes.entry(id.to_string()).or_insert(definition);
            }
        }
    }
    let mut captures = Captures::new();
    let mut used = BTreeSet::new();
    let mut systems_used = BTreeSet::new();
    for group in &doc.groups {
        if group.contexts.is_empty() {
            return Err(Error::Invalid("unreferenced graph"));
        }
        let expanded = group.graph.expand(&doc, &mut used)?;
        let mut validated = BTreeMap::<_, LockedFetch>::new();
        for (name, systems) in &group.contexts {
            if name.is_empty() {
                return Err(Error::Invalid("empty context"));
            }
            let contexts = captures.entry(name.clone()).or_default();
            let selected =
                if systems.is_empty() { doc.environments.keys().collect::<Vec<_>>() } else { systems.iter().collect() };
            if selected.is_empty() {
                return Err(Error::Invalid("no systems"));
            }
            for system in selected {
                let env = doc.environments.get(system).ok_or(Error::Invalid("unknown system"))?;
                if system.is_empty() || contexts.contains_key(system) {
                    return Err(Error::Invalid("invalid or repeated context"));
                }
                systems_used.insert(system);
                let fetch = match validated.entry(system) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.get().clone(),
                    std::collections::btree_map::Entry::Vacant(entry) => entry.insert(expanded.validate(env)?).clone(),
                };
                contexts.insert(system.clone(), fetch);
            }
        }
    }
    if used.len() != doc.nodes.len()
        || doc.common.keys().any(|id| !used.contains(id))
        || systems_used.len() != doc.environments.len()
    {
        return Err(Error::Invalid("unused shared record"));
    }
    Ok(captures)
}

impl Graph {
    fn expand(&self, doc: &Fragment, used: &mut BTreeSet<String>) -> Result<Expanded> {
        if !self.nodes.is_empty() && !doc.nodes.is_empty() {
            return Err(Error::Invalid("mixed graph dictionaries"));
        }
        let shared = self.nodes.is_empty();
        let definitions = if shared { &doc.nodes } else { &self.nodes };
        // Rediscover the original breadth-first numbering. Only follow the
        // chosen child list for this path. Back edges reuse an existing index.
        let children =
            |id: &str| self.children.get(id).or_else(|| doc.common.get(id)).map(Vec::as_slice).unwrap_or_default();
        let mut order = Vec::new();
        let mut ids = BTreeMap::new();
        let mut cursor = 0;
        while cursor <= order.len() {
            let list = if cursor == 0 { &self.roots[..] } else { children(order[cursor - 1]) };
            for edge in list {
                let key = edge.target();
                if !definitions.contains_key(key) {
                    return Err(Error::Invalid("missing node"));
                }
                ids.entry(key).or_insert_with(|| {
                    order.push(key);
                    NodeId(order.len() - 1)
                });
            }
            cursor += 1;
        }
        if self.children.keys().any(|k| !ids.contains_key(k.as_str())) || (!shared && order.len() != self.nodes.len()) {
            return Err(Error::Invalid("unreachable graph record"));
        }
        if shared {
            used.extend(order.iter().map(|s| s.to_string()));
        }
        let mut modules = BTreeMap::<Coordinate, Selection>::new();
        let mut details = Vec::new();
        for id in &order {
            let d = definitions[*id].expand()?;
            let selection = &d.selection;
            if modules.entry(selection.module.clone()).or_insert_with(|| selection.clone()) != selection {
                return Err(Error::Invalid("contradictory module selections"));
            }
            details.push(d);
        }
        let numbers: BTreeMap<_, _> = modules.keys().cloned().enumerate().map(|(i, m)| (m, ModuleId(i))).collect();
        let selections: Vec<_> = modules.into_values().collect();
        let positions: Vec<_> = details.iter().map(|d| numbers[&d.selection.module]).collect();
        let edges = |list: &[Request]| {
            list.iter()
                .map(|r| {
                    let target = ids[r.target()];
                    r.edge(target, &selections[positions[target.0].0], &self.boms)
                })
                .collect::<Result<Vec<_>>>()
        };
        let roots = edges(&self.roots)?;
        let nodes: Vec<_> = details
            .into_iter()
            .enumerate()
            .map(|(i, d)| Ok(d.node(positions[i], edges(children(order[i]))?)))
            .collect::<Result<_>>()?;
        let publications = self.files.expand(&nodes, &selections)?;
        Ok(Expanded { roots, nodes, selections, publications })
    }
}

struct Expanded {
    roots: Vec<Edge>,
    nodes: Vec<Node>,
    selections: Vec<Selection>,
    publications: Vec<LockedPublication>,
}

impl Expanded {
    // Rustier deliberately exposes no unchecked constructor for LockedFetch.
    fn validate(&self, environment: &Environment) -> Result<LockedFetch> {
        #[derive(Serialize)]
        struct Resolution<'a> {
            format: u32,
            environment: &'a Environment,
            roots: &'a [Edge],
            nodes: &'a [Node],
            selections: &'a [Selection],
        }
        #[derive(Serialize)]
        struct Fetch<'a> {
            resolution: Resolution<'a>,
            publications: &'a [LockedPublication],
        }
        let record = Fetch {
            resolution: Resolution {
                format: FORMAT_VERSION,
                environment,
                roots: &self.roots,
                nodes: &self.nodes,
                selections: &self.selections,
            },
            publications: &self.publications,
        };
        Ok(serde_json::from_slice(&serde_json::to_vec(&record)?)?)
    }
}
