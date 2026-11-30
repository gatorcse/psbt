use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;

use crate::coursier::{self, Repo, ResolveRequest, ResolvedArtifact};
use crate::fetch;
use crate::lockfile::{ArtifactLock, Lockfile};

use super::fetch::repos_for_url;
use super::{InstallError, LockContext, Resolution, Resolver};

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
    sidecar: &crate::resolver::Sidecar,
    requests: &[&'a ResolveRequest],
    labels: &[(ResolveRequest, String)],
    ctx: &LockContext,
    repos: &[Repo],
    cache: &Path,
) -> Result<HashMap<&'a ResolveRequest, Resolution>, InstallError> {
    let mut distinct: Vec<&ResolveRequest> = Vec::new();
    for r in requests {
        if !distinct.contains(r) {
            distinct.push(r);
        }
    }
    let results = sidecar.resolve(&distinct, &ctx.systems, &ctx.jdk, repos, cache)?;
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

/// Why the sidecar didn't look where a module may be, when `groups` decided it (design §5.4):
/// it routes inside resolution, so a module of a restricted group was asked only of its own
/// repositories, and one no rule covers only of those without `groups`. `cs` finds such a copy
/// elsewhere and scpm refuses it afterwards, with this explanation; the sidecar only reports
/// what it didn't find. Empty when `groups` played no part.
fn groups_hint(msg: &str, repos: &[Repo]) -> String {
    if repos.iter().all(|r| r.groups.is_empty()) {
        return String::new();
    }
    let mut groups: Vec<&str> = msg
        .lines()
        .filter_map(|l| l.trim().strip_prefix("Error downloading "))
        .map(|coord| coursier::group_of(coord.trim()))
        .collect();
    groups.sort();
    groups.dedup();
    let ids = |group: &str| -> String {
        coursier::allowed_repos(repos, group).iter().map(|r| format!("`{}`", r.id)).collect::<Vec<_>>().join(", ")
    };
    let mut out = String::new();
    for group in groups {
        if coursier::allowed_repos(repos, group).is_empty() {
            continue;
        }
        if coursier::group_is_restricted(repos, group) {
            out.push_str(&format!(
                "\n  note: group `{group}` may only come from {} (their `groups`), so no other repository was asked; a \
                 copy of an internal name in another repository is never used, since it may be dependency confusion\n  \
                 help: publish it there, or check the version; if another repository is meant to serve it, add the \
                 group to that repository's `groups`",
                ids(group)
            ));
        } else {
            out.push_str(&format!(
                "\n  note: group `{group}` is covered by no `groups` rule, so only the repositories without `groups` \
                 ({}) were asked\n  help: check the coordinates; if a repository with `groups` serves it through a \
                 combined URL that also proxies Central, point that repository at its internal-only URL (such as \
                 …/repository/acme-releases/), and reach Central through a mirror of `central` (in the user config)",
                ids(group)
            ));
        }
    }
    out
}

/// The note a frozen run gives about variants (and a boot section) locked without the full
/// resolution context, which it uses as they are (design §5.4). Only for a lock that already
/// mixes them with sidecar-written ones, or when the sidecar resolves: under `cs` every variant
/// is unmarked, and a note on every frozen run would say nothing new.
pub(super) fn unmarked_note(lock: &Lockfile, resolver: Resolver) -> Option<String> {
    let unmarked: Vec<&str> =
        lock.variants.iter().filter(|(_, v)| !v.full_context).map(|(id, _)| id.as_str()).collect();
    let boot = !lock.boot.is_empty() && !lock.boot_full_context;
    let sidecar_wrote =
        lock.native_mappings.is_some() || lock.boot_full_context || lock.variants.values().any(|v| v.full_context);
    if (unmarked.is_empty() && !boot) || !(sidecar_wrote || resolver.full_context()) {
        return None;
    }
    let mut what = Vec::new();
    if !unmarked.is_empty() {
        what.push(unmarked.join(", "));
    }
    if boot {
        what.push("the boot section".to_string());
    }
    Some(format!(
        "{} {} locked without the full resolution context (by `cs`, whose OS and arch profiles follow the machine it \
         ran on); used as locked, and a non-frozen install with the resolver sidecar re-locks {}",
        what.join(" and "),
        if unmarked.len() + usize::from(boot) == 1 { "was" } else { "were" },
        if unmarked.len() + usize::from(boot) == 1 { "it" } else { "them" },
    ))
}

