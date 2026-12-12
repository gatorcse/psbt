#[cfg(unix)]
use std::fs::{self, File};
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
use crate::worker;

#[cfg(unix)]
use super::{DaemonInfo, Paths, lock_held, ps, read_info, try_lock};

/// Whether `pid` is this key's daemon process.
#[cfg(unix)]
pub(super) fn is_daemon(pid: u32, key: &str) -> bool {
    ps(pid, "command").is_some_and(|c| c.contains("daemon serve") && c.contains(&format!("--key {key}")))
}

/// Whether the daemon instance `pid` (or, unknown, any daemon) no longer holds the key: its
/// lock is free, or another instance has taken over.
#[cfg(unix)]
fn instance_gone(p: &Paths, key: &str, pid: Option<u32>) -> bool {
    !lock_held(&p.lock) || pid.is_some_and(|pid| replaced(p, pid) || !is_daemon(pid, key))
}

/// Whether another instance than `pid` has written the key's info (an exiting one removes
/// its info before it lets go of the lock, so missing info doesn't count).
#[cfg(unix)]
fn replaced(p: &Paths, pid: u32) -> bool {
    read_info(&p.info).pid.is_some_and(|other| other != pid)
}

/// Waits up to `limit` for [`instance_gone`].
#[cfg(unix)]
pub(super) fn wait_gone(p: &Paths, key: &str, pid: Option<u32>, limit: Duration) -> bool {
    let started = Instant::now();
    while !instance_gone(p, key, pid) {
        if started.elapsed() >= limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// Signals a daemon that doesn't answer (SIGTERM, then SIGKILL) and kills its worker JVM.
/// Only processes that are this key's daemon instance `expected` (the one listed) and its
/// worker are signalled; a replacement that took over the key counts as stopped.
#[cfg(unix)]
pub(super) fn terminate(p: &Paths, key: &str, expected: Option<u32>) -> bool {
    let info = read_info(&p.info);
    if expected.is_some_and(|e| info.pid.is_some_and(|pid| pid != e)) {
        return true;
    }
    let is_daemon = |pid: u32| is_daemon(pid, key);
    let signal = |pid: u32, sig: i32| {
        // SAFETY: plain syscall; the pid was checked to be ours just before.
        unsafe { libc::kill(pid as i32, sig) };
    };
    if let Some(pid) = expected.or(info.pid).filter(|pid| is_daemon(*pid)) {
        let worker = info.worker_pid.filter(|w| {
            ps(*w, "ppid").is_some_and(|pp| pp == pid.to_string())
                && ps(*w, "command").is_some_and(|c| c.contains("scpm.worker.Main"))
        });
        signal(pid, libc::SIGTERM);
        // A stopped process acts on SIGTERM once continued.
        signal(pid, libc::SIGCONT);
        if !wait_gone(p, key, Some(pid), Duration::from_secs(2)) && is_daemon(pid) {
            signal(pid, libc::SIGKILL);
            wait_gone(p, key, Some(pid), Duration::from_secs(2));
        }
        if let Some(w) = worker
            && ps(w, "command").is_some_and(|c| c.contains("scpm.worker.Main"))
        {
            signal(w, libc::SIGKILL);
        }
    }
    let Some(_lock) = hold_unless_running(p, |_| {}) else {
        // Held by a replacement instance: ours is gone, but its files are the replacement's.
        return expected.is_some_and(|e| !is_daemon(e) || replaced(p, e));
    };
    let _ = fs::remove_file(&p.sock);
    let _ = fs::remove_file(&p.info);
    true
}

/// Takes the daemon's lock if no daemon holds it (`Some(None)` when there is no lock file);
/// while it is held, no daemon can start. Calls `running` with the daemon's info otherwise.
#[cfg(unix)]
pub(super) fn hold_unless_running(p: &Paths, running: impl FnOnce(DaemonInfo)) -> Option<Option<File>> {
    match try_lock(&p.lock, false) {
        Ok(None) => {
            running(read_info(&p.info));
            None
        }
        Ok(Some(file)) => Some(Some(file)),
        Err(_) => Some(None),
    }
}

/// Rotates the log (keeping one `.log.1`) and, unless run from a terminal, sends this
/// process's output to it.
#[cfg(unix)]
pub(super) fn redirect_output(log: &Path) {
    use std::io::IsTerminal;
    use std::os::fd::AsRawFd;
    if fs::metadata(log).is_ok_and(|m| m.len() > 0) {
        let _ = fs::rename(log, log.with_extension("log.1"));
    }
    if std::io::stderr().is_terminal() {
        return;
    }
    if let Ok(f) = worker::open_log(log) {
        // SAFETY: both fds are valid; dup2 replaces stdout/stderr atomically.
        unsafe {
            libc::dup2(f.as_raw_fd(), 1);
            libc::dup2(f.as_raw_fd(), 2);
        }
    }
}
