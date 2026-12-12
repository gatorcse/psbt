//! scpm's own JVM helpers: the compile worker and the test runner (design §5.2.1, §6.3).
//!
//! Release builds embed scpm's 2 helper JARs (`scpm-compile-worker.jar`, `scpm-test-runner.jar`)
//! directly into the binary via `build.rs` (`SCPM_EMBED_HELPERS_DIR`) and materialize them
//! atomically into `<scpm-cache>/helpers/<sha256>.jar` on demand (zero network).
//!
//! Where a helper's jar comes from, in order:
//! 1. its environment variable ([`Helper::env_var`]), for development;
//! 2. a source checkout's own build above the running binary, when no helpers were embedded
//!    (development builds);
//! 3. embedded JARs materialized into `<scpm-cache>/helpers/<sha256>.jar`.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use scpm_fs::fs_util;

#[derive(Clone, Copy)]
pub(crate) struct EmbeddedHelper {
    pub sha256: &'static str,
    pub size: u64,
    pub name: &'static str,
    pub bytes: &'static [u8],
}

mod embedded {
    use super::EmbeddedHelper;
    include!(concat!(env!("OUT_DIR"), "/embedded_helpers.rs"));
}

fn embedded_helper(helper: Helper) -> Option<&'static EmbeddedHelper> {
    match helper {
        Helper::CompileWorker => embedded::COMPILE_WORKER.as_ref(),
        Helper::TestRunner => embedded::TEST_RUNNER.as_ref(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Helper {
    CompileWorker,
    TestRunner,
}

impl Helper {
    pub const ALL: [Helper; 2] = [Helper::CompileWorker, Helper::TestRunner];

    /// Human-readable name.
    pub fn name(self) -> &'static str {
        match self {
            Helper::CompileWorker => "compile-worker",
            Helper::TestRunner => "test-runner",
        }
    }

    /// The variable that replaces the helper's jar.
    pub fn env_var(self) -> &'static str {
        match self {
            Helper::CompileWorker => "SCPM_WORKER_JAR",
            Helper::TestRunner => "SCPM_TEST_RUNNER_JAR",
        }
    }

    /// The sbt project in `worker/` that builds it.
    fn project(self) -> &'static str {
        match self {
            Helper::CompileWorker => "scpm-compile-worker",
            Helper::TestRunner => "scpm-test-runner",
        }
    }

    /// How to build it in a source checkout.
    fn build_hint(self) -> &'static str {
        "`sbt package` in worker/"
    }
}

#[derive(Debug, thiserror::Error)]
pub enum HelperError {
    #[error("{0}")]
    Setup(String),
}

/// Summary of [`verify_cached`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct VerifyReport {
    pub verified: usize,
    pub present: usize,
    pub repaired: usize,
}

/// A helper's jars, and a note to print when they replace embedded/pinned ones.
#[derive(Debug, Clone)]
pub struct Jars {
    pub paths: Vec<PathBuf>,
    pub notice: Option<String>,
    /// Each jar's pinned sha256, when they came from embedded/pinned artifacts.
    pub pinned: Option<Vec<String>>,
}

/// `<scpm-cache>/helpers`: the materialized embedded jars, named by their sha256.
pub fn cache_dir() -> Result<PathBuf, HelperError> {
    scpm_fs::cache::scpm_cache_dir()
        .map(|c| c.join("helpers"))
        .ok_or_else(|| HelperError::Setup("cannot find the user cache directory; set SCPM_CACHE_DIR".into()))
}

/// `helper`'s jar (see the module docs for where it comes from).
pub fn jars(helper: Helper) -> Result<Jars, HelperError> {
    if let Some(value) = std::env::var_os(helper.env_var()).filter(|v| !v.is_empty()) {
        let released = embedded_helper(helper).is_some();
        return from_env(helper, &value, released);
    }
    if embedded_helper(helper).is_none()
        && let Some(paths) = local_build(helper)
    {
        return Ok(Jars { paths, notice: None, pinned: None });
    }

    let emb = embedded_helper(helper).ok_or_else(|| {
        HelperError::Setup(format!(
            "this scpm build has no embedded {} jar (a development build)\n  help: in a source checkout, run {}; \
             or set {} to the jar",
            helper.name(),
            helper.build_hint(),
            helper.env_var(),
        ))
    })?;
    let dir = cache_dir()?;
    let (path, _) = materialize_embedded(&dir, emb, false)?;
    Ok(Jars { paths: vec![path], notice: None, pinned: Some(vec![emb.sha256.to_string()]) })
}

