//! The Rust lock-restore fetcher against a local HTTP server (no network, no `cs`).

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use scpm_model::lockfile::{ArtifactLock, Classpath, ClasspathEntry, Lockfile};
use scpm_resolve::fetch::{FetchItem, FetchOptions, fetch_all, sha256_file};
use scpm_resolve::install::fetch_items;
use scpm_resolve::repo::{Auth, Repo};

use crate::support::{HELLO_JAR_PATH, Reply, Server, hello_repo_files};

const JAR: &[u8] = b"PK\x03\x04 not really a jar, but bytes with a known sha256";

fn sha256(bytes: &[u8]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("f");
    fs::write(&p, bytes).unwrap();
    sha256_file(&p).unwrap()
}

fn item(url: String, dest: &Path, body: &[u8]) -> FetchItem {
    FetchItem {
        key: "com.example:hello:1.0".into(),
        url,
        dest: dest.to_path_buf(),
        sha256: sha256(body),
        size: body.len() as u64,
        auth: Ok(None),
        verify_cached: false,
        cache_verdict: false,
        fallbacks: Vec::new(),
    }
}

#[test]
fn fallbacks_are_asked_only_after_a_not_found_each_with_its_own_credentials() {
    let basic = |user: &str, password: &str| Ok(Some(Auth::Basic { user: user.into(), password: password.into() }));
    let source = |server: &Server, cache: &Path, auth: Result<Option<Auth>, String>| FetchItem {
        auth,
        ..item(server.url(HELLO_JAR_PATH), &cache.join(format!("{}/hello-1.0.jar", server.port)), JAR)
    };

    // The hint answers 404 for its own token; the fallback must get its own token, not the hint's.
    let hint = Server::maven(Default::default(), Some(("a", "token-a")));
    let other = Server::maven(hello_repo_files(JAR), Some(("b", "token-b")));
    let cache = tempfile::tempdir().unwrap();
    let mut first = source(&hint, cache.path(), basic("a", "token-a"));
    first.fallbacks = vec![source(&other, cache.path(), basic("b", "token-b"))];
    assert_eq!(fetch_all(vec![first], FetchOptions::default()).unwrap().downloaded, 1);
    assert_eq!(hint.count(HELLO_JAR_PATH), 1);
    let sent: Vec<Option<String>> = other.requests.lock().unwrap().iter().map(|r| r.authorization.clone()).collect();
    assert_eq!(sent.len(), 1);
    assert!(sent.iter().all(|a| a.as_deref() == Some("Basic Yjp0b2tlbi1i")), "token B only: {sent:?}");

    // A 401 (or 403) from the hint is an answer, not a miss: no fallback is asked.
    let locked = Server::maven(hello_repo_files(JAR), Some(("alice", "s3cret")));
    let open = Server::maven(hello_repo_files(JAR), None);
    let cache = tempfile::tempdir().unwrap();
    let mut first = source(&locked, cache.path(), Ok(None));
    first.fallbacks = vec![source(&open, cache.path(), Ok(None))];
    let err = fetch_all(vec![first], FetchOptions::default()).unwrap_err().to_string();
    assert!(err.contains("HTTP 401"), "{err}");
    assert_eq!(open.requests.lock().unwrap().len(), 0);

    // A hint that can't be asked (an unset credential variable) is skipped like a 404; its
    // problem is the error only when no source has the file.
    let cache = tempfile::tempdir().unwrap();
    let mut first = source(&locked, cache.path(), Err("repository `a` needs `UNSET`, which is not set".into()));
    first.fallbacks = vec![source(&open, cache.path(), Ok(None))];
    let report = fetch_all(vec![first], FetchOptions::default()).unwrap();
    assert_eq!(report.downloaded, 1);
    // ... but it is a warning, so a missing token doesn't go unnoticed.
    assert_eq!(report.warnings.len(), 1, "{:?}", report.warnings);
    assert!(
        report.warnings[0].contains("was not asked") && report.warnings[0].contains("`UNSET`"),
        "{:?}",
        report.warnings
    );
    let empty = Server::maven(Default::default(), None);
    let mut first = source(&locked, cache.path(), Err("repository `a` needs `UNSET`, which is not set".into()));
    first.fallbacks = vec![source(&empty, cache.path(), Ok(None))];
    first.dest = cache.path().join("elsewhere/hello-1.0.jar");
    let err = fetch_all(vec![first], FetchOptions::default()).unwrap_err().to_string();
    assert!(err.contains("`UNSET`"), "{err}");

    // The hint answers 404 and the only other source can't be asked: the error says why.
    let cache = tempfile::tempdir().unwrap();
    let mut first = source(&empty, cache.path(), Ok(None));
    first.fallbacks =
        vec![source(&open, cache.path(), Err("repository `acme` needs `ACME_TOKEN`, which is not set".into()))];
    let err = fetch_all(vec![first], FetchOptions::default()).unwrap_err().to_string();
    assert!(err.contains("HTTP 404"), "{err}");
    assert!(err.contains("note: ") && err.contains("was not asked") && err.contains("`ACME_TOKEN`"), "{err}");
}

