//! Copy-on-write cloning of `.scpm/out/` with clean fallback and mtime preservation.

use std::fs;
use std::io;
use std::path::Path;

use super::{SeedMode, WorktreeError};

pub(super) fn should_skip_entry(name: &std::ffi::OsStr) -> bool {
    let Some(s) = name.to_str() else { return false };
    s == scpm_model::out_layout::OutLayout::LOCK_FILE
        || s == ".scpm-invalid"
        || s.starts_with(".scpm-backup-")
        || s.starts_with(".scpm-clean-")
        || scpm_model::out_layout::VariantOut::is_test_classes_temp(s)
}

/// Clones `.scpm/out/` from `src_out` into `dst_out`, using copy-on-write where supported and
/// falling back to a metadata-preserving copy otherwise.
///
/// Clones into a sibling staging directory under `dst_out`'s parent first and atomically renames
/// it into `dst_out` only after the entire tree copy succeeds, removing the staged directory on
/// any failure so incomplete outputs are never left at `.scpm/out`.
pub fn seed_out_dir(src_out: &Path, dst_out: &Path) -> Result<(SeedMode, usize), WorktreeError> {
    let parent = match dst_out.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        Some(_) => Path::new("."),
        None => {
            return Err(WorktreeError::Command(format!("invalid destination path {}", dst_out.display())));
        }
    };
    fs::create_dir_all(parent)
        .map_err(|e| WorktreeError::Command(format!("cannot create {}: {e}", parent.display())))?;
    let staging = tempfile::Builder::new()
        .prefix(".out-seed-")
        .tempdir_in(parent)
        .map_err(|e| WorktreeError::Command(format!("cannot create staging directory in {}: {e}", parent.display())))?;

    let mut stats = CloneStats::default();
    if let Err(e) = clone_tree(src_out, staging.path(), &mut stats) {
        drop(staging);
        let _ = fs::remove_dir(parent);
        return Err(e);
    }
    if stats.files == 0 {
        drop(staging);
        let _ = fs::remove_dir(parent);
        return Ok((SeedMode::None, 0));
    }

    let staging_path = staging.keep();
    if let Err(e) = fs::rename(&staging_path, dst_out) {
        let _ = fs::remove_dir_all(&staging_path);
        let _ = fs::remove_dir(parent);
        return Err(WorktreeError::Command(format!("cannot publish seeded outputs to {}: {e}", dst_out.display())));
    }

    let mode = if stats.used_copy { SeedMode::Copy } else { SeedMode::Cow };
    Ok((mode, stats.files))
}

#[derive(Default)]
struct CloneStats {
    files: usize,
    used_copy: bool,
}

fn clone_tree(src: &Path, dst: &Path, stats: &mut CloneStats) -> Result<(), WorktreeError> {
    let entries = fs::read_dir(src).map_err(|e| WorktreeError::Command(format!("reading {}: {e}", src.display())))?;
    for entry in entries {
        let entry = entry.map_err(|e| WorktreeError::Command(format!("reading {}: {e}", src.display())))?;
        let name = entry.file_name();
        if should_skip_entry(&name) {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst.join(&name);
        let ft = entry.file_type().map_err(|e| WorktreeError::Command(format!("stat {}: {e}", src_path.display())))?;
        if ft.is_dir() {
            fs::create_dir_all(&dst_path)
                .map_err(|e| WorktreeError::Command(format!("creating {}: {e}", dst_path.display())))?;
            clone_tree(&src_path, &dst_path, stats)?;
        } else if ft.is_file() {
            let cow = clone_or_copy_file(&src_path, &dst_path).map_err(|e| {
                WorktreeError::Command(format!("cloning {} to {}: {e}", src_path.display(), dst_path.display()))
            })?;
            if !cow {
                stats.used_copy = true;
            }
            stats.files += 1;
        } else if ft.is_symlink() {
            let target = fs::read_link(&src_path)
                .map_err(|e| WorktreeError::Command(format!("reading symlink {}: {e}", src_path.display())))?;
            create_symlink(&target, src, &dst_path)
                .map_err(|e| WorktreeError::Command(format!("creating symlink {}: {e}", dst_path.display())))?;
            stats.files += 1;
        }
    }
    Ok(())
}

/// Clones a single regular file using OS CoW primitives where available, falling back cleanly
/// to a regular copy that preserves file modification time (required for Zinc product stamps).
/// Returns `Ok(true)` if CoW succeeded, `Ok(false)` if copied.
#[cfg(target_os = "macos")]
fn clone_or_copy_file(src: &Path, dst: &Path) -> io::Result<bool> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    unsafe extern "C" {
        fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32) -> libc::c_int;
    }

    let src_c = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "source path contains NUL"))?;
    let dst_c = CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "destination path contains NUL"))?;

    // SAFETY: `src_c` and `dst_c` are valid NUL-terminated C strings; flags = 0 uses defaults
    // (preserving mtime and permissions atomically on APFS).
    let rc = unsafe { clonefile(src_c.as_ptr(), dst_c.as_ptr(), 0) };
    if rc == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if is_cow_unsupported(&err) {
        copy_preserving_metadata(src, dst)?;
        return Ok(false);
    }
    Err(err)
}

