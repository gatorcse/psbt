//! Shared cross-worktree cache for integration tests (`coursier-cache`, `fixture-locks`, and `aot`).
//!
//! By default tests share `<user-cache-dir>/scpm/test-cache` so sibling worktrees reuse
//! downloaded Maven artifacts, seeded fixture locks, and Leyden AOT archives instead of hitting
//! Maven Central, starting cold resolver JVMs per worktree, or writing throwaway archives into the
//! user's `<cache>/scpm/aot`. Set `SCPM_TEST_CACHE_DIR` to override the root (or `SCPM_AOT_DIR`
//! to override the AOT directory independently); if the user cache directory is unavailable or
//! read-only (e.g. inside a sandbox), this automatically falls back to `CARGO_TARGET_TMPDIR`.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const ENV_VAR: &str = "SCPM_TEST_CACHE_DIR";
pub const AOT_ENV_VAR: &str = "SCPM_AOT_DIR";

static ROOT: OnceLock<PathBuf> = OnceLock::new();

/// Root directory for cross-worktree test caches (`coursier-cache/`, `fixture-locks/`, and `aot/`).
pub fn root() -> &'static Path {
    ROOT.get_or_init(|| {
        let env_override = std::env::var_os(ENV_VAR).filter(|v| !v.is_empty());
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let user_cache = dirs::cache_dir();
        let fallback = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        resolve_root(env_override, &cwd, user_cache, &fallback)
    })
}

fn resolve_override_dir(var: &str, raw: OsString, cwd: &Path) -> PathBuf {
    let path = PathBuf::from(raw);
    let joined = if path.is_absolute() { path } else { cwd.join(&path) };
    let abs = std::path::absolute(&joined)
        .unwrap_or_else(|e| panic!("{var} ({}) cannot be made absolute: {e}", joined.display()));
    fs::create_dir_all(&abs).unwrap_or_else(|e| panic!("{var} ({}) is not usable: {e}", abs.display()));
    abs
}

fn resolve_root(env_override: Option<OsString>, cwd: &Path, user_cache: Option<PathBuf>, fallback: &Path) -> PathBuf {
    if let Some(raw) = env_override {
        return resolve_override_dir(ENV_VAR, raw, cwd);
    }

    if let Some(base) = user_cache {
        let candidate = base.join("scpm").join("test-cache");
        if is_writable_dir(&candidate) {
            return candidate;
        }
    }

    fs::create_dir_all(fallback)
        .unwrap_or_else(|e| panic!("fallback test cache dir ({}) is not usable: {e}", fallback.display()));
    fallback.to_path_buf()
}

fn is_writable_dir(dir: &Path) -> bool {
    fs::create_dir_all(dir).is_ok() && tempfile::NamedTempFile::new_in(dir).is_ok()
}

