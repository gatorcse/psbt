//! Short forms are used only on exact equality with an expanded Rustier record.
//! A new resolver decision or publication shape falls back to explicit evidence.
use rustier::core::{Satisfaction, SelectionSource};
use rustier::lock::{
    Bom, Coordinate, Edge, Exclusion, LockedPublication, Management, ManagementOrigin, ModuleId, Node, NodeId, Outcome,
    PublicationId, PublicationSpec, Selection, Source,
};
use serde::{Deserialize, Serialize};

use super::{Error, Result};
use crate::resolver::maven_parts;

/// A node's local selection number and children are deliberately absent. Other
/// paths to this selection can have a different publication or exclusions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum Definition {
    Jar(String),
    WithScheme([String; 2]),
    Explicit(Box<Details>),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Details {
    pub selection: Selection,
    configuration: String,
    publication: PublicationSpec,
    exclusions: Vec<Exclusion>,
    transitive: bool,
    optional: Option<bool>,
}

fn jar(name: &str, ty: &str) -> PublicationSpec {
    PublicationSpec { name: name.into(), ty: ty.into(), extension: ty.into(), classifier: String::new() }
}

impl Definition {
    pub fn capture(selected: &Selection, node: &Node) -> Self {
        let details = Details {
            selection: selected.clone(),
            configuration: node.configuration.clone(),
            publication: node.publication.clone(),
            exclusions: node.exclusions.clone(),
            transitive: node.transitive,
            optional: node.optional,
        };
        let module = &selected.module;
        let key = format!("{}:{}:{}", module.organization, module.name, selected.version);
        let short = match &selected.version_scheme {
            None => Self::Jar(key),
            Some(scheme) => Self::WithScheme([key, scheme.clone()]),
        };
        if short.expand().as_ref().is_ok_and(|d| d == &details) { short } else { Self::Explicit(Box::new(details)) }
    }

    pub fn expand(&self) -> Result<Details> {
        let (key, scheme) = match self {
            Self::Jar(key) => (key, None),
            Self::WithScheme([key, scheme]) => (key, Some(scheme.clone())),
            Self::Explicit(details) => return Ok(*details.clone()),
        };
        let p = maven_parts(key)
            .filter(|p| p.classifier.is_none() && !key.contains('@'))
            .ok_or(Error::Invalid("invalid graph coordinate"))?;
        Ok(Details {
            selection: Selection {
                module: Coordinate {
                    organization: p.group.into(),
                    name: p.artifact.into(),
                    attributes: Default::default(),
                },
                constraint: p.version.into(),
                version: p.version.into(),
                version_scheme: scheme,
                source: SelectionSource::Reconciled,
            },
            configuration: "default(runtime)".into(),
            publication: jar("", ""),
            exclusions: Vec::new(),
            transitive: true,
            optional: None,
        })
    }
}

