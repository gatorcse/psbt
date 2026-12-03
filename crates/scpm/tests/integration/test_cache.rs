//! Shared cross-worktree cache for integration tests (`coursier-cache` and `fixture-locks`).
//!
//! By default tests share `<user-cache-dir>/scpm/test-cache` so sibling worktrees reuse
//! downloaded Maven artifacts and seeded fixture locks instead of hitting Maven Central and
//! starting cold resolver JVMs per worktree. Set `SCPM_TEST_CACHE_DIR` to override the root;
//! if the user cache directory is unavailable or read-only (e.g. inside a sandbox), this
//! automatically falls back to `CARGO_TARGET_TMPDIR`.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const ENV_VAR: &str = "SCPM_TEST_CACHE_DIR";

static ROOT: OnceLock<PathBuf> = OnceLock::new();

/// Root directory for cross-worktree test caches (`coursier-cache/` and `fixture-locks/`).
pub fn root() -> &'static Path {
    ROOT.get_or_init(|| {
        let env_override = std::env::var_os(ENV_VAR).filter(|v| !v.is_empty());
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let user_cache = dirs::cache_dir();
        let fallback = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        resolve_root(env_override, &cwd, user_cache, &fallback)
    })
}

fn resolve_root(env_override: Option<OsString>, cwd: &Path, user_cache: Option<PathBuf>, fallback: &Path) -> PathBuf {
    if let Some(raw) = env_override {
        let path = PathBuf::from(raw);
        let joined = if path.is_absolute() { path } else { cwd.join(&path) };
        let abs = std::path::absolute(&joined)
            .unwrap_or_else(|e| panic!("{ENV_VAR} ({}) cannot be made absolute: {e}", joined.display()));
        fs::create_dir_all(&abs).unwrap_or_else(|e| panic!("{ENV_VAR} ({}) is not usable: {e}", abs.display()));
        return abs;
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
}
