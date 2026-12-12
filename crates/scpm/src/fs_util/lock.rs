//! Advisory cross-process file locking compatible with coursier's cache lock files.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const LOCK_WAIT: Duration = Duration::from_secs(120);

/// Error returned when acquiring an advisory file lock fails.
#[derive(Debug, thiserror::Error)]
pub(crate) enum FileLockError {
    #[error("{0}")]
    Io(#[from] io::Error),
    #[error("timed out waiting for another process to release the lock")]
    Timeout,
}

/// `<dir>/.<name>.part` (coursier's `CachePath.temporaryFile`).
pub(crate) fn part_path(dest: &Path) -> PathBuf {
    let name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("download");
    dest.with_file_name(format!(".{name}.part"))
}

/// `<dir>/<name>.lock` (coursier's `CachePath.lockFile`).
pub(crate) fn lock_path(dest: &Path) -> PathBuf {
    let name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("download");
    dest.with_file_name(format!("{name}.lock"))
}

/// Takes the per-file lock, waiting (polling, like coursier's retries) while another process
/// holds it.
pub(crate) fn acquire(lock_path: &Path) -> Result<File, FileLockError> {
    let started = Instant::now();
    loop {
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(lock_path)?;
        match lock_opened(file, lock_path)? {
            Some(file) => return Ok(file),
            None if started.elapsed() < LOCK_WAIT => std::thread::sleep(Duration::from_millis(50)),
            None => return Err(FileLockError::Timeout),
        }
    }
}

/// Locks an opened lock file, keeping it only if it is still the file at `lock_path`. A
/// waiter may open the file just before its owner unlinks it in [`release`]; locking that
/// orphaned inode would not exclude a process that locks a new file at the same path, so the
/// caller retries with whatever is at the path now.
fn lock_opened(file: File, lock_path: &Path) -> io::Result<Option<File>> {
    if !try_lock(&file)? {
        return Ok(None);
    }
    Ok(is_current(&file, lock_path).then_some(file))
}

#[cfg(unix)]
fn is_current(file: &File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (file.metadata(), fs::metadata(path)) {
        (Ok(held), Ok(at_path)) => held.dev() == at_path.dev() && held.ino() == at_path.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn is_current(_file: &File, path: &Path) -> bool {
    // Windows can't delete a file another handle has open, so an open lock file is still there.
    path.exists()
}

pub(crate) fn release(lock: File, lock_path: &Path) {
    // Coursier deletes the lock file after use; do the same, then drop (unlock) the handle.
    let _ = fs::remove_file(lock_path);
    drop(lock);
}

#[cfg(unix)]
pub(crate) fn try_lock(file: &File) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    // SAFETY: `flock` is plain data; zeroed is a valid initial state and we set every field
    // fcntl reads.
    let mut fl: libc::flock = unsafe { std::mem::zeroed() };
    fl.l_type = libc::F_WRLCK as _;
    fl.l_whence = libc::SEEK_SET as _;
    fl.l_start = 0;
    fl.l_len = 0;
    // SAFETY: valid fd for the lifetime of `file`; `fl` outlives the call.
    let r = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &fl) };
    if r == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(code) if code == libc::EAGAIN || code == libc::EACCES => Ok(false),
        _ => Err(err),
    }
}

#[cfg(not(unix))]
pub(crate) fn try_lock(file: &File) -> io::Result<bool> {
    // On Windows the JDK's FileChannel.tryLock uses LockFileEx, as does std's try_lock.
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(e)) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temp_and_lock_names_match_coursier() {
        let dest = Path::new("/c/https/h/a/a-1.0.jar");
        assert_eq!(part_path(dest), Path::new("/c/https/h/a/.a-1.0.jar.part"));
        assert_eq!(lock_path(dest), Path::new("/c/https/h/a/a-1.0.jar.lock"));
    }

    #[test]
    fn lock_is_exclusive_across_processes() {
        // fcntl locks are per process, so prove exclusivity with a child process holding it.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.lock");
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path).unwrap();
        assert!(try_lock(&file).unwrap());
        if cfg!(unix) {
            let status = std::process::Command::new("python3")
                .args([
                    "-c",
                    "import fcntl,sys\nf=open(sys.argv[1],'r+')\ntry:\n fcntl.lockf(f,fcntl.LOCK_EX|fcntl.LOCK_NB)\n sys.exit(0)\nexcept OSError:\n sys.exit(3)",
                ])
                .arg(&path)
                .status();
            if let Ok(status) = status {
                assert_eq!(status.code(), Some(3), "another process must not get the lock");
            }
        }
    }

    #[test]
    fn a_waiter_never_keeps_an_unlinked_lock_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.jar.lock");
        let open = || OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path).unwrap();
        // B opens the lock file, then pauses before locking it.
        let waiter = open();
        // A finishes and releases: the lock file is unlinked.
        let owner = lock_opened(open(), &path).unwrap().expect("A gets the lock");
        release(owner, &path);
        // C opens and locks a new file at the same path.
        let newcomer = lock_opened(open(), &path).unwrap().expect("C gets the new lock file");
        // B resumes: it can lock its orphaned inode, but must not use it.
        assert!(lock_opened(waiter, &path).unwrap().is_none());
        assert!(is_current(&newcomer, &path));
        release(newcomer, &path);
        // B retries from the path and gets a lock on the file that is there now.
        let retried = acquire(&path).unwrap();
        assert!(is_current(&retried, &path));
    }
}
