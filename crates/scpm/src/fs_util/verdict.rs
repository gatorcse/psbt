//! Persisted `(path, size, mtime) -> sha256` verdict sidecars (`.scpm-sha256`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::{AtomicWriteOptions, WriteMode, atomic_write_with};

/// `<dir>/.<name>.scpm-sha256`: cached sha256 verdict for a verified artifact copy. Kept out
/// of coursier's `.part`, `.lock` and `.sha1` naming so `cs` never touches or mistakes it.
pub(crate) fn verdict_path(dest: &Path) -> PathBuf {
    match dest.file_name() {
        Some(name) => {
            let mut file_name = std::ffi::OsString::from(".");
            file_name.push(name);
            file_name.push(".scpm-sha256");
            dest.with_file_name(file_name)
        }
        None => dest.with_file_name(".download.scpm-sha256"),
    }
}

const VERDICT_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Sha256Verdict {
    version: u32,
    path: PathBuf,
    len: u64,
    modified_secs: i64,
    modified_nanos: u32,
    sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileStamp {
    path: PathBuf,
    len: u64,
    modified_secs: i64,
    modified_nanos: u32,
}

fn system_time_parts(t: SystemTime) -> Option<(i64, u32)> {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => Some((i64::try_from(d.as_secs()).ok()?, d.subsec_nanos())),
        Err(e) => {
            let d = e.duration();
            let secs = i64::try_from(d.as_secs()).ok()?;
            if d.subsec_nanos() == 0 { Some((-secs, 0)) } else { Some((-secs - 1, 1_000_000_000 - d.subsec_nanos())) }
        }
    }
}

pub(crate) fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::metadata(path).ok()?;
    file_stamp_from_meta(path, &meta)
}

pub(crate) fn file_stamp_from_meta(path: &Path, meta: &fs::Metadata) -> Option<FileStamp> {
    if !meta.is_file() {
        return None;
    }
    let modified = meta.modified().ok()?;
    let (modified_secs, modified_nanos) = system_time_parts(modified)?;
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    Some(FileStamp { path: abs, len: meta.len(), modified_secs, modified_nanos })
}

pub(crate) fn has_verdict(path: &Path) -> bool {
    verdict_path(path).is_file()
}

pub(crate) fn remove_verdict(path: &Path) {
    let _ = fs::remove_file(verdict_path(path));
}

/// Whether `vpath` parses as a supported [`Sha256Verdict`] JSON document.
pub(crate) fn is_valid_verdict_file(vpath: &Path) -> bool {
    let Ok(bytes) = fs::read(vpath) else {
        return false;
    };
    serde_json::from_slice::<Sha256Verdict>(&bytes).is_ok_and(|v| v.version == VERDICT_VERSION)
}

pub(crate) fn take_verdict_flag(path: &Path) -> bool {
    let had = has_verdict(path);
    if had {
        remove_verdict(path);
    }
    had
}

pub(crate) fn read_verdict(path: &Path, meta: &fs::Metadata) -> Option<String> {
    let vpath = verdict_path(path);
    let stamp = file_stamp_from_meta(path, meta)?;
    let Ok(bytes) = fs::read(&vpath) else {
        return None;
    };
    let Ok(verdict) = serde_json::from_slice::<Sha256Verdict>(&bytes) else {
        let _ = fs::remove_file(&vpath);
        return None;
    };
    if verdict.version == VERDICT_VERSION
        && verdict.path == stamp.path
        && verdict.len == stamp.len
        && verdict.modified_secs == stamp.modified_secs
        && verdict.modified_nanos == stamp.modified_nanos
    {
        Some(verdict.sha256)
    } else {
        let _ = fs::remove_file(&vpath);
        None
    }
}

pub(crate) fn write_verdict(path: &Path, stamp: &FileStamp, sha256: &str) {
    let vpath = verdict_path(path);
    let verdict = Sha256Verdict {
        version: VERDICT_VERSION,
        path: stamp.path.clone(),
        len: stamp.len,
        modified_secs: stamp.modified_secs,
        modified_nanos: stamp.modified_nanos,
        sha256: sha256.to_string(),
    };
    let Ok(json) = serde_json::to_vec(&verdict) else {
        return;
    };
    let _ = atomic_write_with(&vpath, &json, AtomicWriteOptions { mode: WriteMode::Public, ..Default::default() });
}

