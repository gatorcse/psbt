//! Restoring locked artifacts into the coursier cache without coursier (design §5.2).
//!
//! The lock already knows every URL and sha256, so there is no resolution: missing jars are
//! downloaded in one concurrent burst (HTTP/2, no POMs). Files are written the way coursier
//! writes them: a `.<name>.part` temporary renamed into place while holding the per-file
//! `<file>.lock` that coursier's JVM side also takes (`FileChannel.tryLock`, which is a POSIX
//! `fcntl` record lock on Unix), so `cs` and `scpk` can share one cache concurrently. No
//! checksum sidecars are written: coursier fetches `.sha1` files on demand when it needs them.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;
use tokio::sync::Semaphore;

use crate::machine::{ProxyChoice, ProxySettings};
use crate::repo::{Auth, user_agent};
use scpk_fs::fs_util::{self, FileLockError, FileStamp};

pub use scpk_fs::fs_util::sha256_file;

/// One file to make present in the cache.
#[derive(Debug, Clone)]
pub struct FetchItem {
    pub key: String,
    pub url: String,
    pub dest: PathBuf,
    /// Lowercase hex sha256 the file must have.
    pub sha256: String,
    pub size: u64,
    /// Credentials for the URL's repository; an error (e.g. an unset environment variable) is
    /// only reported if the file actually has to be downloaded.
    pub auth: Result<Option<Auth>, String>,
    /// `dest` may hold a file cached under another identity: trust it only if its sha256
    /// matches the lock (or matches a persisted verdict when `cache_verdict` is true).
    pub verify_cached: bool,
    /// Persist and reuse a `(path, size, mtime) -> sha256` verdict file (`.scpk-sha256`) alongside
    /// `dest` so repeated restores avoid re-hashing unchanged files outside `--verify`.
    pub cache_verdict: bool,
    /// Other repositories the file may come from, tried in order when this one answers 404 or
    /// 410 (design §5.4: the lock's repository is a hint). Each has its own URL, cache path and
    /// credentials, and none has fallbacks of its own; the sha256 is checked either way.
    pub fallbacks: Vec<FetchItem>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FetchOptions {
    /// Re-hash files already in the cache against the lock (`scpk install --verify`) and
    /// re-download those that don't match.
    pub verify: bool,
    /// The proxy (design §5.9); reqwest's own environment lookup is off. An unusable proxy for
    /// a scheme is only reported if something must be downloaded with that scheme.
    pub proxy: ProxyChoice,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct FetchReport {
    pub present: usize,
    pub downloaded: usize,
    pub bytes: u64,
    /// Cached files re-hashed with `--verify`.
    pub verified: usize,
    /// Cached files that failed `--verify` and were downloaded again.
    pub repaired: usize,
    /// Problems that didn't stop the restore, e.g. a lock's repository that couldn't be asked
    /// (an unset credential variable) while another repository had the file.
    #[serde(skip)]
    pub warnings: Vec<String>,
    /// Winning destination path per [`FetchItem::key`] (both already-present and fetched items).
    #[serde(skip)]
    pub paths: BTreeMap<String, PathBuf>,
}

#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("{key}: {url} returned HTTP {status}{hint}")]
    Http { key: String, url: String, status: u16, hint: &'static str, retry_after: Option<Duration> },
    #[error("{key}: download from {url} failed: {message}")]
    Transport { key: String, url: String, host: String, message: String },
    #[error("{key}: {url} sent {actual} bytes, but the lock says {expected}")]
    Size { key: String, url: String, expected: u64, actual: u64 },
    #[error("{key}: checksum mismatch for {url}: expected sha256 {expected}, got {actual}")]
    Checksum { key: String, url: String, expected: String, actual: String },
    #[error("{key}: cannot write {path}: {source}")]
    Io { key: String, path: PathBuf, source: io::Error },
    #[error("{key}: timed out waiting for another process to finish downloading {path}")]
    LockTimeout { key: String, path: PathBuf },
    #[error("{key}: {message}")]
    Credentials { key: String, message: String },
    #[error("{0}")]
    Proxy(String),
    /// No source had the file: the first one's answer, and why other sources weren't asked.
    #[error("{error}{}", notes.iter().map(|n| format!("\n  note: {n}")).collect::<String>())]
    WithNotes { error: Box<FetchError>, notes: Vec<String> },
}

/// Every failed download, plus how many downloads were attempted per host.
#[derive(Debug)]
pub struct FetchFailure {
    pub errors: Vec<FetchError>,
    pub attempted: BTreeMap<String, usize>,
}

impl fmt::Display for FetchFailure {
    /// One line per problem: transport errors are collapsed per host (with a hint when every
    /// request to the host failed before an HTTP response), and credential and proxy errors per
    /// message.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut lines: Vec<String> = Vec::new();
        let mut transport: BTreeMap<&str, Vec<&FetchError>> = BTreeMap::new();
        let mut credentials: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        let mut proxy: Vec<&str> = Vec::new();
        for e in &self.errors {
            match e {
                FetchError::Transport { host, .. } => transport.entry(host).or_default().push(e),
                FetchError::Credentials { key, message } => credentials.entry(message).or_default().push(key),
                FetchError::Proxy(message) => {
                    if !proxy.contains(&message.as_str()) {
                        proxy.push(message);
                    }
                }
                other => lines.push(other.to_string()),
            }
        }
        for (host, errors) in transport {
            let mut line = if errors.len() == 1 {
                errors[0].to_string()
            } else {
                let FetchError::Transport { key, url, message, .. } = errors[0] else { unreachable!() };
                format!("{host}: {} downloads failed (first: {key} from {url}): {message}", errors.len())
            };
            if self.attempted.get(host).is_some_and(|n| *n == errors.len()) {
                line.push_str(&format!(
                    "\n  help: every request to {host} failed before an HTTP response; are you offline or behind a proxy?"
                ));
            }
            lines.push(line);
        }
        for (message, keys) in credentials {
            lines.push(if keys.len() == 1 {
                format!("{}: {message}", keys[0])
            } else {
                format!("{message} (needed to download {} artifacts, e.g. {})", keys.len(), keys[0])
            });
        }
        lines.extend(proxy.into_iter().map(str::to_string));
        f.write_str(&lines.join("\n"))
    }
}

const CONCURRENCY: usize = 32;
const ATTEMPTS: u32 = 4;
/// The longest `Retry-After` honoured on 429/503.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);

pub(crate) fn http_hint(status: u16) -> &'static str {
    match status {
        401 | 403 => " (check the repository's credentials)",
        404 => " (the artifact is missing from the repository; was the lock made against another repository?)",
        _ => "",
    }
}