#[test]
fn oversized_bodies_are_rejected_before_they_are_written() {
    let big = vec![b'x'; 4 << 20];
    let server = Server::start(move |_, _| Reply::Ok(big.clone()));
    let cache = tempfile::tempdir().unwrap();
    let dest = cache.path().join("hello-1.0.jar");
    let err =
        fetch_all(vec![item(server.url(HELLO_JAR_PATH), &dest, JAR)], FetchOptions::default()).unwrap_err().to_string();
    assert!(err.contains("but the lock says"), "{err}");
    assert!(!dest.exists());
    assert_eq!(fs::read_dir(cache.path()).unwrap().count(), 0, "no partial file is left behind");
}

#[test]
fn files_cached_under_another_user_are_hash_checked() {
    let cache = tempfile::tempdir().unwrap();
    let dest = cache.path().join("hello-1.0.jar");
    let tampered = vec![b'!'; JAR.len()];
    fs::write(&dest, &tampered).unwrap();
    let mut it = item("http://127.0.0.1:9/never".into(), &dest, JAR);
    it.auth = Err("repository `acme`: environment variable `ACME_USER` (user) is not set".into());
    it.verify_cached = true;
    let err = fetch_all(vec![it.clone()], FetchOptions::default()).unwrap_err().to_string();
    assert!(err.contains("ACME_USER"), "a same-size file with other bytes is not trusted: {err}");
    fs::write(&dest, JAR).unwrap();
    assert_eq!(fetch_all(vec![it], FetchOptions::default()).unwrap().present, 1);
}

#[test]
fn truncated_bodies_are_retried() {
    let server =
        Server::start(|_, seen| if seen == 0 { Reply::Truncated(JAR[..10].to_vec()) } else { Reply::Ok(JAR.to_vec()) });
    let cache = tempfile::tempdir().unwrap();
    let dest = cache.path().join("hello-1.0.jar");
    let report = fetch_all(vec![item(server.url(HELLO_JAR_PATH), &dest, JAR)], FetchOptions::default()).unwrap();
    assert_eq!(report.downloaded, 1);
    assert_eq!(fs::read(&dest).unwrap(), JAR);
    assert_eq!(server.count(HELLO_JAR_PATH), 2, "the truncated body was retried");
}

#[test]
fn retry_after_is_honoured() {
    let server = Server::start(|_, seen| {
        if seen == 0 { Reply::Status(503, vec![("Retry-After".into(), "2".into())]) } else { Reply::Ok(JAR.to_vec()) }
    });
    let cache = tempfile::tempdir().unwrap();
    let dest = cache.path().join("hello-1.0.jar");
    let started = Instant::now();
    fetch_all(vec![item(server.url(HELLO_JAR_PATH), &dest, JAR)], FetchOptions::default()).unwrap();
    // The default first backoff is 500ms; Retry-After asked for 2s.
    assert!(started.elapsed() >= Duration::from_secs(2), "{:?}", started.elapsed());
    assert_eq!(server.count(HELLO_JAR_PATH), 2);
}

