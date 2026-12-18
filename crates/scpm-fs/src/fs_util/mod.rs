//! Filesystem, hashing, file-locking, verdict-sidecar, and environment helpers shared across
//! modules without depending on `fetch` or `install`.

mod env;
mod hash;
mod lock;
mod verdict;

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub use env::in_ci;
pub use hash::{hex, sha256_file, sha256_hex};
pub use lock::{FileLockError, acquire, lock_path, part_path, release, try_lock};
pub use verdict::{
    FileStamp, file_stamp, file_stamp_from_meta, has_verdict, is_valid_verdict_file, read_verdict, remove_verdict,
    take_verdict_flag, verdict_path, verify_cached_sha256_with, write_verdict, write_verdict_if_unchanged,
};

/// Opt-in lock contention reporting for legacy commands and terminal adapters.
/// Library operations without an explicit consumer stay silent.
pub fn print_lock_wait(message: &str) {
    eprintln!("{message}");
}

/// `canonicalize` on Windows returns `\\?\C:\…`; the plain `C:\…` form is what the JVM, git,
/// error messages, and string joins expect. UNC and other verbatim forms are kept as they are.
pub fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    if cfg!(windows)
        && let Some(plain) = path.to_str().and_then(strip_verbatim_drive)
    {
        return PathBuf::from(plain);
    }
    path
}

/// Strips a Windows `\\?\` verbatim prefix from a drive-letter path (`\\?\C:\…` -> `C:\…`).
/// Returns `None` for non-verbatim paths, UNC verbatim paths, or bare drive prefixes.
pub(crate) fn strip_verbatim_drive(path: &str) -> Option<&str> {
    let rest = path.strip_prefix(r"\\?\")?;
    let b = rest.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\').then_some(rest)
}

/// A path for output: `/`-separated on every OS. Only the platform's separator is converted;
/// a backslash is an ordinary file name character on Unix.
pub fn slash_path(path: &Path) -> String {
    path.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/")
}

/// Relative path for output: strips `root` if present and formats with `/`-separators on every OS.
pub fn rel_slash_path(root: &Path, path: &Path) -> String {
    slash_path(path.strip_prefix(root).unwrap_or(path))
}

/// Permission policy for files written via [`atomic_write_with`].
#[derive(Debug, Clone, Copy, Default)]
pub enum WriteMode {
    /// Keep the temporary file's private permissions (`0600` on Unix).
    #[default]
    Private,
    /// Set `0644` on Unix.
    Public,
    /// Preserve the destination file's existing permissions on Unix, or default to `0644`.
    PreserveOrPublic,
}

/// Options controlling [`atomic_write_with`] and [`atomic_write_if_changed`].
#[derive(Debug, Clone, Copy, Default)]
pub struct AtomicWriteOptions {
    /// Call `sync_all()` on the temporary file before persisting.
    pub sync: bool,
    /// Create missing parent directories before creating the temporary file.
    pub create_parents: bool,
    /// Unix file permission mode applied before persisting.
    pub mode: WriteMode,
}

/// Atomically writes `bytes` to `path` via a same-directory temporary file using default options
/// (private `0600` permissions on Unix, no `sync_all`, existing parent directory).
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_write_with(path, bytes, AtomicWriteOptions::default())
}

/// Atomically writes `bytes` to `path` via a unique same-directory temporary file renamed into
/// place.
pub fn atomic_write_with(path: &Path, bytes: &[u8], opts: AtomicWriteOptions) -> io::Result<()> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    if opts.create_parents {
        fs::create_dir_all(dir)?;
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
    let mut tmp = tempfile::Builder::new().prefix(&format!(".{name}.")).suffix(".tmp").tempfile_in(dir)?;
    tmp.write_all(bytes)?;
    if opts.sync {
        tmp.as_file().sync_all()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = match opts.mode {
            WriteMode::Private => None,
            WriteMode::Public => Some(fs::Permissions::from_mode(0o644)),
            WriteMode::PreserveOrPublic => {
                Some(fs::metadata(path).map(|m| m.permissions()).unwrap_or_else(|_| fs::Permissions::from_mode(0o644)))
            }
        };
        if let Some(perms) = perms {
            tmp.as_file().set_permissions(perms)?;
        }
    }
    #[cfg(not(unix))]
    let _ = opts.mode;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// Atomically writes `bytes` to `path` unless `path` already has identical contents. Returns
/// whether the file was written.
pub(crate) fn atomic_write_if_changed(path: &Path, bytes: &[u8], opts: AtomicWriteOptions) -> io::Result<bool> {
    if fs::read(path).is_ok_and(|old| old == bytes) {
        return Ok(false);
    }
    atomic_write_with(path, bytes, opts)?;
    Ok(true)
}

/// Writes `content` to `path` (creating parent directories) unless the file already has exactly
/// that content. The write is atomic: a temporary file in the same directory renamed into place.
/// A replaced file keeps its permissions; a new one gets `0644` (temporary files are created
/// `0600`). Returns whether the file was written.
pub fn write_if_changed(path: &Path, content: &str) -> io::Result<bool> {
    atomic_write_if_changed(
        path,
        content.as_bytes(),
        AtomicWriteOptions { create_parents: true, mode: WriteMode::PreserveOrPublic, ..Default::default() },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_windows_verbatim_drive_prefix() {
        assert_eq!(strip_verbatim_drive(r"\\?\C:\co\target\release\scpm.exe"), Some(r"C:\co\target\release\scpm.exe"));
        assert_eq!(strip_verbatim_drive(r"\\?\C:\repo\wt"), Some(r"C:\repo\wt"));
        assert_eq!(strip_verbatim_drive(r"\\?\UNC\server\share\scpm.exe"), None);
        assert_eq!(strip_verbatim_drive(r"C:\co\scpm.exe"), None);
        assert_eq!(strip_verbatim_drive(r"\\?\C:"), None);
        assert_eq!(strip_verbatim_drive("/unix/path"), None);
    }

    #[test]
    fn atomic_write_replaces_and_cleans_up_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        atomic_write(&path, b"first").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"first");
        atomic_write_with(&path, b"second", AtomicWriteOptions { sync: true, ..Default::default() }).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1, "no temporary files left");
    }

    #[test]
    fn atomic_write_if_changed_skips_equal_and_creates_parents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/config.json");
        let opts = AtomicWriteOptions { create_parents: true, mode: WriteMode::PreserveOrPublic, sync: false };
        assert!(atomic_write_if_changed(&path, b"v1", opts).unwrap());
        assert!(!atomic_write_if_changed(&path, b"v1", opts).unwrap());
        assert!(atomic_write_if_changed(&path, b"v2", opts).unwrap());
        assert_eq!(fs::read(&path).unwrap(), b"v2");
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o644);
            fs::set_permissions(&path, fs::Permissions::from_mode(0o664)).unwrap();
            assert!(atomic_write_if_changed(&path, b"v3", opts).unwrap());
            assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o664);
        }
    }

    #[test]
    #[cfg(unix)]
    fn backslashes_are_file_name_characters_on_unix() {
        assert_eq!(slash_path(Path::new("modules/a\\b")), "modules/a\\b");
        assert_eq!(rel_slash_path(Path::new("/ws"), Path::new("/ws/modules/a\\b/scpm.yaml")), "modules/a\\b/scpm.yaml");
        assert_eq!(rel_slash_path(Path::new("/ws"), Path::new("/ws/modules/a\\b")), "modules/a\\b");
        assert_eq!(rel_slash_path(Path::new("/ws"), Path::new("/other/a\\b")), "/other/a\\b");
    }
}
