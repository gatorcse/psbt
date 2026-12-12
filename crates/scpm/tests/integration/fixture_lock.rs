//! Cross-process, cross-worktree cache of `scpm-lock.yaml` per test fixture under
//! [`crate::test_cache::fixture_locks`].
//!
//! `cargo-nextest` runs each integration test in its own process, so an in-memory cache would only
//! help within one test binary. Instead, the first test process that needs a locked fixture runs
//! `scpm install` once under a file lock and stores the resulting `scpm-lock.yaml` keyed by the
//! fixture manifests, `Cargo.lock`, lock-determining source inputs, and target platform; every
//! subsequent test (across worktrees) copies that lockfile into its workspace instead of re-resolving.

#![allow(dead_code)]

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

const SEED_TIMEOUT: Duration = Duration::from_secs(300);

/// Copies a cached `scpm-lock.yaml` for `fixture` into `ws_dir`, generating it once on first use.
pub fn seed_lock(fixture: &str, fixture_src: &Path, ws_dir: &Path, coursier_cache: &Path) {
    let dest = ws_dir.join("scpm-lock.yaml");
    let cache_dir = crate::test_cache::fixture_locks();

    let key = cache_key(fixture, fixture_src);
    let cached = cache_dir.join(format!("{fixture}-{key}.yaml"));
    if fs::copy(&cached, &dest).is_ok() {
        return;
    }

    let lock_path = cache_dir.join(format!("{fixture}-{key}.lock"));
    let lock_file = OpenOptions::new().create(true).read(true).write(true).truncate(false).open(&lock_path).unwrap();
    lock_file.lock().unwrap();

    if fs::copy(&cached, &dest).is_ok() {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    copy_dir(fixture_src, tmp.path());

    let empty_cfg = crate::test_cache::empty_user_config();

    let mut cmd = Command::new(assert_cmd::cargo::cargo_bin("scpm"));
    cmd.arg("-C")
        .arg(tmp.path())
        .arg("install")
        .env("COURSIER_CACHE", coursier_cache)
        .env("SCPM_CONFIG", &empty_cfg)
        .env("SCPM_AOT_DIR", crate::test_cache::aot_dir())
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .env_remove("COURSIER_CREDENTIALS")
        .env_remove("SCPM_TEST_SKIP_BOOT");

    if let Err(msg) = run_with_timeout(fixture, &mut cmd, SEED_TIMEOUT) {
        drop(lock_file);
        panic!("{msg}");
    }

    let lock_bytes = fs::read(tmp.path().join("scpm-lock.yaml")).unwrap();
    let staging = cache_dir.join(format!(".{fixture}-{key}.{}.tmp", std::process::id()));
    fs::write(&staging, &lock_bytes).unwrap();
    fs::rename(&staging, &cached).unwrap();
    fs::copy(&cached, &dest).unwrap();
}

fn run_with_timeout(fixture: &str, cmd: &mut Command, timeout: Duration) -> Result<(), String> {
    let mut stdout_file = tempfile::tempfile().unwrap();
    let mut stderr_file = tempfile::tempfile().unwrap();
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file.try_clone().unwrap()))
        .stderr(Stdio::from(stderr_file.try_clone().unwrap()));

    let mut child = cmd.spawn().map_err(|e| format!("fixture_lock failed to spawn install for {fixture}: {e}"))?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                let (stdout, stderr) = read_logs(&mut stdout_file, &mut stderr_file);
                return Err(format!(
                    "fixture_lock install failed for {fixture} ({status}):\nstdout: {stdout}\nstderr: {stderr}"
                ));
            }
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                let (stdout, stderr) = read_logs(&mut stdout_file, &mut stderr_file);
                return Err(format!(
                    "fixture_lock install timed out after {}s for {fixture}:\nstdout: {stdout}\nstderr: {stderr}",
                    timeout.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("fixture_lock failed waiting on install for {fixture}: {e}"));
            }
        }
    }
}

fn read_logs(stdout_file: &mut File, stderr_file: &mut File) -> (String, String) {
    fn read_all(file: &mut File) -> String {
        let _ = file.seek(SeekFrom::Start(0));
        let mut buf = Vec::new();
        let _ = file.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    }
    (read_all(stdout_file), read_all(stderr_file))
}

fn cache_key(fixture: &str, fixture_src: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"v3\0");
    hasher.update(fixture.as_bytes());
    hasher.update([0]);
    hasher.update(std::env::consts::OS.as_bytes());
    hasher.update([0]);
    hasher.update(std::env::consts::ARCH.as_bytes());
    hasher.update([0]);

    let mut manifests = Vec::new();
    collect_manifests(fixture_src, fixture_src, &mut manifests);
    manifests.sort_by(|a, b| a.0.cmp(&b.0));
    for (rel, path) in manifests {
        hasher.update(rel.as_bytes());
        hasher.update([0]);
        hasher.update(fs::read(&path).unwrap());
        hasher.update([0]);
    }

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    for rel in [
        "../../Cargo.lock",
        "../../worker/deps/compile-worker.txt",
        "../../worker/deps/test-runner.txt",
        "../scpm-model/src/lockfile.rs",
        "../scpm-resolve/src/install/lock.rs",
        "../scpm-resolve/src/install/plan.rs",
        "../scpm-resolve/src/install/mod.rs",
        "../scpm-model/src/natives.rs",
        "../scpm-model/src/system.rs",
        "../scpm-resolve/src/resolver/mod.rs",
        "../scpm-resolve/src/resolver/routing.rs",
        "../scpm-resolve/src/resolver/merge.rs",
        "../scpm-resolve/src/resolver/engine.rs",
        "../scpm-resolve/src/repo.rs",
        "../scpm-model/src/coord.rs",
        "../scpm-model/src/platform.rs",
        "../scpm-model/src/config.rs",
        "../scpm-model/src/workspace/mod.rs",
        "../scpm-model/src/workspace/expand.rs",
        "../scpm-model/src/workspace/discover.rs",
        "../scpm-model/src/graph.rs",
    ] {
        hasher.update(rel.as_bytes());
        hasher.update([0]);
        let bytes =
            fs::read(manifest_dir.join(rel)).unwrap_or_else(|e| panic!("fixture_lock cache_key missing {rel}: {e}"));
        hasher.update(&bytes);
        hasher.update([0]);
    }

    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

fn collect_manifests(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            collect_manifests(root, &path, out);
        } else if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && name.starts_with("scpm")
            && name.ends_with(".yaml")
        {
            let rel = path.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            out.push((rel, path));
        }
    }
}

fn copy_dir(from: &Path, to: &Path) {
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            fs::create_dir_all(&target).unwrap();
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_key_is_deterministic_and_tracks_manifest_changes() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("scpm.yaml"), "name: app\nscala: '3.7.0'\n").unwrap();

        let first = cache_key("app", dir.path());
        let second = cache_key("app", dir.path());
        assert_eq!(first, second);

        fs::write(dir.path().join("scpm.yaml"), "name: app\nscala: '3.7.1'\n").unwrap();
        let changed = cache_key("app", dir.path());
        assert_ne!(first, changed);
    }
}