#[test]
fn transport_errors_collapse_per_host_with_a_hint() {
    // A port nothing listens on.
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let cache = tempfile::tempdir().unwrap();
    let items: Vec<FetchItem> = (0..3)
        .map(|i| {
            let mut it =
                item(format!("http://127.0.0.1:{port}/m/a{i}.jar"), &cache.path().join(format!("a{i}.jar")), JAR);
            it.key = format!("g:a{i}:1.0");
            it
        })
        .collect();
    let err = fetch_all(items, FetchOptions::default()).unwrap_err().to_string();
    assert_eq!(err.lines().count(), 2, "one line for the host plus the hint: {err}");
    assert!(err.contains(&format!("127.0.0.1:{port}: 3 downloads failed")), "{err}");
    assert!(err.to_lowercase().contains("connection refused"), "the source chain is included: {err}");
    assert!(err.contains("are you offline or behind a proxy?"), "{err}");
}

#[test]
fn http_errors_are_not_mistaken_for_being_offline() {
    let server = Server::maven(hello_repo_files(JAR), None);
    let cache = tempfile::tempdir().unwrap();
    let missing = item(server.url("/maven/missing.jar"), &cache.path().join("missing.jar"), JAR);
    let err = fetch_all(vec![missing], FetchOptions::default()).unwrap_err().to_string();
    assert!(err.contains("HTTP 404") && !err.contains("offline"), "{err}");
}

#[test]
fn verify_rehashes_and_repairs_cached_files() {
    let server = Server::maven(hello_repo_files(JAR), None);
    let cache = tempfile::tempdir().unwrap();
    let dest = cache.path().join("hello-1.0.jar");
    let mut corrupt = JAR.to_vec();
    corrupt[0] ^= 0xff;
    fs::write(&dest, &corrupt).unwrap();
    let it = || item(server.url(HELLO_JAR_PATH), &dest, JAR);

    // Without --verify, a file of the right size is trusted.
    let report = fetch_all(vec![it()], FetchOptions::default()).unwrap();
    assert_eq!((report.present, report.downloaded), (1, 0));

    let report = fetch_all(vec![it()], FetchOptions { verify: true, ..Default::default() }).unwrap();
    assert_eq!((report.verified, report.repaired, report.downloaded), (1, 1, 1));
    assert_eq!(fs::read(&dest).unwrap(), JAR);

    let report = fetch_all(vec![it()], FetchOptions { verify: true, ..Default::default() }).unwrap();
    assert_eq!((report.verified, report.repaired, report.present), (1, 0, 1));
}

#[test]
fn credential_errors_only_matter_when_downloading() {
    let cache = tempfile::tempdir().unwrap();
    let dest = cache.path().join("hello-1.0.jar");
    let mut it = item("http://127.0.0.1:9/never".into(), &dest, JAR);
    it.auth = Err("repository `acme`: environment variable `ACME_TOKEN` (token) is not set".into());
    let err = fetch_all(vec![it.clone()], FetchOptions::default()).unwrap_err().to_string();
    assert!(err.contains("ACME_TOKEN"), "{err}");

    fs::write(&dest, JAR).unwrap();
    assert_eq!(fetch_all(vec![it], FetchOptions::default()).unwrap().present, 1);
}

fn hello_lock() -> Lockfile {
    let mut lock = Lockfile { lockfile_version: 2, ..Default::default() };
    lock.boot.insert("test".into(), Classpath::plain([ClasspathEntry::Artifact("com.example:hello:1.0".into())]));
    lock.artifacts.insert(
        "com.example:hello:1.0".into(),
        ArtifactLock { repo: "local".into(), sha256: sha256(JAR), size: JAR.len() as u64 },
    );
    lock
}

#[cfg(unix)]
struct RestoreMode(std::path::PathBuf, u32);

#[cfg(unix)]
impl Drop for RestoreMode {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(self.1));
    }
}

