use std::fs;
use std::sync::atomic::AtomicBool;

use scpk_api::ErrorKind;
use scpk_api::build::{BuildServer, CancelToken, Execution};
use scpk_api::launch::{Program, Request, prepare};

#[test]
fn cancelled_shared_launch_never_installs_or_publishes_a_run() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("scpk.yaml"), "name: app\nscala: none\n").unwrap();
    let server = BuildServer::new(false);
    let cancel = CancelToken::new();
    let cancelled = AtomicBool::new(true);
    let execution = Execution::shared(&server, &cancelled, &cancel);
    let error = prepare(root, &[], Program::Main { class: None }, Request::default(), execution).err().unwrap();
    assert!(error.error.message.contains("cancelled"), "{error:?}");
    assert!(!root.join("scpk-lock.yaml").exists());
    assert!(!root.join(".scpk/runs").exists());
    server.shutdown();
}

#[test]
fn selection_and_repl_errors_precede_install_even_in_frozen_mode() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("scpk-workspace.yaml"), "modules: ['modules/*']\n").unwrap();
    for name in ["app", "lib"] {
        let path = root.join("modules").join(name);
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("scpk.yaml"), format!("name: {name}\nscala: none\n")).unwrap();
    }
    for (program, target, filters, expected) in [
        (Program::Main { class: None }, None, vec![], "name the one to run"),
        (Program::Main { class: None }, Some("app"), vec!["lib".into()], "excluded by --filter"),
        (Program::Console { tests: true }, Some("app"), vec!["lib".into()], "excluded by --filter"),
        (Program::Console { tests: false }, Some("app"), vec![], "has no Scala REPL"),
    ] {
        let request = Request { target: target.map(str::to_owned), frozen: true, ..Request::default() };
        let failure = prepare(root, &filters, program, request, Execution::default()).err().unwrap();
        assert_eq!(failure.error.kind, ErrorKind::Usage, "{failure:?}");
        assert!(failure.error.message.contains(expected), "{failure:?}");
    }
    assert!(!root.join(".scpk").exists());
}
