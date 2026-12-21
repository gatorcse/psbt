use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use crate::fetch::FetchItem;
use crate::repo::{self, Auth, Repo};
use scpk_fs::cache;
use scpk_fs::fs_util;
use scpk_model::lockfile::{ArtifactLock, ClasspathEntry, ClasspathKind, Lockfile, ProjectedLock};
use scpk_model::workspace::Workspace;

use super::{InstallError, RestoreSystems, projection_with_host, repositories};

/// Keep the primary system's view even when the download set spans several systems.
#[derive(Debug)]
pub(super) struct RestorePlan {
    pub lock: ProjectedLock,
    pub keys: BTreeSet<String>,
    pub outside_note: Option<String>,
}

pub(super) fn restore_plan(
    lock: &Lockfile,
    host: &str,
    restore: &RestoreSystems,
    notes: &mut Vec<String>,
) -> Result<RestorePlan, InstallError> {
    let target = match restore {
        RestoreSystems::Only(system) | RestoreSystems::MetadataOnly(system) => system.as_str(),
        _ => host,
    };
    let (view, outside_note) = projection_with_host(lock, target, Some(host))?;
    if matches!(restore, RestoreSystems::MetadataOnly(_)) {
        return Ok(RestorePlan { lock: view, keys: BTreeSet::new(), outside_note });
    }
    notes.extend(outside_note);
    let mut keys: BTreeSet<String> = view.referenced_artifacts().into_iter().map(str::to_string).collect();
    let others = match restore {
        RestoreSystems::Also(others) => others.as_slice(),
        RestoreSystems::All => lock.systems.as_slice(),
        _ => &[],
    };
    for system in others.iter().filter(|s| *s != target) {
        let (other, note) = projection_with_host(lock, system, Some(host))?;
        notes.extend(note);
        keys.extend(other.referenced_artifacts().into_iter().map(str::to_string));
    }
    Ok(RestorePlan { lock: view, keys, outside_note: None })
}

/// The configured repositories serving `url`, matched against where they are downloaded from
/// (their mirror, if any), so a mirror maps back to repository ids. The longest prefix wins;
/// repositories sharing a mirror all match, in resolution order.
pub(super) fn repos_for_url<'a>(repos: &'a [Repo], url: &str) -> Vec<&'a Repo> {
    let matching = repos.iter().filter(|r| url.starts_with(r.fetch_url()));
    let longest = matching.clone().map(|r| r.fetch_url().len()).max().unwrap_or(0);
    matching.filter(|r| r.fetch_url().len() == longest).collect()
}

#[cfg(test)]
pub(super) fn repo_for_url<'a>(repos: &'a [Repo], url: &str) -> Option<&'a Repo> {
    repos_for_url(repos, url).first().copied()
}

/// How the fetcher reaches a repository: its credentials (read lazily; an error only matters
/// if something must be downloaded) and the `user@` segment coursier uses in cache paths.
pub(crate) struct RepoAccess {
    auth: Result<Option<Auth>, String>,
    cache_user: CacheUser,
}

enum CacheUser {
    Anonymous,
    Known(String),
    /// Configured basic auth whose user variable is not set: find the file under any user.
    Unknown,
}

/// `shared` is what the resolver sends too ([`repo::shared_credentials`]): the repository's
/// own credentials, or another repository's on its origin.
pub(super) fn repo_access(repo: &Repo, shared: Option<Auth>) -> RepoAccess {
    if let Some(auth) = shared {
        let cache_user = CacheUser::Known(auth.user().to_string());
        return RepoAccess { auth: Ok(Some(auth)), cache_user };
    }
    if repo.credentials.is_some() {
        let cache_user = match repo.configured_user() {
            Some(user) => CacheUser::Known(user),
            None => CacheUser::Unknown,
        };
        return RepoAccess { auth: repo.auth().map_err(|e| e.to_string()), cache_user };
    }
    RepoAccess { auth: Ok(None), cache_user: CacheUser::Anonymous }
}

/// Builds per-repository [`RepoAccess`] for `repos`, applying origin credential sharing.
pub(crate) fn repo_access_map<'a>(
    repos: &'a [Repo],
    warnings: Option<&mut Vec<String>>,
) -> HashMap<&'a str, RepoAccess> {
    // Origins with different credentials stop resolution; here each repository on such an origin
    // keeps its own, and every other origin still shares its credentials.
    let found = repo::credential_sources(repos, &|var| std::env::var(var).ok(), &mut Vec::new());
    if let Some(warnings) = warnings {
        for clash in &found.clashes {
            warnings.push(format!("{}; restoring sends each repository there its own", clash.with_help_inline()));
        }
    }
    repos.iter().zip(found.sources).map(|(r, s)| (r.id.as_str(), repo_access(r, s.map(|(_, auth)| auth)))).collect()
}

