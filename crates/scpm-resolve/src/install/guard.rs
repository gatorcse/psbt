//! Workspace writer coordination for dependency edits and non-frozen installs.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use scpm_fs::journal::{WriteError, check_output};
use scpm_model::lockfile::{LOCK_FILE, LockError, LockfileChange, write_lock_bytes};

use super::InstallError;

/// Restore the previous bytes under the install lock only if our output is still current.
pub fn rollback_lockfile(ws_root: &Path, change: LockfileChange) -> Result<(), WriteError> {
    let guard = InstallGuard::acquire(ws_root, None).map_err(|e| WriteError(e.to_string()))?;
    guard.rollback_lockfile(change)
}

/// Exclusive access to one workspace's manifest and lockfile writes. Separate from the
/// build-output lock, so a build and an install never wait on each other's output.
pub struct InstallGuard {
    pub(super) root: PathBuf,
    _file: std::fs::File,
}

impl InstallGuard {
    /// Lock before validating a dependency edit. Only cancellable callers need to poll.
    pub fn acquire(root: &Path, cancel: Option<&AtomicBool>) -> Result<Self, InstallError> {
        Self::acquire_with_wait(root, cancel, scpm_fs::fs_util::print_lock_wait)
    }

    /// Notify the caller on the first contention, without imposing terminal output.
    pub fn acquire_with_wait(
        root: &Path,
        cancel: Option<&AtomicBool>,
        waiting_message: fn(&str),
    ) -> Result<Self, InstallError> {
        let dir = root.join(".scpm");
        std::fs::create_dir_all(&dir).map_err(|source| LockError::Write { path: dir.clone(), source })?;
        let path = dir.join("install.lock");
        let err = |source: std::io::Error| LockError::Write { path: path.clone(), source };
        let file =
            std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path).map_err(err)?;
        let mut waiting = false;
        loop {
            if cancel.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                return Err(InstallError::Cancelled);
            }
            let result = if waiting && cancel.is_none() {
                file.lock().map_err(std::fs::TryLockError::Error)
            } else {
                file.try_lock()
            };
            match result {
                Ok(()) => return Ok(Self { root: root.to_owned(), _file: file }),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if !waiting {
                        waiting_message(
                            "waiting for another scpm install or dependency edit in this workspace to finish…",
                        );
                        waiting = true;
                    }
                    if cancel.is_some() {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
                Err(std::fs::TryLockError::Error(e)) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(std::fs::TryLockError::Error(source)) => return Err(err(source).into()),
            }
        }
    }

    /// Roll back without attempting to re-acquire the lock held by this transaction.
    pub fn rollback_lockfile(&self, change: LockfileChange) -> Result<(), WriteError> {
        let ws_root = &self.root;
        let lock_path = ws_root.join(LOCK_FILE);
        check_output(&lock_path, &change.written)?;
        match change.previous {
            Some(bytes) => write_lock_bytes(ws_root, &bytes).map_err(|e| WriteError(e.to_string())),
            None => std::fs::remove_file(&lock_path)
                .map_err(|e| WriteError(format!("cannot remove {}: {e}", lock_path.display()))),
        }
    }
}