#[cfg(target_os = "linux")]
fn clone_or_copy_file(src: &Path, dst: &Path) -> io::Result<bool> {
    use std::os::fd::AsRawFd;

    // `_IOW(0x94, 9, int)` from `<linux/fs.h>`.
    const FICLONE: libc::Ioctl = 0x4004_9409 as libc::Ioctl;

    let mut src_file = fs::File::open(src)?;
    let meta = src_file.metadata()?;
    let mut dst_file = fs::OpenOptions::new().write(true).create_new(true).open(dst)?;

    // SAFETY: both descriptors are valid open files for the duration of the ioctl call.
    let rc = unsafe { libc::ioctl(dst_file.as_raw_fd(), FICLONE, src_file.as_raw_fd()) };
    if rc == 0 {
        if let Ok(mtime) = meta.modified() {
            let _ = dst_file.set_modified(mtime);
        }
        let _ = dst_file.set_permissions(meta.permissions());
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    if is_cow_unsupported(&err) {
        if let Err(copy_err) = io::copy(&mut src_file, &mut dst_file) {
            drop(dst_file);
            let _ = fs::remove_file(dst);
            return Err(copy_err);
        }
        if let Ok(mtime) = meta.modified() {
            let _ = dst_file.set_modified(mtime);
        }
        let _ = dst_file.set_permissions(meta.permissions());
        return Ok(false);
    }
    drop(dst_file);
    let _ = fs::remove_file(dst);
    Err(err)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn clone_or_copy_file(src: &Path, dst: &Path) -> io::Result<bool> {
    copy_preserving_metadata(src, dst)?;
    Ok(false)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[allow(unreachable_patterns)] // On Linux, ENOTSUP == EOPNOTSUPP; on macOS they are distinct.
fn is_cow_unsupported(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::ENOTSUP | libc::EOPNOTSUPP | libc::EXDEV | libc::EINVAL | libc::ENOSYS | libc::ENOTTY)
    )
}

#[cfg(not(target_os = "linux"))]
fn copy_preserving_metadata(src: &Path, dst: &Path) -> io::Result<()> {
    let mut src_file = fs::File::open(src)?;
    let meta = src_file.metadata()?;
    let mut dst_file = fs::OpenOptions::new().write(true).create_new(true).open(dst)?;
    if let Err(copy_err) = io::copy(&mut src_file, &mut dst_file) {
        drop(dst_file);
        let _ = fs::remove_file(dst);
        return Err(copy_err);
    }
    // Apply mtime before permissions so read-only files don't block timestamp updates.
    if let Ok(mtime) = meta.modified() {
        let _ = dst_file.set_modified(mtime);
    }
    let _ = dst_file.set_permissions(meta.permissions());
    Ok(())
}

#[cfg(unix)]
fn create_symlink(target: &Path, _src_parent: &Path, dst: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, dst)
}

#[cfg(not(unix))]
fn create_symlink(target: &Path, src_parent: &Path, dst: &Path) -> io::Result<()> {
    // Resolve relative targets against the source symlink's parent rather than process cwd.
    let resolved = if target.is_absolute() { target.to_path_buf() } else { src_parent.join(target) };
    if resolved.is_dir() {
        std::os::windows::fs::symlink_dir(target, dst)
    } else {
        std::os::windows::fs::symlink_file(target, dst)
    }
}