#[cfg(unix)]
fn make_unreadable(path: &Path) -> Option<RestoreMode> {
    use std::os::unix::fs::PermissionsExt;
    let prev = fs::metadata(path).ok()?.permissions().mode();
    fs::set_permissions(path, fs::Permissions::from_mode(0o000)).ok()?;
    let guard = RestoreMode(path.to_path_buf(), prev);
    if fs::File::open(path).is_err() {
        Some(guard)
    } else {
        drop(guard);
        None
    }
}

#[test]
fn fallback_download_caches_verdict_and_invalidates_on_change_or_verify() {
    let hint = Server::maven(Default::default(), None);
    let fallback = Server::maven(hello_repo_files(JAR), None);
    let repos = vec![
        Repo { id: "local".into(), url: hint.url("/maven/"), ..Default::default() },
        Repo { id: "mirror".into(), url: fallback.url("/maven/"), ..Default::default() },
    ];
    let cache = tempfile::tempdir().unwrap();
    let lock = hello_lock();
    let fallback_jar =
        cache.path().join(format!("http/127.0.0.1%3A{}/maven/com/example/hello/1.0/hello-1.0.jar", fallback.port));

    // First restore misses on `local` (404) and downloads from `mirror` (fallback).
    let items = fetch_items(&lock, &repos, cache.path(), &mut Vec::new()).unwrap();
    assert_eq!(items[0].url, hint.url(HELLO_JAR_PATH));
    let report = fetch_all(items, FetchOptions::default()).unwrap();
    assert_eq!((report.downloaded, report.present), (1, 0));
    assert_eq!(hint.count(HELLO_JAR_PATH), 1);
    assert_eq!(fallback.count(HELLO_JAR_PATH), 1);
    assert_eq!(fs::read(&fallback_jar).unwrap(), JAR);

    // Second restore must trust the cached verdict without opening/reading `fallback_jar`.
    #[cfg(unix)]
    let _guard = make_unreadable(&fallback_jar);
    let items = fetch_items(&lock, &repos, cache.path(), &mut Vec::new()).unwrap();
    assert_eq!(items[0].dest, fallback_jar);
    let report = fetch_all(items, FetchOptions::default()).unwrap();
    assert_eq!((report.downloaded, report.present), (0, 1));
    assert_eq!(hint.count(HELLO_JAR_PATH), 1);
    assert_eq!(fallback.count(HELLO_JAR_PATH), 1);
    #[cfg(unix)]
    drop(_guard);

    // Changing mtime with corrupt same-size bytes invalidates the verdict and repairs from fallback.
    let mtime = fs::metadata(&fallback_jar).unwrap().modified().unwrap();
    let mut corrupt = JAR.to_vec();
    corrupt[0] ^= 0xff;
    fs::write(&fallback_jar, &corrupt).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&fallback_jar)
        .unwrap()
        .set_modified(mtime + Duration::from_secs(2))
        .unwrap();
    let items = fetch_items(&lock, &repos, cache.path(), &mut Vec::new()).unwrap();
    assert_eq!(items[0].url, hint.url(HELLO_JAR_PATH), "corrupt fallback copy must not displace the hint");
    assert!(items[0].fallbacks[0].verify_cached);
    let report = fetch_all(items, FetchOptions::default()).unwrap();
    assert_eq!((report.downloaded, report.repaired), (1, 1));
    assert_eq!(fs::read(&fallback_jar).unwrap(), JAR);
    assert_eq!(fallback.count(HELLO_JAR_PATH), 2);

    // Changing size invalidates the verdict and repairs.
    fs::write(&fallback_jar, &JAR[..10]).unwrap();
    let items = fetch_items(&lock, &repos, cache.path(), &mut Vec::new()).unwrap();
    assert_eq!(items[0].url, hint.url(HELLO_JAR_PATH));
    let report = fetch_all(items, FetchOptions::default()).unwrap();
    assert_eq!((report.downloaded, report.present), (1, 0));
    assert_eq!(fs::read(&fallback_jar).unwrap(), JAR);

    // Even with `(len, mtime)` preserved after corruption, `--verify` detects and repairs it.
    let stamp_time = fs::metadata(&fallback_jar).unwrap().modified().unwrap();
    fs::write(&fallback_jar, &corrupt).unwrap();
    fs::OpenOptions::new().write(true).open(&fallback_jar).unwrap().set_modified(stamp_time).unwrap();
    let items = fetch_items(&lock, &repos, cache.path(), &mut Vec::new()).unwrap();
    let report = fetch_all(items, FetchOptions { verify: true, ..Default::default() }).unwrap();
    assert_eq!((report.verified, report.repaired, report.downloaded), (1, 1, 1));
    assert_eq!(fs::read(&fallback_jar).unwrap(), JAR);

    // After `--verify` repair, the refreshed verdict works without re-reading the file.
    #[cfg(unix)]
    let _guard = make_unreadable(&fallback_jar);
    let items = fetch_items(&lock, &repos, cache.path(), &mut Vec::new()).unwrap();
    assert_eq!(items[0].dest, fallback_jar);
    let report = fetch_all(items, FetchOptions::default()).unwrap();
    assert_eq!((report.downloaded, report.present), (0, 1));
}

