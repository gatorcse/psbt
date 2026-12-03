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
    pub(super) reselect_catalogs: std::collections::BTreeSet<String>,
    pub(super) catalogs: Mutex<BTreeMap<String, CatalogSelection>>,
    pub(super) listed: Mutex<HashMap<String, Vec<String>>>,
    pub(super) sidecar: &'a LazySidecar<'a>,
}

/// The resolver sidecar, started at the first request that needs it and used for the rest of
/// the command (design §5.2.1, "Lifecycle").
pub(crate) struct LazySidecar<'a> {
    machine: &'a crate::machine::Machine,
    repos: &'a [Repo],
    cell: std::cell::OnceCell<crate::resolver::Sidecar>,
}

impl<'a> LazySidecar<'a> {
    pub(super) fn new(machine: &'a crate::machine::Machine, repos: &'a [Repo]) -> Self {
        LazySidecar { machine, repos, cell: std::cell::OnceCell::new() }
    }

    pub(super) fn get(&self) -> Result<&crate::resolver::Sidecar, InstallError> {
        if let Some(s) = self.cell.get() {
            return Ok(s);
        }
        // A repository that needs an unusable environment proxy fails up front.
        if let Some(p) = &self.machine.proxy {
            for r in self.repos {
                p.route(r.fetch_url()).map_err(|e| InstallError::Repo(repo::RepoError::Config(e)))?;
            }
        }
        let started = crate::resolver::Sidecar::start(self.machine)?;
        Ok(self.cell.get_or_init(|| started))
    }

