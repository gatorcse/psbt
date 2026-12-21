//! Undo file changes newest first, leaving later saves and deletions alone.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::fs_util::{AtomicWriteOptions, WriteMode, atomic_write_with};

/// A file operation that failed, as a message naming the path.
#[derive(Debug)]
pub struct WriteError(pub String);

fn io_error(what: &str, path: &Path, e: io::Error) -> WriteError {
    WriteError(format!("cannot {what} {}: {e}", path.display()))
}

/// Refuse links before reading or looking up permissions for atomic replacement.
fn read_regular(path: &Path) -> Result<Option<Vec<u8>>, WriteError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_symlink() => {
            Err(WriteError(format!("{} is a symbolic link; refusing to overwrite", path.display())))
        }
        Ok(meta) if !meta.is_file() => Err(WriteError(format!("{} is not a regular file", path.display()))),
        Ok(_) => fs::read(path).map(Some).map_err(|e| io_error("read", path, e)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_error("stat", path, e)),
    }
}

fn replace(path: &Path, bytes: &[u8]) -> Result<(), WriteError> {
    // A rename only needs access to the directory on Unix. Check the existing file
    // without truncating it, including ACLs and read-only modes even when privileged.
    let meta = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|file| file.metadata())
        .map_err(|e| io_error("write", path, e))?;
    if meta.permissions().readonly() {
        return Err(WriteError(format!("{} is read-only", path.display())));
    }
    let opts = AtomicWriteOptions { mode: WriteMode::PreserveOrPublic, ..Default::default() };
    atomic_write_with(path, bytes, opts).map_err(|e| io_error("write", path, e))
}

// Prefer publishing a complete file. Never overwrite a path that appeared during the write.
fn create(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let builder = &mut tempfile::Builder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Same as create_new, subject to the process umask.
        builder.permissions(fs::Permissions::from_mode(0o666));
    }
    let mut file = builder.tempfile_in(parent)?;
    io::Write::write_all(&mut file, bytes)?;
    match file.persist_noclobber(path) {
        Ok(_) => Ok(()),
        Err(e) => create_after_persist_error(path, bytes, e.error),
    }
}

// Some mounts support neither exclusive rename nor hard links. A failed link can
// also return EPERM. Exclusive creation still protects existing files and symlinks.
fn create_after_persist_error(path: &Path, bytes: &[u8], error: io::Error) -> io::Result<()> {
    use io::ErrorKind::{InvalidInput, PermissionDenied, Unsupported};
    let unsupported = matches!(error.kind(), Unsupported | PermissionDenied | InvalidInput);
    // Apple platforms distinguish ENOTSUP from EOPNOTSUPP.
    #[cfg(target_vendor = "apple")]
    let unsupported = unsupported || matches!(error.raw_os_error(), Some(libc::ENOTSUP | libc::EOPNOTSUPP));
    if !unsupported {
        return Err(error);
    }
    let mut file = fs::File::create_new(path)?;
    if let Err(write_error) = io::Write::write_all(&mut file, bytes) {
        // Only clean up our own partial write. A later save wins here too.
        let written = io::Seek::stream_position(&mut file);
        drop(file);
        let cleanup = written.and_then(|n| {
            let prefix = bytes.get(..n as usize).ok_or_else(|| io::Error::other("unexpected file position"))?;
            check_output(path, prefix).map_err(|e| io::Error::other(e.0))?;
            fs::remove_file(path)
        });
        if let Err(e) = cleanup {
            return Err(io::Error::new(write_error.kind(), format!("{write_error}\nincomplete rollback: {e}")));
        }
        return Err(write_error);
    }
    Ok(())
}

enum Op {
    Dir(PathBuf),
    Created(PathBuf, Vec<u8>),
    Appended(PathBuf, Vec<u8>, Vec<u8>),
    Renamed {
        from: PathBuf,
        to: PathBuf,
    },
    /// A file removed, with its content.
    Removed(PathBuf, Vec<u8>),
    /// Both versions are needed to distinguish our output from a later save.
    Replaced(PathBuf, Vec<u8>, Vec<u8>),
}

