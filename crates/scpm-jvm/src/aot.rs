//! Project Leyden AOT caching (`-XX:AOTCacheOutput=` / `-XX:AOTMode=on -XX:AOTCache=`) for
//! `scpm`'s long-startup JVM helper (`compile-worker`) on JDK 25+.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::helpers::Helper;
use crate::jdk::{Java, kill_process_group};
use scpm_fs::fs_util;

/// Project Leyden AOT ergonomics (`-XX:AOTCacheOutput` / `-XX:AOTCache`) arrived in JDK 25 (JEP 514).
pub const MIN_JAVA: u32 = 25;
/// Disables Leyden AOT caching when set to anything other than empty or `"0"`.
pub(crate) const NO_AOT_ENV: &str = "SCPM_NO_AOT";
/// Overrides the AOT cache directory (`<cache>/scpm/aot` by default).
pub(crate) const AOT_DIR_ENV: &str = "SCPM_AOT_DIR";

const CACHE_VERSION: &str = "v1";
const KEY_LEN: usize = 16;
/// Leaves headroom inside `daemon::START_TIMEOUT` (30 s) for JVM startup and `initialize`.
const TRAIN_TIMEOUT: Duration = Duration::from_secs(15);
/// Default upper bound on total size of `.aot` archives retained in the AOT cache directory (256 MiB).
const DEFAULT_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Default upper bound on `.aot` archives retained per helper (`compile-worker`).
const DEFAULT_MAX_PER_HELPER: usize = 8;
/// Grace age before abandoned `.aot.tmp-*` files and orphan `.lock` files are cleaned up.
const STALE_LEFTOVER_AGE: Duration = Duration::from_secs(60);
const AMBIENT_JAVA_ENVS: [&str; 3] = ["JAVA_TOOL_OPTIONS", "_JAVA_OPTIONS", "JDK_JAVA_OPTIONS"];

// Process-scoped scratch-file counter and in-process training lock map (synchronization only, not config state).
static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);
static IN_PROCESS_TRAINING: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

struct InProcessGuard(PathBuf);

impl InProcessGuard {
    fn try_acquire(path: &Path) -> Option<Self> {
        let map = IN_PROCESS_TRAINING.get_or_init(|| Mutex::new(HashSet::new()));
        let mut guard = scpm_fs::lock(map);
        if guard.contains(path) {
            return None;
        }
        guard.insert(path.to_path_buf());
        Some(Self(path.to_path_buf()))
    }
}

impl Drop for InProcessGuard {
    fn drop(&mut self) {
        if let Some(map) = IN_PROCESS_TRAINING.get() {
            scpm_fs::lock(map).remove(&self.0);
        }
    }
}

/// An AOT archive selected for a worker launch, carrying its file identity so invalidation only
/// removes the exact generation that failed.
#[derive(Debug, Clone)]
pub struct AotArchive {
    pub path: PathBuf,
    lock_path: PathBuf,
    len: u64,
    modified: Option<SystemTime>,
}

/// Whether Leyden AOT caching is enabled by the environment (`SCPM_NO_AOT` unset, empty, or `"0"`).
pub fn enabled() -> bool {
    enabled_from(std::env::var_os(NO_AOT_ENV).as_deref())
}

fn enabled_from(no_aot: Option<&OsStr>) -> bool {
    no_aot.is_none_or(|v| v.is_empty() || v == "0")
}

/// Only long-startup scpm-owned helpers use AOT; `test-runner` loads arbitrary per-project classes.
pub(crate) fn eligible_helper(helper: Helper) -> bool {
    matches!(helper, Helper::CompileWorker)
}

/// `<SCPM_AOT_DIR>` if non-empty, else `<scpm-cache>/aot`.
pub fn cache_dir() -> Option<PathBuf> {
    cache_dir_from(std::env::var_os(AOT_DIR_ENV).as_deref(), scpm_fs::cache::scpm_cache_dir())
}

fn cache_dir_from(override_dir: Option<&OsStr>, scpm_cache: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(dir) = override_dir.filter(|d| !d.is_empty()) {
        let p = PathBuf::from(dir);
        return Some(std::path::absolute(&p).unwrap_or(p));
    }
    scpm_cache.map(|c| c.join("aot"))
}

/// Summary of whether Project Leyden AOT caching can be used for `java`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AotAvailability {
    Available { cache_dir: PathBuf, archives: usize },
    DisabledByEnv,
    JdkTooOld { detected: u32, min: u32 },
    IncompatibleAmbientEnv { vars: Vec<String> },
    NoCacheDir,
}

/// Inspects Leyden AOT readiness for `java` without training or creating directories.
pub fn availability(java: &Java) -> AotAvailability {
    if !enabled() {
        return AotAvailability::DisabledByEnv;
    }
    if java.major < MIN_JAVA {
        return AotAvailability::JdkTooOld { detected: java.major, min: MIN_JAVA };
    }
    let vars: Vec<String> = AMBIENT_JAVA_ENVS
        .iter()
        .filter(|name| std::env::var(name).is_ok_and(|v| v.split_whitespace().any(has_incompatible_option)))
        .map(|s| (*s).to_string())
        .collect();
    if !vars.is_empty() {
        return AotAvailability::IncompatibleAmbientEnv { vars };
    }
    let Some(dir) = cache_dir() else {
        return AotAvailability::NoCacheDir;
    };
    let archives = fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "aot") && e.path().is_file())
        .count();
    AotAvailability::Available { cache_dir: dir, archives }
}

fn has_incompatible_option(opt: &str) -> bool {
    opt.starts_with("-XX:AOT")
        || opt.starts_with("-Xshare:")
        || matches!(opt, "-XX:+DisableCDS" | "-XX:-UseSharedSpaces")
        || opt.starts_with("-javaagent:")
        || opt.starts_with("-agentlib:")
        || opt.starts_with("-agentpath:")
        || matches!(opt, "--patch-module" | "--upgrade-module-path" | "--limit-modules")
        || opt.starts_with("--patch-module=")
        || opt.starts_with("--upgrade-module-path=")
        || opt.starts_with("--limit-modules=")
}

/// Whether this helper launch can safely train and use a Leyden AOT cache.
pub fn is_eligible(
    helper: Helper,
    java: &Java,
    jvm_options: &[String],
    classpath: &[PathBuf],
    ambient_java_opts: &[(&str, &str)],
) -> bool {
    is_eligible_with(enabled(), helper, java, jvm_options, classpath, ambient_java_opts)
}

fn is_eligible_with(
    enabled: bool,
    helper: Helper,
    java: &Java,
    jvm_options: &[String],
    classpath: &[PathBuf],
    ambient_java_opts: &[(&str, &str)],
) -> bool {
    enabled
        && eligible_helper(helper)
        && java.major >= MIN_JAVA
        && !classpath.is_empty()
        && classpath.iter().all(|p| p.is_file())
        && !jvm_options.iter().any(|o| has_incompatible_option(o))
        && !ambient_java_opts.iter().any(|(_, v)| v.split_whitespace().any(has_incompatible_option))
}

