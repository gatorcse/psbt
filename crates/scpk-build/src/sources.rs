//! Sources-JAR lookup and on-demand fetching shared by IDE generators and the BSP server.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::toolchain::Toolchain;
use scpk_fs::cache;
use scpk_fs::fs_util::{sha256_hex, write_if_changed};
use scpk_model::workspace::Workspace;
use scpk_resolve::resolver::SourcesFetch;

/// Whether a locked artifact is a jar (lock keys carry `@<type>` only for other file types,
/// such as `@aar` or `@exe`, which don't belong on an IDE classpath).
pub fn is_jar(key: &str) -> bool {
    !key.contains('@')
}

/// The Maven module a locked artifact belongs to, for finding its sources jar: `org:name:version`
/// without classifier. `None` for non-jar artifacts (`…@aar`, `…@exe`), which have no sources.
pub fn sources_module(key: &str) -> Option<String> {
    if !is_jar(key) {
        return None;
    }
    let parts: Vec<&str> = key.split(':').collect();
    match parts.as_slice() {
        [g, a, v] | [g, a, v, _] => Some(format!("{g}:{a}:{v}")),
        _ => None,
    }
}

/// How sources jars were found.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SourcesReport {
    /// Already in the coursier cache.
    pub cached: usize,
    /// Downloaded now.
    pub fetched: usize,
    /// The module publishes no sources jar (or fetching was off or failed).
    pub missing: usize,
}

/// How to get sources jars that aren't cached yet.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SourcesOptions {
    /// Download them (`scpk ide …`); otherwise only cached ones are used (the install refresh).
    pub fetch: bool,
    /// Ask again for modules recorded as having no sources jar (`--refresh-sources`).
    pub refresh: bool,
}

const NO_SOURCES: &str = ".scpk/ide/no-sources";

/// A fingerprint of where sources come from: each repository's id and URL, and the user it
/// authenticates as, never a secret. A 404 seen with one set of repositories or credentials
/// says nothing about another.
fn sources_fingerprint(ws: &Workspace) -> String {
    let mut text = String::new();
    // The repositories as fetched: mirrors and machine credentials applied (design §5.9).
    let repos = scpk_resolve::install::repositories(ws).map(|(repos, _)| repos).unwrap_or_default();
    for repo in repos {
        let user = match repo.auth() {
            Ok(Some(auth)) => auth.user().to_string(),
            Ok(None) => String::new(),
            Err(_) => "<unset>".to_string(),
        };
        text.push_str(&format!("{} {} {user}\n", repo.id, repo.fetch_url()));
    }
    sha256_hex(text.as_bytes())[..16].to_string()
}

/// Sources jars for the artifacts `keys` (lock keys), by [`sources_module`]: jars already in the
/// cache next to the artifact, plus (with `opts.fetch`) whatever the resolver downloads
/// (one intransitive `sources` request per module). Failures to fetch are warnings, never
/// errors: sources are optional.
pub fn sources_jars(
    tc: &Toolchain,
    keys: &BTreeSet<String>,
    opts: SourcesOptions,
    warnings: &mut Vec<String>,
) -> (BTreeMap<String, PathBuf>, SourcesReport) {
    let jars: BTreeMap<String, PathBuf> = keys
        .iter()
        .filter(|k| is_jar(k))
        .filter_map(|k| match tc.file(k) {
            Ok(path) => Some((k.clone(), path)),
            Err(e) => {
                warnings.push(e.to_string());
                None
            }
        })
        .collect();
    let fetch = |modules: &[String]| -> Result<SourcesFetch, String> {
        let (repos, machine) = scpk_resolve::install::repositories(tc.ws).map_err(|e| e.to_string())?;
        let cache = cache::cache_dir();
        scpk_resolve::resolver::ResolverContext::new(machine, &repos, &cache)
            .sources(modules, tc.lock.system(), tc.lock.jdk())
            .map_err(|e| e.to_string())
    };
    let fingerprint = if opts.fetch { sources_fingerprint(tc.ws) } else { String::new() };
    find_sources(&tc.ws.root, &jars, &fingerprint, opts, fetch, warnings)
}