pub(crate) fn host_of(url: &str) -> String {
    url.split_once("://").map(|(_, rest)| rest.split('/').next().unwrap_or(rest)).unwrap_or(url).to_string()
}

/// Downloads every missing item. Present files are trusted if their size matches the lock
/// (artifacts are immutable); with `verify` they are re-hashed and re-downloaded on mismatch.
pub fn fetch_all(items: Vec<FetchItem>, opts: FetchOptions) -> Result<FetchReport, FetchFailure> {
    let mut report = FetchReport::default();
    let mut present = Vec::new();
    let mut missing = Vec::new();
    for item in items {
        if let Ok(meta) = fs::metadata(&item.dest)
            && meta.len() == item.size
        {
            present.push((item, meta));
        } else {
            let record_verdict = fs_util::take_verdict_flag(&item.dest) || item.cache_verdict;
            missing.push((item, false, record_verdict));
        }
    }
    if !opts.verify {
        // Files possibly cached by another identity (or pinned helpers) are trusted after a hash
        // check, or a matching persisted `(path, size, mtime)` verdict when `cache_verdict` is set.
        let mut checked_present = Vec::new();
        let mut to_hash = Vec::new();
        for (item, meta) in present {
            if !item.verify_cached
                || (item.cache_verdict && fs_util::read_verdict(&item.dest, &meta).is_some_and(|h| h == item.sha256))
            {
                checked_present.push(item);
            } else {
                let before = item.cache_verdict.then(|| fs_util::file_stamp_from_meta(&item.dest, &meta)).flatten();
                to_hash.push((item, before));
            }
        }
        let hashes = hash_files(to_hash.iter().map(|(i, _)| i.dest.as_path()).collect());
        for ((item, before), hash) in to_hash.into_iter().zip(hashes) {
            if hash.as_deref().is_ok_and(|h| h == item.sha256) {
                if item.cache_verdict {
                    fs_util::write_verdict_if_unchanged(&item.dest, before.as_ref(), &item.sha256);
                }
                checked_present.push(item);
            } else {
                let record_verdict = fs_util::take_verdict_flag(&item.dest) || item.cache_verdict;
                missing.push((item, true, record_verdict));
            }
        }
        report.present = checked_present.len();
        for item in checked_present {
            report.paths.insert(item.key, item.dest);
        }
    } else {
        report.verified = present.len();
        let before_stamps: Vec<Option<FileStamp>> = present
            .iter()
            .map(|(i, m)| {
                (i.cache_verdict || fs_util::has_verdict(&i.dest))
                    .then(|| fs_util::file_stamp_from_meta(&i.dest, m))
                    .flatten()
            })
            .collect();
        let hashes = hash_files(present.iter().map(|(i, _)| i.dest.as_path()).collect());
        for (((item, _), before), hash) in present.into_iter().zip(before_stamps).zip(hashes) {
            if hash.as_deref().is_ok_and(|h| h == item.sha256) {
                fs_util::write_verdict_if_unchanged(&item.dest, before.as_ref(), &item.sha256);
                report.present += 1;
                report.paths.insert(item.key, item.dest);
            } else {
                let record_verdict = fs_util::take_verdict_flag(&item.dest) || item.cache_verdict;
                missing.push((item, true, record_verdict));
            }
        }
    }
    if missing.is_empty() {
        return Ok(report);
    }
    let mut errors = Vec::new();
    let mut proxy_errors: Vec<String> = Vec::new();
    let mut downloads = Vec::new();
    let proxy = opts.proxy.as_ref();
    for (item, repair, record_verdict) in missing {
        // With fallbacks, a source that can't be asked is skipped like one answering 404
        // ([`fetch_with_fallbacks`]); its problem is reported only if no source has the file.
        if !item.fallbacks.is_empty() {
            downloads.push((item, repair, record_verdict));
        } else if let Err(message) = &item.auth {
            errors.push(FetchError::Credentials { key: item.key.clone(), message: message.clone() });
        } else if let Some(Err(message)) = proxy.map(|p| p.route(&item.url)) {
            // The environment's proxy for this URL's scheme is unusable; other schemes go on.
            if !proxy_errors.contains(&message) {
                proxy_errors.push(message);
            }
        } else {
            downloads.push((item, repair, record_verdict));
        }
    }
    errors.extend(proxy_errors.into_iter().map(FetchError::Proxy));
    if downloads.is_empty() {
        return if errors.is_empty() { Ok(report) } else { Err(FetchFailure { errors, attempted: BTreeMap::new() }) };
    }
    let client = match client(proxy) {
        Ok(client) => client,
        Err(e) => {
            errors.push(FetchError::Proxy(format!("cannot use the proxy: {}", error_chain(&e))));
            return Err(FetchFailure { errors, attempted: BTreeMap::new() });
        }
    };
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
    // Only requests actually sent count, so "every request failed" stays true to its word.
    let (results, attempted) = runtime.block_on(download_all(&client, downloads, opts.verify, proxy));
    for (r, repair) in results {
        match r {
            Ok(Fetched { downloaded, rehashed, warnings, key, dest }) => {
                report.paths.insert(key, dest);
                for w in warnings {
                    if !report.warnings.contains(&w) {
                        report.warnings.push(w);
                    }
                }
                if rehashed && opts.verify {
                    report.verified += 1;
                }
                match downloaded {
                    Some(bytes) => {
                        report.downloaded += 1;
                        report.bytes += bytes;
                        if repair || rehashed {
                            report.repaired += 1;
                        }
                    }
                    None => report.present += 1,
                }
            }
            Err(e) => errors.push(e),
        }
    }
    if errors.is_empty() { Ok(report) } else { Err(FetchFailure { errors, attempted }) }
}