fn normalize_jvm_option(opt: &str) -> Cow<'_, str> {
    for prefix in ["-Duser.home=", "-Dcoursier.config-dir=", "-Dscala-cli.config="] {
        if opt.starts_with(prefix) {
            return Cow::Owned(format!("{prefix}*"));
        }
    }
    Cow::Borrowed(opt)
}

fn mtime_secs(meta: &fs::Metadata) -> u64 {
    meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs())
}

fn java_fingerprint(java: &Java) -> String {
    let resolved = java.path.canonicalize().unwrap_or_else(|_| java.path.clone());
    let (len, mtime) = fs::metadata(&resolved).map_or((0, 0), |m| (m.len(), mtime_secs(&m)));
    let release = resolved
        .parent()
        .and_then(Path::parent)
        .and_then(crate::jdk::ReleaseFile::read)
        .map(|r| r.fingerprint())
        .unwrap_or_default();
    format!("{}|{}|{len}|{mtime}|{release}", resolved.display(), java.version)
}

/// Inputs that determine a unique Leyden AOT cache key.
pub(crate) struct CacheKeyInput<'a> {
    pub helper: Helper,
    pub java: &'a Java,
    pub java_flags: &'a [&'a str],
    pub jvm_options: &'a [String],
    pub classpath: &'a [PathBuf],
    pub main: &'a str,
    pub ambient_java_opts: &'a [(&'a str, &'a str)],
}

/// Strict 16-hex-char key covering cache format, platform, helper, JDK identity, flags,
/// normalized JVM options, ambient JVM options (when inherited), main class, and ordered classpath.
fn cache_key(input: &CacheKeyInput<'_>) -> String {
    let mut h = Sha256::new();
    h.update(format!(
        "{CACHE_VERSION}\nos={}\narch={}\nhelper={}\nmain={}\n",
        std::env::consts::OS,
        std::env::consts::ARCH,
        input.helper.name(),
        input.main
    ));
    h.update(format!("java={}\n", java_fingerprint(input.java)));
    for flag in input.java_flags {
        h.update(format!("flag={flag}\n"));
    }
    for opt in input.jvm_options {
        h.update(format!("opt={}\n", normalize_jvm_option(opt)));
    }
    for (k, v) in input.ambient_java_opts {
        h.update(format!("env={k}={v}\n"));
    }
    for p in input.classpath {
        let abs = std::path::absolute(p).unwrap_or_else(|_| p.clone());
        // Second-resolution mtime matches HotSpot's CDS location check and survives tar-based CI caches.
        let (len, mtime) = fs::metadata(&abs).map_or((0, 0), |m| (m.len(), mtime_secs(&m)));
        h.update(format!("cp={} {len} {mtime}\n", abs.display()));
    }
    fs_util::hex(&h.finalize())[..KEY_LEN].to_string()
}

/// `<dir>/<helper>-<key16>.aot`.
pub fn cache_path(dir: &Path, helper: Helper, key: &str) -> PathBuf {
    dir.join(format!("{}-{key}.aot", helper.name()))
}

/// JVM flags appended to use a prepared AOT cache (`-XX:AOTMode=on` ensures invalid/stale caches
/// fail fast so `scpm` can delete and recover cleanly instead of printing noisy warnings).
pub fn aot_jvm_args(cache: &Path) -> [String; 2] {
    ["-XX:AOTMode=on".to_string(), format!("-XX:AOTCache={}", cache.display())]
}

/// Deletes `archive` under its publication lock only if it is still the same file generation that
/// failed, so a concurrent process's valid replacement is never evicted.
pub fn invalidate_cache(archive: &AotArchive) {
    let Ok(lock_file) = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&archive.lock_path)
    else {
        return;
    };
    let Ok(true) = fs_util::try_lock(&lock_file) else {
        return;
    };
    if let Ok(meta) = fs::metadata(&archive.path)
        && meta.is_file()
        && meta.len() == archive.len
        && meta.modified().ok() == archive.modified
    {
        let _ = fs::remove_file(&archive.path);
    }
}

fn archive_stamp(path: &Path, lock_path: &Path) -> Option<AotArchive> {
    let meta = fs::metadata(path).ok()?;
    (meta.is_file() && meta.len() > 0).then(|| AotArchive {
        path: path.to_path_buf(),
        lock_path: lock_path.to_path_buf(),
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

fn is_valid_cache_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() > 0)
}

/// Best-effort update of the paired `.lock` file's mtime for LRU tracking without modifying the
/// `.aot` file's own mtime (which `invalidate_cache` uses for generation checks).
fn touch_lock(aot_path: &Path, lock_path: &Path) {
    // Skip if another thread in this process is actively training or evicting this archive so we
    // never open/close the same path and inadvertently drop an in-process Unix `fcntl` lock.
    let Some(_in_process) = InProcessGuard::try_acquire(aot_path) else {
        return;
    };
    #[cfg(unix)]
    if matches!(touch_existing_no_fd(lock_path), Ok(true)) {
        return;
    }
    if let Ok(file) = OpenOptions::new().write(true).create(true).truncate(false).open(lock_path) {
        let _ = file.set_modified(SystemTime::now());
    }
}

#[cfg(unix)]
fn touch_existing_no_fd(path: &Path) -> std::io::Result<bool> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return Ok(false);
    };
    // SAFETY: `c_path` is NUL-terminated; `times = NULL` updates atime/mtime to now without
    // opening or closing a file descriptor (preserving any `fcntl` locks held by this process).
    let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), std::ptr::null(), 0) };
    if rc == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ENOENT) { Ok(false) } else { Err(err) }
}

fn helper_group(stem: &str) -> &str {
    for helper in Helper::ALL {
        let name = helper.name();
        if stem.starts_with(name) && stem[name.len()..].starts_with('-') {
            return name;
        }
    }
    stem.rsplit_once('-').map_or(stem, |(prefix, _)| prefix)
}

fn is_temp_leftover_name(name: &str) -> bool {
    name.contains(".aot.tmp-")
}

/// Summary of a Leyden AOT cache directory for diagnostics (`scpm doctor`).
pub struct CacheInspection {
    pub archives: usize,
    pub stale_temps: usize,
}

/// Counts `.aot` archives and stale `.aot.tmp-*` leftovers in `dir`, applying
/// [`STALE_LEFTOVER_AGE`] so active in-flight training files are not flagged.
pub fn inspect_cache_dir(dir: &Path) -> CacheInspection {
    let now = SystemTime::now();
    let mut archives = 0usize;
    let mut stale_temps = 0usize;
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(".aot") {
            archives += 1;
        } else if is_temp_leftover_name(&name) && is_stale(meta.modified().ok(), now, STALE_LEFTOVER_AGE) {
            stale_temps += 1;
        }
    }
    CacheInspection { archives, stale_temps }
}

