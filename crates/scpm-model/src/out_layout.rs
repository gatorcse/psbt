//! Layout of per-workspace and per-variant build outputs under `.scpm/out/`.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::de::DeserializeOwned;

/// Workspace-level helpers for `.scpm/out/`.
pub struct OutLayout;

impl OutLayout {
    pub const SCPM_DIR: &str = ".scpm";
    pub const OUT_DIR: &str = "out";
    pub const LOCK_FILE: &str = ".lock";

    /// `.scpm/out` under `ws_root`.
    pub fn root(ws_root: &Path) -> PathBuf {
        ws_root.join(Self::SCPM_DIR).join(Self::OUT_DIR)
    }

    /// `.scpm/out/.lock` under `ws_root`.
    pub fn lock_file(ws_root: &Path) -> PathBuf {
        Self::root(ws_root).join(Self::LOCK_FILE)
    }

    /// `.scpm/out/<id>` relative to the workspace root.
    pub fn relative_variant_dir(id: &str) -> PathBuf {
        Path::new(Self::SCPM_DIR).join(Self::OUT_DIR).join(id)
    }
}

/// Outcome of [`VariantOut::clean_target`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleanOutcome {
    Done(Vec<String>),
    Cancelled,
}

/// Output directory layout for one variant (`.scpm/out/<variant>/`, or an alternative root such
/// as `.scpm/idea-out/<variant>/`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariantOut {
    dir: PathBuf,
}

impl VariantOut {
    pub const CLASSES_DIR: &str = "classes";
    pub const TEST_CLASSES_DIR: &str = "test-classes";
    pub const ANALYSIS_FILE: &str = "analysis.zip";
    pub const TEST_ANALYSIS_FILE: &str = "test-analysis.zip";
    pub const FINGERPRINT_FILE: &str = "fingerprint";
    pub const TEST_FINGERPRINT_FILE: &str = "test-fingerprint";
    pub const DIAGNOSTICS_FILE: &str = "fingerprint.diagnostics.json";
    pub const TEST_DIAGNOSTICS_FILE: &str = "test-fingerprint.diagnostics.json";
    pub const RESOURCES_MANIFEST_FILE: &str = "resources.manifest";
    pub const TEST_RESOURCES_MANIFEST_FILE: &str = "test-resources.manifest";
    pub const TEST_CLASSES_CACHE_FILE: &str = "test-classes.json";
    pub const TEST_REPORTS_DIR: &str = "test-reports";
    pub const TEST_CLASSES_TMP_PREFIX: &str = ".test-classes.";
    pub const TEST_CLASSES_TMP_SUFFIX: &str = ".tmp";

    /// `.scpm/out/<id>` under `ws_root`.
    pub fn new(ws_root: &Path, id: &str) -> Self {
        Self { dir: OutLayout::root(ws_root).join(id) }
    }