/// sha256 of each file, on a few threads.
fn hash_files(paths: Vec<&Path>) -> Vec<io::Result<String>> {
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 8);
    let chunk = paths.len().div_ceil(threads).max(1);
    std::thread::scope(|s| {
        let handles: Vec<_> = paths
            .chunks(chunk)
            .map(|c| s.spawn(move || c.iter().map(|p| fs_util::sha256_file(p)).collect::<Vec<_>>()))
            .collect();
        handles.into_iter().flat_map(|h| h.join().expect("hashing thread")).collect()
    })
}

/// The HTTP client: exactly the resolved proxy, never reqwest's own environment lookup.
/// Which requests use it is decided by [`ProxySettings::route`], the same matcher `scpk config
/// explain` uses and `cs`'s `http.nonProxyHosts` is built to agree with. Redirects never go
/// from HTTPS to plain HTTP, as in coursier.
fn client(proxy: Option<&ProxySettings>) -> reqwest::Result<reqwest::Client> {
    let routes = proxy.cloned();
    let mut builder = reqwest::Client::builder()
        .user_agent(user_agent())
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            match redirect_refusal(attempt.previous(), attempt.url(), routes.as_ref()) {
                Some(reason) => attempt.error(reason),
                None => attempt.follow(),
            }
        }))
        .no_proxy();
    if let Some(p) = proxy {
        // A proxy URL reqwest can't parse would silently mean "direct" inside the closure.
        for s in p.https.iter().chain(&p.http) {
            reqwest::Proxy::all(s.url())?;
        }
        let p = p.clone();
        builder = builder.proxy(reqwest::Proxy::custom(move |url| p.for_url(url.as_str()).map(|s| s.url())));
    }
    builder.build()
}

