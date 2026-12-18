//! Restore external artifacts from a v1 projection. Keep local outputs and
//! system selection in scpm. Rustier only sees the selected Maven entries.
use std::collections::BTreeSet;
use std::path::Path;

use rustier::cache::{ExpectedArtifact, VerifiedFileError};
use rustier::replay::{MavenKey, Operation, ReplayFailure, ReplayItem, ReplayWarning, Trust};
use rustier::routing::SourceId;
use rustier::{Classifier, Extension, Version};
use scpm_fs::{cache, fs_util};
use scpm_model::lockfile::{ArtifactLock, LOCK_FILE};

use super::{Resolver, engine, routing};
use crate::fetch::{FetchError, FetchFailure, FetchReport, host_of, http_hint};
use crate::install::InstallError;
use crate::machine::Machine;
use crate::repo::{self, Repo};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Install,
    Verify,
    Lookup,
}

/// The original restore path handles deferred credentials (including an
/// unknown cache username), origin clashes and lazy proxy errors. Choose once,
/// before any transfers. A failed verification must never retry via another engine.
pub(crate) fn supported(machine: &Machine, repos: &[Repo], keys: &BTreeSet<String>) -> bool {
    // A v1 lock does not record the concrete snapshot required by replay.
    if keys.iter().any(|key| {
        cache::maven_parts(key).is_some_and(|parts| {
            parts.version.ends_with("SNAPSHOT")
                || rustier::core::maven::to_base_version(&Version::new(parts.version)) != parts.version
        })
    }) {
        return false;
    }
    machine.proxy.is_none()
        && !repos.is_empty()
        && repos.iter().all(|repo| {
            repo.credentials.is_none()
                && repo.mirror.is_none()
                && !repo.url.contains(['?', '#', '%', '\\', '\r', '\n', '\t', ' '])
                && !repo.url.split('/').any(|part| matches!(part, "." | ".."))
                && (repo.url.starts_with("https://") || repo.url.starts_with("http://"))
        })
}

fn item(key: &str, art: &ArtifactLock) -> Result<ReplayItem, InstallError> {
    let invalid = || InstallError::Resolve(format!("{LOCK_FILE} has an invalid artifact key `{key}`"));
    let parts = cache::maven_parts(key).ok_or_else(invalid)?;
    let module = format!("{}:{}", parts.group, parts.artifact).parse().map_err(|_| invalid())?;
    let mut maven = MavenKey::new(module, Version::new(parts.version), Extension::new(parts.ext));
    if let Some(classifier) = parts.classifier {
        maven = maven.with_classifier(Classifier::new(classifier));
    }
    let mut sha256 = [0u8; 32];
    let bad_hash = || InstallError::Resolve(format!("{LOCK_FILE} has an invalid sha256 for {key}"));
    if art.sha256.len() != 64 || !art.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad_hash());
    }
    for (i, byte) in sha256.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&art.sha256[i * 2..i * 2 + 2], 16).map_err(|_| bad_hash())?;
    }
    Ok(ReplayItem::new(maven, ExpectedArtifact { size: art.size, sha256 }).with_hint(SourceId::new(art.repo.as_str())))
}

fn replay_request(
    list: Vec<ReplayItem>,
    machine: &Machine,
    repos: &[Repo],
    cache_dir: &Path,
    mode: Mode,
) -> Result<rustier::replay::Replay, InstallError> {
    let shared = Resolver::shared();
    let spec = engine::CacheSpec {
        cache_dir,
        repositories: repos,
        machine,
        ttl: None,
        refresh: false,
        offline: mode == Mode::Lookup,
    };
    let cache = engine::build_file_cache(&spec, &shared.throttle)?.with_retry(3).with_max_redirections(Some(10));
    let resolver = rustier::Resolver::with_cache(cache).with_routing(routing::routing(repos, false)?);
    let request =
        resolver.replay(vec![list]).with_trust(if mode == Mode::Verify { Trust::Strict } else { Trust::Fast });
    Ok(request)
}

