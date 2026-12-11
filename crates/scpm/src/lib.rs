//! scpm: a fast, package-manager-first workspace tool for Scala.
//!
//! See `internal-docs/design.md` in the repository for the design this crate implements.

// Diagnostics are deliberately rich values; they are only built on error paths.
#![allow(clippy::result_large_err)]

pub mod aot;
pub(crate) mod bsp;
pub(crate) mod cache;
pub(crate) mod classfile;
pub mod cli;
pub mod compile;
pub(crate) mod config;
pub mod console;
pub(crate) mod convert;
pub mod coord;
pub mod daemon;
pub mod deps;
pub(crate) mod diag;
pub(crate) mod doctor;
pub(crate) mod explain;
pub mod fetch;
pub(crate) mod filter;
pub(crate) mod foreign;
pub(crate) mod fs_util;
pub(crate) mod graph;
pub mod helpers;
pub mod ide;
pub mod import;
pub(crate) mod init;
pub mod install;
pub(crate) mod jdk;
pub(crate) mod journal;
pub mod lockfile;
pub mod machine;
pub mod mcp;
pub(crate) mod merge;
pub mod natives;
pub(crate) mod out_layout;
pub(crate) mod platform;
pub mod repo;
pub(crate) mod report;
pub mod resolver;
pub mod rpc;
pub(crate) mod selector;
pub mod semver;
pub(crate) mod sources;
pub mod system;
pub mod testing;
pub(crate) mod testkit;
pub(crate) mod toolchain;
pub(crate) mod uri;
pub(crate) mod version;
pub(crate) mod version_scheme;
pub(crate) mod why;
pub mod worker;
pub(crate) mod worker_slot;
pub mod workspace;
pub(crate) mod worktree;
pub(crate) mod yaml_blocks;
pub(crate) mod yaml_edit;

/// Locks a mutex, recovering its guard if a panicking thread poisoned it.
pub(crate) fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The protocol channel for stdio servers (`scpm bsp`, `scpm mcp`): the real stdout, moved to a
/// private close-on-exec descriptor, with descriptor 1 pointed at stderr so stray output (ours or
/// a child's) cannot corrupt the protocol stream (on Unix).
///
/// On Unix, the fd 1 redirection persists for the lifetime of the process.
pub(crate) fn protocol_stdout() -> Box<dyn std::io::Write + Send> {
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