/// Up to 10 redirects, never from HTTPS to plain HTTP: the bytes are checked against the lock
/// either way, but coursier refuses such a downgrade and the fetcher must not differ. (reqwest
/// already drops `Authorization` when a redirect changes the scheme, host or port.) Nor to a
/// URL whose scheme's environment proxy is unusable: checked before the first request, it must
/// be checked again for the next, or the request would go out directly.
fn redirect_refusal(previous: &[reqwest::Url], next: &reqwest::Url, proxy: Option<&ProxySettings>) -> Option<String> {
    if previous.len() >= 10 {
        return Some("too many redirects".into());
    }
    let origin = next.host_str().map(|h| format!(" ({h})")).unwrap_or_default();
    let from_https = previous.iter().any(|u| u.scheme() == "https");
    if from_https && next.scheme() == "http" {
        return Some(format!("refused a redirect from HTTPS to plain HTTP{origin}"));
    }
    match proxy.map(|p| p.route(next.as_str())) {
        Some(Err(e)) => Some(format!("refused a redirect{origin}: {e}")),
        _ => None,
    }
}

/// Requests sent per host, for the "every request failed" help.
type Attempted = std::sync::Mutex<BTreeMap<String, usize>>;

async fn download_all(
    client: &reqwest::Client,
    items: Vec<(FetchItem, bool, bool)>,
    verify: bool,
    proxy: Option<&ProxySettings>,
) -> (Vec<(Result<Fetched, FetchError>, bool)>, BTreeMap<String, usize>) {
    let permits = Arc::new(Semaphore::new(CONCURRENCY));
    let attempted = Arc::new(Attempted::default());
    let tasks: Vec<_> = items
        .into_iter()
        .map(|(item, repair, record_verdict)| {
            let client = client.clone();
            let permits = permits.clone();
            let attempted = attempted.clone();
            let proxy = proxy.cloned();
            tokio::spawn(async move {
                let _permit = permits.acquire().await.expect("semaphore open");
                (
                    fetch_with_fallbacks(&client, &item, repair, verify, record_verdict, proxy.as_ref(), &attempted)
                        .await,
                    repair,
                )
            })
        })
        .collect();
    let mut out = Vec::with_capacity(tasks.len());
    for t in tasks {
        out.push(t.await.expect("download task panicked"));
    }
    let attempted = scpk_fs::lock(&attempted).clone();
    (out, attempted)
}

