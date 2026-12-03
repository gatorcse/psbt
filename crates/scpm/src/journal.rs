//! File changes that can be taken back: `scpm init` and `scpm convert` record everything they
//! do, and undo it (newest first) when the result doesn't load.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// A file operation that failed, as a message naming the path.
#[derive(Debug)]
pub struct WriteError(pub String);

fn io_error(what: &str, path: &Path, e: io::Error) -> WriteError {
    WriteError(format!("cannot {what} {}: {e}", path.display()))
}

enum Op {
    /// A directory or file this writer created.
    Created(PathBuf),
    /// A file appended to, with its previous content.
    Appended(PathBuf, Vec<u8>),
    /// An existing file whose content was replaced, with its previous content and (if write
    /// succeeded) the bytes written so rollback can avoid clobbering concurrent external edits.
    Replaced {
        path: PathBuf,
        original: Vec<u8>,
        expected_on_undo: Option<Vec<u8>>,
    },
    /// A snapshot of a file (or its absence) taken before an external operation (such as
    /// `scpm install` writing `scpm-lock.yaml`), restored on [`Writer::undo`].
    Snapshot {
        path: PathBuf,
        original: Option<Vec<u8>>,
    },
    Renamed {
        from: PathBuf,
        to: PathBuf,
    },
    /// A file removed, with its content.
    Removed(PathBuf, Vec<u8>),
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
                Ok(()) => self.ops.push(Op::Created(d)),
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
        // `create_new`: a file that appeared since the caller's check is not overwritten either.
        let mut f =
            fs::OpenOptions::new().write(true).create_new(true).open(path).map_err(|e| io_error("write", path, e))?;
        self.ops.push(Op::Created(path.to_path_buf()));
        io::Write::write_all(&mut f, content.as_bytes()).map_err(|e| io_error("write", path, e))
    }

    pub fn append(&mut self, path: &Path, original: &[u8], extra: &[u8]) -> Result<(), WriteError> {
        // Recorded first: a write that fails part way still gets the original back on undo.
        self.ops.push(Op::Appended(path.to_path_buf(), original.to_vec()));
        fs::write(path, [original, extra].concat()).map_err(|e| io_error("write", path, e))
    }

    /// Replaces an existing file's content, recording its original bytes so [`Self::undo`]
    /// restores them cleanly.
    pub fn replace(&mut self, path: &Path, content: &str) -> Result<(), WriteError> {
        let original = fs::read(path).map_err(|e| io_error("read", path, e))?;
        self.replace_checked(path, &original, content)
    }

    /// Replaces an existing file's content only if its current bytes match `expected_original`,
    /// failing instead of clobbering concurrent edits. On [`Self::undo`], the original bytes are
    /// restored only if the file still holds what this write wrote (or if the write failed
    /// mid-way).
    ///
    /// Callers editing workspace manifests must hold the workspace manifest edit lock
    /// (`.scpm/manifest.lock`) across read, compare-and-write, and any rollback so concurrent
    /// `scpm` processes are serialized. External editors operating outside `scpm`'s lock can
    /// still race between the read check and the write/restore; this check is a best-effort
    /// safeguard against clobbering external edits, not an OS-level atomic transaction against
    /// unlocked external writers.
    pub fn replace_checked(&mut self, path: &Path, expected_original: &[u8], content: &str) -> Result<(), WriteError> {
        let current = fs::read(path).map_err(|e| io_error("read", path, e))?;
        if current != expected_original {
            return Err(WriteError(format!(
                "{} was modified concurrently before changes could be written; re-run the command",
                path.display()
            )));
        }
        let idx = self.ops.len();
        self.ops.push(Op::Replaced { path: path.to_path_buf(), original: current, expected_on_undo: None });
        fs::write(path, content).map_err(|e| io_error("write", path, e))?;
        if let Op::Replaced { expected_on_undo, .. } = &mut self.ops[idx] {
            *expected_on_undo = Some(content.as_bytes().to_vec());
        }
        Ok(())
    }

    /// Records the current state of `path` (its bytes, or its absence) so [`Self::undo`] restores
    /// it if a subsequent operation (such as `scpm install` writing `scpm-lock.yaml`) modifies or
    /// creates it and then fails.
    pub fn snapshot_file(&mut self, path: &Path) -> Result<(), WriteError> {
        let original = match fs::read(path) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(io_error("read", path, e)),
        };
        self.ops.push(Op::Snapshot { path: path.to_path_buf(), original });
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
                Op::Created(p) if p.is_file() => Some(p.clone()),
                _ => None,
            })
            .collect()
    }

    /// The files appended to.
    pub fn appended(&self) -> Vec<PathBuf> {
        self.ops
            .iter()
            .filter_map(|op| match op {
                Op::Appended(p, _) => Some(p.clone()),
                _ => None,
            })
            .collect()
    }

    /// Takes back everything, newest first, returning any restore errors encountered (with their
    /// affected paths) so callers can surface partial rollback failures.
    ///
    /// A created directory that is no longer empty is left in place without error. For manifest
    /// edits, callers should invoke `undo()` while still holding `.scpm/manifest.lock`; external
    /// editors operating outside `scpm`'s lock can still race between the read check and restore.
    pub fn undo(&mut self) -> Vec<WriteError> {
        let mut errors = Vec::new();
        for op in self.ops.drain(..).rev() {
            match op {
                Op::Created(path) if path.is_dir() => {
                    let _ = fs::remove_dir(&path);
                }
                Op::Created(path) => {
                    if let Err(e) = fs::remove_file(&path)
                        && e.kind() != io::ErrorKind::NotFound
                    {
                        errors.push(io_error("remove", &path, e));
                    }
                }
                Op::Appended(path, original) | Op::Removed(path, original) => {
                    if let Err(e) = fs::write(&path, original) {
                        errors.push(io_error("restore", &path, e));
                    }
                }
                Op::Replaced { path, original, expected_on_undo } => {
                    let safe_to_restore = match expected_on_undo {
                        Some(written) => match fs::read(&path) {
                            Ok(current) if current == written => true,
                            Ok(current) if current == original => false,
                            Ok(_) => {
                                errors.push(io_error(
                                    "restore",
                                    &path,
                                    io::Error::other("modified concurrently; leaving file unchanged"),
                                ));
                                false
                            }
                            Err(e) => {
                                errors.push(io_error("read", &path, e));
                                false
                            }
                        },
                        None => true,
                    };
                    if safe_to_restore && let Err(e) = fs::write(&path, original) {
                        errors.push(io_error("restore", &path, e));
                    }
                }
                Op::Snapshot { path, original } => match original {
                    Some(bytes) => {
                        if fs::read(&path).ok().as_deref() != Some(bytes.as_slice())
                            && let Err(e) = fs::write(&path, bytes)
                        {
                            errors.push(io_error("restore", &path, e));
                        }
                    }
                    None => {
                        if let Err(e) = fs::remove_file(&path)
                            && e.kind() != io::ErrorKind::NotFound
                        {
                            errors.push(io_error("remove", &path, e));
                        }
                    }
                },
                Op::Renamed { from, to } => {
                    if let Err(e) = fs::rename(&to, &from) {
                        errors.push(io_error("restore", &from, e));
                    }
                }
            }
        }
        errors
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undo_takes_back_every_kind_of_change_newest_first() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir(root.join("src")).unwrap();
        fs::write(root.join("src/a.scala"), "a").unwrap();
        fs::write(root.join("scpm.yaml"), "scala: 3.9.0\n").unwrap();
        fs::write(root.join(".gitignore"), "x\n").unwrap();

        let mut w = Writer::default();
        w.create_dir_all(&root.join("modules/app")).unwrap();
        w.rename(&root.join("src"), &root.join("modules/app/src")).unwrap();
        w.write(&root.join("modules/app/scpm.yaml"), "new").unwrap();
        w.remove_file(&root.join("scpm.yaml")).unwrap();
        w.append(&root.join(".gitignore"), b"x\n", b"y\n").unwrap();
        assert!(w.rename(&root.join("nope"), &root.join(".gitignore")).is_err(), "never replaces a path");
        assert_eq!(w.created_files(), [root.join("modules/app/scpm.yaml")]);
        w.undo();

        assert_eq!(fs::read_to_string(root.join("src/a.scala")).unwrap(), "a");
        assert_eq!(fs::read_to_string(root.join("scpm.yaml")).unwrap(), "scala: 3.9.0\n");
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
    fn replace_checked_detects_concurrent_edit_and_undo_protects_external_edit() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("scpm.yaml");
        fs::write(&p, "v1\n").unwrap();

        let mut w = Writer::default();
        // Concurrent change between read and write is rejected.
        fs::write(&p, "v1-other\n").unwrap();
        assert!(w.replace_checked(&p, b"v1\n", "v2\n").is_err());
        assert_eq!(fs::read_to_string(&p).unwrap(), "v1-other\n");

        // Matching original succeeds; if externally modified afterwards, undo won't clobber it.
        w.replace_checked(&p, b"v1-other\n", "v2\n").unwrap();
        fs::write(&p, "v3-external\n").unwrap();
        w.undo();
        assert_eq!(fs::read_to_string(&p).unwrap(), "v3-external\n");
    }

    #[test]
    fn snapshot_file_restores_previous_or_removes_new_file_on_undo() {
        let tmp = tempfile::tempdir().unwrap();
        let existing = tmp.path().join("scpm-lock.yaml");
        let created = tmp.path().join("new-lock.yaml");
        fs::write(&existing, "old-lock\n").unwrap();

        let mut w = Writer::default();
        w.snapshot_file(&existing).unwrap();
        w.snapshot_file(&created).unwrap();
        fs::write(&existing, "new-lock\n").unwrap();
        fs::write(&created, "created-lock\n").unwrap();

        let errs = w.undo();
        assert!(errs.is_empty(), "{errs:?}");
        assert_eq!(fs::read_to_string(&existing).unwrap(), "old-lock\n");
        assert!(!created.exists());
    }

    #[test]
    fn undo_returns_restore_errors_with_affected_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("scpm.yaml");
        fs::write(&p, "v1\n").unwrap();

        let mut w = Writer::default();
        w.replace_checked(&p, b"v1\n", "v2\n").unwrap();
        // Replace the file with a directory so undo's read/restore fails.
        fs::remove_file(&p).unwrap();
        fs::create_dir(&p).unwrap();

        let errs = w.undo();
        assert_eq!(errs.len(), 1, "{errs:?}");
        assert!(errs[0].0.contains("scpm.yaml"), "{errs:?}");
    }
}
