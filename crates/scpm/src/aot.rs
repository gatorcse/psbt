//! Project Leyden AOT caching (`-XX:AOTCacheOutput=` / `-XX:AOTMode=on -XX:AOTCache=`) for
//! `scpm`'s long-startup JVM helpers (`resolver` and `compile-worker`) on JDK 25+.

use std::borrow::Cow;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::fetch;
use crate::helpers::Helper;
use crate::worker::{Java, Spawn};

/// Project Leyden AOT ergonomics (`-XX:AOTCacheOutput` / `-XX:AOTCache`) arrived in JDK 25 (JEP 514).
pub const MIN_JAVA: u32 = 25;
/// Disables Leyden AOT caching when set to anything other than empty or `"0"`.
pub const NO_AOT_ENV: &str = "SCPM_NO_AOT";
/// Overrides the AOT cache directory (`<cache>/scpm/aot` by default).
pub const AOT_DIR_ENV: &str = "SCPM_AOT_DIR";

const CACHE_VERSION: &str = "v1";
const KEY_LEN: usize = 16;
/// Leaves headroom inside `daemon::START_TIMEOUT` (30 s) for JVM startup and `initialize`.
const TRAIN_TIMEOUT: Duration = Duration::from_secs(15);
const AMBIENT_JAVA_ENVS: [&str; 3] = ["JAVA_TOOL_OPTIONS", "_JAVA_OPTIONS", "JDK_JAVA_OPTIONS"];

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);
static IN_PROCESS_TRAINING: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();

struct InProcessGuard(PathBuf);

impl InProcessGuard {
    fn try_acquire(path: &Path) -> Option<Self> {
        let map = IN_PROCESS_TRAINING.get_or_init(|| Mutex::new(HashSet::new()));
        let mut guard = crate::lock(map);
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
            crate::lock(map).remove(&self.0);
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
pub fn eligible_helper(helper: Helper) -> bool {
    matches!(helper, Helper::Resolver | Helper::CompileWorker)
}

/// `<SCPM_AOT_DIR>` if non-empty, else `<cache>/scpm/aot`.
pub fn cache_dir() -> Option<PathBuf> {
    cache_dir_from(std::env::var_os(AOT_DIR_ENV).as_deref(), dirs::cache_dir())
}

fn cache_dir_from(override_dir: Option<&OsStr>, platform_cache: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(dir) = override_dir.filter(|d| !d.is_empty()) {
        let p = PathBuf::from(dir);
        return Some(std::path::absolute(&p).unwrap_or(p));
    }
    platform_cache.map(|c| c.join("scpm/aot"))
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
        .filter(|name| std::env::var(name).is_ok_and(|v| env_has_incompatible_options(&v)))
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

/// Tokenizes a Java launcher options environment variable (`JAVA_TOOL_OPTIONS`, `_JAVA_OPTIONS`,
/// `JDK_JAVA_OPTIONS`) using HotSpot / JLI quoting rules: ASCII whitespace separates tokens, and
/// single (`'...'`) or double (`"..."`) quotes group characters (including whitespace and the
/// other quote character) and are stripped. Returns `Err(())` on an unclosed quote.
fn parse_java_env_options(raw: &str) -> Result<Vec<String>, ()> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;

    for ch in raw.chars() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else {
                    cur.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    in_token = true;
                }
                c if c.is_ascii_whitespace() => {
                    if in_token {
                        tokens.push(std::mem::take(&mut cur));
                        in_token = false;
                    }
                }
                _ => {
                    cur.push(ch);
                    in_token = true;
                }
            },
        }
    }
    if quote.is_some() {
        return Err(());
    }
    if in_token {
        tokens.push(cur);
    }
    Ok(tokens)
}

fn env_has_incompatible_options(val: &str) -> bool {
    match parse_java_env_options(val) {
        Ok(tokens) => tokens.iter().any(|t| has_incompatible_option(t)),
        Err(()) => true,
    }
}