/// Shared Coursier artifact cache across worktrees.
pub fn coursier_cache() -> PathBuf {
    let dir = root().join("coursier-cache");
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Shared seeded `scpm-lock.yaml` cache across worktrees.
pub fn fixture_locks() -> PathBuf {
    let dir = root().join("fixture-locks");
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Shared Project Leyden AOT archive directory across worktrees, or `SCPM_AOT_DIR` if set.
pub fn aot_dir() -> PathBuf {
    let env_override = std::env::var_os(AOT_ENV_VAR);
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    resolve_aot_dir(env_override, &cwd, root())
}

fn resolve_aot_dir(env_override: Option<OsString>, cwd: &Path, cache_root: &Path) -> PathBuf {
    if let Some(raw) = env_override.filter(|v| !v.is_empty()) {
        return resolve_override_dir(AOT_ENV_VAR, raw, cwd);
    }
    let dir = cache_root.join("aot");
    fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("AOT cache dir ({}) is not usable: {e}", dir.display()));
    dir
}

/// An empty user config file under `CARGO_TARGET_TMPDIR`, created atomically so concurrent test
/// processes never observe a partially created or truncated file.
pub fn empty_user_config() -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"));
    fs::create_dir_all(dir).unwrap();
    let config = dir.join("empty-user-config.yaml");
    if !fs::metadata(&config).is_ok_and(|m| m.len() == 0) {
        let tmp = tempfile::NamedTempFile::new_in(dir).unwrap();
        tmp.persist(&config).unwrap();
    }
    config
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_root_prefers_explicit_override_and_absolutizes_relative_paths() {
        let base = tempfile::tempdir().unwrap();
        let user_cache = base.path().join("user-cache");
        let fallback = base.path().join("fallback");
        let explicit = base.path().join("explicit-cache");

        let resolved =
            resolve_root(Some(explicit.as_os_str().to_os_string()), base.path(), Some(user_cache), &fallback);
        assert_eq!(resolved, explicit);
        assert!(resolved.is_dir());

        let rel_resolved = resolve_root(Some(OsString::from("rel-cache/nested")), base.path(), None, &fallback);
        assert!(rel_resolved.is_absolute());
        assert_eq!(rel_resolved, std::path::absolute(base.path().join("rel-cache/nested")).unwrap());
        assert!(rel_resolved.is_dir());
    }

    #[test]
    fn resolve_root_uses_user_cache_when_writable() {
        let base = tempfile::tempdir().unwrap();
        let user_cache = base.path().join("user-cache");
        let fallback = base.path().join("fallback");

        let resolved = resolve_root(None, base.path(), Some(user_cache.clone()), &fallback);
        assert_eq!(resolved, user_cache.join("scpm").join("test-cache"));
        assert!(resolved.is_dir());
    }

    #[test]
    fn resolve_root_falls_back_when_user_cache_is_missing() {
        let base = tempfile::tempdir().unwrap();
        let fallback = base.path().join("fallback");

        let resolved = resolve_root(None, base.path(), None, &fallback);
        assert_eq!(resolved, fallback);
        assert!(resolved.is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_root_falls_back_when_user_cache_is_read_only() {
        use std::os::unix::fs::PermissionsExt;

        // Root ignores mode 0o555 permissions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let base = tempfile::tempdir().unwrap();
        let user_cache = base.path().join("ro-cache");
        fs::create_dir_all(&user_cache).unwrap();
        fs::set_permissions(&user_cache, fs::Permissions::from_mode(0o555)).unwrap();

        let fallback = base.path().join("fallback");
        let resolved = resolve_root(None, base.path(), Some(user_cache.clone()), &fallback);

        // Restore write permission so TempDir cleanup succeeds.
        let _ = fs::set_permissions(&user_cache, fs::Permissions::from_mode(0o755));
        assert_eq!(resolved, fallback);
        assert!(resolved.is_dir());
    }

    #[test]
    fn resolve_aot_dir_defaults_under_root_and_honors_explicit_override() {
        let base = tempfile::tempdir().unwrap();
        let cache_root = base.path().join("test-cache");

        let default = resolve_aot_dir(None, base.path(), &cache_root);
        assert_eq!(default, cache_root.join("aot"));
        assert!(default.is_dir());

        let empty = resolve_aot_dir(Some(OsString::new()), base.path(), &cache_root);
        assert_eq!(empty, cache_root.join("aot"));
        assert!(empty.is_dir());

        let explicit = base.path().join("explicit-aot");
        let resolved = resolve_aot_dir(Some(explicit.as_os_str().to_os_string()), base.path(), &cache_root);
        assert_eq!(resolved, explicit);
        assert!(resolved.is_dir());

        let rel_resolved = resolve_aot_dir(Some(OsString::from("rel-aot/nested")), base.path(), &cache_root);
        assert!(rel_resolved.is_absolute());
        assert_eq!(rel_resolved, std::path::absolute(base.path().join("rel-aot/nested")).unwrap());
        assert!(rel_resolved.is_dir());
    }
}
