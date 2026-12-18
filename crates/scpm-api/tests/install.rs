use std::fs;

use scpm_api::{BuildPlan, BuildRequest, InstallError, InstallRequest, InstallSystems, install};

#[test]
fn selection_and_cancellation_precede_install_side_effects() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("scpm.yaml"), "name: app\nscala: none\nide: {metals: true}\n").unwrap();
    let request = BuildRequest::Compile { tests: false, frozen: false };
    let bad = BuildPlan::select(root, &["absent".into()], request).unwrap_err();
    assert!(matches!(bad.error, InstallError::Usage(_)), "{bad}");
    let plan = BuildPlan::select(root, &["app".into()], request).unwrap();
    assert!(plan.selected().contains("app@jvm"));
    let cancelled = std::sync::atomic::AtomicBool::new(true);
    let error = plan.prepare(Some(&cancelled)).unwrap_err();
    assert!(error.to_string().contains("cancelled"), "{error}");
    assert!(!root.join(".scpm").exists());
    assert!(!root.join("scpm-lock.yaml").exists());
    assert!(!root.join(".metals").exists());
}

#[test]
fn invalid_requests_keep_error_kinds_and_have_no_install_side_effects() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let manifest = root.join("scpm.yaml");
    fs::write(&manifest, "name: app\nscala: none\ntoolchain: {jdk: invalid}\n").unwrap();
    let error = install(root, InstallRequest::default()).unwrap_err();
    assert!(matches!(error, InstallError::Config(_)), "{error}");
    assert!(error.to_string().contains("toolchain.jdk"));

    fs::write(&manifest, "name: app\nscala: none\n").unwrap();
    let request = InstallRequest {
        systems: InstallSystems::Also(vec!["linux-x86_64".into(), "invalid".into()]),
        verify: true,
        ..Default::default()
    };
    let error = install(root, request).unwrap_err();
    assert!(matches!(error, InstallError::Usage(_)), "{error}");
    assert!(error.to_string().contains("unknown system `invalid`"));
    assert!(!root.join("scpm-lock.yaml").exists());
    assert!(!root.join(".scpm").join("install.lock").exists());
}