/// [`fetch_one`] from `item`, then from each of its fallbacks while the answer is 404 or 410
/// (design §5.4). A source whose credentials can't be read or whose scheme's proxy is unusable
/// can't be asked, and counts like a 404; any other answer (a 401 or 403, a transport error, a
/// checksum mismatch) ends the search. If no source has the file, the first one's answer is the
/// error, with a note for each source that couldn't be asked. If the first source couldn't be
/// asked but another had the file, that is a warning, so a missing token doesn't go unnoticed.
async fn fetch_with_fallbacks(
    client: &reqwest::Client,
    item: &FetchItem,
    repair: bool,
    verify: bool,
    record_verdict: bool,
    proxy: Option<&ProxySettings>,
    attempted: &Attempted,
) -> Result<Fetched, FetchError> {
    let unusable = |source: &FetchItem| -> Option<FetchError> {
        if let Err(message) = &source.auth {
            return Some(FetchError::Credentials { key: source.key.clone(), message: message.clone() });
        }
        proxy.and_then(|p| p.route(&source.url).err()).map(FetchError::Proxy)
    };
    let not_asked = |source: &FetchItem, why: &FetchError| {
        let why = match why {
            FetchError::Credentials { message, .. } | FetchError::Proxy(message) => message.clone(),
            other => other.to_string(),
        };
        format!("{} was not asked: {why}", source.url)
    };
    let count = |source: &FetchItem| {
        *scpk_fs::lock(attempted).entry(host_of(&source.url)).or_default() += 1;
    };
    let not_found = |r: &Result<Fetched, FetchError>| matches!(r, Err(FetchError::Http { status: 404 | 410, .. }));
    let mut skipped: Vec<String> = Vec::new();
    let first = match unusable(item) {
        Some(problem) => {
            if !item.fallbacks.is_empty() {
                skipped.push(not_asked(item, &problem));
            }
            Err(problem)
        }
        None => {
            count(item);
            let first = fetch_one(client, item, repair, verify, record_verdict).await;
            if !not_found(&first) {
                return first;
            }
            first
        }
    };
    let first_skipped = !skipped.is_empty();
    for fallback in &item.fallbacks {
        if let Some(problem) = unusable(fallback) {
            skipped.push(not_asked(fallback, &problem));
            continue;
        }
        count(fallback);
        // Copies fetched from a fallback remember their sha256 verdict so later restores skip re-hashing.
        let mut next = fetch_one(client, fallback, repair, verify, true).await;
        if let Ok(fetched) = &mut next
            && first_skipped
        {
            fetched.warnings.push(format!("{}: {}; {} had it", item.key, skipped[0], fallback.url));
        }
        if !not_found(&next) {
            return next;
        }
    }
    match first {
        // The first source's own problem is already the error; only the others need a note.
        Err(error) if first_skipped => {
            let notes: Vec<String> = skipped.into_iter().skip(1).collect();
            if notes.is_empty() { Err(error) } else { Err(FetchError::WithNotes { error: Box::new(error), notes }) }
        }
        Err(error) if !skipped.is_empty() => Err(FetchError::WithNotes { error: Box::new(error), notes: skipped }),
        other => other,
    }
}

/// What [`fetch_one`] did with a file.
struct Fetched {
    /// `Some(bytes)` if this call downloaded the file, `None` if another process did.
    downloaded: Option<u64>,
    /// A file that appeared while waiting for the lock was hashed against the lock (and
    /// downloaded again if it didn't match).
    rehashed: bool,
    /// Worth a warning though the file is present (see [`fetch_with_fallbacks`]).
    warnings: Vec<String>,
    key: String,
    dest: PathBuf,
}