fn has_incompatible_option(opt: &str) -> bool {
    // `@argfile` expansion can inject arbitrary JVM options (agents, AOT/CDS, module overrides)
    // that cannot be screened reliably without expanding and tracking external files.
    opt.starts_with('@')
        || opt.starts_with("-XX:AOT")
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
        && !ambient_java_opts.iter().any(|(_, v)| env_has_incompatible_options(v))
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
        .and_then(|home| fs::read_to_string(home.join("release")).ok())
        .unwrap_or_default();
    format!("{}|{}|{len}|{mtime}|{release}", resolved.display(), java.version)
}

/// Inputs that determine a unique Leyden AOT cache key.
pub struct CacheKeyInput<'a> {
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
pub fn cache_key(input: &CacheKeyInput<'_>) -> String {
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
    fetch::hex(&h.finalize())[..KEY_LEN].to_string()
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
    let Ok(true) = fetch::try_lock(&lock_file) else {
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

/// Returns an existing or freshly trained AOT archive for `spec`, or `None` when AOT is
/// ineligible, disabled, cancelled, currently being trained by another worker, or training failed.
pub fn prepare_cache(spec: &Spawn<'_>, java: &Java, java_flags: &[&str], classpath: &[PathBuf]) -> Option<AotArchive> {
    let dir = cache_dir()?;
    prepare_cache_in(&dir, spec, java, java_flags, classpath)
}

fn prepare_cache_in(
    dir: &Path,
    spec: &Spawn<'_>,
    java: &Java,
    java_flags: &[&str],
    classpath: &[PathBuf],
) -> Option<AotArchive> {
    let helper = spec.aot?;
    if spec.cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
        return None;
    }
    let ambient_owned = ambient_java_options(spec.clear_env);
    let ambient: Vec<(&str, &str)> = ambient_owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
    if !is_eligible(helper, java, spec.jvm_options, classpath, &ambient) {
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
        return Some(existing);
    }

    let _in_process = InProcessGuard::try_acquire(&aot_path)?;
    let lock_file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&lock_path).ok()?;
    if !fetch::try_lock(&lock_file).ok()? {
        return None;
    }
    // Another process may have finished training just before we acquired the lock.
    if let Some(existing) = archive_stamp(&aot_path, &lock_path) {
        return Some(existing);
    }

    train_cache(dir, &aot_path, &lock_path, helper, &key, spec, java, java_flags, classpath)
}