fn is_stale(mtime: Option<SystemTime>, now: SystemTime, stale_age: Duration) -> bool {
    mtime.is_some_and(|t| now.duration_since(t).is_ok_and(|age| age > stale_age))
}

fn try_evict_archive(aot_path: &Path, lock_path: &Path) -> bool {
    let Some(_in_process) = InProcessGuard::try_acquire(aot_path) else {
        return false;
    };
    let Ok(lock_file) = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(lock_path) else {
        return false;
    };
    if !matches!(fs_util::try_lock(&lock_file), Ok(true)) {
        return false;
    }
    let aot_removed = match fs::remove_file(aot_path) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    };
    if !aot_removed {
        return false;
    }
    let _ = fs::remove_file(lock_path);
    drop(lock_file);
    true
}

struct CacheEntry {
    aot_path: PathBuf,
    lock_path: PathBuf,
    helper: String,
    len: u64,
    last_used: SystemTime,
    is_keep: bool,
    evicted: bool,
}

/// Enforces per-helper count and total byte-size LRU caps across `dir` (never evicting
/// `keep_path`), and removes stale `.aot.tmp-*` / orphan `.lock` leftovers older than `stale_age`.
fn prune_cache_in(dir: &Path, keep_path: Option<&Path>, max_bytes: u64, max_per_helper: usize, stale_age: Duration) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    let mut existing_aots: HashSet<PathBuf> = HashSet::new();
    let mut lock_files: Vec<(PathBuf, Option<SystemTime>)> = Vec::new();
    let mut lock_mtimes: HashMap<PathBuf, SystemTime> = HashMap::new();
    let mut temp_files: Vec<(PathBuf, Option<SystemTime>)> = Vec::new();
    let mut raw_aots: Vec<(PathBuf, u64, Option<SystemTime>)> = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let Some(name_os) = path.file_name() else {
            continue;
        };
        let name = name_os.to_string_lossy();
        if path.extension().is_some_and(|e| e == "aot") {
            existing_aots.insert(path.clone());
            raw_aots.push((path, meta.len(), meta.modified().ok()));
        } else if path.extension().is_some_and(|e| e == "lock") {
            let mtime = meta.modified().ok();
            if let Some(t) = mtime {
                lock_mtimes.insert(path.clone(), t);
            }
            lock_files.push((path, mtime));
        } else if is_temp_leftover_name(&name) {
            temp_files.push((path, meta.modified().ok()));
        }
    }

    for (tmp_path, mtime) in temp_files {
        if is_stale(mtime, now, stale_age) {
            let _ = fs::remove_file(&tmp_path);
        }
    }

    for (lock_path, mtime) in lock_files {
        let aot_path = lock_path.with_extension("aot");
        if existing_aots.contains(&aot_path) || !is_stale(mtime, now, stale_age) {
            continue;
        }
        let Some(_in_process) = InProcessGuard::try_acquire(&aot_path) else {
            continue;
        };
        let Ok(lock_file) = OpenOptions::new().read(true).write(true).open(&lock_path) else {
            continue;
        };
        if matches!(fs_util::try_lock(&lock_file), Ok(true)) && !aot_path.exists() {
            let _ = fs::remove_file(&lock_path);
        }
        drop(lock_file);
    }

    let mut total_bytes: u64 = 0;
    let mut helper_counts: HashMap<String, usize> = HashMap::new();
    let mut archives: Vec<CacheEntry> = raw_aots
        .into_iter()
        .map(|(aot_path, len, aot_mtime)| {
            let lock_path = aot_path.with_extension("lock");
            let lock_mtime = lock_mtimes.get(&lock_path).copied();
            let last_used = match (aot_mtime, lock_mtime) {
                (Some(a), Some(l)) => a.max(l),
                (Some(a), None) => a,
                (None, Some(l)) => l,
                (None, None) => UNIX_EPOCH,
            };
            let stem = aot_path.file_stem().and_then(OsStr::to_str).unwrap_or("");
            let helper = helper_group(stem).to_string();
            let is_keep = keep_path.is_some_and(|k| k == aot_path);
            total_bytes = total_bytes.saturating_add(len);
            *helper_counts.entry(helper.clone()).or_insert(0) += 1;
            CacheEntry { aot_path, lock_path, helper, len, last_used, is_keep, evicted: false }
        })
        .collect();

    archives.sort_by(|a, b| a.last_used.cmp(&b.last_used).then_with(|| a.aot_path.cmp(&b.aot_path)));

    for entry in &mut archives {
        if entry.is_keep {
            continue;
        }
        let count = helper_counts.get(&entry.helper).copied().unwrap_or(0);
        if count <= max_per_helper {
            continue;
        }
        if try_evict_archive(&entry.aot_path, &entry.lock_path) {
            entry.evicted = true;
            total_bytes = total_bytes.saturating_sub(entry.len);
            if let Some(c) = helper_counts.get_mut(&entry.helper) {
                *c = c.saturating_sub(1);
            }
        }
    }

    if total_bytes > max_bytes {
        for entry in &mut archives {
            if total_bytes <= max_bytes {
                break;
            }
            if entry.evicted || entry.is_keep {
                continue;
            }
            if try_evict_archive(&entry.aot_path, &entry.lock_path) {
                entry.evicted = true;
                total_bytes = total_bytes.saturating_sub(entry.len);
            }
        }
    }
}

fn ambient_java_options(clear_env: bool) -> Vec<(&'static str, String)> {
    if clear_env {
        return Vec::new();
    }
    AMBIENT_JAVA_ENVS
        .iter()
        .filter_map(|&name| {
            let val = std::env::var(name).ok()?;
            (!val.is_empty()).then_some((name, val))
        })
        .collect()
}

/// Borrowed launch inputs needed to key and train an AOT archive without coupling to `worker::Spawn`.
pub(crate) struct TrainSpec<'a> {
    pub helper: Helper,
    pub main: &'a str,
    pub jvm_options: &'a [String],
    pub env: &'a [(OsString, OsString)],
    pub cwd: Option<&'a Path>,
    pub clear_env: bool,
    pub cancel: Option<&'a AtomicBool>,
}

/// Returns an existing or freshly trained AOT archive for `spec`, or `None` when AOT is
/// ineligible, disabled, cancelled, currently being trained by another worker, or training failed.
pub(crate) fn prepare_cache(
    spec: &TrainSpec<'_>,
    java: &Java,
    java_flags: &[&str],
    classpath: &[PathBuf],
) -> Option<AotArchive> {
    let dir = cache_dir()?;
    prepare_cache_in(&dir, spec, java, java_flags, classpath)
}

