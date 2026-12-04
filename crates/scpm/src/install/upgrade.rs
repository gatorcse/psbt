use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Mutex;

use crate::coord::CrossKind;
use crate::lockfile::CatalogSelection;
use crate::repo::{self, Repo};
use crate::semver::{Range, latest_release};
use crate::version::VersionSpec;
use crate::workspace::{Dependency, Variant, Workspace};

use super::plan::{artifact_name, versioned};
use super::{InstallError, with_notice};

pub(super) struct Selector<'a> {
    pub(super) repos: &'a [Repo],
    pub(super) cache: &'a Path,
    pub(super) previous: &'a BTreeMap<String, CatalogSelection>,
    pub(super) catalogs: Mutex<BTreeMap<String, CatalogSelection>>,
    pub(super) listed: Mutex<HashMap<String, Vec<String>>>,
    pub(super) sidecar: &'a LazySidecar<'a>,
}

/// The resolver sidecar, started at the first request that needs it and used for the rest of
/// the command (design §5.2.1, "Lifecycle"), or borrowed from a persistent [`ResolverSlot`] in
/// `scpm bsp` / `scpm mcp` (issue #61).
pub(crate) struct LazySidecar<'a> {
    machine: &'a crate::machine::Machine,
    repos: &'a [Repo],
    slot: Option<&'a crate::resolver::ResolverSlot>,
    verify: bool,
    cell: std::cell::OnceCell<crate::resolver::Sidecar>,
}

impl<'a> LazySidecar<'a> {
    pub(super) fn new(
        machine: &'a crate::machine::Machine,
        repos: &'a [Repo],
        slot: Option<&'a crate::resolver::ResolverSlot>,
        verify: bool,
    ) -> Self {
        LazySidecar { machine, repos, slot, verify, cell: std::cell::OnceCell::new() }
    }

    fn check_proxies(&self) -> Result<(), InstallError> {
        // A repository that needs an unusable environment proxy fails up front.
        if let Some(p) = &self.machine.proxy {
            for r in self.repos {
                p.route(r.fetch_url()).map_err(|e| InstallError::Repo(repo::RepoError::Config(e)))?;
            }
        }
        Ok(())
    }

    pub(super) fn run<T>(
        &self,
        mut f: impl FnMut(&crate::resolver::Sidecar) -> Result<T, crate::resolver::ResolverError>,
    ) -> Result<T, InstallError> {
        self.check_proxies()?;
        if let Some(slot) = self.slot {
            return slot.run_with_verify(self.machine, self.repos, self.verify, f).map_err(InstallError::from);
        }
        let s = match self.cell.get() {
            Some(s) => s,
            None => {
                let started = crate::resolver::Sidecar::start_with_verify(self.machine, self.repos, self.verify)?;
                self.cell.get_or_init(|| started)
            }
        };
        f(s).map_err(InstallError::from)
    }

    /// Stops the one-shot sidecar if one was started; a persistent slot stays alive.
    pub(super) fn finish(self) {
        if let Some(sidecar) = self.cell.into_inner() {
            sidecar.shutdown();
        }
    }
}

impl Selector<'_> {
    /// Returns the exact version to request for `dep` in `variant`.
    pub(super) fn select(&self, variant: &Variant, dep: &Dependency) -> Result<String, InstallError> {
        let range = match &dep.version {
            VersionSpec::Exact { version } => return Ok(version.clone()),
            VersionSpec::Range { range } => range,
            other => unreachable!("catalog and workspace specs are resolved when loading: {other}"),
        };
        let parsed =
            Range::parse(range).map_err(|e| InstallError::Resolve(format!("{}: {}: {e}", variant.id, dep.coord)))?;
        let catalog_key = catalog_key(variant, dep);
        if let Some(key) = &catalog_key {
            if let Some(sel) = crate::lock(&self.catalogs).get(key) {
                return Ok(sel.version.clone());
            }
            if let Some(prev) = self.previous.get(key).filter(|p| &p.range == range) {
                crate::lock(&self.catalogs).insert(key.clone(), prev.clone());
                return Ok(prev.version.clone());
            }
        }
        let artifact = artifact_name(variant, &dep.coord);
        let list_key = format!("{}:{artifact}", dep.coord.org);
        let versions = {
            let cached = crate::lock(&self.listed).get(&list_key).cloned();
            match cached {
                Some(v) => v,
                None => {
                    // Only the repositories its group comes from are asked (design §5.4).
                    let allowed: Vec<Repo> =
                        repo::allowed_repos(self.repos, &dep.coord.org).into_iter().cloned().collect();
                    if allowed.is_empty() {
                        return Err(InstallError::Resolve(format!(
                            "{}: {}: {}",
                            variant.id,
                            dep.coord,
                            repo::no_repository_for(&dep.coord.org)
                        )));
                    }
                    // Contacting the repositories: an ignored setting of another tool may be why it fails.
                    // The sidecar routes by `exclusiveGroups`/`alsoServes` itself, so it gets every repository.
                    let v = self
                        .sidecar
                        .run(|s| s.list_versions(&list_key, self.repos, self.cache))
                        .map_err(|e| with_notice(e, self.repos, true))?;
                    crate::lock(&self.listed).insert(list_key.clone(), v.clone());
                    v
                }
            }
        };
        let chosen = parsed.select(versions.iter().map(String::as_str)).ok_or_else(|| {
            InstallError::Resolve(format!(
                "{}: no version of {}:{artifact} matches `{range}` (latest release: {})",
                variant.id,
                dep.coord.org,
                latest_release(versions.iter().map(String::as_str)).unwrap_or("none found")
            ))
        })?;
        if let Some(key) = catalog_key {
            crate::lock(&self.catalogs)
                .insert(key, CatalogSelection { range: range.clone(), version: chosen.to_string() });
        }
        Ok(chosen.to_string())
    }
}

