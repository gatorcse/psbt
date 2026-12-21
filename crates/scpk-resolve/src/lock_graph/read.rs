use std::collections::{BTreeMap, BTreeSet};

use rustier::lock::{
    Coordinate, Edge, Environment, FORMAT_VERSION, LockedFetch, LockedPublication, ModuleId, Node, NodeId, Selection,
};
use serde::Serialize;

use super::records::Request;
use super::{Captures, Error, Fragment, Graph, Result, dictionary};

use scpk_model::lockfile::{Classpath, ClasspathEntry, ClasspathKind, LockError, Lockfile};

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
    prepare(&mut doc, lock)?;
    let mut captures = Captures::new();
    visit(&doc, |_, name, system, fetch| {
        captures.entry(name.to_owned()).or_default().insert(system.to_owned(), fetch.clone());
        Ok(())
    })?;
    Ok(captures)
}

fn prepare(doc: &mut Fragment, lock: Option<&Lockfile>) -> Result<()> {
    if doc.format != 1 {
        return Err(Error::Invalid("unsupported graph format"));
    }
    if doc.base != lock.map(super::base_hash) {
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
    Ok(())
}

// Validate one group at a time. A shared graph must never require a materialized
// copy for every consumer just to read a single classpath.
fn visit(doc: &Fragment, mut consume: impl FnMut(usize, &str, &str, &LockedFetch) -> Result<()>) -> Result<()> {
    let mut seen = BTreeSet::new();
    let mut used = BTreeSet::new();
    let mut systems_used = BTreeSet::new();
    for (index, group) in doc.groups.iter().enumerate() {
        if group.contexts.is_empty() {
            return Err(Error::Invalid("unreferenced graph"));
        }
        let expanded = group.graph.expand(doc, &mut used)?;
        let mut validated = BTreeMap::<_, LockedFetch>::new();
        for (name, systems) in &group.contexts {
            if name.is_empty() {
                return Err(Error::Invalid("empty context"));
            }

            let selected =
                if systems.is_empty() { doc.environments.keys().collect::<Vec<_>>() } else { systems.iter().collect() };
            if selected.is_empty() {
                return Err(Error::Invalid("no systems"));
            }
            for system in selected {
                let env = doc.environments.get(system).ok_or(Error::Invalid("unknown system"))?;
                if system.is_empty() || !seen.insert((name, system)) {
                    return Err(Error::Invalid("invalid or repeated context"));
                }
                systems_used.insert(system);
                let fetch = match validated.entry(system) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => entry.insert(expanded.validate(env)?),
                };
                consume(index, name, system, fetch)?;
            }
        }
    }
    if used.len() != doc.nodes.len()
        || doc.common.keys().any(|id| !used.contains(id))
        || systems_used.len() != doc.environments.len()
    {
        return Err(Error::Invalid("unused shared record"));
    }
    Ok(())
}

/// Validated context lookup for a single immutable install snapshot.
#[derive(Debug)]
pub struct Index {
    doc: Fragment,
    locations: BTreeMap<String, BTreeMap<String, usize>>,
}

impl From<Error> for LockError {
    fn from(e: Error) -> Self {
        Self::Graphs(e.to_string())
    }
}