fn prepare_cache_in(
    dir: &Path,
    spec: &TrainSpec<'_>,
    java: &Java,
    java_flags: &[&str],
    classpath: &[PathBuf],
) -> Option<AotArchive> {
    prepare_cache_in_with(enabled(), dir, spec, java, java_flags, classpath)
}

fn prepare_cache_in_with(
    enabled: bool,
    dir: &Path,
    spec: &TrainSpec<'_>,
    java: &Java,
    java_flags: &[&str],
    classpath: &[PathBuf],
) -> Option<AotArchive> {
    let helper = spec.helper;
    if spec.cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
        return None;
    }
    let ambient_owned = ambient_java_options(spec.clear_env);
    let ambient: Vec<(&str, &str)> = ambient_owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
    if !is_eligible_with(enabled, helper, java, spec.jvm_options, classpath, &ambient) {
        return None;
    }
    fs::create_dir_all(dir).ok()?;
    let key = cache_key(&CacheKeyInput {
        helper,
        java,
        java_flags,
        jvm_options: spec.jvm_options,
        classpath,
        main: spec.main,
        ambient_java_opts: &ambient,
    });
    let aot_path = cache_path(dir, helper, &key);
    let lock_path = dir.join(format!("{}-{key}.lock", helper.name()));
    if let Some(existing) = archive_stamp(&aot_path, &lock_path) {
        touch_lock(&aot_path, &lock_path);
        return Some(existing);
    }

    let _in_process = InProcessGuard::try_acquire(&aot_path)?;
    let lock_file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&lock_path).ok()?;
    if !fs_util::try_lock(&lock_file).ok()? {
        return None;
    }
    // Another process may have finished training just before we acquired the lock.
    if let Some(existing) = archive_stamp(&aot_path, &lock_path) {
        let _ = lock_file.set_modified(SystemTime::now());
        return Some(existing);
    }

    let published = train_cache(dir, &aot_path, &lock_path, helper, &key, spec, java, java_flags, classpath);
    if let Some(ref archive) = published {
        let _ = lock_file.set_modified(SystemTime::now());
        prune_cache_in(dir, Some(&archive.path), DEFAULT_MAX_BYTES, DEFAULT_MAX_PER_HELPER, STALE_LEFTOVER_AGE);
    }
    published
}

fn kill_process_tree(child: &mut Child) {
    kill_process_group(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

#[allow(clippy::too_many_arguments)]
fn train_cache(
    dir: &Path,
    aot_path: &Path,
    lock_path: &Path,
    helper: Helper,
    key: &str,
    spec: &TrainSpec<'_>,
    java: &Java,
    java_flags: &[&str],
    classpath: &[PathBuf],
) -> Option<AotArchive> {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!("{}-{key}.aot.tmp-{}-{seq}", helper.name(), std::process::id()));
    let config_tmp = PathBuf::from(format!("{}.config", tmp_path.display()));
    let _ = fs::remove_file(&tmp_path);
    let _ = fs::remove_file(&config_tmp);

    let abs_cp: Vec<PathBuf> = classpath.iter().map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone())).collect();
    let cp = crate::jdk::join_classpath(&abs_cp);

    let mut cmd = Command::new(&java.path);
    if spec.clear_env {
        cmd.env_clear();
    }
    cmd.args(java_flags)
        .args(spec.jvm_options)
        .arg(format!("-XX:AOTCacheOutput={}", tmp_path.display()))
        .arg("-cp")
        .arg(cp)
        .arg(spec.main)
        .envs(spec.env.iter().map(|(k, v)| (k.as_os_str(), v.as_os_str())));
    if let Some(cwd) = spec.cwd {
        cmd.current_dir(cwd);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Own process group so timeout/cancel stops both the training JVM and its AOT assembly child.
        cmd.process_group(0);
    }
    // Discard HotSpot's training/CDS diagnostic messages so scpm's stdout and stderr stay clean.
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().ok()?;

    if let Some(mut stdin) = child.stdin.take() {
        let protocol_version = 1;
        let probe = format!(
            "{{\"id\":1,\"method\":\"initialize\",\"params\":{{\"protocolVersion\":{protocol_version}}}}}\n\
             {{\"id\":2,\"method\":\"shutdown\",\"params\":{{}}}}\n"
        );
        let _ = stdin.write_all(probe.as_bytes());
        let _ = stdin.flush();
    }

    let started = Instant::now();
    let status = loop {
        if spec.cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
            kill_process_tree(&mut child);
            break None;
        }
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if started.elapsed() < TRAIN_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(15));
            }
            Ok(None) | Err(_) => {
                kill_process_tree(&mut child);
                break None;
            }
        }
    };

    let ok = status.is_some_and(|s| s.success()) && is_valid_cache_file(&tmp_path);
    if ok {
        if fs::rename(&tmp_path, aot_path).is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
    } else {
        let _ = fs::remove_file(&tmp_path);
    }
    let _ = fs::remove_file(&config_tmp);

    archive_stamp(aot_path, lock_path)
}

/// Prepared Leyden AOT plan for a one-shot generator `tool:` JVM launch.
pub struct ToolAotPlan {
    pub aot_path: PathBuf,
    pub lock_path: PathBuf,
    pub train_tmp: Option<PathBuf>,
    pub existing: Option<AotArchive>,
    _in_process: Option<InProcessGuard>,
    _lock_file: Option<File>,
}

/// Computes a 16-hex-char Leyden AOT cache key for a generator `tool:` invocation.
fn tool_cache_key(
    boot_name: &str,
    java: &Java,
    java_flags: &[&str],
    jvm_options: &[String],
    classpath: &[PathBuf],
    main: &str,
    ambient_java_opts: &[(&str, &str)],
) -> String {
    let mut h = Sha256::new();
    h.update(format!(
        "{CACHE_VERSION}\nos={}\narch={}\ntool={boot_name}\nmain={main}\n",
        std::env::consts::OS,
        std::env::consts::ARCH,
    ));
    h.update(format!("java={}\n", java_fingerprint(java)));
    for flag in java_flags {
        h.update(format!("flag={flag}\n"));
    }
    for opt in jvm_options {
        h.update(format!("opt={}\n", normalize_jvm_option(opt)));
    }
    for (k, v) in ambient_java_opts {
        h.update(format!("env={k}={v}\n"));
    }
    for p in classpath {
        let abs = std::path::absolute(p).unwrap_or_else(|_| p.clone());
        let (len, mtime) = fs::metadata(&abs).map_or((0, 0), |m| (m.len(), mtime_secs(&m)));
        h.update(format!("cp={} {len} {mtime}\n", abs.display()));
    }
    fs_util::hex(&h.finalize())[..KEY_LEN].to_string()
}