impl Op {
    fn undo(self) -> Result<(), WriteError> {
        match self {
            Self::Dir(path) => match fs::remove_dir(&path) {
                Ok(()) => Ok(()),
                // A later save may need this directory. Report conflicts on the files themselves.
                Err(e) if matches!(e.kind(), io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::NotFound) => Ok(()),
                Err(e) => Err(io_error("remove directory", &path, e)),
            },
            Self::Created(path, written) => {
                check_output(&path, &written)?;
                fs::remove_file(&path).map_err(|e| io_error("remove", &path, e))
            }
            Self::Appended(path, original, written) | Self::Replaced(path, original, written) => {
                check_output(&path, &written)?;
                replace(&path, &original)
            }
            Self::Removed(path, original) => create(&path, &original).map_err(|e| io_error("restore", &path, e)),
            Self::Renamed { from, to } => {
                match fs::symlink_metadata(&from) {
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(io_error("stat", &from, e)),
                    Ok(_) => return Err(WriteError(format!("{} was recreated", from.display()))),
                }
                fs::rename(to, &from).map_err(|e| io_error("restore", &from, e))
            }
        }
    }
}

/// Check a rollback target before replacing or deleting it. Best effort for external
/// editors: a save can race the final comparison and rename.
pub fn check_output(path: &Path, written: &[u8]) -> Result<(), WriteError> {
    match read_regular(path)? {
        Some(current) if current == written => Ok(()),
        Some(_) => Err(WriteError(format!("{} changed after scpk wrote it, left untouched", path.display()))),
        None => Err(WriteError(format!("{} was deleted after scpk wrote it, left absent", path.display()))),
    }
}

#[derive(Default)]
pub struct Writer {
    ops: Vec<Op>,
}

impl Writer {
    pub fn create_dir_all(&mut self, dir: &Path) -> Result<(), WriteError> {
        let missing: Vec<PathBuf> = dir.ancestors().take_while(|a| !a.exists()).map(Path::to_path_buf).collect();
        // One at a time, each recorded once made: a failure part way still undoes the others.
        for d in missing.into_iter().rev() {
            match fs::create_dir(&d) {
                Ok(()) => self.ops.push(Op::Dir(d)),
                // `a/b/..` once `a/b` exists: it was never missing, so nothing to record.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists && d.is_dir() => {}
                Err(e) => return Err(io_error("create", &d, e)),
            }
        }
        Ok(())
    }

    /// Writes a new file (and its missing parent directories); never overwrites one.
    pub fn write(&mut self, path: &Path, content: &str) -> Result<(), WriteError> {
        if let Some(parent) = path.parent() {
            self.create_dir_all(parent)?;
        }
        create(path, content.as_bytes()).map_err(|e| io_error("write", path, e))?;
        self.ops.push(Op::Created(path.to_path_buf(), content.as_bytes().to_vec()));
        Ok(())
    }

    /// Writes a new file, or replaces an existing regular file while recording its previous
    /// content for [`Self::undo`]. Returns `true` when an existing file was replaced. Symlinks
    /// are rejected so replacing a workspace path never follows a link outside the workspace.
    pub fn write_or_replace(&mut self, path: &Path, content: &str) -> Result<bool, WriteError> {
        let Some(original) = read_regular(path)? else {
            self.write(path, content)?;
            return Ok(false);
        };
        self.replace_existing(path, original, content)?;
        Ok(true)
    }

    /// Recheck at replacement time in case an external editor saved after plan validation.
    pub fn replace_if_unchanged(&mut self, path: &Path, expected: &[u8], content: &str) -> Result<(), WriteError> {
        let Some(original) = read_regular(path)?.filter(|bytes| bytes == expected) else {
            return Err(WriteError(format!("{} changed before replacement; retry the command", path.display())));
        };
        self.replace_existing(path, original, content)
    }

    fn replace_existing(&mut self, path: &Path, original: Vec<u8>, content: &str) -> Result<(), WriteError> {
        replace(path, content.as_bytes())?;
        self.ops.push(Op::Replaced(path.to_path_buf(), original, content.as_bytes().to_vec()));
        Ok(())
    }

    pub fn append(&mut self, path: &Path, original: &[u8], extra: &[u8]) -> Result<(), WriteError> {
        if read_regular(path)?.as_deref() != Some(original) {
            return Err(WriteError(format!("{} changed before append", path.display())));
        }
        let written = [original, extra].concat();
        replace(path, &written)?;
        self.ops.push(Op::Appended(path.to_path_buf(), original.to_vec(), written));
        Ok(())
    }

    /// Moves a file or directory to a path that doesn't exist yet.
    pub fn rename(&mut self, from: &Path, to: &Path) -> Result<(), WriteError> {
        if to.exists() {
            return Err(WriteError(format!("{} already exists", to.display())));
        }
        fs::rename(from, to).map_err(|e| io_error("move", from, e))?;
        self.ops.push(Op::Renamed { from: from.to_path_buf(), to: to.to_path_buf() });
        Ok(())
    }