/// Makes `item` present. `replace` downloads even if a file of the right size is present (it
/// failed a hash check). With `verify` (or [`FetchItem::verify_cached`]), a file another process
/// wrote while this one waited for the lock is hashed before it is trusted.
async fn fetch_one(
    client: &reqwest::Client,
    item: &FetchItem,
    replace: bool,
    verify: bool,
    record_verdict: bool,
) -> Result<Fetched, FetchError> {
    let io_err =
        |path: &Path, source: io::Error| FetchError::Io { key: item.key.clone(), path: path.to_path_buf(), source };
    let dir = item.dest.parent().expect("cache files have a parent");
    fs::create_dir_all(dir).map_err(|e| io_err(dir, e))?;
    let lock_path = fs_util::lock_path(&item.dest);
    let lock = {
        let key = item.key.clone();
        let lock_path = lock_path.clone();
        tokio::task::spawn_blocking(move || {
            fs_util::acquire(&lock_path).map_err(|e| match e {
                FileLockError::Io(source) => FetchError::Io { key, path: lock_path, source },
                FileLockError::Timeout => FetchError::LockTimeout { key, path: lock_path },
            })
        })
        .await
        .expect("lock task")?
    };
    // Under the lock, look again: another process may have written (or repaired) the file.
    let mut rehashed = false;
    if let Ok(meta) = fs::metadata(&item.dest)
        && meta.len() == item.size
    {
        let verdict_ok = !verify
            && !replace
            && record_verdict
            && fs_util::read_verdict(&item.dest, &meta).is_some_and(|h| h == item.sha256);
        if verdict_ok || !(replace || verify || item.verify_cached || record_verdict) {
            fs_util::release(lock, &lock_path);
            return Ok(Fetched {
                downloaded: None,
                rehashed,
                warnings: Vec::new(),
                key: item.key.clone(),
                dest: item.dest.clone(),
            });
        }
        // A queued repair was already counted as verified; a new file wasn't.
        rehashed = !replace;
        let before = fs_util::file_stamp_from_meta(&item.dest, &meta);
        let dest = item.dest.clone();
        let hash = tokio::task::spawn_blocking(move || fs_util::sha256_file(&dest)).await.expect("hash task");
        if hash.is_ok_and(|h| h == item.sha256) {
            if record_verdict || fs_util::has_verdict(&item.dest) {
                fs_util::write_verdict_if_unchanged(&item.dest, before.as_ref(), &item.sha256);
            }
            fs_util::release(lock, &lock_path);
            return Ok(Fetched {
                downloaded: None,
                rehashed,
                warnings: Vec::new(),
                key: item.key.clone(),
                dest: item.dest.clone(),
            });
        }
        fs_util::remove_verdict(&item.dest);
    }
    let auth = item.auth.as_ref().ok().cloned().flatten();
    let part = fs_util::part_path(&item.dest);
    let mut last_error: Option<FetchError> = None;
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            let backoff = Duration::from_millis(250 * 2u64.pow(attempt));
            let delay = match &last_error {
                Some(FetchError::Http { retry_after: Some(after), .. }) => (*after).min(MAX_RETRY_AFTER),
                _ => backoff,
            };
            tokio::time::sleep(delay).await;
        }
        match download(client, item, auth.as_ref(), &part).await {
            Ok(bytes) => {
                let renamed = fs::rename(&part, &item.dest).map_err(|e| io_err(&item.dest, e));
                if renamed.is_ok() {
                    if record_verdict {
                        if let Some(stamp) = fs_util::file_stamp(&item.dest) {
                            fs_util::write_verdict(&item.dest, &stamp, &item.sha256);
                        }
                    } else {
                        fs_util::remove_verdict(&item.dest);
                    }
                }
                fs_util::release(lock, &lock_path);
                return renamed.map(|()| Fetched {
                    downloaded: Some(bytes),
                    rehashed,
                    warnings: Vec::new(),
                    key: item.key.clone(),
                    dest: item.dest.clone(),
                });
            }
            Err(e) if retryable(&e) => last_error = Some(e),
            Err(e) => {
                let _ = fs::remove_file(&part);
                fs_util::release(lock, &lock_path);
                return Err(e);
            }
        }
    }
    let _ = fs::remove_file(&part);
    fs_util::release(lock, &lock_path);
    Err(last_error.expect("at least one attempt"))
}

fn retryable(e: &FetchError) -> bool {
    match e {
        FetchError::Http { status, .. } => *status == 429 || *status >= 500,
        FetchError::Transport { .. } | FetchError::Size { .. } => true,
        _ => false,
    }
}

/// An error's message followed by its sources: `error sending request: … : Connection refused`.
fn error_chain(e: &dyn std::error::Error) -> String {
    let mut message = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        let text = s.to_string();
        if !message.contains(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }
        source = s.source();
    }
    message
}

/// `Retry-After` in seconds (the HTTP-date form is not used by Maven repositories).
fn retry_after(resp: &reqwest::Response) -> Option<Duration> {
    let value = resp.headers().get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    value.trim().parse::<u64>().ok().map(Duration::from_secs)
}