/// [`sources_jars`] without the toolchain: `jars` maps lock keys to cached jar paths, and
/// `fetch` downloads sources for `org:name:version` modules.
fn find_sources(
    root: &Path,
    jars: &BTreeMap<String, PathBuf>,
    fingerprint: &str,
    opts: SourcesOptions,
    fetch: impl FnOnce(&[String]) -> Result<SourcesFetch, String>,
    warnings: &mut Vec<String>,
) -> (BTreeMap<String, PathBuf>, SourcesReport) {
    let mut report = SourcesReport::default();
    let mut found = BTreeMap::new();
    let mut wanted: BTreeSet<String> = BTreeSet::new();
    for (key, jar) in jars {
        let Some(module) = sources_module(key) else { continue };
        if found.contains_key(&module) || wanted.contains(&module) {
            continue;
        }
        let parts: Vec<&str> = module.split(':').collect();
        let candidate = jar.with_file_name(format!("{}-{}-sources.jar", parts[1], parts[2]));
        if candidate.is_file() {
            report.cached += 1;
            found.insert(module, candidate);
        } else {
            wanted.insert(module);
        }
    }
    if opts.fetch && !wanted.is_empty() {
        let file = root.join(NO_SOURCES);
        let header = format!("# repositories {fingerprint}");
        // The list only holds for the repositories and credentials it was made with.
        let mut known_missing: BTreeSet<String> = match fs::read_to_string(&file) {
            Ok(text) if !opts.refresh && text.lines().next() == Some(header.as_str()) => {
                text.lines().skip(1).map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect()
            }
            _ => BTreeSet::new(),
        };
        let to_fetch: Vec<String> = wanted.iter().filter(|m| !known_missing.contains(*m)).cloned().collect();
        if !to_fetch.is_empty() {
            match fetch(&to_fetch) {
                Ok(SourcesFetch { found: fetched, failed }) => {
                    report.fetched += fetched.len();
                    // Only modules the repositories answered "none" for are recorded; a failed
                    // request (a refused token, a timeout) is asked again next time.
                    known_missing.extend(
                        to_fetch.iter().filter(|m| !fetched.contains_key(*m) && !failed.contains_key(*m)).cloned(),
                    );
                    found.extend(fetched);
                    if let Some((module, why)) = failed.iter().next() {
                        let more = match failed.len() {
                            1 => String::new(),
                            n => format!(" (and {} more)", n - 1),
                        };
                        warnings.push(format!(
                            "could not fetch the sources jar of {module}{more}, so navigation into it is limited; \
                             the next `scpk ide …` asks again: {why}"
                        ));
                    }
                }
                // Nothing is recorded: the next `scpk ide …` asks again.
                Err(e) => {
                    warnings.push(format!("could not fetch sources jars (navigation into libraries is limited): {e}"))
                }
            }
        }
        let text: String = std::iter::once(header).chain(known_missing).map(|l| format!("{l}\n")).collect();
        if let Err(e) = write_if_changed(&file, &text) {
            warnings.push(format!("cannot write {}: {e}", file.display()));
        }
    }
    report.missing = wanted.iter().filter(|m| !found.contains_key(*m)).count();
    (found, report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn sources_modules() {
        assert_eq!(sources_module("org:a_3:1.0").as_deref(), Some("org:a_3:1.0"));
        assert_eq!(sources_module("io.netty:epoll:4.1:linux-x86_64").as_deref(), Some("io.netty:epoll:4.1"));
        assert_eq!(sources_module("com.x:lib:1.0@aar"), None);
    }

    /// A workspace with two cached jars, `org:a:1` (sources cached too) and `org:b:1`.
    fn jars(dir: &Path) -> BTreeMap<String, PathBuf> {
        fs::create_dir_all(dir.join("cache")).unwrap();
        for f in ["a-1.jar", "a-1-sources.jar", "b-1.jar"] {
            fs::write(dir.join("cache").join(f), "").unwrap();
        }
        [("org:a:1", "a-1.jar"), ("org:b:1", "b-1.jar"), ("org:c:1@aar", "c-1.aar")]
            .into_iter()
            .map(|(k, f)| (k.to_string(), dir.join("cache").join(f)))
            .collect()
    }

    #[test]
    fn missing_sources_are_remembered_per_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let jars = jars(root);
        let calls = Cell::new(0);
        let none = |m: &[String]| {
            assert_eq!(m, ["org:b:1"], "only uncached jar modules are asked for");
            calls.set(calls.get() + 1);
            Ok(SourcesFetch::default())
        };
        let fetch = SourcesOptions { fetch: true, refresh: false };
        let mut w = Vec::new();
        let (found, report) = find_sources(root, &jars, "fp1", fetch, none, &mut w);
        assert_eq!((found.len(), report), (1, SourcesReport { cached: 1, fetched: 0, missing: 1 }));
        assert_eq!(fs::read_to_string(root.join(NO_SOURCES)).unwrap(), "# repositories fp1\norg:b:1\n");
        // Known missing: not asked again, also not by a cached-only run.
        find_sources(root, &jars, "fp1", fetch, none, &mut w);
        find_sources(root, &jars, "", SourcesOptions::default(), none, &mut w);
        assert_eq!(calls.get(), 1);
        // Other repositories or credentials, or --refresh-sources: asked again.
        find_sources(root, &jars, "fp2", fetch, none, &mut w);
        assert_eq!(calls.get(), 2);
        find_sources(root, &jars, "fp2", SourcesOptions { fetch: true, refresh: true }, none, &mut w);
        assert_eq!(calls.get(), 3);
        assert!(w.is_empty(), "{w:?}");
    }

    #[test]
    fn failed_fetches_warn_and_record_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let jars = jars(root);
        let fetch = SourcesOptions { fetch: true, refresh: false };
        let mut w = Vec::new();
        let (_, report) = find_sources(root, &jars, "fp", fetch, |_| Err("HTTP 429".into()), &mut w);
        assert_eq!(report.missing, 1);
        assert!(w[0].contains("could not fetch sources jars") && w[0].contains("HTTP 429"), "{w:?}");
        assert_eq!(fs::read_to_string(root.join(NO_SOURCES)).unwrap(), "# repositories fp\n");
        let fetched = root.join("cache/b-1-sources.jar");
        // A module whose own request failed (not "no sources jar") warns and is asked again.
        let refused = |m: &[String]| {
            Ok(SourcesFetch { failed: [(m[0].clone(), "unauthorized (401)".to_string())].into(), ..Default::default() })
        };
        let mut w = Vec::new();
        find_sources(root, &jars, "fp", fetch, refused, &mut w);
        assert!(w[0].contains("could not fetch the sources jar of org:b:1") && w[0].contains("401"), "{w:?}");
        assert_eq!(fs::read_to_string(root.join(NO_SOURCES)).unwrap(), "# repositories fp\n", "not recorded");
        let (found, report) = find_sources(
            root,
            &jars,
            "fp",
            fetch,
            |m| Ok(SourcesFetch { found: [(m[0].clone(), fetched.clone())].into(), ..Default::default() }),
            &mut Vec::new(),
        );
        assert_eq!((report.fetched, found.get("org:b:1")), (1, Some(&fetched)), "retried next time");
    }
}
