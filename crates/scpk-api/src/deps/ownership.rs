//! Dependency occurrences retain their own scopes and declarations. Group writes
//! by the one version entry they would change, across the entire workspace.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use scpk_model::coord::Coord;
use scpk_model::diag::slash_path;
use scpk_model::version::VersionSpec;
use scpk_model::workspace::{DeclarationOwner, Dependency, Variant, VersionSource, Workspace};

use super::update::UpdateChange;
use super::{DepsError, matches_dep_filter};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum VersionOwner {
    Module,
    Workspace,
    Catalog,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct VersionTarget {
    pub file: PathBuf,
    pub path: Vec<String>,
    pub source: String,
    pub owner: VersionOwner,
}

impl VersionTarget {
    // A version bump (or a formatting edit) must not change the identity.
    // Encode the tuple structurally so delimiters in keys and paths cannot alias.
    pub(super) fn id(&self, coord: &Coord) -> String {
        let key =
            serde_json::to_vec(&(slash_path(&self.file), &self.path, coord.to_string())).expect("strings serialize");
        format!("dep1-{}", scpk_fs::fs_util::sha256_hex(&key))
    }

    pub(super) fn of(ws: &Workspace, v: &Variant, dep: &Dependency) -> Self {
        if let Some(VersionSource::Catalog { name, .. }) = dep.source.last() {
            let (path, source) = if name == "default" {
                (vec!["catalog".into()], "catalog".into())
            } else {
                (vec!["catalogs".into(), name.clone()], format!("catalog:{name}"))
            };
            return Self {
                file: ws.setting_file(&super::catalog_key(name)).into(),
                path,
                source,
                owner: VersionOwner::Catalog,
            };
        }
        let decl = &dep.declaration;
        let source = match &decl.owner {
            DeclarationOwner::Module => v.module.clone(),
            DeclarationOwner::Preset(name) => format!("presets.{name}"),
            DeclarationOwner::Workspace => "workspace.boms".into(),
            DeclarationOwner::Bundle { name, .. } => format!("bundles.{name}"),
        };
        Self {
            file: decl.file.clone(),
            path: decl.path().into_iter().map(str::to_owned).collect(),
            source,
            owner: if decl.owner == DeclarationOwner::Module { VersionOwner::Module } else { VersionOwner::Workspace },
        }
    }
}

#[derive(Default)]
pub(super) struct ScopeConsumers {
    pub variants: BTreeSet<String>,
    pub bundles: BTreeSet<String>,
    pub maven_modules: BTreeSet<String>,
}

pub(super) struct DepGroup {
    pub target: VersionTarget,
    pub coord: Coord,
    pub current: String,
    pub variants: BTreeSet<String>,
    pub bundles: BTreeSet<String>,
    pub maven_modules: BTreeSet<String>,
    pub scopes: BTreeMap<&'static str, ScopeConsumers>,
}

pub(super) fn maven_module(v: &Variant, dep: &Dependency) -> String {
    let artifact = match &v.scala {
        Some(s) => dep.coord.artifact_name(&s.full, v.platform),
        None => dep.coord.name.clone(),
    };
    format!("{}:{}", dep.coord.org, artifact)
}

pub(super) fn roots(ws: &Workspace) -> impl Iterator<Item = (&Variant, &Dependency)> {
    ws.variants().flat_map(|v| v.dependencies.iter().chain(&v.compiler_plugins).chain(&v.boms).map(move |d| (v, d)))
}

/// An explicit `add --catalog` pin can change consumers outside the edited
/// YAML blocks. Reusing the existing version or adding a new key is safe.
pub(super) fn check_catalog_pin(
    ws: &Workspace,
    selected: &BTreeSet<&str>,
    catalog: &str,
    coord: &Coord,
    version: &str,
) -> Result<(), DepsError> {
    // A module-local add may reuse a catalog version but cannot repin even
    // an unused bundle. Its workspace owner survives every local edit.
    let key = coord.to_string();
    let entries = if catalog == "default" { Some(&ws.config.catalog) } else { ws.config.catalogs.get(catalog) };
    if entries.and_then(|e| e.get(&key)).is_none_or(|v| v.as_str() == version) {
        return Ok(());
    }
    for (name, bundle) in &ws.config.bundles {
        let shared = bundle.members().any(|(member, spec)| {
            member == key && matches!(VersionSpec::parse(spec), Ok(VersionSpec::Catalog {catalog: c}) if c.as_deref().unwrap_or("default") == catalog)
        });
        if shared {
            return Err(DepsError::Usage(format!(
                "changing `{coord}` in catalog `{catalog}` would also change workspace bundle `{name}`; use a workspace-wide update"
            )));
        }
    }
    for (v, dep) in roots(ws) {
        if &dep.coord == coord
            && let Some(VersionSource::Catalog { name, declared }) = dep.source.last()
            && name == catalog
            && declared != version
            && !selected.contains(v.id.as_str())
        {
            return Err(DepsError::Usage(format!(
                "changing `{coord}` in catalog `{catalog}` would also affect excluded variant `{}`",
                v.id
            )));
        }
    }
    Ok(())
}

/// A managed member can coexist with an editable pin for the same artifact.
pub(super) fn managed_members<'a>(
    ws: &'a Workspace,
    selected: &BTreeSet<String>,
    filters: &[String],
) -> indexmap::IndexSet<&'a Coord> {
    roots(ws)
        .filter(|(v, dep)| selected.contains(&v.id) && dep.is_bom_managed() && matches_dep_filter(&dep.coord, filters))
        .map(|(_, dep)| &dep.coord)
        .collect()
}