#[test]
fn cached_verdict_for_verify_cached_item_skips_rehash_until_change_or_verify() {
    let server = Server::maven(hello_repo_files(JAR), None);
    let cache = tempfile::tempdir().unwrap();
    let dest = cache.path().join("helpers/hello-1.0.jar");
    let mut fetch_item = item(server.url(HELLO_JAR_PATH), &dest, JAR);
    fetch_item.verify_cached = true;
    fetch_item.cache_verdict = true;

    let report = fetch_all(vec![fetch_item.clone()], FetchOptions::default()).unwrap();
    assert_eq!((report.downloaded, report.present), (1, 0));
    assert_eq!(server.count(HELLO_JAR_PATH), 1);

    // Second check trusts the persisted verdict without opening/hashing `dest`.
    #[cfg(unix)]
    let _guard = make_unreadable(&dest);
    let report = fetch_all(vec![fetch_item.clone()], FetchOptions::default()).unwrap();
    assert_eq!((report.downloaded, report.present), (0, 1));
    assert_eq!(server.count(HELLO_JAR_PATH), 1);
    #[cfg(unix)]
    drop(_guard);

    // Changing mtime invalidates the verdict, detects corrupt bytes, repairs, and refreshes verdict.
    let mtime = fs::metadata(&dest).unwrap().modified().unwrap();
    let mut corrupt = JAR.to_vec();
    corrupt[0] ^= 0xff;
    fs::write(&dest, &corrupt).unwrap();
    fs::OpenOptions::new().write(true).open(&dest).unwrap().set_modified(mtime + Duration::from_secs(2)).unwrap();
    let report = fetch_all(vec![fetch_item.clone()], FetchOptions::default()).unwrap();
    assert_eq!((report.downloaded, report.repaired), (1, 1));
    assert_eq!(server.count(HELLO_JAR_PATH), 2);
    assert_eq!(fs::read(&dest).unwrap(), JAR);

    // Preserving `(len, mtime)` after corruption still triggers repair under `--verify`.
    let stamp_time = fs::metadata(&dest).unwrap().modified().unwrap();
    fs::write(&dest, &corrupt).unwrap();
    fs::OpenOptions::new().write(true).open(&dest).unwrap().set_modified(stamp_time).unwrap();
    let report = fetch_all(vec![fetch_item.clone()], FetchOptions { verify: true, ..Default::default() }).unwrap();
    assert_eq!((report.verified, report.repaired, report.downloaded), (1, 1, 1));
    assert_eq!(fs::read(&dest).unwrap(), JAR);

    // Repaired file has a fresh valid verdict and again skips reading `dest`.
    #[cfg(unix)]
    let _guard = make_unreadable(&dest);
    let report = fetch_all(vec![fetch_item], FetchOptions::default()).unwrap();
    assert_eq!((report.downloaded, report.present), (0, 1));
}