async fn download(
    client: &reqwest::Client,
    item: &FetchItem,
    auth: Option<&Auth>,
    part: &Path,
) -> Result<u64, FetchError> {
    let transport = |e: reqwest::Error| FetchError::Transport {
        key: item.key.clone(),
        url: item.url.clone(),
        host: host_of(&item.url),
        message: error_chain(&e),
    };
    let mut req = client.get(&item.url);
    match auth {
        Some(Auth::Bearer(token)) => req = req.bearer_auth(token),
        Some(Auth::Basic { user, password }) => req = req.basic_auth(user, Some(password)),
        None => {}
    }
    let resp = req.send().await.map_err(transport)?;
    let status = resp.status().as_u16();
    if status != 200 {
        let hint = http_hint(status);
        let retry_after = if matches!(status, 429 | 503) { retry_after(&resp) } else { None };
        return Err(FetchError::Http { key: item.key.clone(), url: item.url.clone(), status, hint, retry_after });
    }
    let io_err = |source: io::Error| FetchError::Io { key: item.key.clone(), path: part.to_path_buf(), source };
    let mut file = tokio::fs::File::create(part).await.map_err(io_err)?;
    let mut hasher = Sha256::new();
    let mut bytes = 0u64;
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(transport)?;
        let len = chunk.len() as u64;
        if len > item.size - bytes {
            // Never write more than the lock's size: an oversized body could fill the disk.
            drop(file);
            let _ = fs::remove_file(part);
            return Err(FetchError::Size {
                key: item.key.clone(),
                url: item.url.clone(),
                expected: item.size,
                actual: bytes + len,
            });
        }
        hasher.update(&chunk);
        bytes += len;
        file.write_all(&chunk).await.map_err(io_err)?;
    }
    file.sync_all().await.map_err(io_err)?;
    drop(file);
    if bytes != item.size {
        // A truncated (or padded) body: worth another attempt.
        let _ = fs::remove_file(part);
        return Err(FetchError::Size {
            key: item.key.clone(),
            url: item.url.clone(),
            expected: item.size,
            actual: bytes,
        });
    }
    let actual = fs_util::hex(&hasher.finalize());
    if actual != item.sha256 {
        let _ = fs::remove_file(part);
        return Err(FetchError::Checksum {
            key: item.key.clone(),
            url: item.url.clone(),
            expected: item.sha256.clone(),
            actual,
        });
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_errors_are_collapsed_by_message() {
        let failure = FetchFailure {
            errors: vec![
                FetchError::Proxy("HTTPS_PROXY: bad".into()),
                FetchError::Proxy("HTTPS_PROXY: bad".into()),
                FetchError::Proxy("HTTP_PROXY: bad".into()),
            ],
            attempted: BTreeMap::new(),
        };
        assert_eq!(failure.to_string(), "HTTPS_PROXY: bad\nHTTP_PROXY: bad");
    }

    #[test]
    fn redirects_never_downgrade_to_plain_http() {
        let url = |u: &str| reqwest::Url::parse(u).unwrap();
        let https = url("https://repo.example/a.jar");
        let http = url("http://repo.example:8080/a.jar");
        assert!(redirect_refusal(std::slice::from_ref(&https), &http, None).unwrap().contains("HTTPS to plain HTTP"));
        let chain = [https.clone(), url("https://cdn.example/a.jar")];
        assert!(redirect_refusal(&chain, &http, None).is_some(), "not even later in the chain");
        assert_eq!(redirect_refusal(std::slice::from_ref(&http), &https, None), None, "upgrades are fine");
        assert_eq!(redirect_refusal(std::slice::from_ref(&https), &url("https://cdn.example/a.jar"), None), None);
        assert_eq!(redirect_refusal(std::slice::from_ref(&http), &http, None), None);
        assert!(redirect_refusal(&vec![http.clone(); 10], &http, None).unwrap().contains("too many"));

        // A redirect to a host whose scheme's proxy is unusable is refused, not sent directly;
        // a working route or a `noProxy` host is fine.
        let proxy = ProxySettings {
            https: None,
            http: Some(crate::machine::ProxyServer { host: "proxy.example".into(), port: 3128 }),
            no_proxy: vec!["cdn.internal".into()],
            ignored_no_proxy: Vec::new(),
            errors: [("https".to_string(), "HTTPS_PROXY: bad".to_string())].into(),
            source: "test".into(),
        };
        let refused = redirect_refusal(std::slice::from_ref(&http), &https, Some(&proxy)).unwrap();
        assert_eq!(refused, "refused a redirect (repo.example): HTTPS_PROXY: bad");
        assert_eq!(
            redirect_refusal(std::slice::from_ref(&http), &url("https://cdn.internal/a.jar"), Some(&proxy)),
            None
        );
        assert_eq!(redirect_refusal(std::slice::from_ref(&http), &http, Some(&proxy)), None);
    }
}