/// The jar an environment variable names, which isn't checked against any pin. Only emits a notice
/// when replacing an embedded JAR (dev builds set these variables routinely).
fn from_env(helper: Helper, value: &std::ffi::OsStr, released: bool) -> Result<Jars, HelperError> {
    let var = helper.env_var();
    let path = PathBuf::from(value);
    if !path.is_file() {
        return Err(HelperError::Setup(format!("{var} points to {}, which does not exist", path.display())));
    }
    let notice = released.then(|| {
        format!(
            "{var} replaces the {} jar, which is then not checked against the sha256 built into scpm",
            helper.name()
        )
    });
    Ok(Jars { paths: vec![path], notice, pinned: None })
}

/// Discovers a helper's local checkout build under `worker/target/out/jvm` above the running
/// binary, ignoring environment overrides.
pub fn checkout_build(helper: Helper) -> Option<Vec<PathBuf>> {
    local_build(helper)
}

/// The directories above the scpm binary where a source checkout's `worker/` build output is
/// looked for: those above its resolved path first, so a symlink to it (`~/.local/bin/scpm` →
/// `<checkout>/target/release/scpm`) finds the checkout (macOS and Windows report the path the
/// binary was started through), then those above the path as started, so a checkout whose
/// `target/` is a symlink to another disk still finds itself.
pub(crate) fn checkout_ancestors(exe: &Path) -> Vec<PathBuf> {
    let resolved = exe.canonicalize().map(fs_util::without_verbatim_prefix).ok();
    let mut dirs: Vec<PathBuf> = Vec::new();
    for path in resolved.iter().map(PathBuf::as_path).chain([exe]) {
        for dir in path.ancestors().skip(1) {
            if !dirs.iter().any(|d| d == dir) {
                dirs.push(dir.to_path_buf());
            }
        }
    }
    dirs
}

/// `<dir>/worker/target/out/jvm`, joined one component at a time: Windows doesn't read `/` as
/// a separator in a `\\?\` path.
pub(crate) fn worker_out(dir: &Path) -> PathBuf {
    ["worker", "target", "out", "jvm"].iter().fold(dir.to_path_buf(), |p, c| p.join(c))
}

/// A source checkout's own build of `helper`, above the running binary.
fn local_build(helper: Helper) -> Option<Vec<PathBuf>> {
    let exe = std::env::current_exe().ok()?;
    checkout_ancestors(&exe).into_iter().find_map(|dir| {
        let out = worker_out(&dir);
        find_jar(&out, helper.project()).map(|j| vec![j])
    })
}

/// The newest `<project>*.jar` in sbt 2's output (`<out>/<scala dir>/<project>/`).
pub(crate) fn find_jar(out: &Path, project: &str) -> Option<PathBuf> {
    let mut found = Vec::new();
    for scala_dir in std::fs::read_dir(out).ok()?.flatten() {
        let dir = scala_dir.path().join(project);
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(project) && name.ends_with(".jar") && !name.ends_with("-tests.jar") {
                found.push(entry.path());
            }
        }
    }
    found.sort();
    found.pop()
}

/// Materializes an embedded helper JAR into `<dir>/<sha256>.jar` atomically when missing or when
/// its SHA-256 does not match. Uses `.scpm-sha256` verdict caching on subsequent uses (bypassed
/// when `verify` is `true`). Returns `(path, repaired)`.
pub(crate) fn materialize_embedded(
    dir: &Path,
    emb: &EmbeddedHelper,
    verify: bool,
) -> Result<(PathBuf, bool), HelperError> {
    materialize_embedded_parts(dir, emb.sha256, emb.size, emb.name, emb.bytes, verify)
}

fn embedded_dest_lock(dest: &Path) -> Arc<Mutex<()>> {
    // Process-scoped mutex map serializing concurrent embedded JAR materialization per destination path.
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = scpm_fs::lock(map);
    Arc::clone(guard.entry(dest.to_path_buf()).or_insert_with(|| Arc::new(Mutex::new(()))))
}