impl Index {
    pub fn read(lock: &Lockfile) -> std::result::Result<Option<Self>, LockError> {
        let Some(value) = lock.graphs.as_deref() else { return Ok(None) };
        let mut doc: Fragment =
            serde_yaml_ng::with::singleton_map_recursive::deserialize(value.clone()).map_err(Error::from)?;
        prepare(&mut doc, Some(lock))?;
        let mut expected = BTreeMap::new();
        for (id, v) in &lock.variants {
            for kind in ClasspathKind::ALL {
                expected.insert(super::classpath(id, kind), kind.classpath(v));
            }
            if !v.compiler_plugins.is_empty() {
                expected.insert(super::plugins(id), &v.compiler_plugins);
            }
        }
        for (name, cp) in &lock.boot {
            expected.insert(super::boot(name), cp);
        }
        if !doc.environments.keys().eq(lock.systems.iter()) || lock.systems.is_empty() {
            return Err(Error::Invalid("graph systems disagree with the lock").into());
        }
        for (system, env) in &doc.environments {
            if env.jdk.as_ref() != Some(&lock.jdk) || !crate::resolver::matches_system(system, env) {
                return Err(Error::Invalid("graph environment disagrees with the lock").into());
            }
        }
        let mut locations = BTreeMap::<String, BTreeMap<String, usize>>::new();
        visit(&doc, |index, name, system, fetch| {
            let cp = expected.get(name).ok_or(Error::Invalid("unknown graph context"))?;
            check_classpath(cp, system, fetch)?;
            locations.entry(name.to_owned()).or_default().insert(system.to_owned(), index);
            Ok(())
        })?;
        if locations.len() != expected.len() || locations.values().any(|m| m.len() != lock.systems.len()) {
            return Err(Error::Invalid("missing graph context or system").into());
        }
        Ok(Some(Self { doc, locations }))
    }

    fn fetch(&self, index: usize, system: &str) -> Result<LockedFetch> {
        self.doc.groups[index].graph.expand(&self.doc, &mut BTreeSet::new())?.validate(&self.doc.environments[system])
    }

    /// A system outside the recorded set has no historical graph, even if
    /// the classpath can be projected there.
    pub fn test_runtime(
        &self,
        variant: &str,
        system: &str,
    ) -> std::result::Result<crate::resolver::DependencyGraph, LockError> {
        let name = super::classpath(variant, ClasspathKind::TestRuntime);
        let index = self.locations.get(&name).and_then(|m| m.get(system)).ok_or_else(|| {
            LockError::Graphs(format!("no graph for {variant} on {system}. Choose a locked system with --system"))
        })?;
        let fetch = self.fetch(*index, system)?;
        Ok(crate::resolver::DependencyGraph::from_locked(fetch.resolution()))
    }

    pub(crate) fn retain(&self, names: impl Iterator<Item = String>) -> std::result::Result<Captures, LockError> {
        // Only expand groups that survive the edit, once per group. Validate
        // each system once even when many classpaths share the same evidence.
        let mut retained = BTreeMap::<usize, BTreeMap<&str, Vec<&str>>>::new();
        for name in names {
            let (name, systems) =
                self.locations.get_key_value(&name).ok_or(Error::Invalid("missing retained context"))?;
            for (system, &index) in systems {
                retained.entry(index).or_default().entry(system).or_default().push(name);
            }
        }
        let mut captures = Captures::new();
        for (index, systems) in retained {
            let expanded = self.doc.groups[index].graph.expand(&self.doc, &mut BTreeSet::new())?;
            for (system, names) in systems {
                let fetch = expanded.validate(&self.doc.environments[system])?;
                for name in names {
                    captures.entry(name.to_owned()).or_default().insert(system.to_owned(), fetch.clone());
                }
            }
        }
        Ok(captures)
    }
}

fn check_classpath(cp: &Classpath, system: &str, fetch: &LockedFetch) -> Result<()> {
    let selected = fetch.resolution().selections();
    let mut seen = BTreeSet::new();
    let keys = fetch
        .publications()
        .iter()
        .filter(|p| p.outcome == rustier::lock::Outcome::Found)
        .map(|p| {
            let s = &selected[p.selection.0];
            crate::resolver::maven::key(
                &s.module.organization,
                &s.module.name,
                &s.version,
                Some(&p.publication.classifier),
                &p.publication.extension,
            )
        })
        .filter(|k| seen.insert(k.clone()));
    let locked = cp.project(system).into_iter().filter_map(|entry| match entry {
        ClasspathEntry::Artifact(key) => Some(key),
        _ => None,
    });
    if !keys.eq(locked) {
        return Err(Error::Invalid("graph publications disagree with the ordered classpath"));
    }
    Ok(())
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