/// Runs distinct requests on a few threads (each is one `cs` process). `labels` names what
/// each request is for, so failures say which variant and classpath they belong to.
pub(super) fn resolve_concurrently<'a>(
    requests: &[&'a ResolveRequest],
    labels: &[(ResolveRequest, String)],
    ctx: &LockContext,
    repos: &[Repo],
    proxy: &crate::machine::ProxyChoice,
    cache: &Path,
    scratch: &Path,
) -> Result<HashMap<&'a ResolveRequest, Resolution>, InstallError> {
    // Nothing to resolve: a lock with several systems that is up to date only restores.
    if requests.is_empty() {
        return Ok(HashMap::new());
    }
    // Checked by the caller: `cs` resolves one system.
    debug_assert!(ctx.systems.len() <= 1, "cs resolves a single system");
    let mut distinct: Vec<&ResolveRequest> = Vec::new();
    for r in requests {
        if !distinct.contains(r) {
            distinct.push(r);
        }
    }
    let queue = Mutex::new(distinct.clone());
    let results: Mutex<HashMap<&ResolveRequest, Result<Vec<ResolvedArtifact>, coursier::CoursierError>>> =
        Mutex::new(HashMap::new());
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 8);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let Some(req) = crate::lock(&queue).pop() else { break };
                    let r = coursier::resolve(req, repos, proxy, cache, scratch);
                    crate::lock(&results).insert(req, r);
                }
            });
        }
    });
    let mut results = results.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut out = HashMap::new();
    // Report failures in a stable order (the order requests were built in).
    for req in distinct {
        let result = results.remove(req).expect("every request ran");
        let resolved = result.map_err(|e| {
            let what: Vec<&str> = labels.iter().filter(|(r, _)| r == req).map(|(_, l)| l.as_str()).collect();
            let what = if what.is_empty() { "a request".to_string() } else { what.join(", ") };
            match e {
                coursier::CoursierError::Failed(msg) => {
                    InstallError::Resolve(format!("resolving {what} failed:\n{msg}"))
                }
                coursier::CoursierError::NoArtifact(_) => InstallError::Resolve(format!("resolving {what}: {e}")),
                other => other.into(),
            }
        })?;
        out.insert(req, Resolution::Merged(resolved.into_iter().map(|a| (a, None)).collect()));
    }
    Ok(out)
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
        let allowed = coursier::allowed_repos(repos, coursier::group_of(&a.key));
        let candidates: Vec<&Repo> = by_url.iter().copied().filter(|r| allowed.iter().any(|x| x.id == r.id)).collect();
        let group = coursier::group_of(&a.key);
        // A group restricted by `groups` that `cs` found elsewhere (its own repository lacks it):
        // locking those bytes would let a public repository supply an internal name.
        // When the bytes came through a user config mirror, that mirror (one machine's setting) is
        // what to fix, not the repository's URL in the workspace.
        let via = source.mirror.as_ref().map(|m| format!(" through the user config mirror {}", m.url));
        if candidates.is_empty() && coursier::group_is_restricted(repos, group) {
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
                     repository's `groups`",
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
            return Err(InstallError::Resolve(format!("{}: {}", a.key, coursier::no_repository_for(group))));
        }
        // `groups` route both ways: a group no rule covers comes only from repositories without
        // `groups`, so bytes a grouped repository served for it (a combined URL that also proxies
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
                    "point `{from}` at the internal-only repository URL (such as …/repository/acme-releases/), not a \
                     combined one that also proxies Central; to reach Central through the company server, add a mirror \
                     of `central` (in the user config)",
                    from = source.id,
                ),
            };
            return Err(InstallError::Resolve(format!(
                "{key} was served by repository `{from}`{via} ({url}), which has `groups`, but group `{group}` is \
                 covered by no `groups` rule, so it may only come from the repositories without `groups` ({ids}); it is \
                 not locked\n  help: {help}",
                key = a.key,
                from = source.id,
                via = via.as_deref().unwrap_or_default(),
                url = a.url,
                ids = ids.join(", "),
            )));
        }
        let kept = lock.artifacts.get(&a.key).and_then(|e| candidates.iter().find(|r| r.id == e.repo));
        let repo = kept.or(candidates.first()).copied().expect("candidates is not empty");
        let path = coursier::maven_path(&a.key)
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