fn materialize_embedded_parts(
    dir: &Path,
    sha256: &str,
    size: u64,
    name: &str,
    bytes: &[u8],
    verify: bool,
) -> Result<(PathBuf, bool), HelperError> {
    let dest = dir.join(format!("{sha256}.jar"));
    if let Ok(meta) = fs::metadata(&dest)
        && meta.len() == size
        && fs_util::verify_cached_sha256_with(&dest, &meta, sha256, verify, fs_util::sha256_file)
    {
        return Ok((dest, false));
    }

    let io_err = |path: &Path, e: std::io::Error| HelperError::Setup(format!("cannot write {}: {e}", path.display()));
    fs::create_dir_all(dir).map_err(|e| io_err(dir, e))?;
    let thread_lock = embedded_dest_lock(&dest);
    let _thread_guard = scpm_fs::lock(&thread_lock);
    let lock_path = fs_util::lock_path(&dest);
    let lock = fs_util::acquire(&lock_path)
        .map_err(|e| HelperError::Setup(format!("cannot lock {name} ({}): {e}", dest.display())))?;

    if let Ok(meta) = fs::metadata(&dest)
        && meta.len() == size
    {
        let before = fs_util::file_stamp(&dest);
        if fs_util::sha256_file(&dest).is_ok_and(|h| h == sha256) {
            if let Some(stamp) = before {
                fs_util::write_verdict(&dest, &stamp, sha256);
            }
            fs_util::release(lock, &lock_path);
            return Ok((dest, false));
        }
    }

    let was_present = dest.exists();
    let part = fs_util::part_path(&dest);
    let write_res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new().write(true).create(true).truncate(true).open(&part)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = f.set_permissions(fs::Permissions::from_mode(0o644));
        }
        drop(f);
        fs::rename(&part, &dest)
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&part);
        fs_util::release(lock, &lock_path);
        return Err(io_err(&dest, e));
    }
    if let Some(stamp) = fs_util::file_stamp(&dest) {
        fs_util::write_verdict(&dest, &stamp, sha256);
    }
    fs_util::release(lock, &lock_path);
    Ok((dest, was_present))
}

/// Re-hashes materialized embedded helper JARs in `<cache>/scpm/helpers`, bypassing `.scpm-sha256`
/// verdict caching and repairing mismatched jars. Used by `scpm install --verify`.
pub fn verify_cached() -> Result<VerifyReport, HelperError> {
    let helpers_dir = cache_dir().ok();
    verify_cached_in(helpers_dir.as_deref())
}