    pub fn remove_file(&mut self, path: &Path) -> Result<(), WriteError> {
        let content = fs::read(path).map_err(|e| io_error("read", path, e))?;
        fs::remove_file(path).map_err(|e| io_error("remove", path, e))?;
        self.ops.push(Op::Removed(path.to_path_buf(), content));
        Ok(())
    }

    /// The files created, in the order written.
    pub fn created_files(&self) -> Vec<PathBuf> {
        self.ops
            .iter()
            .filter_map(|op| match op {
                Op::Created(p, _) => Some(p.clone()),
                _ => None,
            })
            .collect()
    }

    /// The files appended to.
    pub fn appended(&self) -> Vec<PathBuf> {
        self.ops
            .iter()
            .filter_map(|op| match op {
                Op::Appended(p, ..) => Some(p.clone()),
                _ => None,
            })
            .collect()
    }

    /// The files appended to or replaced.
    pub fn updated_files(&self) -> Vec<PathBuf> {
        self.ops
            .iter()
            .filter_map(|op| match op {
                Op::Appended(p, ..) | Op::Replaced(p, ..) => Some(p.clone()),
                _ => None,
            })
            .collect()
    }

    /// Try every reversal, even when a later save or an I/O error prevents one of them.
    pub fn undo_checked(&mut self) -> Vec<WriteError> {
        self.ops.drain(..).rev().filter_map(|op| op.undo().err()).collect()
    }

    /// Best-effort rollback for callers without a structured error report.
    pub fn undo(&mut self) {
        for e in self.undo_checked() {
            eprintln!("incomplete rollback: {}", e.0);
        }
    }
}