/// Checks whether a generator `tool:` JVM launch is eligible for Leyden AOT caching.
fn is_tool_eligible(
    java: &Java,
    jvm_options: &[String],
    classpath: &[PathBuf],
    ambient_java_opts: &[(&str, &str)],
) -> bool {
    enabled()
        && java.major >= MIN_JAVA
        && !classpath.is_empty()
        && classpath.iter().all(|p| p.is_file())
        && !jvm_options.iter().any(|o| has_incompatible_option(o))
        && !ambient_java_opts.iter().any(|(_, v)| v.split_whitespace().any(has_incompatible_option))
}

/// Prepares either an existing AOT archive or a single-run `-XX:AOTCacheOutput=` training plan
/// for a generator `tool:`. Returns `None` when AOT is disabled or ineligible.
pub fn prepare_tool_cache(
    boot_name: &str,
    java: &Java,
    java_flags: &[&str],
    jvm_options: &[String],
    classpath: &[PathBuf],
    main: &str,
    clear_env: bool,
) -> Option<ToolAotPlan> {
    let dir = cache_dir()?;
    prepare_tool_cache_in(&dir, boot_name, java, java_flags, jvm_options, classpath, main, clear_env)
}

#[allow(clippy::too_many_arguments)]
fn prepare_tool_cache_in(
    dir: &Path,
    boot_name: &str,
    java: &Java,
    java_flags: &[&str],
    jvm_options: &[String],
    classpath: &[PathBuf],
    main: &str,
    clear_env: bool,
) -> Option<ToolAotPlan> {
    let ambient_owned = ambient_java_options(clear_env);
    let ambient: Vec<(&str, &str)> = ambient_owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
    if !is_tool_eligible(java, jvm_options, classpath, &ambient) {
        return None;
    }
    fs::create_dir_all(dir).ok()?;
    let key = tool_cache_key(boot_name, java, java_flags, jvm_options, classpath, main, &ambient);
    let aot_path = dir.join(format!("tool-{key}.aot"));
    let lock_path = dir.join(format!("tool-{key}.lock"));
    if let Some(existing) = archive_stamp(&aot_path, &lock_path) {
        return Some(ToolAotPlan {
            aot_path,
            lock_path,
            train_tmp: None,
            existing: Some(existing),
            _in_process: None,
            _lock_file: None,
        });
    }
    let in_process = InProcessGuard::try_acquire(&aot_path)?;
    let lock_file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&lock_path).ok()?;
    if !fs_util::try_lock(&lock_file).ok()? {
        return None;
    }
    if let Some(existing) = archive_stamp(&aot_path, &lock_path) {
        return Some(ToolAotPlan {
            aot_path,
            lock_path,
            train_tmp: None,
            existing: Some(existing),
            _in_process: None,
            _lock_file: None,
        });
    }
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!("tool-{key}.aot.tmp-{}-{seq}", std::process::id()));
    let _ = fs::remove_file(&tmp_path);
    let _ = fs::remove_file(format!("{}.config", tmp_path.display()));
    Some(ToolAotPlan {
        aot_path,
        lock_path,
        train_tmp: Some(tmp_path),
        existing: None,
        _in_process: Some(in_process),
        _lock_file: Some(lock_file),
    })
}

/// Publishes or cleans up the temporary AOT cache produced during a single-run `tool:` training.
pub fn finish_tool_training(plan: &ToolAotPlan, ok: bool) {
    let Some(tmp_path) = &plan.train_tmp else { return };
    let config_tmp = PathBuf::from(format!("{}.config", tmp_path.display()));
    if ok && is_valid_cache_file(tmp_path) {
        if fs::rename(tmp_path, &plan.aot_path).is_err() {
            let _ = fs::remove_file(tmp_path);
        }
    } else {
        let _ = fs::remove_file(tmp_path);
    }
    let _ = fs::remove_file(&config_tmp);
}

/// Whether HotSpot stderr output from a `-XX:AOTMode=on` launch indicates an AOT cache failure.
pub fn is_aot_failure(stderr_lines: &[String]) -> bool {
    stderr_lines.iter().any(|l| {
        l.contains("An error has occurred while processing the AOT cache")
            || l.contains("An error has occurred while processing the shared archive")
            || l.contains("Not a valid AOT cache")
            || l.contains("Unable to map ")
            || l.contains("Unable to use shared archive")
            || l.contains("Specified AOT cache")
            || l.contains("Cannot open AOT cache")
            || l.contains("[aot]")
            || l.contains("[aot ")
            || (l.contains("[cds") && l.contains("error"))
    })
}