/// `<catalog>/<key>@<platform>-<scala binary>` for catalog references, else `None`. A Java
/// coordinate (`org:name`) names the same artifact on every Scala version, so it gets one
/// selection per platform (`@<platform>-java`).
pub(super) fn catalog_key(variant: &Variant, dep: &Dependency) -> Option<String> {
    let VersionSpec::Catalog { catalog } = VersionSpec::parse(&dep.spec) else { return None };
    let binary = match &variant.scala {
        Some(s) if dep.coord.cross != CrossKind::Java => s.binary.as_str(),
        _ => "java",
    };
    Some(format!("{}/{}@{}-{binary}", catalog.as_deref().unwrap_or("default"), dep.coord, variant.platform))
}

/// Locks written before Java coordinates shared one catalog selection keyed them by the
/// variant's Scala version. Moves such selections to the shared key (when it has none yet), so
/// they survive pruning and are honoured: a range is never re-selected implicitly (§5.5).
///
/// Legacy selections of one coordinate for different Scala versions can disagree. They can't
/// all survive under one shared key, so the first (in variant order) is kept and the others
/// are named in a warning: those variants move to the shared version on their next re-lock.
pub(super) fn migrate_catalog_keys(
    ws: &Workspace,
    catalogs: &mut BTreeMap<String, CatalogSelection>,
    warnings: &mut Vec<String>,
) {
    let mut migrated: BTreeMap<String, String> = BTreeMap::new();
    for v in ws.variants() {
        for dep in versioned(v) {
            let (Some(key), Some(legacy)) = (catalog_key(v, dep), legacy_catalog_key(v, dep)) else { continue };
            let Some(sel) = catalogs.get(&legacy).cloned() else { continue };
            match catalogs.get(&key) {
                None => {
                    catalogs.insert(key.clone(), sel);
                    migrated.insert(key, legacy);
                }
                // Also when the shared key came from elsewhere (e.g. a Java-only module): the
                // legacy selection is about to be pruned either way.
                Some(shared) if shared.version != sel.version => {
                    let warning = format!(
                        "{}: the lock selected {} for {} (`{legacy}`) and {} (`{}`); Java coordinates now share one selection, so {} moves to {} when it re-locks",
                        dep.coord,
                        sel.version,
                        v.id,
                        shared.version,
                        migrated.get(&key).unwrap_or(&key),
                        v.id,
                        shared.version
                    );
                    if !warnings.contains(&warning) {
                        warnings.push(warning);
                    }
                }
                Some(_) => {}
            }
        }
    }
}

/// The pre-sharing catalog key of a Java coordinate in a Scala variant, if it differs.
pub(super) fn legacy_catalog_key(variant: &Variant, dep: &Dependency) -> Option<String> {
    let VersionSpec::Catalog { catalog } = VersionSpec::parse(&dep.spec) else { return None };
    let scala = variant.scala.as_ref().filter(|_| dep.coord.cross == CrossKind::Java)?;
    Some(format!("{}/{}@{}-{}", catalog.as_deref().unwrap_or("default"), dep.coord, variant.platform, scala.binary))
}