impl Details {
    pub fn node(self, selection: ModuleId, children: Vec<Edge>) -> Node {
        Node {
            selection,
            children,
            configuration: self.configuration,
            publication: self.publication,
            exclusions: self.exclusions,
            transitive: self.transitive,
            optional: self.optional,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(super) enum Request {
    Exact(String),
    Evicted([String; 2]),
    Managed {
        to: String,
        bom: usize,
    },
    Explicit {
        to: String,
        declared: String,
        managed: Option<Box<Management>>,
        requested: String,
        scheme: Option<String>,
        satisfaction: Satisfaction,
    },
}

impl Request {
    pub fn capture(to: String, edge: &Edge, selected: &Selection, boms: &mut Vec<Bom>) -> Self {
        if let Some(m) = &edge.management
            && let ManagementOrigin::GlobalBom(import) = &m.origin
        {
            let index = boms.iter().position(|b| b == import).unwrap_or(boms.len());
            if Self::managed(edge.target, selected, import) == *edge {
                if index == boms.len() {
                    boms.push(import.clone());
                }
                return Self::Managed { to, bom: index };
            }
        }
        let short = if edge.requested_version == selected.version {
            Self::Exact(to.clone())
        } else {
            Self::Evicted([to.clone(), edge.requested_version.clone()])
        };
        if short.edge(edge.target, selected, &[]).is_ok_and(|e| e == *edge) {
            short
        } else {
            Self::Explicit {
                to,
                declared: edge.declared_version.clone(),
                managed: edge.management.clone(),
                requested: edge.requested_version.clone(),
                scheme: edge.requested_version_scheme.clone(),
                satisfaction: edge.satisfaction,
            }
        }
    }

    pub fn target(&self) -> &str {
        match self {
            Self::Exact(id) | Self::Managed { to: id, .. } | Self::Evicted([id, _]) | Self::Explicit { to: id, .. } => {
                id
            }
        }
    }

    fn managed(target: NodeId, selected: &Selection, import: &Bom) -> Edge {
        Edge {
            target,
            declared_version: String::new(),
            management: Some(Box::new(Management {
                constraint: selected.version.clone(),
                origin: ManagementOrigin::GlobalBom(import.clone()),
            })),
            requested_version: selected.version.clone(),
            requested_version_scheme: selected.version_scheme.clone(),
            satisfaction: Satisfaction::Satisfied,
        }
    }

    pub fn edge(&self, target: NodeId, selected: &Selection, boms: &[Bom]) -> Result<Edge> {
        let (version, scheme, satisfaction) = match self {
            Self::Managed { bom, .. } => {
                return Ok(Self::managed(target, selected, boms.get(*bom).ok_or(Error::Invalid("unknown BOM"))?));
            }
            Self::Exact(_) => (&selected.version, selected.version_scheme.clone(), Satisfaction::Satisfied),
            Self::Evicted([_, v]) => (v, None, Satisfaction::Unsatisfied),
            Self::Explicit { declared, managed, requested, scheme, satisfaction, .. } => {
                return Ok(Edge {
                    target,
                    declared_version: declared.clone(),
                    management: managed.clone(),
                    requested_version: requested.clone(),
                    requested_version_scheme: scheme.clone(),
                    satisfaction: *satisfaction,
                });
            }
        };
        Ok(Edge {
            target,
            declared_version: version.clone(),
            management: None,
            requested_version: version.clone(),
            requested_version_scheme: scheme,
            satisfaction,
        })
    }
}

/// A regular fetch usually returns a JAR for each selection in discovery order.
/// This is only a compression baseline. Never use it directly for restore.
pub(super) fn regular_files(
    nodes: &[Node],
    selections: &[Selection],
    source: &Option<Source>,
) -> Vec<LockedPublication> {
    let mut seen = vec![false; selections.len()];
    nodes
        .iter()
        .filter_map(|n| {
            let index = n.selection.0;
            if std::mem::replace(&mut seen[index], true) {
                return None;
            }
            let selected = &selections[index];
            Some(LockedPublication {
                selection: n.selection,
                publication: jar(&selected.module.name, "jar"),
                file_version: selected.version.clone(),
                source: source.clone(),
                parent: None,
                optional: false,
                outcome: Outcome::Found,
            })
        })
        .collect()
}

/// Only record differences from the ordinary JAR sequence. Extra native siblings
/// are insertions, so one additional classifier doesn't shift every later edit.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Files {
    source: Option<Source>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    optional: Vec<usize>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    siblings: std::collections::BTreeMap<usize, String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    exceptions: std::collections::BTreeMap<usize, LockedPublication>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    take: Option<usize>,
}

impl Files {
    fn sibling(previous: &LockedPublication, index: usize, classifier: &str) -> LockedPublication {
        let mut file = previous.clone();
        file.publication.classifier = classifier.into();
        file.parent = Some(PublicationId(index));
        file.optional = true;
        file
    }

    pub fn capture(fetch: &rustier::lock::LockedFetch) -> Self {
        let files = fetch.publications();
        let graph = fetch.resolution();
        let source = files.first().and_then(|p| p.source.clone());
        let regular = regular_files(graph.nodes(), graph.selections(), &source);
        let mut baseline = regular.iter();
        let mut optional = Vec::new();
        let mut exceptions = std::collections::BTreeMap::new();
        let mut siblings = std::collections::BTreeMap::new();
        for (position, file) in files.iter().enumerate() {
            if file.parent.is_none()
                && let Some(expected) = baseline.next()
            {
                if expected == file {
                    continue;
                }
                if file.optional && *file == (LockedPublication { optional: true, ..expected.clone() }) {
                    optional.push(position);
                    continue;
                }
            }
            let classifier = &file.publication.classifier;
            if position > 0
                && file.parent.is_some()
                && Self::sibling(&files[position - 1], position - 1, classifier) == *file
            {
                siblings.insert(position, classifier.clone());
            } else {
                exceptions.insert(position, file.clone());
            }
        }
        let take = (baseline.len() != 0).then_some(files.len());
        Self { source, optional, siblings, exceptions, take }
    }

    pub fn expand(&self, nodes: &[Node], selections: &[Selection]) -> Result<Vec<LockedPublication>> {
        let mut baseline = regular_files(nodes, selections, &self.source).into_iter();
        let mut optional = self.optional.iter().copied().peekable();
        let mut exceptions = self.exceptions.iter().peekable();
        let mut siblings = self.siblings.iter().peekable();
        let mut files = Vec::new();
        while Some(files.len()) != self.take {
            let position = files.len();
            if let Some((_, classifier)) = siblings.next_if(|(i, _)| **i == position) {
                let previous = files.last().ok_or(Error::Invalid("missing sibling parent"))?;
                files.push(Self::sibling(previous, position - 1, classifier));
            } else if let Some((_, file)) = exceptions.next_if(|(i, _)| **i == position) {
                if file.parent.is_none() {
                    baseline.next();
                }
                files.push(file.clone());
            } else if let Some(mut file) = baseline.next() {
                file.optional = optional.next_if_eq(&position).is_some();
                files.push(file);
            } else {
                break;
            }
        }
        if siblings.next().is_some()
            || optional.next().is_some()
            || exceptions.next().is_some()
            || self.take.is_some_and(|n| n != files.len())
        {
            return Err(Error::Invalid("invalid publication position"));
        }
        Ok(files)
    }
}
