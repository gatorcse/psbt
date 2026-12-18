//! Exercise the public operations without a terminal, server, JDK or network.

use std::fs;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use scpm_api::deps::{
    self, AddOptions, ConvertOptions, ExtractTestkitOptions, RemoveOptions, TestkitRequest, UpdateOptions,
};
use scpm_api::{CommandError, ErrorKind};

#[test]
fn direct_edits_respect_previews_cancellation_and_install_policy() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let manifest = root.join("scpm.yaml");
    fs::write(&manifest, "name: app\nscala: none\nide: {metals: true}\n").unwrap();

    let added = deps::add(
        root,
        &AddOptions { dependencies: vec!["org.fix:lib:1.0".into()], no_install: true, ..Default::default() },
    )
    .unwrap();
    assert_eq!(added.changes[0].location.module.as_deref(), Some("app"));
    assert!(added.install.is_none());
    let before = fs::read(&manifest).unwrap();
    let mut request =
        UpdateOptions { dependencies: vec!["org.fix:lib@2.0".into()], dry_run: true, ..Default::default() };
    let preview = deps::update(root, &request).unwrap();
    assert_eq!(preview.changes[0].from, "1.0");
    assert_eq!(preview.changes[0].to, "2.0");
    assert_eq!(fs::read(&manifest).unwrap(), before);

    request.dry_run = false;
    request.no_install = true;
    request.cancel = Some(Arc::new(AtomicBool::new(true)));
    assert!(deps::update(root, &request).unwrap_err().to_string().contains("cancelled"));
    assert_eq!(fs::read(&manifest).unwrap(), before);

    request.cancel = None;
    let report = deps::update(root, &request).unwrap();
    assert_eq!(serde_json::to_value(report.changes).unwrap(), serde_json::to_value(preview.changes).unwrap());
    assert!(fs::read_to_string(&manifest).unwrap().contains("2.0"));
    let removed = deps::remove(
        root,
        &RemoveOptions { dependencies: vec!["org.fix:lib".into()], no_install: true, ..Default::default() },
    )
    .unwrap();
    assert_eq!(removed.changes.len(), 1);
    assert!(!fs::read_to_string(manifest).unwrap().contains("org.fix:lib"));
    assert!(!root.join("scpm-lock.yaml").exists());
    assert!(!root.join(".metals").exists());
}

#[test]
fn testkit_preview_and_commit_use_the_same_moves() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let helper = root.join("core/src/test/scala/Helper.scala");
    fs::create_dir_all(helper.parent().unwrap()).unwrap();
    fs::write(root.join("scpm-workspace.yaml"), "modules: [core]\n").unwrap();
    fs::write(root.join("core/scpm.yaml"), "scala: 3.9.0\n").unwrap();
    fs::write(&helper, "object Helper\n").unwrap();
    let mut request = TestkitRequest {
        extraction: ExtractTestkitOptions { module: "core".into(), all: true, dry_run: true, ..Default::default() },
        no_install: false,
    };
    let preview = serde_json::to_value(deps::convert_testkit(root, &request).unwrap()).unwrap();
    assert_eq!(preview["dryRun"], true);
    assert!(preview.get("install").is_none());
    assert!(helper.is_file());
    assert!(!root.join("core-testkit").exists());
    assert!(!root.join(".scpm").exists());

    request.extraction.dry_run = false;
    request.no_install = true;
    let report = deps::convert_testkit(root, &request).unwrap();
    assert!(report.install.is_none());
    assert_eq!(preview["filesMoved"], serde_json::to_value(&report.extraction.files_moved).unwrap());
    assert!(!helper.exists());
    assert!(root.join(&report.extraction.files_moved[0].to).is_file());
    assert!(!root.join("scpm-lock.yaml").exists());
}

#[test]
fn workspace_conversion_returns_diagnostic_context_to_rust_clients() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("scpm.yaml"), "name: app\nplatforms: [jmv]\n").unwrap();
    let error: CommandError = deps::convert_workspace(dir.path(), &ConvertOptions::default()).unwrap_err().into();
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.starts_with("the project does not load, so nothing was changed\nscpm.yaml:"));
    assert!(error.diagnostics.is_some());
}

#[cfg(unix)]
#[test]
fn testkit_no_install_preserves_module_discovery_warnings() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let helper = root.join("modules/core/src/test/java/Helper.java");
    fs::create_dir_all(helper.parent().unwrap()).unwrap();
    fs::write(root.join("scpm-workspace.yaml"), "modules: ['modules/*']\n").unwrap();
    fs::write(root.join("modules/core/scpm.yaml"), "scala: none\n").unwrap();
    fs::write(&helper, "class Helper {}\n").unwrap();
    // A target component longer than NAME_MAX triggers a discovery warning
    // without requiring special user permissions.
    std::os::unix::fs::symlink("x".repeat(300), root.join("modules/unreadable")).unwrap();
    let request = TestkitRequest {
        extraction: ExtractTestkitOptions { module: "core".into(), all: true, ..Default::default() },
        no_install: true,
    };
    let result = deps::convert_testkit(root, &request).unwrap();
    let warnings = result.extraction.warnings;
    assert_eq!(warnings.iter().filter(|w| w.contains("modules/unreadable")).count(), 1, "{warnings:?}");
}