    /// Wraps an existing variant output directory (such as `.scpm/idea-out/<id>` or an entry read
    /// from `.scpm/out`).
    pub fn from_dir(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn classes(&self) -> PathBuf {
        self.dir.join(Self::CLASSES_DIR)
    }

    pub fn test_classes(&self) -> PathBuf {
        self.dir.join(Self::TEST_CLASSES_DIR)
    }

    pub fn classes_for(&self, test: bool) -> PathBuf {
        if test { self.test_classes() } else { self.classes() }
    }

    pub fn analysis(&self) -> PathBuf {
        self.dir.join(Self::ANALYSIS_FILE)
    }

    pub fn test_analysis(&self) -> PathBuf {
        self.dir.join(Self::TEST_ANALYSIS_FILE)
    }

    pub fn analysis_for(&self, test: bool) -> PathBuf {
        if test { self.test_analysis() } else { self.analysis() }
    }

    pub fn fingerprint(&self) -> PathBuf {
        self.dir.join(Self::FINGERPRINT_FILE)
    }

    pub fn test_fingerprint(&self) -> PathBuf {
        self.dir.join(Self::TEST_FINGERPRINT_FILE)
    }

    pub fn fingerprint_for(&self, test: bool) -> PathBuf {
        if test { self.test_fingerprint() } else { self.fingerprint() }
    }

    pub fn diagnostics(&self) -> PathBuf {
        self.dir.join(Self::DIAGNOSTICS_FILE)
    }

    pub fn test_diagnostics(&self) -> PathBuf {
        self.dir.join(Self::TEST_DIAGNOSTICS_FILE)
    }

    pub fn diagnostics_for(&self, test: bool) -> PathBuf {
        if test { self.test_diagnostics() } else { self.diagnostics() }
    }

    pub fn resources_manifest(&self) -> PathBuf {
        self.dir.join(Self::RESOURCES_MANIFEST_FILE)
    }

    pub fn test_resources_manifest(&self) -> PathBuf {
        self.dir.join(Self::TEST_RESOURCES_MANIFEST_FILE)
    }

    pub fn resources_manifest_for(&self, test: bool) -> PathBuf {
        if test { self.test_resources_manifest() } else { self.resources_manifest() }
    }

    pub fn test_classes_cache(&self) -> PathBuf {
        self.dir.join(Self::TEST_CLASSES_CACHE_FILE)
    }

    pub fn test_reports(&self) -> PathBuf {
        self.dir.join(Self::TEST_REPORTS_DIR)
    }

    pub fn is_test_classes_dir(path: &Path) -> bool {
        path.file_name() == Some(OsStr::new(Self::TEST_CLASSES_DIR))
    }

    pub fn is_test_classes_temp(name: &str) -> bool {
        name.starts_with(Self::TEST_CLASSES_TMP_PREFIX) && name.ends_with(Self::TEST_CLASSES_TMP_SUFFIX)
    }

    /// Reads cached compile diagnostics for this variant's main (`test = false`) or test
    /// (`test = true`) target; returns empty if missing or unreadable.
    pub fn read_cached_diagnostics<T: DeserializeOwned>(&self, test: bool) -> Vec<T> {
        fs::read(self.diagnostics_for(test)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    /// Removes all outputs for the main (`test = false`) or test (`test = true`) target, starting
    /// with the fingerprint so an interrupted clean is never mistaken for a valid build.
    pub fn clean_target(&self, test: bool, cancelled: Option<&AtomicBool>) -> CleanOutcome {
        let paths: Vec<PathBuf> = if test {
            vec![
                self.test_fingerprint(),
                self.test_classes_cache(),
                self.test_analysis(),
                self.test_classes(),
                self.test_resources_manifest(),
                self.test_diagnostics(),
                self.test_reports(),
            ]
        } else {
            vec![self.fingerprint(), self.analysis(), self.classes(), self.resources_manifest(), self.diagnostics()]
        };
        let mut failed = Vec::new();
        for p in paths {
            if cancelled.is_some_and(|c| c.load(Ordering::SeqCst)) {
                return CleanOutcome::Cancelled;
            }
            let removed = if p.is_dir() { fs::remove_dir_all(&p) } else { fs::remove_file(&p) };
            if let Err(e) = removed
                && e.kind() != io::ErrorKind::NotFound
            {
                failed.push(format!("{}: {e}", p.display()));
            }
        }
        CleanOutcome::Done(failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_target_removes_only_requested_scope_and_respects_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let out = VariantOut::new(dir.path(), "app@jvm-3");
        fs::create_dir_all(out.classes()).unwrap();
        fs::write(out.classes().join("A.class"), b"a").unwrap();
        fs::write(out.fingerprint(), "fp").unwrap();
        fs::create_dir_all(out.test_classes()).unwrap();
        fs::write(out.test_classes().join("T.class"), b"t").unwrap();
        fs::write(out.test_fingerprint(), "tfp").unwrap();
        fs::write(out.test_classes_cache(), "{}").unwrap();
        fs::create_dir_all(out.test_reports()).unwrap();
        fs::write(out.test_reports().join("junit.xml"), "<xml/>").unwrap();

        let cancelled = AtomicBool::new(true);
        assert_eq!(out.clean_target(true, Some(&cancelled)), CleanOutcome::Cancelled);
        assert!(out.test_fingerprint().exists());

        assert_eq!(out.clean_target(true, None), CleanOutcome::Done(Vec::new()));
        assert!(!out.test_classes().exists());
        assert!(!out.test_fingerprint().exists());
        assert!(!out.test_classes_cache().exists());
        assert!(!out.test_reports().exists());
        assert!(out.classes().exists(), "cleaning test target leaves main classes untouched");
        assert!(out.fingerprint().exists());

        assert_eq!(out.clean_target(false, None), CleanOutcome::Done(Vec::new()));
        assert!(!out.classes().exists());
        assert!(!out.fingerprint().exists());
    }

    #[test]
    fn read_cached_diagnostics_handles_missing_and_valid_json() {
        let dir = tempfile::tempdir().unwrap();
        let out = VariantOut::new(dir.path(), "app@jvm-3");
        let empty: Vec<serde_json::Value> = out.read_cached_diagnostics(false);
        assert!(empty.is_empty());

        fs::create_dir_all(out.dir()).unwrap();
        fs::write(out.test_diagnostics(), r#"[{"severity":"warning","message":"hi"}]"#).unwrap();
        let diags: Vec<serde_json::Value> = out.read_cached_diagnostics(true);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0]["message"], "hi");
    }
}