fn kill_process_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        // SAFETY: plain syscall targeting the process group created by `process_group(0)`.
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
    }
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
    spec: &Spawn<'_>,
    java: &Java,
    java_flags: &[&str],
    classpath: &[PathBuf],
) -> Option<AotArchive> {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!("{}-{key}.aot.tmp-{}-{seq}", helper.name(), std::process::id()));
    let config_tmp = PathBuf::from(format!("{}.config", tmp_path.display()));
    let _ = fs::remove_file(&tmp_path);
    let _ = fs::remove_file(&config_tmp);

    let sep = if cfg!(windows) { ";" } else { ":" };
    let cp = classpath
        .iter()
        .map(|p| std::path::absolute(p).unwrap_or_else(|_| p.clone()).display().to_string())
        .collect::<Vec<_>>()
        .join(sep);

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
        let probe = b"{\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":1}}\n\
                      {\"id\":2,\"method\":\"shutdown\",\"params\":{}}\n";
        let _ = stdin.write_all(probe);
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

/// Prepared Leyden AOT state for a one-shot generator tool JVM.
#[derive(Debug, Clone)]
pub struct ToolAotPlan {
    pub aot_path: PathBuf,
    pub lock_path: PathBuf,
    pub existing: Option<AotArchive>,
}

/// Active training handle for a one-shot generator tool JVM (`-XX:AOTCacheOutput=...`).
/// Publishes the archive atomically on success and cleans up temporary files on drop.
pub struct ToolAotTraining {
    aot_path: PathBuf,
    tmp_path: PathBuf,
    config_tmp: PathBuf,
    _lock_file: fs::File,
    _in_process: InProcessGuard,
    finished: bool,
}

impl ToolAotTraining {
    /// JVM flag enabling single-run JEP 514 training during the real tool invocation.
    pub fn jvm_arg(&self) -> String {
        format!("-XX:AOTCacheOutput={}", self.tmp_path.display())
    }

    /// Commits the trained archive when the tool exited successfully, else discards it.
    pub fn finish(mut self, success: bool) {
        self.finished = true;
        if success && is_valid_cache_file(&self.tmp_path) {
            if fs::rename(&self.tmp_path, &self.aot_path).is_err() {
                let _ = fs::remove_file(&self.tmp_path);
            }
        } else {
            let _ = fs::remove_file(&self.tmp_path);
        }
        let _ = fs::remove_file(&self.config_tmp);
    }
}

impl Drop for ToolAotTraining {
    fn drop(&mut self) {
        if !self.finished {
            let _ = fs::remove_file(&self.tmp_path);
            let _ = fs::remove_file(&self.config_tmp);
        }
    }
}

fn env_key_matches(a: &str, b: &str) -> bool {
    if cfg!(windows) { a.eq_ignore_ascii_case(b) } else { a == b }
}

fn effective_java_options_from(
    ambient: Vec<(&'static str, String)>,
    env_overrides: &[(String, String)],
) -> Vec<(&'static str, String)> {
    AMBIENT_JAVA_ENVS
        .iter()
        .filter_map(|&name| {
            let val = env_overrides
                .iter()
                .rev()
                .find(|(k, _)| env_key_matches(k, name))
                .map(|(_, v)| v.clone())
                .or_else(|| ambient.iter().find(|(k, _)| *k == name).map(|(_, v)| v.clone()))?;
            (!val.is_empty()).then_some((name, val))
        })
        .collect()
}

/// Checks Leyden AOT eligibility for a locked generator `tool:` JVM and returns its cache plan.
pub fn plan_tool_cache(
    tool_id: &str,
    java: &Java,
    jvm_options: &[String],
    classpath: &[PathBuf],
    main: &str,
    env_overrides: &[(String, String)],
) -> Option<ToolAotPlan> {
    let dir = cache_dir()?;
    plan_tool_cache_in(
        &dir,
        enabled(),
        tool_id,
        java,
        jvm_options,
        classpath,
        main,
        ambient_java_options(false),
        env_overrides,
    )
}

#[allow(clippy::too_many_arguments)]
fn plan_tool_cache_in(
    dir: &Path,
    enabled: bool,
    tool_id: &str,
    java: &Java,
    jvm_options: &[String],
    classpath: &[PathBuf],
    main: &str,
    ambient: Vec<(&'static str, String)>,
    env_overrides: &[(String, String)],
) -> Option<ToolAotPlan> {
    if !enabled || java.major < MIN_JAVA || classpath.is_empty() || !classpath.iter().all(|p| p.is_file()) {
        return None;
    }
    let effective_owned = effective_java_options_from(ambient, env_overrides);
    let effective: Vec<(&str, &str)> = effective_owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
    if jvm_options.iter().any(|o| has_incompatible_option(o))
        || effective.iter().any(|(_, v)| env_has_incompatible_options(v))
    {
        return None;
    }
    fs::create_dir_all(dir).ok()?;
    let mut h = Sha256::new();
    h.update(format!(
        "{CACHE_VERSION}\nos={}\narch={}\nhelper=generator-tool\ntool={tool_id}\nmain={main}\n",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    h.update(format!("java={}\n", java_fingerprint(java)));
    for opt in jvm_options {
        h.update(format!("opt={}\n", normalize_jvm_option(opt)));
    }
    for (k, v) in &effective {
        h.update(format!("env={k}={v}\n"));
    }
    for p in classpath {
        let abs = std::path::absolute(p).unwrap_or_else(|_| p.clone());
        let (len, mtime) = fs::metadata(&abs).map_or((0, 0), |m| (m.len(), mtime_secs(&m)));
        h.update(format!("cp={} {len} {mtime}\n", abs.display()));
    }
    let key = fetch::hex(&h.finalize())[..KEY_LEN].to_string();
    let aot_path = dir.join(format!("gen-tool-{key}.aot"));
    let lock_path = dir.join(format!("gen-tool-{key}.lock"));
    let existing = archive_stamp(&aot_path, &lock_path);
    Some(ToolAotPlan { aot_path, lock_path, existing })
}

/// Acquires locks to train a generator tool's Leyden AOT cache during its real execution.
/// Returns `None` if another process/thread is already training or the archive just appeared.
pub fn begin_tool_training(plan: &ToolAotPlan) -> Option<ToolAotTraining> {
    let in_process = InProcessGuard::try_acquire(&plan.aot_path)?;
    let lock_file =
        OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&plan.lock_path).ok()?;
    if !fetch::try_lock(&lock_file).ok()? {
        return None;
    }
    if is_valid_cache_file(&plan.aot_path) {
        return None;
    }
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = PathBuf::from(format!("{}.tmp-{}-{seq}", plan.aot_path.display(), std::process::id()));
    let config_tmp = PathBuf::from(format!("{}.config", tmp_path.display()));
    let _ = fs::remove_file(&tmp_path);
    let _ = fs::remove_file(&config_tmp);
    Some(ToolAotTraining {
        aot_path: plan.aot_path.clone(),
        tmp_path,
        config_tmp,
        _lock_file: lock_file,
        _in_process: in_process,
        finished: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_java(dir: &Path, major: u32, version: &str) -> Java {
        let home = dir.join(format!("jdk-{version}"));
        fs::create_dir_all(home.join("bin")).unwrap();
        let exe = home.join("bin").join(if cfg!(windows) { "java.exe" } else { "java" });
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

        assert!(is_eligible_with(true, Helper::Resolver, &j25, &[], std::slice::from_ref(&jar), &[]));
        assert!(is_eligible_with(true, Helper::CompileWorker, &j25, &[], std::slice::from_ref(&jar), &[]));
        assert!(!is_eligible_with(true, Helper::TestRunner, &j25, &[], std::slice::from_ref(&jar), &[]));
        assert!(!is_eligible_with(true, Helper::Resolver, &j21, &[], std::slice::from_ref(&jar), &[]));
        assert!(!is_eligible_with(false, Helper::Resolver, &j25, &[], std::slice::from_ref(&jar), &[]));

        // Missing files and directories (e.g., fake test class dirs) are skipped cleanly.
        assert!(!is_eligible_with(true, Helper::Resolver, &j25, &[], &[tmp.path().join("missing.jar")], &[]));
        assert!(!is_eligible_with(true, Helper::Resolver, &j25, &[], &[tmp.path().to_path_buf()], &[]));

        // Helper flags used in production are allowed; conflicting AOT/agent/module flags disable AOT.
        let prod_opts = vec![
            "-XX:TieredStopAtLevel=1".into(),
            "-Xmx512m".into(),
            "-XX:-UsePerfData".into(),
            "-XX:+DisableAttachMechanism".into(),
        ];
        assert!(is_eligible_with(true, Helper::Resolver, &j25, &prod_opts, std::slice::from_ref(&jar), &[]));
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
        let fallback = tmp.path().join("platform-cache");
        assert_eq!(cache_dir_from(Some(custom.as_os_str()), Some(fallback.clone())), Some(custom));
        assert_eq!(cache_dir_from(Some(OsStr::new("")), Some(fallback.clone())), Some(fallback.join("scpm/aot")));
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
            helper: Helper::Resolver,
            java: &j25,
            java_flags: &flags,
            jvm_options: &opts,
            classpath: &cp,
            main: "scpm.resolver.Main",
            ambient_java_opts: &[],
        });
        assert_eq!(base.len(), KEY_LEN);

        // Changing -Duser.home=... keeps the same key.
        let opts_other_home = vec!["-Xmx512m".into(), "-Duser.home=/tmp/u2".into()];
        let same = cache_key(&CacheKeyInput {
            helper: Helper::Resolver,
            java: &j25,
            java_flags: &flags,
            jvm_options: &opts_other_home,
            classpath: &cp,
            main: "scpm.resolver.Main",
            ambient_java_opts: &[],
        });
        assert_eq!(base, same);

        // Reordering classpath changes the key.
        let reordered = cache_key(&CacheKeyInput {
            helper: Helper::Resolver,
            java: &j25,
            java_flags: &flags,
            jvm_options: &opts,
            classpath: &[jar2.clone(), jar1.clone()],
            main: "scpm.resolver.Main",
            ambient_java_opts: &[],
        });
        assert_ne!(base, reordered);

        // Changing JDK version/home changes the key.
        let other_jdk = cache_key(&CacheKeyInput {
            helper: Helper::Resolver,
            java: &j25_other,
            java_flags: &flags,
            jvm_options: &opts,
            classpath: &cp,
            main: "scpm.resolver.Main",
            ambient_java_opts: &[],
        });
        assert_ne!(base, other_jdk);

        // Changing JVM options (heap/GC) changes the key.
        let other_heap = cache_key(&CacheKeyInput {
            helper: Helper::Resolver,
            java: &j25,
            java_flags: &flags,
            jvm_options: &["-Xmx4g".into(), "-XX:+UseZGC".into()],
            classpath: &cp,
            main: "scpm.resolver.Main",
            ambient_java_opts: &[],
        });
        assert_ne!(base, other_heap);

        // Changing jar size/contents changes the key.
        fs::write(&jar1, b"aaa-updated").unwrap();
        let updated_jar = cache_key(&CacheKeyInput {
            helper: Helper::Resolver,
            java: &j25,
            java_flags: &flags,
            jvm_options: &opts,
            classpath: &cp,
            main: "scpm.resolver.Main",
            ambient_java_opts: &[],
        });
        assert_ne!(base, updated_jar);
    }

    #[test]
    fn tool_cache_plan_respects_effective_java_env_overrides() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("aot-cache");
        let jar = dummy_jar(tmp.path(), "tool.jar", b"tool-bytes");
        let j25 = fake_java(tmp.path(), 25, "25.0.5.1");
        let cp = vec![jar];
        let opts = vec!["-Xmx128m".into()];

        let base = plan_tool_cache_in(
            &cache,
            true,
            "generator-tool@com.example:gen@1.0.0",
            &j25,
            &opts,
            &cp,
            "com.example.Gen",
            Vec::new(),
            &[],
        )
        .expect("clean tool launch is AOT eligible");

        // An incompatible option injected via generator `env:` disqualifies AOT.
        let blocked = plan_tool_cache_in(
            &cache,
            true,
            "generator-tool@com.example:gen@1.0.0",
            &j25,
            &opts,
            &cp,
            "com.example.Gen",
            Vec::new(),
            &[("JAVA_TOOL_OPTIONS".into(), "-javaagent:/tmp/agent.jar".into())],
        );
        assert!(blocked.is_none(), "incompatible generator env JAVA_TOOL_OPTIONS must disable AOT");

        // Clearing an incompatible ambient option via generator `env:` restores eligibility.
        let cleared = plan_tool_cache_in(
            &cache,
            true,
            "generator-tool@com.example:gen@1.0.0",
            &j25,
            &opts,
            &cp,
            "com.example.Gen",
            vec![("JAVA_TOOL_OPTIONS", "-javaagent:/tmp/agent.jar".into())],
            &[("JAVA_TOOL_OPTIONS".into(), String::new())],
        )
        .expect("clearing ambient JAVA_TOOL_OPTIONS restores eligibility");
        assert_eq!(cleared.aot_path, base.aot_path);

        // Compatible Java env overrides alter the cache key so archives never collide.
        let with_env = plan_tool_cache_in(
            &cache,
            true,
            "generator-tool@com.example:gen@1.0.0",
            &j25,
            &opts,
            &cp,
            "com.example.Gen",
            Vec::new(),
            &[("JDK_JAVA_OPTIONS".into(), "-Dgen.mode=strict".into())],
        )
        .expect("compatible env override remains eligible");
        assert_ne!(with_env.aot_path, base.aot_path);
    }

    #[test]
    fn option_screening_handles_java_launcher_quoting_and_argfiles() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("aot-cache");
        let jar = dummy_jar(tmp.path(), "tool.jar", b"tool-bytes");
        let j25 = fake_java(tmp.path(), 25, "25.0.5.1");
        let cp = vec![jar];
        let opts = vec!["-Xmx128m".into()];

        // Quoted incompatible options in env vars must still disable AOT.
        for (env_name, env_val) in [
            ("JAVA_TOOL_OPTIONS", "\"-javaagent:/tmp/my agent.jar\""),
            ("JAVA_TOOL_OPTIONS", "'-XX:AOTCache=/tmp/other.aot'"),
            ("_JAVA_OPTIONS", "-Dfoo=bar '-agentlib:jdwp=transport=dt_socket'"),
            ("JDK_JAVA_OPTIONS", "'--patch-module' java.base=/tmp/patch"),
            ("JDK_JAVA_OPTIONS", "@/tmp/extra.args"),
            ("JDK_JAVA_OPTIONS", "\"@/tmp/extra args.txt\""),
            ("JAVA_TOOL_OPTIONS", "\"-Xmx512m"), // unclosed double quote
            ("JDK_JAVA_OPTIONS", "'-Dfoo=bar"),  // unclosed single quote
        ] {
            assert!(
                !is_eligible_with(true, Helper::CompileWorker, &j25, &opts, &cp, &[(env_name, env_val)]),
                "expected ineligible for {env_name}={env_val}"
            );
            assert!(
                plan_tool_cache_in(
                    &cache,
                    true,
                    "generator-tool@com.example:gen@1.0.0",
                    &j25,
                    &opts,
                    &cp,
                    "com.example.Gen",
                    Vec::new(),
                    &[(env_name.into(), env_val.into())],
                )
                .is_none(),
                "expected tool AOT disabled for {env_name}={env_val}"
            );
        }

        // `@argfile` directly in `jvm_options` must also disable AOT.
        let argfile_opts = vec!["@/tmp/jvm.args".into()];
        assert!(!is_eligible_with(true, Helper::CompileWorker, &j25, &argfile_opts, &cp, &[]));
        assert!(
            plan_tool_cache_in(
                &cache,
                true,
                "generator-tool@com.example:gen@1.0.0",
                &j25,
                &argfile_opts,
                &cp,
                "com.example.Gen",
                Vec::new(),
                &[],
            )
            .is_none()
        );

        // Properly quoted compatible options (including spaces and literal flag-like property values)
        // stay AOT-eligible.
        for (env_name, env_val) in [
            ("JAVA_TOOL_OPTIONS", "-Dapp.name=\"hello world\" '-Dmode=fast' -Xmx256m"),
            ("JDK_JAVA_OPTIONS", "-Dnote=\"not -javaagent:flag\""),
        ] {
            assert!(
                is_eligible_with(true, Helper::CompileWorker, &j25, &opts, &cp, &[(env_name, env_val)]),
                "expected eligible for {env_name}={env_val}"
            );
            assert!(
                plan_tool_cache_in(
                    &cache,
                    true,
                    "generator-tool@com.example:gen@1.0.0",
                    &j25,
                    &opts,
                    &cp,
                    "com.example.Gen",
                    Vec::new(),
                    &[(env_name.into(), env_val.into())],
                )
                .is_some(),
                "expected tool AOT eligible for {env_name}={env_val}"
            );
        }
    }
}