pub(crate) fn restore<'a>(
    keys: &BTreeSet<String>,
    artifact: impl Fn(&str) -> Option<&'a ArtifactLock>,
    machine: &Machine,
    repos: &[Repo],
    cache_dir: &Path,
    mode: Mode,
) -> Result<FetchReport, InstallError> {
    if keys.is_empty() {
        return Ok(FetchReport::default());
    }
    let mut list = Vec::with_capacity(keys.len());
    for key in keys {
        let art = artifact(key).ok_or_else(|| {
            InstallError::Resolve(format!("{LOCK_FILE} references {key}, which has no artifacts entry"))
        })?;
        let group = repo::group_of(key);
        if repo::allowed_repos(repos, group).is_empty() {
            return Err(InstallError::Resolve(format!("{key}: {}", repo::no_repository_for(group))));
        }
        list.push(item(key, art)?);
    }
    let request = replay_request(list, machine, repos, cache_dir, mode)?;
    let shared = Resolver::shared();
    let result = shared
        .runtime
        .block_on(async { if mode == Mode::Lookup { request.lookup().await } else { request.run().await } });
    let report = match &result {
        Ok(report) => report,
        Err(error) => error.partial().ok_or_else(|| InstallError::Resolve(error.to_string()))?,
    };
    let mut out = FetchReport::default();
    let mut failure = FetchFailure { errors: Vec::new(), attempted: Default::default() };
    // list(0) preserves the projected positions even when transfers coalesce.
    for (key, record) in keys.iter().zip(report.list(0).expect("one projection")) {
        let mut url = None;
        for attempt in record.attempts.iter().filter(|a| a.operation == Operation::Download) {
            if let Some(repo) = repos.iter().find(|r| r.id == attempt.source.id.as_str()) {
                let source = format!("{}{}", repo.fetch_url(), cache::maven_path(key).expect("validated key"));
                *failure.attempted.entry(host_of(&source)).or_default() += 1;
                url = Some(source);
            }
        }
        match &record.result {
            Ok(found) => {
                let file = &found.file;
                out.paths.insert(key.clone(), file.path.clone());
                let downloaded = file.status != rustier::cache::TransferStatus::Present;
                // Only count same-size cache hits hashed under --verify.
                let corrupt = record.warnings.iter().any(|warning| {
                    let ReplayWarning::CorruptCopy { attempt } = warning else { return false };
                    matches!(&record.attempts[*attempt].result,
                        Err(ReplayFailure::Transfer(VerifiedFileError::Mismatch(m))) if m.observed_sha256.is_some())
                });
                out.verified += usize::from(mode == Mode::Verify && (!downloaded || corrupt));
                out.repaired += usize::from(downloaded && corrupt);
                out.downloaded += usize::from(downloaded);
                out.present += usize::from(!downloaded);
                out.bytes += file.bytes_downloaded;
            }
            // Only a genuine miss may be projected to a future path. Falling
            // back to the size-only path lookup after a failed probe could
            // put a known corrupt copy back on a classpath.
            Err(ReplayFailure::Missing) if mode == Mode::Lookup => {}
            Err(error) if mode == Mode::Lookup => {
                return Err(InstallError::Resolve(format!("cannot locate cached artifact {key}: {error}")));
            }
            Err(error) => failure.errors.push(fetch_error(key.to_owned(), url.unwrap_or_default(), error)),
        }
    }
    if !failure.errors.is_empty() {
        return Err(InstallError::Fetch(failure));
    }
    Ok(out)
}