pub(crate) fn write_verdict_if_unchanged(path: &Path, before: Option<&FileStamp>, sha256: &str) {
    if let Some(stamp) = before
        && file_stamp(path).as_ref() == Some(stamp)
    {
        write_verdict(path, stamp, sha256);
    }
}

/// Checks whether `path` (whose `meta` already matched the expected size) has sha256 `expected`.
/// Trusts a cached `(path, len, modified)` verdict when `verify` is false; bypasses it when
/// `verify` is true, updating or removing stale verdicts on completion.
pub(crate) fn verify_cached_sha256_with(
    path: &Path,
    meta: &fs::Metadata,
    expected: &str,
    verify: bool,
    hash_file: impl FnOnce(&Path) -> io::Result<String>,
) -> bool {
    if !verify && let Some(cached) = read_verdict(path, meta) {
        return cached == expected;
    }
    let before = file_stamp_from_meta(path, meta);
    let Ok(actual) = hash_file(path) else {
        if verify {
            remove_verdict(path);
        }
        return false;
    };
    if actual != expected {
        remove_verdict(path);
        return false;
    }
    write_verdict_if_unchanged(path, before.as_ref(), &actual);
    true
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::time::Duration;

    use super::super::hash::sha256_file;
    use super::*;

    #[test]
    fn cached_sha256_verdict_hits_and_invalidates_on_change_or_verify() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a-1.0.jar");
        assert_eq!(verdict_path(&p), dir.path().join(".a-1.0.jar.scpm-sha256"));
        fs::write(&p, b"right").unwrap();
        let expected = sha256_file(&p).unwrap();

        let count_hash = |p: &Path, expected: &str, verify: bool| -> (bool, usize) {
            let meta = fs::metadata(p).unwrap();
            let mut calls = 0usize;
            let ok = verify_cached_sha256_with(p, &meta, expected, verify, |path| {
                calls += 1;
                sha256_file(path)
            });
            (ok, calls)
        };

        // First verification hashes once and persists the verdict cleanly.
        assert_eq!(count_hash(&p, &expected, false), (true, 1));
        assert!(has_verdict(&p));
        let mut entries: Vec<_> =
            fs::read_dir(dir.path()).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        entries.sort();
        assert_eq!(entries, vec![".a-1.0.jar.scpm-sha256", "a-1.0.jar"]);

        // Second verification trusts the persisted verdict without hashing.
        assert_eq!(count_hash(&p, &expected, false), (true, 0));

        // Corrupting the verdict file falls back to re-hashing and heals the verdict.
        fs::write(verdict_path(&p), b"{not json").unwrap();
        assert_eq!(count_hash(&p, &expected, false), (true, 1));
        assert_eq!(count_hash(&p, &expected, false), (true, 0));

        // Moving the verdict to another path invalidates because the stored path differs.
        let moved = dir.path().join("other-1.0.jar");
        fs::write(&moved, b"right").unwrap();
        let t = fs::metadata(&p).unwrap().modified().unwrap();
        OpenOptions::new().write(true).open(&moved).unwrap().set_modified(t).unwrap();
        fs::copy(verdict_path(&p), verdict_path(&moved)).unwrap();
        assert_eq!(count_hash(&moved, &expected, false), (true, 1));

        // Changing mtime invalidates; a mismatching file removes the stale verdict.
        let bumped = t + Duration::from_secs(2);
        fs::write(&p, b"wrong").unwrap();
        OpenOptions::new().write(true).open(&p).unwrap().set_modified(bumped).unwrap();
        assert_eq!(count_hash(&p, &expected, false), (false, 1));
        assert!(!has_verdict(&p));

        // Re-verify valid content, then test `--verify` bypassing a matching stamp.
        fs::write(&p, b"right").unwrap();
        assert_eq!(count_hash(&p, &expected, false), (true, 1));
        assert_eq!(count_hash(&p, &expected, false), (true, 0));
        assert_eq!(count_hash(&p, &expected, true), (true, 1));
        assert!(has_verdict(&p));

        // Even if size and mtime match after silent corruption, `verify = true` detects and clears it.
        let stamp_time = fs::metadata(&p).unwrap().modified().unwrap();
        fs::write(&p, b"wrong").unwrap();
        OpenOptions::new().write(true).open(&p).unwrap().set_modified(stamp_time).unwrap();
        assert_eq!(count_hash(&p, &expected, false), (true, 0));
        assert_eq!(count_hash(&p, &expected, true), (false, 1));
        assert!(!has_verdict(&p));
    }
}
