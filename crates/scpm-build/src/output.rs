//! Cached compiler diagnostics and cleanup of per-target build output.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use scpm_model::out_layout::VariantOut;
use scpm_model::workspace::Variant;

use crate::report::Diagnostic;

/// A failed compilation can publish diagnostics without a successful fingerprint.
/// Missing or unreadable caches (including malformed JSON) contribute no diagnostics.
pub fn read_cached_diagnostics(out: &VariantOut, test: bool) -> Vec<Diagnostic> {
    fs::read(out.diagnostics_for(test)).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

/// Read both scopes without waiting for the next compile to clean up orphaned test output.
pub fn variant_diagnostics(root: &Path, variant: &Variant) -> Vec<Diagnostic> {
    let out = VariantOut::new(root, &variant.id);
    let mut diagnostics = read_cached_diagnostics(&out, false);
    let tests = read_cached_diagnostics(&out, true);
    // Scan only when there are test diagnostics to show. An unreadable source
    // directory is not evidence that the last test disappeared.
    if tests.is_empty()
        || crate::compile::source_files(root, &variant.all_test_sources()).is_ok_and(|files| files.is_empty())
    {
        return diagnostics;
    }
    diagnostics.extend(tests);
    diagnostics
}

/// Files invalidated when a target is cleaned or loses its last source.
/// Invalidate the fingerprint first so an interrupted cleanup cannot look up to date.
pub(crate) fn compiled_files(out: &VariantOut, test: bool) -> impl Iterator<Item = PathBuf> {
    [out.fingerprint_for(test), out.analysis_for(test), out.resources_manifest_for(test), out.diagnostics_for(test)]
        .into_iter()
        .chain(test.then(|| out.test_classes_cache()))
}

/// Outcome of [`clean_target`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleanOutcome {
    Done(Vec<String>),
    Cancelled(Vec<String>),
}

/// Remove a target's outputs, including reports, under the caller's workspace lock.
/// Continue after individual failures so the client can report every affected path.
pub fn clean_target(out: &VariantOut, test: bool, cancelled: Option<&AtomicBool>) -> CleanOutcome {
    remove_outputs(target_outputs(out, test), cancelled)
}

fn target_outputs(out: &VariantOut, test: bool) -> impl Iterator<Item = PathBuf> {
    compiled_files(out, test).chain([out.classes_for(test)]).chain(test.then(|| out.test_reports()))
}

/// Clean exactly the requested scope, including the matching generator stamps.
pub fn clean_variant(root: &Path, v: &Variant, test: bool, cancelled: &AtomicBool) -> CleanOutcome {
    let out = VariantOut::new(root, &v.id);
    let generated = v.generators.iter().filter(|g| g.is_test() == test).flat_map(|g| {
        let id = crate::generators::GenKey::for_variant(v, g).stamp_id();
        [root.join(&g.output_dir), root.join(".scpm/gen/.stamps").join(format!("{id}.json"))]
    });
    let paths = target_outputs(&out, test).chain(generated);
    remove_outputs(paths, Some(cancelled))
}

fn remove_outputs(paths: impl Iterator<Item = PathBuf>, cancelled: Option<&AtomicBool>) -> CleanOutcome {
    let mut failed = Vec::new();
    for p in paths {
        if cancelled.is_some_and(|c| c.load(Ordering::SeqCst)) {
            return CleanOutcome::Cancelled(failed);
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
        assert_eq!(clean_target(&out, true, Some(&cancelled)), CleanOutcome::Cancelled(Vec::new()));
        assert!(out.test_fingerprint().exists());

        assert_eq!(clean_target(&out, true, None), CleanOutcome::Done(Vec::new()));
        assert!(!out.test_classes().exists());
        assert!(!out.test_fingerprint().exists());
        assert!(!out.test_classes_cache().exists());
        assert!(!out.test_reports().exists());
        assert!(out.classes().exists(), "cleaning test target leaves main classes untouched");
        assert!(out.fingerprint().exists());

        assert_eq!(clean_target(&out, false, None), CleanOutcome::Done(Vec::new()));
        assert!(!out.classes().exists());
        assert!(!out.fingerprint().exists());
    }

    #[test]
    fn read_cached_diagnostics_handles_missing_and_valid_json() {
        let dir = tempfile::tempdir().unwrap();
        let out = VariantOut::new(dir.path(), "app@jvm-3");
        let empty = read_cached_diagnostics(&out, false);
        assert!(empty.is_empty());

        fs::create_dir_all(out.dir()).unwrap();
        fs::write(out.test_diagnostics(), "incomplete").unwrap();
        assert!(read_cached_diagnostics(&out, true).is_empty());
        fs::write(out.test_diagnostics(), r#"[{"severity":"warning","message":"hi"}]"#).unwrap();
        let diags = read_cached_diagnostics(&out, true);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].message, "hi");
    }
}
