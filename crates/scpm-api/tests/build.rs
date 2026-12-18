use std::fs;
use std::sync::atomic::AtomicBool;

use scpm_api::ErrorKind;
use scpm_api::build::{self, BuildServer, CancelToken, Execution, Operation, TestRequest};

#[test]
fn ci_owns_one_log_and_removes_selected_reports_even_on_setup_failure() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("scpm.yaml"), "name: app\nscala: none\ntoolchain: {jdk: '99'}\n").unwrap();
    let reports = root.join(".scpm/out/app@jvm/test-reports");
    fs::create_dir_all(&reports).unwrap();
    fs::write(reports.join("junit.xml"), "stale").unwrap();
    let result = build::execute(root, &[], Operation::Ci { timeout_seconds: 0 }, Execution::default()).unwrap();
    assert!(result.install.is_none());
    assert_eq!(result.outcome.result.as_ref().unwrap_err().kind, ErrorKind::Command);
    assert!(!result.outcome.ok());
    assert!(!reports.exists());
    let summary = result.outcome.summary();
    assert_eq!(summary["command"], "ci");
    assert_eq!(summary["ok"], false);
    let log = fs::read_to_string(root.join(".scpm/runs/latest.ndjson")).unwrap();
    assert_eq!(log.matches("run.start").count(), 1);
    assert_eq!(log.matches("run.end").count(), 1);
}

#[test]
fn cancelled_shared_test_does_not_publish_a_run_or_remove_reports() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("scpm.yaml"), "name: app\nscala: none\n").unwrap();
    let reports = root.join(".scpm/out/app@jvm/test-reports");
    fs::create_dir_all(&reports).unwrap();
    fs::write(reports.join("junit.xml"), "keep").unwrap();
    let server = BuildServer::new(false);
    let cancel = CancelToken::new();
    let cancelled = AtomicBool::new(true);
    let execution = Execution::shared(&server, &cancelled, &cancel);
    let error = build::execute(root, &[], Operation::Test(TestRequest::default()), execution).err().unwrap();
    assert!(error.error.message.contains("cancelled"), "{error:?}");
    assert!(!root.join("scpm-lock.yaml").exists());
    assert!(!root.join(".scpm/runs").exists());
    assert_eq!(fs::read_to_string(reports.join("junit.xml")).unwrap(), "keep");
    server.shutdown();
}

#[test]
fn invalid_suite_parallelism_precedes_workspace_access_in_test_and_preview() {
    let dir = tempfile::tempdir().unwrap();
    for value in [0, i32::MAX as u64 + 1] {
        let request = || TestRequest { suite_parallelism: Some(value), ..Default::default() };
        let test = build::execute(dir.path(), &[], Operation::Test(request()), Execution::default()).err().unwrap();
        let preview = build::preview_test(dir.path(), &[], request(), Execution::default()).err().unwrap();
        assert_eq!(test.error.kind, ErrorKind::Usage);
        assert!(test.error.message.contains("suiteParallelism"));
        assert_eq!(test.error, preview.error);
    }
}

#[cfg(unix)]
#[test]
fn quiet_ci_retains_discovery_warnings_on_preparation_failure() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("modules/core")).unwrap();
    fs::write(root.join("scpm-workspace.yaml"), "modules: ['modules/*']\ntoolchain: {jdk: '99'}\n").unwrap();
    fs::write(root.join("modules/core/scpm.yaml"), "scala: none\n").unwrap();
    // A component longer than NAME_MAX triggers a warning even for privileged users.
    std::os::unix::fs::symlink("x".repeat(300), root.join("modules/unreadable")).unwrap();
    let report = build::execute(root, &[], Operation::Ci { timeout_seconds: 0 }, Execution::default()).unwrap();
    assert!(report.install.is_none());
    assert_eq!(report.warnings().iter().filter(|w| w.contains("modules/unreadable")).count(), 1);
}
