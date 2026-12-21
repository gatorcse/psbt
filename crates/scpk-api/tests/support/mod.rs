//! Shared fixtures for application tests.

use std::os::fd::AsRawFd;
use std::path::Path;

/// Trigger a discovery warning even when the test runs as a privileged user.
/// Probe the actual filesystem since the component limit varies by volume.
pub fn unreadable_module(modules: &Path) {
    let dir = std::fs::File::open(modules).unwrap();
    // SAFETY: dir keeps the descriptor open through the call.
    let limit = unsafe { libc::fpathconf(dir.as_raw_fd(), libc::_PC_NAME_MAX) };
    let limit = usize::try_from(limit).expect("module fixture requires a finite file name limit");
    let name = "x".repeat(limit + 1);
    let link = modules.join("unreadable");
    std::os::unix::fs::symlink(name, &link).unwrap();
    assert_eq!(link.metadata().unwrap_err().raw_os_error(), Some(libc::ENAMETOOLONG));
}
