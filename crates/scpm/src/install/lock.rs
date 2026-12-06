use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use crate::cache;
use crate::fetch;
use crate::lockfile::{ArtifactLock, Lockfile};
use crate::machine::Machine;
use crate::repo::{self, Repo};
use crate::resolver::{EvictionInfo, ResolveRequest, ResolvedArtifact};

use super::fetch::repos_for_url;
use super::{InstallError, LockContext, Resolution};

/// The resolver sidecar, started at the first request that needs it and used for the rest of
/// the command (design §5.2.1, "Lifecycle"), or borrowed from a persistent [`ResolverSlot`] in
/// `scpm bsp` / `scpm mcp` (issue #61).
pub(super) struct LazySidecar<'a> {
    machine: &'a Machine,
    repos: &'a [Repo],
    slot: Option<&'a crate::resolver::ResolverSlot>,
    verify: bool,
    cell: std::cell::OnceCell<crate::resolver::Sidecar>,
}

impl<'a> LazySidecar<'a> {
    pub(super) fn new(
        machine: &'a Machine,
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

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct NativeFindings {
    /// No mapping row covers a system at the resolved version (a library that doesn't support
    /// it, or a version older than its native jars): expected, so a note.
    pub(super) notes: Vec<String>,
    /// A built-in row maps the system, but the repository answered 404 or 403 for the jar (the
    /// sidecar leaves it out, as coursier skips an optional artifact on either). The table
    /// follows Maven Central, so this is a proxy's negative cache, a mirror without the
    /// classifiers, or the like: a warning.
    pub(super) warnings: Vec<String>,
    /// The same for a mapping the user wrote (`natives:`, `lock.nativeClassifiers`), most
    /// likely a typo in a classifier: an error.
    pub(super) errors: Vec<String>,
}

/// [`NativeFindings`] for one request's resolution. A module whose matching rows map nothing
/// (`natives: {}`, which turns mapping off) is never mentioned.
pub(super) fn native_notes(req: &ResolveRequest, res: &Resolution, systems: &[String]) -> NativeFindings {
    let mut found = NativeFindings::default();
    if req.natives.is_empty() {
        return found;
    }
    // Keys on each system.
    let on: BTreeMap<&str, BTreeSet<&str>> = systems
        .iter()
        .map(|s| {
            let keys: BTreeSet<&str> = match res {
                Resolution::Merged(list) => list
                    .iter()
                    .filter(|(_, sys)| sys.as_ref().is_none_or(|l| l.contains(s)))
                    .map(|(a, _)| a.key.as_str())
                    .collect(),
                Resolution::BySystem(m) => m.get(s).into_iter().flatten().map(|a| a.key.as_str()).collect(),
            };
            (s.as_str(), keys)
        })
        .collect();
    let mains: BTreeSet<&str> =
        on.values().flatten().copied().filter(|k| k.split(':').count() == 3 && !k.contains('@')).collect();
    for key in mains {
        let mut parts = key.split(':');
        let (Some(g), Some(a), Some(v)) = (parts.next(), parts.next(), parts.next()) else { continue };
        let module = format!("{g}:{a}");
        let rows: Vec<&crate::natives::NativeSpec> = req.natives.iter().filter(|n| n.module == module).collect();
        if rows.iter().all(|r| r.natives.is_empty()) {
            continue;
        }
        let mut unmapped = Vec::new();
        let (mut absent_built_in, mut absent_written) = (Vec::new(), Vec::new());
        for s in systems.iter().filter(|s| on[s.as_str()].contains(key)) {
            let mapped = rows
                .iter()
                .filter(|r| r.versions.as_deref().is_none_or(|i| interval_contains(i, v)))
                .find_map(|r| r.natives.get(s).map(|c| (c, r.written)));
            match mapped {
                None => unmapped.push(s.as_str()),
                Some((c, written)) if !on[s.as_str()].contains(format!("{key}:{c}").as_str()) => {
                    if written { &mut absent_written } else { &mut absent_built_in }.push(format!("{s} (`{c}`)"))
                }
                Some(_) => {}
            }
        }
        if !unmapped.is_empty() {
            found.notes.push(format!(
                "{key} gets no native jar on {}: no native mapping covers {} at this version",
                unmapped.join(", "),
                if unmapped.len() == 1 { "that system" } else { "those systems" }
            ));
        }
        if !absent_built_in.is_empty() {
            found.warnings.push(format!(
                "{key} gets no native jar on {}: scpm's mapping names that classifier, but the repository answered \
                 404 or 403 for it (a proxy's negative cache, or a mirror without the classifier jars?)",
                absent_built_in.join(", ")
            ));
        }
        if !absent_written.is_empty() {
            found.errors.push(format!(
                "{key}: the repository has no native jar for {} (it answered 404 or 403)\n  help: check the \
                 classifier in `natives:` or `lock.nativeClassifiers`; leave a system out for no native jar",
                absent_written.join(", ")
            ));
        }
    }
    found
}

/// Whether a Maven interval (`[a,b)`, `[a,)`, …) contains `version`.
pub(super) fn interval_contains(interval: &str, version: &str) -> bool {
    use crate::semver::MavenVersion;
    let t = interval.trim();
    let (Some(open), Some(close)) = (t.chars().next(), t.chars().last()) else { return false };
    let Some((lo, hi)) = t.get(1..t.len() - 1).and_then(|inner| inner.split_once(',')) else { return false };
    let v = MavenVersion::parse(version);
    let lo_ok = lo.trim().is_empty() || {
        let b = MavenVersion::parse(lo.trim());
        if open == '[' { v >= b } else { v > b }
    };
    let hi_ok = hi.trim().is_empty() || {
        let b = MavenVersion::parse(hi.trim());
        if close == ']' { v <= b } else { v < b }
    };
    lo_ok && hi_ok
}

/// Resolves every request in one sidecar call (it runs them concurrently, each for every
/// system of the lock). `labels` names what each request is for, in errors.
pub(super) fn resolve_with_sidecar<'a>(
    sidecar: &LazySidecar<'_>,
    requests: &[&'a ResolveRequest],
    labels: &[(ResolveRequest, String)],
    ctx: &LockContext,
    repos: &[Repo],
    cache: &Path,
) -> Result<HashMap<&'a ResolveRequest, (Resolution, Vec<EvictionInfo>)>, InstallError> {
    let mut distinct: Vec<&ResolveRequest> = Vec::new();
    for r in requests {
        if !distinct.contains(r) {
            distinct.push(r);
        }
    }
    let results = sidecar.run(|s| s.resolve_detailed(&distinct, &ctx.systems, &ctx.jdk, repos, cache))?;
    let mut out = HashMap::new();
    for (req, result) in distinct.into_iter().zip(results) {
        let resolution = result.map_err(|msg| {
            let what: Vec<&str> = labels.iter().filter(|(r, _)| r == req).map(|(_, l)| l.as_str()).collect();
            let what = if what.is_empty() { "a request".to_string() } else { what.join(", ") };
            InstallError::Resolve(format!("resolving {what} failed:\n{msg}{}", groups_hint(&msg, repos)))
        })?;
        out.insert(req, resolution);
    }
    Ok(out)
}

/// Why the sidecar didn't look where a module may be, when `exclusiveGroups` or `alsoServes`
/// decided it (design §5.4): it routes inside resolution, so a module of an exclusive group was
/// asked only of its own repositories, and one no exclusive rule covers only of unrestricted
/// repositories plus those whose `alsoServes` covers it. The sidecar only reports what it didn't
/// find. Empty when no repository restricts its groups.
fn groups_hint(msg: &str, repos: &[Repo]) -> String {
    if repos.iter().all(|r| !r.is_scoped()) {
        return String::new();
    }
    let mut groups: Vec<&str> = msg
        .lines()
        .filter_map(|l| l.trim().strip_prefix("Error downloading "))
        .map(|coord| repo::group_of(coord.trim()))
        .collect();
    groups.sort();
    groups.dedup();
    let ids = |group: &str| -> String {
        repo::allowed_repos(repos, group).iter().map(|r| format!("`{}`", r.id)).collect::<Vec<_>>().join(", ")
    };
    let mut out = String::new();
    for group in groups {
        if repo::allowed_repos(repos, group).is_empty() {
            continue;
        }
        if repo::group_is_restricted(repos, group) {
            out.push_str(&format!(
                "\n  note: group `{group}` may only come from {} (their `exclusiveGroups`), so no other repository was \
                 asked; a copy of an internal name in another repository is never used, since it may be dependency \
                 confusion\n  help: publish it there, or check the version; if another repository is meant to serve it \
                 too, add the group to that repository's `exclusiveGroups` (or remove the existing `exclusiveGroups` \
                 claim and use `alsoServes` for non-exclusive routing)",
                ids(group)
            ));
        } else {
            out.push_str(&format!(
                "\n  note: group `{group}` is covered by no `exclusiveGroups` rule, so only {} were asked\n  \
                 help: check the coordinates; if a scoped repository is also meant to serve `{group}`, add it to that \
                 repository's `alsoServes`; if a repository with `exclusiveGroups` serves public artifacts through a \
                 combined URL that also proxies Central, point that repository at its internal-only URL (such as \
                 …/repository/acme-releases/), and reach Central through a mirror of `central` (in the user config)",
                ids(group)
            ));
        }
    }
    out
}

/// Adds artifacts from this run's resolutions to the lock. An artifact's identity is its key and
/// sha256; its `repo` is a hint for restores (design §5.4), derived from where coursier
/// downloaded the file among the repositories allowed for its group: an existing entry keeps
/// its id if that is still one of them (repositories sharing a mirror can't be told apart by
/// URL), else the first of them in declared order. A file that came from a repository its group
/// may not come from (either way `groups` route) is refused, and nothing is locked. An existing entry
/// keeps its sha256 and size (artifacts are immutable) only if the resolved file has them: the
/// lock doesn't record repository URLs, so a repository whose URL changed under the same id
/// must be checked like one with a new id.
pub(super) fn record_artifacts<'a>(
    lock: &mut Lockfile,
    resolved: impl IntoIterator<Item = &'a ResolvedArtifact>,
    repos: &[Repo],
) -> Result<(), InstallError> {
    let mut seen: HashSet<(&str, &str)> = HashSet::new();
    for a in resolved {
        if !seen.insert((&a.key, &a.url)) {
            continue;
        }
        let by_url = repos_for_url(repos, &a.url);
        let source = by_url.first().copied().ok_or_else(|| {
            InstallError::Resolve(format!(
                "{} was downloaded from {}, which matches no configured repository or mirror",
                a.key, a.url
            ))
        })?;
        let allowed = repo::allowed_repos(repos, repo::group_of(&a.key));
        let candidates: Vec<&Repo> = by_url.iter().copied().filter(|r| allowed.iter().any(|x| x.id == r.id)).collect();
        let group = repo::group_of(&a.key);
        // Defense in depth for `groups` routing: locking bytes from an unexpected repository
        // would let a public repository supply an internal name.
        // When the bytes came through a user config mirror, that mirror (one machine's setting) is
        // what to fix, not the repository's URL in the workspace.
        let via = source.mirror.as_ref().map(|m| format!(" through the user config mirror {}", m.url));
        if candidates.is_empty() && repo::group_is_restricted(repos, group) {
            let ids: Vec<String> = allowed.iter().map(|r| format!("`{}`", r.id)).collect();
            let help = match &source.mirror {
                Some(m) => format!(
                    "the copy came from the user config mirror {m_url}, which `{from}` is reached through on this \
                     machine; if that URL serves more than `{from}` (a combined group), point the mirror at one that \
                     serves only `{from}`, or don't mirror `{from}` with it; otherwise publish it to {ids}",
                    m_url = m.url,
                    from = source.id,
                    ids = ids.join(", "),
                ),
                None => format!(
                    "publish it to {ids}, or check the version; if `{from}` is meant to serve it, add the group to that \
                     repository's `exclusiveGroups`",
                    ids = ids.join(", "),
                    from = source.id,
                ),
            };
            return Err(InstallError::Resolve(format!(
                "{key} was found in repository `{from}`{via} ({url}), but group `{group}` may only come from {ids}, \
                 which didn't have it; it is not locked, since a copy of an internal name in another repository may be \
                 dependency confusion\n  help: {help}",
                key = a.key,
                from = source.id,
                via = via.as_deref().unwrap_or_default(),
                url = a.url,
                ids = ids.join(", "),
            )));
        }
        if allowed.is_empty() {
            return Err(InstallError::Resolve(format!("{}: {}", a.key, repo::no_repository_for(group))));
        }
        // Routing enforces both directions: a group no `exclusiveGroups` rule covers comes only
        // from unrestricted repositories and those whose `alsoServes` covers it, so bytes a
        // scoped repository served for an uncovered group (e.g. a combined URL that also proxies
        // Central) are not locked under another repository's name.
        if candidates.is_empty() {
            let ids: Vec<String> = allowed.iter().map(|r| format!("`{}`", r.id)).collect();
            let help = match &source.mirror {
                Some(m) => format!(
                    "`{from}` is reached through the user config mirror {m_url} on this machine, and that URL also \
                     serves public artifacts: point the mirror at an internal-only URL (such as \
                     …/repository/acme-releases/), or don't mirror `{from}` with it; to reach Central through the \
                     company server, mirror `central` instead",
                    m_url = m.url,
                    from = source.id,
                ),
                None => format!(
                    "if `{from}` is meant to serve `{group}` alongside {ids}, add `{group}` to its `alsoServes`; \
                     otherwise point `{from}` at the internal-only repository URL (such as …/repository/acme-releases/), \
                     not a combined one that also proxies Central; to reach Central through the company server, add a \
                     mirror of `central` (in the user config)",
                    from = source.id,
                    ids = ids.join(", "),
                ),
            };
            return Err(InstallError::Resolve(format!(
                "{key} was served by repository `{from}`{via} ({url}), which restricts its groups (`exclusiveGroups` / \
                 `alsoServes`) and does not cover `{group}`, so `{group}` may only come from {ids}; it is not locked\n  \
                 help: {help}",
                key = a.key,
                from = source.id,
                via = via.as_deref().unwrap_or_default(),
                url = a.url,
                ids = ids.join(", "),
            )));
        }
        let kept = lock.artifacts.get(&a.key).and_then(|e| candidates.iter().find(|r| r.id == e.repo));
        let repo = kept.or(candidates.first()).copied().expect("candidates is not empty");
        let path = cache::maven_path(&a.key)
            .ok_or_else(|| InstallError::Resolve(format!("coursier resolved an invalid artifact key `{}`", a.key)))?;
        let expected = format!("{}{path}", source.fetch_url());
        if expected != a.url {
            return Err(InstallError::Resolve(format!(
                "{}: unexpected repository layout (got {}, expected {expected}); snapshots and non-Maven layouts are not supported yet",
                a.key, a.url
            )));
        }
        let file_err = |e: std::io::Error| InstallError::Resolve(format!("{}: {e}", a.file.display()));
        let size = std::fs::metadata(&a.file).map_err(file_err)?.len();
        let sha256 = fetch::sha256_file(&a.file).map_err(file_err)?;
        match lock.artifacts.get_mut(&a.key) {
            // The locked integrity stays only if the repository serves the same bytes;
            // otherwise a restore could never pass the lock's checks.
            Some(existing) => {
                if (size, &sha256) != (existing.size, &existing.sha256) {
                    return Err(InstallError::Resolve(format!(
                        "{key}: {url} (repository `{new}`) serves different bytes than the copy locked from `{old}` \
                         (sha256 {sha256}, locked {locked}); a published artifact must not change\n  \
                         help: if the new bytes are expected, remove `{key}` from the `artifacts` of {lock_file} and run `scpm install`; \
                         if the cached file {file} is damaged, delete it and run `scpm install` again",
                        key = a.key,
                        url = a.url,
                        new = repo.id,
                        old = existing.repo,
                        locked = existing.sha256,
                        lock_file = crate::lockfile::LOCK_FILE,
                        file = a.file.display(),
                    )));
                }
                existing.repo = repo.id.clone();
            }
            None => {
                lock.artifacts.insert(a.key.clone(), ArtifactLock { repo: repo.id.clone(), sha256, size });
            }
        }
    }
    Ok(())
}
