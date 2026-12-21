//! Publish a staged output tree without touching unchanged files.
use std::collections::{BTreeSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// Syncs `staging` into `target`: preserves mtimes of unchanged files, atomically replaces changed
/// files, and removes files/directories that no longer exist in `staging`.
pub(super) fn sync_dir(staging: &Path, target: &Path) -> io::Result<()> {
    if fs::symlink_metadata(target).is_ok_and(|m| m.is_symlink()) {
        return Err(io::Error::other(format!("generated output {} is a symlink", target.display())));
    }
    fs::create_dir_all(target)?;
    let mut staged_rel_files: BTreeSet<PathBuf> = BTreeSet::new();
    let mut staged_rel_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut queue = VecDeque::from([PathBuf::new()]);

    while let Some(rel_dir) = queue.pop_front() {
        let src_dir = if rel_dir.as_os_str().is_empty() { staging.to_path_buf() } else { staging.join(&rel_dir) };
        let dst_dir = if rel_dir.as_os_str().is_empty() { target.to_path_buf() } else { target.join(&rel_dir) };
        if !rel_dir.as_os_str().is_empty() && fs::symlink_metadata(&dst_dir).is_ok_and(|m| !m.is_dir()) {
            fs::remove_file(&dst_dir)?;
        }
        fs::create_dir_all(&dst_dir)?;
        for entry in fs::read_dir(&src_dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let rel_path = if rel_dir.as_os_str().is_empty() { PathBuf::from(&name) } else { rel_dir.join(&name) };
            let src_path = entry.path();
            let dst_path = dst_dir.join(&name);
            let ft = entry.file_type()?;
            if ft.is_dir() {
                staged_rel_dirs.insert(rel_path.clone());
                queue.push_back(rel_path);
            } else if ft.is_file() {
                staged_rel_files.insert(rel_path);
                if files_identical(&src_path, &dst_path)? {
                    continue;
                }
                if fs::symlink_metadata(&dst_path).is_ok_and(|m| m.is_dir()) {
                    fs::remove_dir_all(&dst_path)?;
                }
                fs::rename(&src_path, &dst_path).or_else(|_| {
                    let mut tmp = tempfile::Builder::new().prefix(".sync-").suffix(".tmp").tempfile_in(&dst_dir)?;
                    let mut src_f = File::open(&src_path)?;
                    io::copy(&mut src_f, &mut tmp)?;
                    tmp.flush()?;
                    tmp.persist(&dst_path).map_err(|e| e.error)?;
                    Ok::<(), io::Error>(())
                })?;
            }
        }
    }

    // Remove stale files and directories in `target` that weren't in `staging`.
    prune_stale_tree(target, Path::new(""), &staged_rel_files, &staged_rel_dirs)?;
    Ok(())
}

fn files_identical(a: &Path, b: &Path) -> io::Result<bool> {
    let Ok(ma) = fs::metadata(a) else { return Ok(false) };
    let Ok(mb) = fs::metadata(b) else { return Ok(false) };
    if !ma.is_file() || !mb.is_file() || ma.len() != mb.len() {
        return Ok(false);
    }
    let mut fa = File::open(a)?;
    let mut fb = File::open(b)?;
    let mut ba = [0u8; 8192];
    let mut bb = [0u8; 8192];
    loop {
        let na = fa.read(&mut ba)?;
        let nb = fb.read(&mut bb)?;
        if na != nb || ba[..na] != bb[..nb] {
            return Ok(false);
        }
        if na == 0 {
            return Ok(true);
        }
    }
}

fn prune_stale_tree(
    root: &Path,
    rel_dir: &Path,
    keep_files: &BTreeSet<PathBuf>,
    keep_dirs: &BTreeSet<PathBuf>,
) -> io::Result<()> {
    let cur_dir = if rel_dir.as_os_str().is_empty() { root.to_path_buf() } else { root.join(rel_dir) };
    for entry in fs::read_dir(&cur_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let rel = if rel_dir.as_os_str().is_empty() { PathBuf::from(&name) } else { rel_dir.join(&name) };
        let p = entry.path();
        let ft = entry.file_type()?;
        if ft.is_dir() {
            if !keep_dirs.contains(&rel) {
                fs::remove_dir_all(&p)?;
            } else {
                prune_stale_tree(root, &rel, keep_files, keep_dirs)?;
            }
        } else if !keep_files.contains(&rel) {
            fs::remove_file(&p)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sync_dir_preserves_unchanged_mtime_and_prunes_stale_files() {
        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("staging");
        let target = tmp.path().join("target");
        fs::create_dir_all(staging.join("pkg")).unwrap();
        fs::write(staging.join("pkg/Keep.scala"), "object Keep").unwrap();
        fs::write(staging.join("pkg/Old.scala"), "object Old").unwrap();
        sync_dir(&staging, &target).unwrap();

        let keep_mtime = fs::metadata(target.join("pkg/Keep.scala")).unwrap().modified().unwrap();
        // Wait briefly? Even without sleeping, `files_identical` skips the rename/write completely.
        fs::create_dir_all(staging.join("pkg")).unwrap();
        fs::write(staging.join("pkg/Keep.scala"), "object Keep").unwrap();
        fs::write(staging.join("pkg/New.scala"), "object New").unwrap();
        let _ = fs::remove_file(staging.join("pkg/Old.scala"));
        sync_dir(&staging, &target).unwrap();

        assert_eq!(fs::metadata(target.join("pkg/Keep.scala")).unwrap().modified().unwrap(), keep_mtime);
        assert!(!target.join("pkg/Old.scala").exists());
        assert_eq!(fs::read_to_string(target.join("pkg/New.scala")).unwrap(), "object New");
    }

    #[test]
    fn sync_dir_replaces_file_with_directory_and_directory_with_file() {
        let tmp = tempfile::tempdir().unwrap();
        let s1 = tmp.path().join("s1");
        let s2 = tmp.path().join("s2");
        let target = tmp.path().join("target");

        fs::create_dir_all(&s1).unwrap();
        fs::write(s1.join("Node"), "file").unwrap();
        sync_dir(&s1, &target).unwrap();
        assert!(target.join("Node").is_file());

        fs::create_dir_all(s2.join("Node")).unwrap();
        fs::write(s2.join("Node/Leaf.scala"), "object Leaf").unwrap();
        sync_dir(&s2, &target).unwrap();
        assert!(target.join("Node").is_dir());
        assert_eq!(fs::read_to_string(target.join("Node/Leaf.scala")).unwrap(), "object Leaf");

        let s3 = tmp.path().join("s3");
        fs::create_dir_all(&s3).unwrap();
        fs::write(s3.join("Node"), "file").unwrap();
        sync_dir(&s3, &target).unwrap();
        assert!(target.join("Node").is_file());
        assert_eq!(fs::read_to_string(target.join("Node")).unwrap(), "file");
    }
}
