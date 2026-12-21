//! Layout of per-workspace and per-variant build outputs under `.scpk/out/`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Workspace-level helpers for `.scpk/out/`.
pub struct OutLayout;

impl OutLayout {
    pub const SCPK_DIR: &str = ".scpk";
    pub const OUT_DIR: &str = "out";
    pub const LOCK_FILE: &str = ".lock";

    /// `.scpk/out` under `ws_root`.
    pub fn root(ws_root: &Path) -> PathBuf {
        ws_root.join(Self::SCPK_DIR).join(Self::OUT_DIR)
    }

    /// `.scpk/out/.lock` under `ws_root`.
    pub fn lock_file(ws_root: &Path) -> PathBuf {
        Self::root(ws_root).join(Self::LOCK_FILE)
    }

    /// `.scpk/out/<id>` relative to the workspace root.
    pub fn relative_variant_dir(id: &str) -> PathBuf {
        Path::new(Self::SCPK_DIR).join(Self::OUT_DIR).join(id)
    }
}

/// Output directory layout for one variant (`.scpk/out/<variant>/`, or an alternative root such
/// as `.scpk/idea-out/<variant>/`).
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

    /// `.scpk/out/<id>` under `ws_root`.
    pub fn new(ws_root: &Path, id: &str) -> Self {
        Self { dir: OutLayout::root(ws_root).join(id) }
    }

    /// Wraps an existing variant output directory (such as `.scpk/idea-out/<id>` or an entry read
    /// from `.scpk/out`).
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
}
