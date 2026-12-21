//! Effective requests are available without a lock. Keep the selected classpaths
//! separate: a flattened lock cannot identify the BOM or parent behind a selection.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use scpk_model::diag::slash_path;
use scpk_model::filter;
use scpk_model::graph::Graph;
use scpk_model::lockfile::{Lockfile, VariantLock};
use scpk_model::workspace::{self, VersionSource, WorkspaceDependency};
use scpk_resolve::install::{self, InstallError};
use serde::Serialize;

use super::DepsError;
use super::ownership::{VersionTarget, maven_module, roots};

#[derive(Debug, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Inventory {
    #[schemars(extend("const" = true))]
    pub ok: bool,
    #[schemars(extend("const" = 1))]
    pub schema_version: u32,
    pub dependencies: Vec<Declaration>,
    pub workspace_dependencies: BTreeMap<String, Vec<WorkspaceDependency>>,
    pub resolution: Resolution,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct Declaration {
    /// Only editable owners have an ID. A managed member has no local pin.
    pub id: Option<String>,
    pub coord: String,
    pub file: String,
    pub path: Vec<String>,
    pub source: String,
    pub current: Option<String>,
    pub consumers: Vec<Consumer>,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Consumer {
    pub variant: String,
    pub scope: &'static str,
    pub maven_module: String,
    pub file: String,
    pub path: Vec<String>,
    pub source: Vec<VersionSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classifier: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// Maven coordinates for a selected artifact, keyed once regardless of how many
/// classpaths reference it. Consumers never have to parse a lock key.
#[derive(Debug, Serialize, schemars::JsonSchema)]
pub struct SelectedArtifact {
    pub group: String,
    pub artifact: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classifier: Option<String>,
    pub extension: String,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum Resolution {
    Missing,
    Stale,
    Current {
        systems: Vec<String>,
        variants: BTreeMap<String, VariantLock>,
        artifacts: BTreeMap<String, SelectedArtifact>,
        /// Available only with lockfile v2. Boot contexts are excluded.
        #[serde(skip_serializing_if = "Option::is_none")]
        graphs: Option<Vec<scpk_resolve::lock_graph::InventoryGraph>>,
    },
}

/// Inspect the workspace without contacting registries, looking for Java or restoring files.
pub fn inventory(start: &Path, filters: &[String], locked: bool) -> Result<Inventory, DepsError> {
    let ws = workspace::load(start)?;
    let graph = Graph::build(&ws)?;
    let cwd = start.canonicalize().map_err(|e| DepsError::Usage(format!("cannot access {}: {e}", start.display())))?;
    let selected = filter::select(&ws, &graph, filters, &cwd)?;
    let resolution = resolution(&ws, &graph, &selected)?;
    if locked && !matches!(resolution, Resolution::Current { .. }) {
        let reason = if matches!(resolution, Resolution::Missing) { "missing" } else { "stale" };
        return Err(DepsError::Command(format!(
            "scpk-lock.yaml is {reason}\n  help: run `scpk install` to refresh it"
        )));
    }

    let mut declarations = BTreeMap::new();
    for (v, dep) in roots(&ws).filter(|(v, _)| selected.contains(&v.id)) {
        let target = VersionTarget::of(&ws, v, dep);
        let coord = dep.coord.to_string();
        let entry = declarations.entry((target.clone(), coord.clone())).or_insert_with(|| Declaration {
            id: (!dep.is_bom_managed()).then(|| target.id(&dep.coord)),
            coord,
            file: slash_path(&target.file),
            path: target.path,
            source: target.source,
            current: (!dep.is_bom_managed()).then(|| dep.version.clone()),
            consumers: Vec::new(),
        });
        entry.consumers.push(Consumer {
            variant: v.id.clone(),
            scope: dep.declaration.scope,
            maven_module: maven_module(v, dep),
            file: slash_path(&dep.declaration.file),
            path: dep.declaration.path().into_iter().map(str::to_owned).collect(),
            source: dep.source.clone(),
            classifier: dep.classifier.clone(),
            kind: dep.kind.clone(),
        });
    }
    let workspace_dependencies = ws
        .variants()
        .filter(|v| selected.contains(&v.id) && !v.workspace_dependencies.is_empty())
        .map(|v| (v.id.clone(), v.workspace_dependencies.clone()))
        .collect();
    Ok(Inventory {
        ok: true,
        schema_version: 1,
        dependencies: declarations.into_values().collect(),
        workspace_dependencies,
        resolution,
        warnings: ws.warnings,
    })
}

fn resolution(ws: &workspace::Workspace, graph: &Graph, selected: &BTreeSet<String>) -> Result<Resolution, DepsError> {
    let Some(mut lock) = Lockfile::read(&ws.root).map_err(InstallError::from)? else {
        return Ok(Resolution::Missing);
    };
    if !install::variant_inputs_current(ws, graph, &lock)? {
        return Ok(Resolution::Stale);
    }
    let graphs = scpk_resolve::lock_graph::inventory(&lock, selected).map_err(InstallError::from)?;
    lock.variants.retain(|id, _| selected.contains(id));
    let mut artifacts = BTreeMap::new();
    for key in lock.variants.values().flat_map(VariantLock::classpaths).flat_map(|cp| cp.artifact_keys()) {
        if artifacts.contains_key(key) {
            continue;
        }
        let parts = scpk_resolve::resolver::maven_parts(key)
            .ok_or_else(|| DepsError::Command(format!("invalid artifact key `{key}` in scpk-lock.yaml")))?;
        artifacts.insert(
            key.to_owned(),
            SelectedArtifact {
                group: parts.group.to_owned(),
                artifact: parts.artifact.to_owned(),
                version: parts.version.to_owned(),
                classifier: parts.classifier.map(str::to_owned),
                extension: parts.ext.to_owned(),
            },
        );
    }
    Ok(Resolution::Current { systems: lock.systems, variants: lock.variants, artifacts, graphs })
}