pub(super) fn managed_warning(coord: &Coord) -> String {
    format!("the BOM-managed request for {coord} has no local version. Update the imported BOM to change it")
}

/// Gather all consumers before filtering. A single module or even a single
/// variant may use one catalog entry in several distinct classpaths.
pub(super) fn collect_dep_groups(ws: &Workspace, selected: &BTreeSet<String>, dep_filters: &[String]) -> Vec<DepGroup> {
    let mut map = BTreeMap::new();
    for (v, dep) in roots(ws) {
        // Update the BOM import itself. The member has no editable version.
        if dep.is_bom_managed() || !matches_dep_filter(&dep.coord, dep_filters) {
            continue;
        }
        let target = VersionTarget::of(ws, v, dep);
        let g = map.entry((target.clone(), dep.coord.to_string())).or_insert_with(|| DepGroup {
            target,
            coord: dep.coord.clone(),
            current: dep.version.clone(),
            variants: BTreeSet::new(),
            bundles: BTreeSet::new(),
            maven_modules: BTreeSet::new(),
            scopes: BTreeMap::new(),
        });
        g.variants.insert(v.id.clone());
        g.bundles.extend(dep.bundle().map(str::to_owned));
        if selected.contains(&v.id) {
            let module = maven_module(v, dep);
            g.maven_modules.insert(module.clone());
            let scope = g.scopes.entry(dep.declaration.scope).or_default();
            scope.maven_modules.insert(module);
            scope.variants.insert(v.id.clone());
            scope.bundles.extend(dep.bundle().map(str::to_owned));
        }
    }
    map.into_values().filter(|g| !g.scopes.is_empty()).collect()
}

/// Use the same ambiguity check for discovery and guarded writes.
pub(super) fn declaration_indices(groups: &[DepGroup]) -> Result<BTreeMap<String, usize>, DepsError> {
    let mut by_id = BTreeMap::new();
    for (index, group) in groups.iter().enumerate() {
        let id = group.target.id(&group.coord);
        if by_id.insert(id.clone(), index).is_some() {
            return Err(DepsError::Usage(format!("ambiguous declaration `{id}`")));
        }
    }
    Ok(by_id)
}

impl DepGroup {
    /// An explicit selection never transfers ownership, even if it includes all consumers.
    pub fn editable(
        &self,
        selected: &BTreeSet<String>,
        explicit: bool,
        warnings: &mut Vec<String>,
    ) -> Result<bool, DepsError> {
        let reason = if self.target.owner != VersionOwner::Module {
            format!("owned by workspace setting `{}`", self.target.source)
        } else if !self.variants.is_subset(selected) {
            let excluded = self.variants.difference(selected).cloned().collect::<Vec<_>>();
            format!("also used by excluded variants {}", excluded.join(", "))
        } else {
            return Ok(true);
        };
        let message = format!(
            "`{}` in {} ({}) is {reason}; omit --filter to edit it workspace-wide",
            self.coord,
            slash_path(&self.target.file),
            self.target.path.join(".")
        );
        if explicit {
            return Err(DepsError::Usage(format!("cannot change {message}")));
        }
        warnings.push(format!("skipping {message}"));
        Ok(false)
    }
}

/// Compare each root occurrence, including the roots the plan must leave alone.
/// Scopes distinguish requests for different versions of the same coordinate.
pub(super) fn verify_versions(
    before: &Workspace,
    after: &Workspace,
    changes: &[UpdateChange],
) -> Result<(), DepsError> {
    let expected: BTreeMap<_, _> = changes.iter().map(|c| ((&c.file, &c.path, &c.coord), &c.to)).collect();
    let mut actual = roots(after);
    for (v, dep) in roots(before) {
        let target = VersionTarget::of(before, v, dep);
        let file = slash_path(&target.file);
        let coord = dep.coord.to_string();
        let version = expected.get(&(&file, &target.path, &coord)).copied().unwrap_or(&dep.version);
        if !actual.next().is_some_and(|(new_v, new)| {
            v.id == new_v.id
                && dep.coord == new.coord
                && dep.declaration == new.declaration
                && dep.bundle() == new.bundle()
                && &new.version == version
                && VersionTarget::of(after, new_v, new) == target
        }) {
            return Err(DepsError::Command(format!(
                "dependency edit verification failed for {} {} `{coord}`: expected {version} from {file} ({})",
                v.id,
                dep.declaration.scope,
                target.path.join(".")
            )));
        }
    }
    if actual.next().is_some() {
        return Err(DepsError::Command("dependency edit introduced unexpected declarations".into()));
    }
    Ok(())
}