fn fetch_error(key: String, url: String, error: &ReplayFailure) -> FetchError {
    if let ReplayFailure::Transfer(VerifiedFileError::Mismatch(m)) = error {
        return match m.observed_sha256 {
            Some(actual) => FetchError::Checksum {
                key,
                url,
                expected: fs_util::hex(&m.expected.sha256),
                actual: fs_util::hex(&actual),
            },
            None => FetchError::Size { key, url, expected: m.expected.size, actual: m.observed_size },
        };
    }
    if let ReplayFailure::Transfer(VerifiedFileError::Artifact(e)) = error
        && let Some(status) = e.http_status()
    {
        return FetchError::Http { key, url, status, hint: http_hint(status), retry_after: None };
    }
    FetchError::Transport { key, host: host_of(&url), url, message: error.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn locked() -> ArtifactLock {
        ArtifactLock { repo: "first".into(), size: 3, sha256: fs_util::sha256_hex(b"jar") }
    }

    #[test]
    fn v1_snapshots_and_nonstandard_repository_roots_use_the_existing_fetcher() {
        let machine = Machine::none();
        let mut repos = [Repo::central()];
        let keys = |version: &str| BTreeSet::from([format!("org.example:lib:{version}")]);
        assert!(supported(&machine, &repos, &keys("1.0")));
        assert!(!supported(&machine, &repos, &keys("1.0-SNAPSHOT")));
        assert!(!supported(&machine, &repos, &keys("1.0-20261130.120102-1")));
        repos[0].url = "https://repo.example/internal%20libs/".into();
        assert!(!supported(&machine, &repos, &keys("1.0")));
    }

    #[test]
    fn typed_key_preserves_classifier_extension_and_digest() {
        let mut art = locked();
        let replay = item("org.example:lib_3:1.0:linux@zip", &art).unwrap();
        assert_eq!(replay.key.classifier.unwrap().as_str(), "linux");
        assert_eq!(replay.key.extension.as_str(), "zip");
        assert_eq!(fs_util::hex(&replay.expected.sha256), art.sha256);
        assert!(item("org.example:../lib:1.0", &art).is_err());
        art.sha256.replace_range(..1, "+");
        assert!(item("org.example:lib:1.0", &art).is_err());
    }

    #[test]
    fn lookup_rechecks_eligibility_and_a_fallbacks_bytes_without_a_download() {
        let tmp = tempfile::tempdir().unwrap();
        let machine = Machine::none();
        let key = "org.example:lib:1.0";
        let keys = BTreeSet::from([key.to_owned()]);
        let art = locked();
        let repos = [
            Repo { id: "first".into(), url: "https://one.invalid/".into(), ..Default::default() },
            Repo {
                id: "second".into(),
                url: "https://two.invalid/".into(),
                exclusive_groups: vec!["org.example".into()],
                ..Default::default()
            },
            Repo {
                id: "third".into(),
                url: "https://three.invalid/".into(),
                also_serves: vec!["org.example".into()],
                ..Default::default()
            },
        ];
        let path = |repo: &Repo| {
            cache::cache_path(tmp.path(), &format!("{}{}", repo.url, cache::maven_path(key).unwrap()), None).unwrap()
        };
        let first = path(&repos[0]);
        let second = path(&repos[1]);
        for file in [&first, &second] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, b"jar").unwrap();
        }
        let lookup = || restore(&keys, |_| Some(&art), &machine, &repos, tmp.path(), Mode::Lookup);
        assert_eq!(lookup().unwrap().paths[key], second);
        // A new request must reuse the verdict for an unchanged file on Unix.
        // On other systems the runtime deliberately rehashes the fallback.
        let request =
            replay_request(vec![item(key, &art).unwrap()], &machine, &repos, tmp.path(), Mode::Lookup).unwrap();
        let report = Resolver::shared().runtime.block_on(request.lookup()).unwrap();
        let evidence = report.records()[0].result.as_ref().unwrap().file.verification;
        assert_eq!(
            evidence,
            if cfg!(unix) { rustier::cache::Verification::Reused } else { rustier::cache::Verification::Hashed }
        );
        std::fs::write(&second, b"bad").unwrap();
        assert!(matches!(lookup(), Err(InstallError::Resolve(message)) if message.contains(key)));
        std::fs::remove_file(&second).unwrap();
        assert!(lookup().unwrap().paths.is_empty());
    }
}