fn verify_cached_in(helpers_dir: Option<&Path>) -> Result<VerifyReport, HelperError> {
    let mut report = VerifyReport::default();

    if let Some(dir) = helpers_dir
        && dir.is_dir()
    {
        for helper in Helper::ALL {
            let Some(emb) = embedded_helper(helper) else { continue };
            let dest = dir.join(format!("{}.jar", emb.sha256));
            if !dest.exists() {
                fs_util::remove_verdict(&dest);
                continue;
            }
            report.verified += 1;
            let (_, repaired) = materialize_embedded(dir, emb, true)?;
            report.present += 1;
            if repaired {
                report.repaired += 1;
            }
        }
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::Digest as _;

    #[test]
    fn embedded_helpers_materialize_verify_and_repair_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = b"embedded-helper-bytes";
        let sha = fs_util::hex(&sha2::Sha256::digest(bytes));
        let size = bytes.len() as u64;

        // First materialization writes the jar and persists its .scpm-sha256 verdict.
        let (path, repaired) =
            materialize_embedded_parts(dir.path(), &sha, size, "scpm-test.jar", bytes, false).unwrap();
        assert!(!repaired);
        assert_eq!(path, dir.path().join(format!("{sha}.jar")));
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert!(fs_util::has_verdict(&path));

        // Second call hits the verdict without error.
        let (path2, repaired2) =
            materialize_embedded_parts(dir.path(), &sha, size, "scpm-test.jar", bytes, false).unwrap();
        assert_eq!(path2, path);
        assert!(!repaired2);

        // Silent corruption preserving `(len, mtime)` is caught and repaired when `verify = true`.
        let mtime = fs::metadata(&path).unwrap().modified().unwrap();
        let mut corrupt = bytes.to_vec();
        corrupt.reverse();
        fs::write(&path, &corrupt).unwrap();
        OpenOptions::new().write(true).open(&path).unwrap().set_modified(mtime).unwrap();
        let (_, repaired3) = materialize_embedded_parts(dir.path(), &sha, size, "scpm-test.jar", bytes, true).unwrap();
        assert!(repaired3);
        assert_eq!(fs::read(&path).unwrap(), bytes);

        // No leftover .part files.
        let entries: Vec<_> = fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.file_name()).collect();
        assert!(!entries.iter().any(|n| n.to_string_lossy().ends_with(".part")), "{entries:?}");
    }

    #[test]
    fn concurrent_embedded_materialization_uses_in_process_lock() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = b"concurrent-embedded-helper-bytes";
        let sha = fs_util::hex(&sha2::Sha256::digest(bytes));
        let size = bytes.len() as u64;
        let expected_dest = dir.path().join(format!("{sha}.jar"));

        let n = 8;
        let barrier = Arc::new(std::sync::Barrier::new(n));
        let results: Vec<_> = std::thread::scope(|s| {
            (0..n)
                .map(|_| {
                    let dir = dir.path();
                    let sha = &sha;
                    let barrier = Arc::clone(&barrier);
                    s.spawn(move || {
                        barrier.wait();
                        materialize_embedded_parts(dir, sha, size, "scpm-concurrent.jar", bytes, false)
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect()
        });

        for res in results {
            let (path, repaired) = res.unwrap();
            assert_eq!(path, expected_dest);
            assert!(!repaired);
        }
        assert_eq!(fs::read(&expected_dest).unwrap(), bytes);
        assert!(fs_util::has_verdict(&expected_dest));
    }

    #[test]
    fn verify_cached_in_missing_dir_returns_empty_report() {
        assert_eq!(verify_cached_in(None).unwrap(), VerifyReport::default());
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(verify_cached_in(Some(&dir.path().join("missing"))).unwrap(), VerifyReport::default());
    }
}

#[cfg(all(test, unix))]
mod checkout_symlink_tests {
    use super::{checkout_ancestors, find_jar, worker_out};
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

    /// A checkout with a built compile worker jar.
    fn checkout(dir: &Path) {
        let jars = worker_out(dir).join("scala-3.9.0/scpm-compile-worker");
        fs::create_dir_all(&jars).unwrap();
        fs::write(jars.join("scpm-compile-worker_3-0.1.0.jar"), b"").unwrap();
    }

    fn binary(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"").unwrap();
    }

    fn find(exe: &Path) -> Option<PathBuf> {
        checkout_ancestors(exe).into_iter().find_map(|d| find_jar(&worker_out(&d), "scpm-compile-worker"))
    }

    #[test]
    fn a_symlinked_binary_finds_its_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let co = tmp.path().join("checkout");
        checkout(&co);
        let exe = co.join("target/release/scpm");
        binary(&exe);
        let link = tmp.path().join("home/.local/bin/scpm");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(&exe, &link).unwrap();

        let found = find(&link).expect("found through the symlink");
        assert_eq!(found.file_name().unwrap(), "scpm-compile-worker_3-0.1.0.jar");
        assert!(found.starts_with(co.canonicalize().unwrap()), "{}", found.display());
        assert_eq!(find(&exe), Some(found), "and from the binary itself");
        assert_eq!(find(&tmp.path().join("home/.local/bin/missing")), None);
    }

    #[test]
    fn a_checkout_whose_target_dir_is_a_symlink_still_finds_itself() {
        // `<checkout>/target` → another disk: only the path as started leads back to the checkout.
        let tmp = tempfile::tempdir().unwrap();
        let co = tmp.path().join("checkout");
        checkout(&co);
        let fast = tmp.path().join("fast/target");
        binary(&fast.join("release/scpm"));
        symlink(&fast, co.join("target")).unwrap();

        let found = find(&co.join("target/release/scpm")).expect("found above the path as started");
        assert!(found.starts_with(&co), "{}", found.display());
    }
}