/// Builds deduplicated [`FetchItem`] sources for `maven_path` across `repos_in_order`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn repo_sources<'a>(
    key: &str,
    maven_path: &str,
    sha256: &str,
    size: u64,
    repos_in_order: impl Iterator<Item = &'a Repo>,
    access: &HashMap<&str, RepoAccess>,
    cache: &Path,
    verify_cached: bool,
    cache_verdict: bool,
) -> Result<Vec<FetchItem>, String> {
    let mut sources: Vec<FetchItem> = Vec::new();
    for repo in repos_in_order {
        // A mirror only changes where the bytes come from; repositories sharing one are one source.
        let url = format!("{}{maven_path}", repo.fetch_url());
        if sources.iter().any(|s| s.url == url) {
            continue;
        }
        let bad_url = || format!("{key}: {url} has no place in the coursier cache");
        let access = &access[repo.id.as_str()];
        let mut item_verify_cached = verify_cached;
        let dest = match &access.cache_user {
            CacheUser::Anonymous => cache::cache_path(cache, &url, None).ok_or_else(bad_url)?,
            CacheUser::Known(user) => cache::cache_path(cache, &url, Some(user)).ok_or_else(bad_url)?,
            CacheUser::Unknown => match cache::cached_with_any_user(cache, &url) {
                Some(found) => {
                    item_verify_cached = true;
                    found
                }
                None => cache::cache_path(cache, &url, None).ok_or_else(bad_url)?,
            },
        };
        sources.push(FetchItem {
            key: key.to_string(),
            url,
            dest,
            sha256: sha256.to_string(),
            size,
            auth: access.auth.clone(),
            verify_cached: item_verify_cached,
            cache_verdict,
            fallbacks: Vec::new(),
        });
    }
    Ok(sources)
}

/// Picks an already-cached copy from `sources` (promoting it to index 0) when present and valid.
/// Returns `true` if a cached copy was chosen.
pub(crate) fn promote_cached_source(
    sources: &mut Vec<FetchItem>,
    sha256: &str,
    size: u64,
    verify: bool,
    trust_primary_by_size: bool,
    mut hash_file: impl FnMut(&Path) -> std::io::Result<String>,
) -> bool {
    let mut chosen = None;
    for (i, s) in sources.iter_mut().enumerate() {
        let Ok(meta) = std::fs::metadata(&s.dest) else {
            continue;
        };
        if meta.len() != size {
            if (i > 0 || !trust_primary_by_size) && fs_util::has_verdict(&s.dest) {
                fs_util::remove_verdict(&s.dest);
            }
            continue;
        }
        if (i == 0 && trust_primary_by_size)
            || fs_util::verify_cached_sha256_with(&s.dest, &meta, sha256, verify, &mut hash_file)
        {
            chosen = Some(i);
            break;
        }
        // A same-size copy at a fallback path did not match: never trust it by size alone.
        s.verify_cached = true;
    }
    if let Some(i) = chosen {
        let cached = sources.remove(i);
        sources.insert(0, cached);
        return true;
    }
    false
}

/// Every artifact the universal lock references, as download instructions across all systems.
pub fn fetch_items(
    lock: &Lockfile,
    repos: &[Repo],
    cache: &Path,
    warnings: &mut Vec<String>,
) -> Result<Vec<FetchItem>, InstallError> {
    let keys: BTreeSet<String> = lock.referenced_artifacts().into_iter().map(str::to_string).collect();
    fetch_items_of(|k| lock.artifacts.get(k), &keys, repos, cache, false, warnings)
}

