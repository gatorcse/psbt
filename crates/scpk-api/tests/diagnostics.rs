use std::fs;

use scpk_api::{DiagnosticsRequest, diagnostics};
use scpk_model::out_layout::VariantOut;
use serde_json::json;

#[test]
fn diagnostics_rank_full_messages_and_recheck_membership_on_each_call() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let manifest = root.join("scpk.yaml");
    fs::write(&manifest, "name: app\nscala: none\n").unwrap();
    let query = || diagnostics(root, DiagnosticsRequest { file: Some("src/A.java") }).unwrap().diagnostics;
    assert!(query().is_empty());
    assert!(!root.join(".scpk").exists());

    let out = VariantOut::new(root, "app@jvm");
    fs::create_dir_all(out.dir()).unwrap();
    let error = |line: u64, col: u64, code: &str, message: &str| {
        let position = json!({"line": line, "col": col});
        json!({
            "file": "app/src/A.java", "task": "app@jvm#compile", "severity": "error",
            "code": code, "message": message, "range": {"start": position, "end": position}
        })
    };
    let prefix = "x".repeat(1600);
    let records = [
        error(10, 1, "A", "later line"),
        error(2, 2, "A", "later column"),
        error(2, 1, "B", "later code"),
        error(2, 1, "A", &format!("{prefix}b")),
        error(2, 1, "A", &format!("{prefix}a")),
    ];
    fs::write(out.diagnostics(), serde_json::to_vec(&records).unwrap()).unwrap();
    let messages: Vec<_> = query().into_iter().map(|d| d.message).collect();
    assert_eq!(
        messages,
        [format!("{prefix}a"), format!("{prefix}b"), "later code".into(), "later column".into(), "later line".into()]
    );

    fs::write(&manifest, "name: renamed\nscala: none\n").unwrap();
    assert!(query().is_empty());
    assert!(out.diagnostics().exists());
}