/// What [`plan_gitignore`] intends to do to `<root>/.gitignore`.
pub enum GitignorePlan {
    Create,
    Append(Vec<u8>),
    Noop,
    /// Leave the file alone and include this warning in the command report.
    Skip(&'static str),
}

/// Plans whether `<root>/.gitignore` needs `.scpk/` created or appended.
pub fn plan_gitignore(root: &Path) -> Result<GitignorePlan, WriteError> {
    let path = root.join(".gitignore");
    if path.is_symlink() {
        return Ok(GitignorePlan::Skip(
            "Skipped .gitignore because it is a symbolic link. Check that Git ignores .scpk/.",
        ));
    }
    match fs::read(&path) {
        Ok(bytes) => {
            // Read leniently: a .gitignore that isn't UTF-8 is still appended to, byte for byte.
            let text = String::from_utf8_lossy(&bytes);
            let ignored = text.lines().map(str::trim).any(|l| matches!(l, ".scpk" | ".scpk/" | "/.scpk" | "/.scpk/"));
            if ignored { Ok(GitignorePlan::Noop) } else { Ok(GitignorePlan::Append(bytes)) }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(GitignorePlan::Create),
        Err(e) => Err(io_error("read", &path, e)),
    }
}

/// Applies a planned [`GitignorePlan`] through `w`, recording the change for [`Writer::undo`].
pub fn apply_gitignore(root: &Path, plan: GitignorePlan, w: &mut Writer) -> Result<(), WriteError> {
    let path = root.join(".gitignore");
    match plan {
        GitignorePlan::Create => w.write(&path, ".scpk/\n"),
        GitignorePlan::Append(bytes) => {
            let sep = if bytes.is_empty() || bytes.ends_with(b"\n") { "" } else { "\n" };
            w.append(&path, &bytes, format!("{sep}.scpk/\n").as_bytes())
        }
        GitignorePlan::Noop | GitignorePlan::Skip(_) => Ok(()),
    }
}

/// Add `.scpk/` to a regular `.gitignore`, returning a warning if the file was skipped.
pub fn ensure_gitignored(root: &Path, w: &mut Writer) -> Result<Option<&'static str>, WriteError> {
    match plan_gitignore(root)? {
        GitignorePlan::Skip(message) => Ok(Some(message)),
        plan => apply_gitignore(root, plan, w).map(|()| None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rollback_creation_without_hard_links_still_refuses_to_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scpk.yaml");
        let create = |error: io::ErrorKind| create_after_persist_error(&path, b"new", error.into());
        assert_eq!(create(io::ErrorKind::AlreadyExists).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert!(!path.exists());
        #[cfg(target_vendor = "apple")]
        create_after_persist_error(&path, b"new", io::Error::from_raw_os_error(libc::ENOTSUP)).unwrap();
        #[cfg(not(target_vendor = "apple"))]
        create(io::ErrorKind::Unsupported).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        fs::write(&path, "later save").unwrap();
        assert_eq!(create(io::ErrorKind::PermissionDenied).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"later save");
    }

    #[test]
    fn undo_takes_back_every_kind_of_change_newest_first() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/a.scala"), "a").unwrap();
        fs::write(root.join("scpk.yaml"), "scala: 3.9.0\n").unwrap();
        fs::write(root.join(".gitignore"), "x\n").unwrap();

        let mut w = Writer::default();
        w.create_dir_all(&root.join("modules/app")).unwrap();
        w.rename(&root.join("src"), &root.join("modules/app/src")).unwrap();
        w.write(&root.join("modules/app/scpk.yaml"), "new").unwrap();
        w.remove_file(&root.join("scpk.yaml")).unwrap();
        w.append(&root.join(".gitignore"), b"x\n", b"y\n").unwrap();
        assert!(w.rename(&root.join("nope"), &root.join(".gitignore")).is_err(), "never replaces a path");
        assert_eq!(w.created_files(), [root.join("modules/app/scpk.yaml")]);
        w.undo();

        assert_eq!(fs::read_to_string(root.join("src/a.scala")).unwrap(), "a");
        assert_eq!(fs::read_to_string(root.join("scpk.yaml")).unwrap(), "scala: 3.9.0\n");
        assert_eq!(fs::read_to_string(root.join(".gitignore")).unwrap(), "x\n");
        assert!(!root.join("modules").exists());
    }

    #[test]
    fn a_path_through_a_new_directory_and_back_is_created() {
        let tmp = tempfile::tempdir().unwrap();
        let mut w = Writer::default();
        w.create_dir_all(&tmp.path().join("foo/../bar")).unwrap();
        assert!(tmp.path().join("bar").is_dir() && tmp.path().join("foo").is_dir());
        w.undo();
        assert!(!tmp.path().join("bar").exists() && !tmp.path().join("foo").exists());
    }

    #[test]
    fn checked_replacement_leaves_changes_since_validation_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scpk.yaml");
        let mut writer = Writer::default();
        fs::write(&path, "external save").unwrap();
        assert!(writer.replace_if_unchanged(&path, b"original", "edited").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "external save");
        fs::remove_file(&path).unwrap();
        assert!(writer.replace_if_unchanged(&path, b"original", "edited").is_err());
        assert!(writer.undo_checked().is_empty());
        assert!(!path.exists());
    }

    #[test]
    fn write_or_replace_restores_overwritten_file_on_undo() {
        let tmp = tempfile::tempdir().unwrap();
        let existing = tmp.path().join("scpk.yaml");
        let fresh = tmp.path().join("nested/scpk.yaml");
        fs::write(&existing, "original\n").unwrap();

        let mut w = Writer::default();
        assert!(w.write_or_replace(&existing, "replaced\n").unwrap());
        assert!(!w.write_or_replace(&fresh, "created\n").unwrap());
        assert_eq!(fs::read_to_string(&existing).unwrap(), "replaced\n");
        assert_eq!(fs::read_to_string(&fresh).unwrap(), "created\n");
        assert_eq!(w.created_files(), std::slice::from_ref(&fresh));
        assert_eq!(w.updated_files(), std::slice::from_ref(&existing));

        w.undo();
        assert_eq!(fs::read_to_string(&existing).unwrap(), "original\n");
        assert!(!fresh.exists());
    }

    #[cfg(unix)]
    #[test]
    fn write_or_replace_refuses_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside.txt");
        let link = tmp.path().join("link.txt");
        fs::write(&outside, "secret\n").unwrap();
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        let mut w = Writer::default();
        assert!(w.write_or_replace(&link, "clobbered\n").is_err());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "secret\n");
    }

    #[test]
    fn rollback_reports_every_conflict_and_io_failure_and_continues() {
        let tmp = tempfile::tempdir().unwrap();
        let restored = tmp.path().join("unchanged");
        let created = tmp.path().join("created");
        let dir = tmp.path().join("blocked");
        let mut w = Writer::default();
        fs::write(&restored, b"original").unwrap();
        w.write_or_replace(&restored, "written").unwrap();
        w.write_or_replace(&created, "new").unwrap();
        fs::write(&created, "saved later").unwrap();
        // A regular file replacing a directory is a real cleanup error.
        w.create_dir_all(&dir).unwrap();
        fs::remove_dir(&dir).unwrap();
        fs::write(&dir, "keep me").unwrap();

        let failures = w.undo_checked();
        assert_eq!(failures.len(), 2, "{failures:?}");
        assert!(failures[0].0.contains("blocked"));
        assert!(failures[1].0.contains("created"));
        assert_eq!(fs::read_to_string(&restored).unwrap(), "original");
        assert_eq!(fs::read_to_string(&created).unwrap(), "saved later");
        assert_eq!(fs::read_to_string(dir).unwrap(), "keep me");
    }

    #[test]
    fn rollback_skips_nonempty_directories_and_reports_only_the_changed_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("new");
        let path = dir.join("nested/scpk.yaml");
        let mut w = Writer::default();
        w.write(&path, "new").unwrap();
        fs::write(&path, "later save").unwrap();
        fs::write(dir.join("unrelated"), "keep me").unwrap();

        let failures = w.undo_checked();
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(failures[0].0.contains("scpk.yaml"));
        assert_eq!(fs::read_to_string(path).unwrap(), "later save");
        assert_eq!(fs::read_to_string(dir.join("unrelated")).unwrap(), "keep me");
    }

    #[test]
    fn rollback_respects_read_only_files_on_replace_append_and_restore() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("scpk.yaml");
        fs::write(&path, "original").unwrap();
        let permissions = fs::metadata(&path).unwrap().permissions();
        let mut readonly = permissions.clone();
        readonly.set_readonly(true);
        fs::set_permissions(&path, readonly.clone()).unwrap();
        let mut w = Writer::default();
        assert!(w.write_or_replace(&path, "new").is_err());
        assert!(w.append(&path, b"original", b"extra").is_err());
        assert!(w.undo_checked().is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");

        fs::set_permissions(&path, permissions.clone()).unwrap();
        w.write_or_replace(&path, "written").unwrap();
        fs::set_permissions(&path, readonly).unwrap();
        let failures = w.undo_checked();
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(failures[0].0.contains("scpk.yaml"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "written");
        fs::set_permissions(&path, permissions).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rollback_rejects_a_substituted_symlink_even_when_contents_match() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("scpk.yaml");
        let outside = tmp.path().join("other");
        fs::write(&path, "original").unwrap();
        fs::write(&outside, "written").unwrap();
        let mut w = Writer::default();
        w.write_or_replace(&path, "written").unwrap();
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&outside, &path).unwrap();
        let failures = w.undo_checked();
        assert_eq!(failures.len(), 1);
        assert!(failures[0].0.contains("symbolic link"));
        assert!(path.is_symlink());
        assert_eq!(fs::read_to_string(outside).unwrap(), "written");
    }

    #[cfg(unix)]
    #[test]
    fn rollback_replaces_atomically_and_keeps_permissions_in_both_directions() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("scpk.yaml");
        fs::write(&path, "original").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let original = tmp.path().join("original");
        fs::hard_link(&path, &original).unwrap();
        let mut w = Writer::default();
        w.write_or_replace(&path, "written").unwrap();
        assert_eq!(fs::read_to_string(original).unwrap(), "original");
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o640);
        let written = tmp.path().join("written");
        fs::hard_link(&path, &written).unwrap();
        assert!(w.undo_checked().is_empty());
        assert_eq!(fs::read_to_string(written).unwrap(), "written");
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o640);
    }

    #[test]
    fn ensure_gitignored_preserves_non_utf8_and_rolls_back() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut w = Writer::default();
        ensure_gitignored(root, &mut w).unwrap();
        assert_eq!(fs::read(root.join(".gitignore")).unwrap(), b".scpk/\n");
        w.undo();
        assert!(!root.join(".gitignore").exists());

        let original = b"target\xff";
        fs::write(root.join(".gitignore"), original).unwrap();
        let mut w = Writer::default();
        ensure_gitignored(root, &mut w).unwrap();
        assert_eq!(fs::read(root.join(".gitignore")).unwrap(), b"target\xff\n.scpk/\n");
        w.undo();
        assert_eq!(fs::read(root.join(".gitignore")).unwrap(), original);

        let mut w = Writer::default();
        fs::write(root.join(".gitignore"), "/.scpk/\n").unwrap();
        ensure_gitignored(root, &mut w).unwrap();
        assert!(w.updated_files().is_empty());
    }
}