/// [`fetch_items`] for the artifacts `keys` names. When `verify` is true, cached fallback
/// copies are re-hashed instead of trusting a cached sha256 verdict.
pub(super) fn fetch_items_of<'a>(
    artifact: impl Fn(&str) -> Option<&'a ArtifactLock>,
    keys: &BTreeSet<String>,
    repos: &[Repo],
    cache: &Path,
    verify: bool,
    warnings: &mut Vec<String>,
) -> Result<Vec<FetchItem>, InstallError> {
    fetch_items_with_hasher(artifact, keys, repos, cache, verify, warnings, fs_util::sha256_file)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn fetch_items_with_hasher<'a>(
    artifact: impl Fn(&str) -> Option<&'a ArtifactLock>,
    keys: &BTreeSet<String>,
    repos: &[Repo],
    cache: &Path,
    verify: bool,
    warnings: &mut Vec<String>,
    mut hash_file: impl FnMut(&Path) -> std::io::Result<String>,
) -> Result<Vec<FetchItem>, InstallError> {
    let access = repo_access_map(repos, Some(warnings));
    let mut items = Vec::new();
    for key in keys.iter().map(String::as_str) {
        let art = artifact(key).ok_or_else(|| {
            InstallError::Resolve(format!(
                "{} references {key}, which has no artifacts entry",
                scpk_model::lockfile::LOCK_FILE
            ))
        })?;
        let path = crate::resolver::maven::path(key).ok_or_else(|| {
            InstallError::Resolve(format!("{} has an invalid artifact key `{key}`", scpk_model::lockfile::LOCK_FILE))
        })?;
        // The recorded repository is a hint (design §5.4): asked first if the artifact's group may
        // come from it, then the others allowed for the group, in declared order; the sha256
        // decides. An id that is no longer configured just isn't asked.
        let group = repo::group_of(key);
        let allowed = repo::allowed_repos(repos, group);
        if allowed.is_empty() {
            return Err(InstallError::Resolve(format!("{key}: {}", repo::no_repository_for(group))));
        }
        let order = allowed
            .iter()
            .copied()
            .filter(|r| r.id == art.repo)
            .chain(allowed.iter().copied().filter(|r| r.id != art.repo));
        let mut sources = repo_sources(key, &path, &art.sha256, art.size, order, &access, cache, false, false)
            .map_err(InstallError::Resolve)?;
        // A copy already cached from any of them is the one used, and the one classpaths name.
        // One from a repository other than the first is used only once its sha256 matches (or
        // has a matching cached verdict for its current path, size and mtime): another
        // repository's file of the same name may differ, and a mismatching copy must not
        // displace the first source (its repair would ask the wrong repository).
        promote_cached_source(&mut sources, &art.sha256, art.size, verify, true, &mut hash_file);
        let mut item = sources.remove(0);
        item.fallbacks = sources;
        items.push(item);
    }
    Ok(items)
}

/// Concrete paths for one projection. Rebuild from the shared cache, including verified
/// fallback copies, so a new process needs no in-memory record of the last download.
pub struct ArtifactPaths<'a> {
    root: &'a Path,
    lock: &'a ProjectedLock,
    files: HashMap<String, PathBuf>,
}

impl<'a> ArtifactPaths<'a> {
    pub fn new(ws: &'a Workspace, lock: &'a ProjectedLock, cache: &Path) -> Result<Self, InstallError> {
        let (repos, machine) = repositories(ws)?;
        let keys = lock.referenced_artifacts().into_iter().map(str::to_owned).collect();
        let mut files = HashMap::new();
        if crate::resolver::replay::supported(machine, &repos, &keys) {
            let report = crate::resolver::replay::restore(
                &keys,
                |k| lock.artifact(k),
                machine,
                &repos,
                cache,
                crate::resolver::replay::Mode::Lookup,
            )?;
            files.extend(report.paths);
        }
        // Metadata-only commands may need a projected path for a file that
        // has not been downloaded yet. A lookup must never initiate a fetch.
        let missing = keys.into_iter().filter(|k| !files.contains_key(k)).collect::<BTreeSet<_>>();
        if !missing.is_empty() {
            let items = fetch_items_of(|k| lock.artifact(k), &missing, &repos, cache, false, &mut Vec::new())?;
            files.extend(items.into_iter().map(|i| (i.key, i.dest)));
        }
        Ok(Self { root: &ws.root, lock, files })
    }

    pub fn file(&self, key: &str) -> Result<PathBuf, InstallError> {
        self.files.get(key).cloned().ok_or_else(|| {
            InstallError::Resolve(format!(
                "{} has no path for {key} on {}",
                scpk_model::lockfile::LOCK_FILE,
                self.lock.system()
            ))
        })
    }

    pub fn classpath(&self, id: &str, kind: ClasspathKind) -> Result<Vec<(Option<String>, PathBuf)>, InstallError> {
        let variant = self.lock.variant(id).ok_or_else(|| InstallError::Stale(vec![id.to_owned()]))?;
        kind.entries(variant)
            .into_iter()
            .map(|e| match e {
                ClasspathEntry::Module { module, test } => {
                    Ok((None, scpk_model::out_layout::VariantOut::new(self.root, module).classes_for(*test)))
                }
                ClasspathEntry::Artifact(key) => Ok((Some(key.clone()), self.file(key)?)),
            })
            .collect()
    }
}

/// Absolute classpath for a variant, including upstream modules' class directories.
pub fn classpath_files(
    ws: &Workspace,
    lock: &ProjectedLock,
    id: &str,
    kind: ClasspathKind,
) -> Result<Vec<PathBuf>, InstallError> {
    let paths = ArtifactPaths::new(ws, lock, &cache::cache_dir())?;
    Ok(paths.classpath(id, kind)?.into_iter().map(|(_, path)| path).collect())
}