/// HotSpot informational lines emitted to stderr during `-XX:AOTCacheOutput=` training.
pub fn is_aot_training_noise(line: &str) -> bool {
    line.starts_with("Temporary AOTConfiguration recorded:")
        || line.starts_with("Launching child process ")
        || line.starts_with("Picked up JAVA_TOOL_OPTIONS:")
        || line.starts_with("Reading AOTConfiguration ")
        || line.starts_with("AOTCache creation is complete:")
        || line.starts_with("Removed temporary AOT configuration file ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_java(dir: &Path, major: u32, version: &str) -> Java {
        let home = dir.join(format!("jdk-{version}"));
        fs::create_dir_all(home.join("bin")).unwrap();
        let exe = home.join("bin").join(crate::jdk::JAVA_EXE);
        fs::write(&exe, b"fake-java").unwrap();
        fs::write(home.join("release"), format!("JAVA_VERSION=\"{version}\"\nOS_ARCH=\"x86_64\"\n")).unwrap();
        Java { path: exe, source: "test".into(), version: version.into(), major }
    }

    fn dummy_jar(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let p = dir.join(name);
        fs::write(&p, bytes).unwrap();
        p
    }

    #[test]
    fn eligibility_requires_jdk_25_supported_helper_and_clean_options() {
        let tmp = tempfile::tempdir().unwrap();
        let jar = dummy_jar(tmp.path(), "app.jar", b"jar");
        let j21 = fake_java(tmp.path(), 21, "21.0.5");
        let j25 = fake_java(tmp.path(), 25, "25.0.5.1");

        assert!(is_eligible_with(true, Helper::CompileWorker, &j25, &[], std::slice::from_ref(&jar), &[]));
        assert!(!is_eligible_with(true, Helper::TestRunner, &j25, &[], std::slice::from_ref(&jar), &[]));
        assert!(!is_eligible_with(true, Helper::CompileWorker, &j21, &[], std::slice::from_ref(&jar), &[]));
        assert!(!is_eligible_with(false, Helper::CompileWorker, &j25, &[], std::slice::from_ref(&jar), &[]));

        // Missing files and directories (e.g., fake test class dirs) are skipped cleanly.
        assert!(!is_eligible_with(true, Helper::CompileWorker, &j25, &[], &[tmp.path().join("missing.jar")], &[]));
        assert!(!is_eligible_with(true, Helper::CompileWorker, &j25, &[], &[tmp.path().to_path_buf()], &[]));

        // Helper flags used in production are allowed; conflicting AOT/agent/module flags disable AOT.
        let prod_opts = vec![
            "-XX:TieredStopAtLevel=1".into(),
            "-Xmx512m".into(),
            "-XX:-UsePerfData".into(),
            "-XX:+DisableAttachMechanism".into(),
        ];
        assert!(is_eligible_with(true, Helper::CompileWorker, &j25, &prod_opts, std::slice::from_ref(&jar), &[]));
        for bad in [
            vec!["-javaagent:/tmp/a.jar".into()],
            vec!["--patch-module=java.base=/tmp/patch".into()],
            vec!["--patch-module".into(), "java.base=/tmp/patch".into()],
            vec!["--upgrade-module-path=/tmp/up".into()],
            vec!["--limit-modules".into(), "java.base".into()],
        ] {
            assert!(
                !is_eligible_with(true, Helper::CompileWorker, &j25, &bad, std::slice::from_ref(&jar), &[]),
                "{bad:?}"
            );
        }
        assert!(!is_eligible_with(
            true,
            Helper::CompileWorker,
            &j25,
            &[],
            std::slice::from_ref(&jar),
            &[("JAVA_TOOL_OPTIONS", "-XX:AOTCache=/tmp/other.aot")]
        ));
        assert!(!is_eligible_with(
            true,
            Helper::CompileWorker,
            &j25,
            &[],
            std::slice::from_ref(&jar),
            &[("JDK_JAVA_OPTIONS", "--patch-module java.base=/tmp/patch")]
        ));
    }

    #[test]
    fn env_opt_out_and_cache_dir_precedence() {
        assert!(enabled_from(None));
        assert!(enabled_from(Some(OsStr::new(""))));
        assert!(enabled_from(Some(OsStr::new("0"))));
        assert!(!enabled_from(Some(OsStr::new("1"))));
        assert!(!enabled_from(Some(OsStr::new("true"))));

        let tmp = tempfile::tempdir().unwrap();
        let custom = tmp.path().join("custom-aot");
        let scpm_cache = tmp.path().join("scpm-cache");
        assert_eq!(cache_dir_from(Some(custom.as_os_str()), Some(scpm_cache.clone())), Some(custom));
        assert_eq!(cache_dir_from(Some(OsStr::new("")), Some(scpm_cache.clone())), Some(scpm_cache.join("aot")));
        assert_eq!(cache_dir_from(None, None), None);
    }

    #[test]
    fn invalidate_cache_preserves_newer_generation() {
        let tmp = tempfile::tempdir().unwrap();
        let aot_path = tmp.path().join("resolver-test.aot");
        let lock_path = tmp.path().join("resolver-test.lock");
        fs::write(&aot_path, b"corrupt-gen-1").unwrap();
        let stale = archive_stamp(&aot_path, &lock_path).unwrap();

        // Replace with a newer generation (different length) before stale invalidation runs.
        fs::write(&aot_path, b"valid-gen-2-larger").unwrap();
        invalidate_cache(&stale);
        assert!(aot_path.exists(), "newer generation must not be deleted");

        // Matching generation is removed cleanly.
        let current = archive_stamp(&aot_path, &lock_path).unwrap();
        invalidate_cache(&current);
        assert!(!aot_path.exists(), "matching failed generation should be deleted");
    }

    #[test]
    fn cache_key_is_deterministic_and_invalidates_on_relevant_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let j25 = fake_java(tmp.path(), 25, "25.0.5.1");
        let j25_other = fake_java(tmp.path(), 25, "25.0.6");
        let jar1 = dummy_jar(tmp.path(), "a.jar", b"aaa");
        let jar2 = dummy_jar(tmp.path(), "b.jar", b"bbbb");
        let cp = vec![jar1.clone(), jar2.clone()];
        let flags = ["-XX:+ExitOnOutOfMemoryError"];
        let opts = vec!["-Xmx512m".into(), "-Duser.home=/tmp/u1".into()];

        let base = cache_key(&CacheKeyInput {
            helper: Helper::CompileWorker,
            java: &j25,
            java_flags: &flags,
            jvm_options: &opts,
            classpath: &cp,
            main: "scpm.worker.Main",
            ambient_java_opts: &[],
        });
        assert_eq!(base.len(), KEY_LEN);

        // Changing -Duser.home=... keeps the same key.
        let opts_other_home = vec!["-Xmx512m".into(), "-Duser.home=/tmp/u2".into()];
        let same = cache_key(&CacheKeyInput {
            helper: Helper::CompileWorker,
            java: &j25,
            java_flags: &flags,
            jvm_options: &opts_other_home,
            classpath: &cp,
            main: "scpm.worker.Main",
            ambient_java_opts: &[],
        });
        assert_eq!(base, same);

        // Reordering classpath changes the key.
        let reordered = cache_key(&CacheKeyInput {
            helper: Helper::CompileWorker,
            java: &j25,
            java_flags: &flags,
            jvm_options: &opts,
            classpath: &[jar2.clone(), jar1.clone()],
            main: "scpm.worker.Main",
            ambient_java_opts: &[],
        });
        assert_ne!(base, reordered);

        // Changing JDK version/home changes the key.
        let other_jdk = cache_key(&CacheKeyInput {
            helper: Helper::CompileWorker,
            java: &j25_other,
            java_flags: &flags,
            jvm_options: &opts,
            classpath: &cp,
            main: "scpm.worker.Main",
            ambient_java_opts: &[],
        });
        assert_ne!(base, other_jdk);

        // Changing JVM options (heap/GC) changes the key.
        let other_heap = cache_key(&CacheKeyInput {
            helper: Helper::CompileWorker,
            java: &j25,
            java_flags: &flags,
            jvm_options: &["-Xmx4g".into(), "-XX:+UseZGC".into()],
            classpath: &cp,
            main: "scpm.worker.Main",
            ambient_java_opts: &[],
        });
        assert_ne!(base, other_heap);

        // Changing jar size/contents changes the key.
        fs::write(&jar1, b"aaa-updated").unwrap();
        let updated_jar = cache_key(&CacheKeyInput {
            helper: Helper::CompileWorker,
            java: &j25,
            java_flags: &flags,
            jvm_options: &opts,
            classpath: &cp,
            main: "scpm.worker.Main",
            ambient_java_opts: &[],
        });
        assert_ne!(base, updated_jar);
    }

    #[test]
    fn aot_failure_classifier_ignores_unrelated_tool_errors() {
        assert!(!is_aot_failure(&["Generator error: invalid AOTCache output directory".into()]));
        assert!(!is_aot_failure(&["Failed reading shared archive from user zip".into()]));
        assert!(is_aot_failure(&[
            "[0.012s][error][aot] An error has occurred while processing the AOT cache file.".into()
        ]));
        assert!(is_aot_failure(&["Unable to map shared archive".into()]));
    }

    fn set_mtime(path: &Path, t: SystemTime) {
        OpenOptions::new().write(true).open(path).unwrap().set_modified(t).unwrap();
    }

    fn write_archive_pair(
        dir: &Path,
        name: &str,
        bytes: &[u8],
        aot_mtime: SystemTime,
        lock_mtime: SystemTime,
    ) -> (PathBuf, PathBuf) {
        let aot_path = dir.join(format!("{name}.aot"));
        let lock_path = dir.join(format!("{name}.lock"));
        fs::write(&aot_path, bytes).unwrap();
        fs::write(&lock_path, b"").unwrap();
        set_mtime(&aot_path, aot_mtime);
        set_mtime(&lock_path, lock_mtime);
        (aot_path, lock_path)
    }

    struct ChildLockGuard(Child);

    impl Drop for ChildLockGuard {
        fn drop(&mut self) {
            drop(self.0.stdin.take());
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn spawn_lock_holder(lock_path: &Path) -> ChildLockGuard {
        use std::io::{BufRead, BufReader};
        let exe = std::env::current_exe().unwrap();
        let mut child = Command::new(exe)
            .args(["--exact", "aot::tests::hold_lock_helper_for_child_test", "--nocapture"])
            .env("SCPM_TEST_HOLD_AOT_LOCK", lock_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).unwrap();
            assert!(n > 0, "child exited before locking {}", lock_path.display());
            if line.trim() == "LOCKED" {
                break;
            }
        }
        ChildLockGuard(child)
    }

    #[test]
    fn hold_lock_helper_for_child_test() {
        let Some(lock_path) = std::env::var_os("SCPM_TEST_HOLD_AOT_LOCK") else {
            return;
        };
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(lock_path).unwrap();
        assert!(fs_util::try_lock(&file).unwrap(), "child must acquire lock");
        println!("LOCKED");
        let _ = std::io::stdout().flush();
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut buf);
    }

    #[test]
    fn lru_eviction_orders_by_lock_touch_and_preserves_aot_mtime() {
        let tmp = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let t_old = now - Duration::from_secs(300);
        let t_mid = now - Duration::from_secs(200);
        let t_new = now - Duration::from_secs(100);

        let (old_aot, old_lock) = write_archive_pair(tmp.path(), "resolver-old", &[1u8; 100], t_old, t_old);
        let (mid_aot, mid_lock) = write_archive_pair(tmp.path(), "resolver-mid", &[2u8; 100], t_mid, t_mid);
        let (new_aot, new_lock) = write_archive_pair(tmp.path(), "resolver-new", &[3u8; 100], t_new, t_new);

        let old_aot_mtime_before = fs::metadata(&old_aot).unwrap().modified().unwrap();
        touch_lock(&old_aot, &old_lock);

        assert_eq!(
            fs::metadata(&old_aot).unwrap().modified().unwrap(),
            old_aot_mtime_before,
            ".aot mtime must stay unchanged on LRU touch"
        );
        assert!(
            fs::metadata(&old_lock).unwrap().modified().unwrap() > t_new,
            ".lock mtime should be promoted past newer archives"
        );

        // Budget fits 2 archives (200 bytes); mid is now the least recently used.
        prune_cache_in(tmp.path(), Some(&new_aot), 220, 8, STALE_LEFTOVER_AGE);

        assert!(old_aot.exists(), "touched older archive must be retained");
        assert!(old_lock.exists());
        assert!(!mid_aot.exists(), "untouched mid archive must be evicted first");
        assert!(!mid_lock.exists(), "evicted archive's .lock must be removed");
        assert!(new_aot.exists(), "keep_path must be retained");
        assert!(new_lock.exists());
    }

    #[test]
    fn prepare_cache_in_warm_hit_touches_lock_without_modifying_aot_mtime() {
        let tmp = tempfile::tempdir().unwrap();
        let aot_dir = tmp.path().join("aot");
        fs::create_dir_all(&aot_dir).unwrap();
        let j25 = fake_java(tmp.path(), 25, "25.0.5.1");
        let jar = dummy_jar(tmp.path(), "app.jar", b"jar-bytes");
        let cp = vec![jar];
        let jvm_opts: Vec<String> = Vec::new();
        let spec = TrainSpec {
            helper: Helper::CompileWorker,
            main: "scpm.worker.Main",
            jvm_options: &jvm_opts,
            env: &[],
            cwd: None,
            clear_env: true,
            cancel: None,
        };
        let key = cache_key(&CacheKeyInput {
            helper: Helper::CompileWorker,
            java: &j25,
            java_flags: &[],
            jvm_options: &jvm_opts,
            classpath: &cp,
            main: spec.main,
            ambient_java_opts: &[],
        });
        let aot_path = cache_path(&aot_dir, Helper::CompileWorker, &key);
        let lock_path = aot_dir.join(format!("compile-worker-{key}.lock"));
        let past = SystemTime::now() - Duration::from_secs(120);
        fs::write(&aot_path, b"pre-trained-aot-archive").unwrap();
        fs::write(&lock_path, b"").unwrap();
        set_mtime(&aot_path, past);
        set_mtime(&lock_path, past);
        let aot_mtime_before = fs::metadata(&aot_path).unwrap().modified().unwrap();

        let hit = prepare_cache_in_with(true, &aot_dir, &spec, &j25, &[], &cp).expect("warm cache hit");
        assert_eq!(hit.path, aot_path);
        assert_eq!(
            fs::metadata(&aot_path).unwrap().modified().unwrap(),
            aot_mtime_before,
            "prepare_cache_in cache hit must not alter .aot mtime"
        );
        assert!(
            fs::metadata(&lock_path).unwrap().modified().unwrap() > past + Duration::from_secs(60),
            "prepare_cache_in cache hit must update .lock mtime"
        );

        // If .lock is absent on a warm cache hit, it is created with a fresh mtime.
        fs::remove_file(&lock_path).unwrap();
        let hit2 = prepare_cache_in_with(true, &aot_dir, &spec, &j25, &[], &cp).expect("warm cache hit without lock");
        assert_eq!(hit2.path, aot_path);
        assert_eq!(fs::metadata(&aot_path).unwrap().modified().unwrap(), aot_mtime_before);
        assert!(lock_path.exists());
        assert!(fs::metadata(&lock_path).unwrap().modified().unwrap() > past + Duration::from_secs(60));
    }

    #[test]
    fn enforces_per_helper_and_byte_caps_and_never_evicts_keep_path() {
        let tmp = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let (cw1, _) = write_archive_pair(
            tmp.path(),
            "compile-worker-1",
            &[1u8; 10],
            now - Duration::from_secs(400),
            now - Duration::from_secs(400),
        );
        let (cw2, _) = write_archive_pair(
            tmp.path(),
            "compile-worker-2",
            &[2u8; 10],
            now - Duration::from_secs(350),
            now - Duration::from_secs(350),
        );
        let (r1, _) = write_archive_pair(
            tmp.path(),
            "resolver-1",
            &[3u8; 10],
            now - Duration::from_secs(300),
            now - Duration::from_secs(300),
        );
        let (r2, _) = write_archive_pair(
            tmp.path(),
            "resolver-2",
            &[4u8; 10],
            now - Duration::from_secs(200),
            now - Duration::from_secs(200),
        );
        let (r3, _) = write_archive_pair(
            tmp.path(),
            "resolver-3",
            &[5u8; 10],
            now - Duration::from_secs(100),
            now - Duration::from_secs(100),
        );

        // Total is 50 <= 100, but resolver has 3 > max_per_helper=2. Only resolver-1 is evicted,
        // even though compile-worker-1 and compile-worker-2 are older overall.
        prune_cache_in(tmp.path(), Some(&r3), 100, 2, STALE_LEFTOVER_AGE);
        assert!(!r1.exists(), "oldest resolver over per-helper cap must be evicted");
        assert!(r2.exists());
        assert!(r3.exists());
        assert!(cw1.exists(), "compile-worker within its own cap must not be evicted");
        assert!(cw2.exists());

        // Add an oversized keep_path (500 bytes > max_bytes=25): keep_path must survive even though
        // it alone exceeds max_bytes, while all other non-keep archives are evicted.
        let (r_keep, _) = write_archive_pair(
            tmp.path(),
            "resolver-keep",
            &[9u8; 500],
            now - Duration::from_secs(50),
            now - Duration::from_secs(50),
        );
        prune_cache_in(tmp.path(), Some(&r_keep), 25, 8, STALE_LEFTOVER_AGE);
        assert!(r_keep.exists(), "keep_path must never be evicted even when larger than max_bytes");
        assert!(!cw1.exists());
        assert!(!cw2.exists());
        assert!(!r2.exists());
        assert!(!r3.exists());
    }

    #[test]
    fn prune_skips_actively_locked_archives_and_evicts_next_oldest() {
        let tmp = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let (oldest_aot, oldest_lock) = write_archive_pair(
            tmp.path(),
            "resolver-oldest",
            &[1u8; 100],
            now - Duration::from_secs(400),
            now - Duration::from_secs(400),
        );
        let (inproc_aot, inproc_lock) = write_archive_pair(
            tmp.path(),
            "resolver-inproc",
            &[2u8; 100],
            now - Duration::from_secs(300),
            now - Duration::from_secs(300),
        );
        let (evictable_aot, evictable_lock) = write_archive_pair(
            tmp.path(),
            "resolver-evictable",
            &[3u8; 100],
            now - Duration::from_secs(200),
            now - Duration::from_secs(200),
        );
        let (newest_aot, _) = write_archive_pair(
            tmp.path(),
            "resolver-newest",
            &[4u8; 100],
            now - Duration::from_secs(100),
            now - Duration::from_secs(100),
        );

        // Hold cross-process flock/LockFileEx on oldest.lock and InProcessGuard on inproc.aot.
        let _child_lock = spawn_lock_holder(&oldest_lock);
        let _in_proc_guard = InProcessGuard::try_acquire(&inproc_aot).unwrap();

        // Budget allows 300 bytes (3 archives out of 4); the two locked older ones are skipped, so
        // resolver-evictable must be evicted instead.
        prune_cache_in(tmp.path(), Some(&newest_aot), 300, 8, STALE_LEFTOVER_AGE);

        assert!(oldest_aot.exists(), "cross-process locked archive must be skipped");
        assert!(oldest_lock.exists());
        assert!(inproc_aot.exists(), "in-process guarded archive must be skipped");
        assert!(inproc_lock.exists());
        assert!(!evictable_aot.exists(), "next-oldest unlocked archive must be evicted");
        assert!(!evictable_lock.exists());
        assert!(newest_aot.exists());
    }

    #[test]
    fn cleans_stale_temp_and_orphan_lock_leftovers_preserving_fresh_and_locked() {
        let tmp = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let stale = now - Duration::from_secs(120);
        let fresh = now - Duration::from_secs(5);

        let stale_tmp = tmp.path().join("resolver-abc.aot.tmp-111-1");
        let stale_cfg = tmp.path().join("resolver-abc.aot.tmp-111-1.config");
        let fresh_tmp = tmp.path().join("resolver-def.aot.tmp-222-2");
        let fresh_cfg = tmp.path().join("resolver-def.aot.tmp-222-2.config");
        for (p, t) in [(&stale_tmp, stale), (&stale_cfg, stale), (&fresh_tmp, fresh), (&fresh_cfg, fresh)] {
            fs::write(p, b"tmp").unwrap();
            set_mtime(p, t);
        }

        let stale_orphan_lock = tmp.path().join("resolver-dead.lock");
        let fresh_orphan_lock = tmp.path().join("resolver-starting.lock");
        let locked_orphan_lock = tmp.path().join("resolver-locked-orphan.lock");
        for (p, t) in [(&stale_orphan_lock, stale), (&fresh_orphan_lock, fresh), (&locked_orphan_lock, stale)] {
            fs::write(p, b"").unwrap();
            set_mtime(p, t);
        }
        let (alive_aot, alive_lock) = write_archive_pair(tmp.path(), "resolver-alive", b"ok", stale, stale);

        let _child_lock = spawn_lock_holder(&locked_orphan_lock);

        prune_cache_in(tmp.path(), None, DEFAULT_MAX_BYTES, DEFAULT_MAX_PER_HELPER, Duration::from_secs(60));

        assert!(!stale_tmp.exists(), "stale .aot.tmp-* must be removed");
        assert!(!stale_cfg.exists(), "stale .aot.tmp-*.config must be removed");
        assert!(fresh_tmp.exists(), "fresh .aot.tmp-* within grace age must be kept");
        assert!(fresh_cfg.exists(), "fresh .aot.tmp-*.config within grace age must be kept");
        assert!(!stale_orphan_lock.exists(), "stale unlocked orphan .lock must be removed");
        assert!(fresh_orphan_lock.exists(), "fresh orphan .lock within grace age must be kept");
        assert!(locked_orphan_lock.exists(), "actively locked orphan .lock must be kept");
        assert!(alive_aot.exists(), "paired .aot must remain");
        assert!(alive_lock.exists(), "paired .lock must remain");
    }
}
