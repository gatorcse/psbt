//! Filesystem, cache-path, atomic-write, verdict, lock, journal, and URI helpers for `scpm`.

pub mod cache;
pub mod fs_util;
pub mod journal;
pub mod uri;
mod wait;
pub use wait::{notify_lock_wait, with_lock_wait_listener};

/// Locks a mutex, recovering its guard if a panicking thread poisoned it.
pub fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Builds a JSON-RPC 2.0 error reply (`{"jsonrpc": "2.0", "id": ..., "error": ...}`).
pub fn json_rpc_error(id: serde_json::Value, code: i64, message: &str) -> serde_json::Value {
    serde_json::json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// The protocol channel for stdio servers (`scpm bsp`, `scpm mcp`): the real stdout, moved to a
/// private close-on-exec descriptor, with descriptor 1 pointed at stderr so stray output (ours or
/// a child's) cannot corrupt the protocol stream (on Unix).
///
/// On Unix, the fd 1 redirection persists for the lifetime of the process, so call this at most
/// once per process; a second call returns a writer that targets stderr.
pub fn protocol_stdout() -> Box<dyn std::io::Write + Send> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::fd::FromRawFd;
        let _ = std::io::stdout().flush();
        // SAFETY: fcntl/dup2 on this process's standard descriptors; F_DUPFD_CLOEXEC atomically
        // creates a private close-on-exec descriptor owned by the returned File alone.
        unsafe {
            let fd = libc::fcntl(1, libc::F_DUPFD_CLOEXEC, 3);
            if fd >= 0 {
                if libc::dup2(2, 1) >= 0 {
                    return Box::new(std::fs::File::from_raw_fd(fd));
                }
                libc::close(fd);
            }
        }
    }
    Box::new(std::io::stdout())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_recovers_after_poison() {
        let m = std::sync::Mutex::new(1);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut g = m.lock().unwrap();
            *g = 2;
            panic!("poison");
        }));
        assert!(m.is_poisoned());
        assert_eq!(*lock(&m), 2);
    }
}