    /// Stops the sidecar if it was started.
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
            if !self.reselect_catalogs.contains(key)
                && let Some(prev) = self.previous.get(key).filter(|p| &p.range == range)
            {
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
                    // The sidecar routes by `groups` itself, so it gets every repository.
                    let v = self
                        .sidecar
                        .get()?
                        .list_versions(&list_key, self.repos, self.cache)
                        .map_err(|e| with_notice(e.into(), self.repos, true))?;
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

/// `<catalog>/<key>@<platform>-<scala>` for catalog references, else `None`:
/// - `CrossKind::Java` (`org:name`) names the same artifact on every Scala version -> `@<platform>-java`.
/// - `CrossKind::Binary` (`org::name`) is shared per Scala binary version -> `@<platform>-<binary>`.
/// - `CrossKind::Full` (`org:::name`) is published per exact Scala version -> `@<platform>-<full>`.
pub(super) fn catalog_key(variant: &Variant, dep: &Dependency) -> Option<String> {
    let VersionSpec::Catalog { catalog } = VersionSpec::parse(&dep.spec) else { return None };
    let scala_key = match (&variant.scala, dep.coord.cross) {
        (Some(s), CrossKind::Full) => s.full.as_str(),
        (Some(s), CrossKind::Binary) => s.binary.as_str(),
        _ => "java",
    };
    Some(format!("{}/{}@{}-{scala_key}", catalog.as_deref().unwrap_or("default"), dep.coord, variant.platform))
}

/// Migrates legacy catalog selection keys in existing lockfiles:
/// - Java coordinates (`org:name`) previously keyed by Scala binary version move to the shared
///   `@<platform>-java` key (warning if legacy selections disagree across Scala versions).
/// - Full cross-version coordinates (`org:::name`) previously keyed by Scala binary version move
///   to `@<platform>-<full>` ONLY when unambiguous (a single full Scala version in the workspace
///   maps from that legacy key); if multiple full Scala versions share the same legacy key, it is
///   not migrated to any single consumer and a warning is emitted instead.
pub(super) fn migrate_catalog_keys(
    ws: &Workspace,
    catalogs: &mut BTreeMap<String, CatalogSelection>,
    warnings: &mut Vec<String>,
) {
    // Track how many distinct new keys map from each legacy `CrossKind::Full` key so an ambiguous
    // legacy key (e.g. `@jvm-3` shared by both Scala 3.3.4 and 3.5.0) is never migrated to only
    // one consumer.
    let mut full_legacy_targets: BTreeMap<String, std::collections::BTreeSet<String>> = BTreeMap::new();
    for v in ws.variants() {
        for dep in versioned(v) {
            if dep.coord.cross == CrossKind::Full
                && let (Some(key), Some(legacy)) = (catalog_key(v, dep), legacy_catalog_key(v, dep))
            {
                full_legacy_targets.entry(legacy).or_default().insert(key);
            }
        }
    }

    let mut migrated: BTreeMap<String, String> = BTreeMap::new();
    for v in ws.variants() {
        for dep in versioned(v) {
            let (Some(key), Some(legacy)) = (catalog_key(v, dep), legacy_catalog_key(v, dep)) else { continue };
            let Some(sel) = catalogs.get(&legacy).cloned() else { continue };
            if dep.coord.cross == CrossKind::Full {
                let target_count = full_legacy_targets.get(&legacy).map_or(0, std::collections::BTreeSet::len);
                if target_count > 1 {
                    let warning = format!(
                        "{}: the lock has a legacy catalog selection `{legacy}` ({}) shared by multiple full Scala versions; \
                         full cross-version (`:::`) coordinates are now keyed by full Scala version, so each variant will select its own version when it re-locks",
                        dep.coord, sel.version
                    );
                    if !warnings.contains(&warning) {
                        warnings.push(warning);
                    }
                    continue;
                }
                if !catalogs.contains_key(&key) {
                    catalogs.insert(key.clone(), sel);
                    migrated.insert(key, legacy);
                }
                continue;
            }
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

/// The pre-migration catalog key of a Java or full cross-version coordinate in a Scala variant,
/// if it differs from [`catalog_key`].
pub(super) fn legacy_catalog_key(variant: &Variant, dep: &Dependency) -> Option<String> {
    let VersionSpec::Catalog { catalog } = VersionSpec::parse(&dep.spec) else { return None };
    let scala = variant.scala.as_ref()?;
    match dep.coord.cross {
        CrossKind::Java => Some(format!(
            "{}/{}@{}-{}",
            catalog.as_deref().unwrap_or("default"),
            dep.coord,
            variant.platform,
            scala.binary
        )),
        CrossKind::Full if scala.binary != scala.full => Some(format!(
            "{}/{}@{}-{}",
            catalog.as_deref().unwrap_or("default"),
            dep.coord,
            variant.platform,
            scala.binary
        )),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load_ws(files: &[(&str, &str)]) -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::tempdir().unwrap();
        for (rel, content) in files {
            let p = dir.path().join(rel);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&p, content).unwrap();
        }
        let ws = crate::workspace::load(dir.path()).unwrap();
        (dir, ws)
    }

    #[test]
    fn full_cross_catalog_key_uses_full_scala_version_and_avoids_ambiguous_migration() {
        let (_dir, ws) = load_ws(&[
            (
                "scpm-workspace.yaml",
                "modules: ['modules/*']\ncatalog:\n  org.example:::plug: '^1.0.0'\n  org.example::lib: '^1.0.0'\n  org.example:java: '^1.0.0'\n",
            ),
            (
                "modules/a/scpm.yaml",
                "scala: 3.3.4\ndependencies:\n  org.example::lib: catalog\n  org.example:java: catalog\ncompilerPlugins:\n  org.example:::plug: catalog\n",
            ),
            (
                "modules/b/scpm.yaml",
                "scala: 3.5.0\ndependencies:\n  org.example::lib: catalog\n  org.example:java: catalog\ncompilerPlugins:\n  org.example:::plug: catalog\n",
            ),
        ]);
        let va = ws.variant("a@jvm-3").unwrap();
        let vb = ws.variant("b@jvm-3").unwrap();

        // Full cross (`:::`) gets distinct keys per full Scala version; binary (`::`) and Java (`:`) share.
        assert_eq!(catalog_key(va, &va.compiler_plugins[0]).as_deref(), Some("default/org.example:::plug@jvm-3.3.4"));
        assert_eq!(catalog_key(vb, &vb.compiler_plugins[0]).as_deref(), Some("default/org.example:::plug@jvm-3.5.0"));
        assert_eq!(catalog_key(va, &va.dependencies[0]), catalog_key(vb, &vb.dependencies[0]));
        assert_eq!(catalog_key(va, &va.dependencies[1]).as_deref(), Some("default/org.example:java@jvm-java"));
        assert_eq!(catalog_key(va, &va.dependencies[1]), catalog_key(vb, &vb.dependencies[1]));

        // Ambiguous legacy `@jvm-3` shared by 3.3.4 and 3.5.0 is NOT migrated to either consumer.
        let mut catalogs = BTreeMap::from([(
            "default/org.example:::plug@jvm-3".to_string(),
            CatalogSelection { range: "^1.0.0".into(), version: "1.2.0".into() },
        )]);
        let mut warnings = Vec::new();
        migrate_catalog_keys(&ws, &mut catalogs, &mut warnings);
        assert!(!catalogs.contains_key("default/org.example:::plug@jvm-3.3.4"));
        assert!(!catalogs.contains_key("default/org.example:::plug@jvm-3.5.0"));
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("full Scala versions"), "{warnings:?}");

        // Unambiguous single full Scala version IS migrated cleanly.
        let (_dir2, ws_single) = load_ws(&[(
            "scpm.yaml",
            "name: solo\nscala: 3.5.0\ncatalog:\n  org.example:::plug: '^1.0.0'\ncompilerPlugins:\n  org.example:::plug: catalog\n",
        )]);
        let mut catalogs2 = BTreeMap::from([(
            "default/org.example:::plug@jvm-3".to_string(),
            CatalogSelection { range: "^1.0.0".into(), version: "1.2.0".into() },
        )]);
        let mut warnings2 = Vec::new();
        migrate_catalog_keys(&ws_single, &mut catalogs2, &mut warnings2);
        assert_eq!(catalogs2["default/org.example:::plug@jvm-3.5.0"].version, "1.2.0");
        assert!(warnings2.is_empty());
    }
}
