//! Ownership transfer must preserve declaration attributes and excluded consumers.
use std::fs;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use scpk_api::deps::{self, EjectOptions};
use serde_json::{Value, json};

use super::{Mcp, Repo, Server, call, run, scpk_cmd, scpk_process};
use crate::support::error_message;

#[test]
fn eject_preview_and_commit_preserve_declaration_bytes_and_report_warnings() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = ws.path();
    let file = root.join("scpk.yaml");
    let original = "name: app\r\nscala: none\r\ncatalog: {g:a: 1.10.0}\r\ncatalogs: {stable: {g:b: 2.0.0}}\r\ndependencies: {  g:a: {version:  catalog,  exclude: [g:x], transitive: false}, g:b: catalog:stable } # keep";
    fs::write(&file, original).unwrap();
    let mut request = EjectOptions {
        dependencies: vec!["g:a@1.9.0".into(), "g:b@2.0.0".into()],
        dry_run: true,
        ..Default::default()
    };
    let preview = serde_json::to_value(deps::eject(root, &request).unwrap()).unwrap();
    assert_eq!(preview["changes"][0]["catalog"], "default");
    assert_eq!(preview["changes"][0]["variants"], json!(["app@jvm"]));
    assert_eq!(preview["changes"][1]["catalog"], "stable");
    let warnings = preview["warnings"].as_array().unwrap();
    assert_eq!(warnings.iter().filter(|w| w.to_string().contains("downgrad")).count(), 1);
    assert_eq!(warnings.iter().filter(|w| w.to_string().contains("stop tracking")).count(), 2);
    assert_eq!(run(root, cache.path(), &["eject", "g:a@1.9.0", "g:b@2.0.0", "--dry-run"]), preview);
    let mut mcp = Mcp::spawn(scpk_process(root, cache.path()));
    let mut args = json!({"dependencies":request.dependencies, "dryRun":true});
    assert_eq!(call(&mut mcp, 1, "eject", args.clone())["structuredContent"], preview);
    request.dry_run = false;
    request.cancel = Some(Arc::new(AtomicBool::new(true)));
    assert!(deps::eject(root, &request).unwrap_err().to_string().contains("cancelled"));
    assert_eq!(fs::read_to_string(&file).unwrap(), original);
    args["dryRun"] = json!(false);
    args["noInstall"] = json!(true);
    let applied = call(&mut mcp, 2, "eject", args);
    assert_eq!(applied["structuredContent"]["changes"], preview["changes"], "{applied}");
    assert!(mcp.finish().success());
    let expected =
        original.replace("version:  catalog", "version:  1.9.0").replace("g:b: catalog:stable", "g:b: 2.0.0");
    assert_eq!(fs::read_to_string(&file).unwrap(), expected);
    let local = run(root, cache.path(), &["eject", "g:a@9.0.0"]);
    assert_eq!(local["changes"], json!([]));
    assert_eq!(fs::read_to_string(file).unwrap(), expected);
    assert!(!root.join("scpk-lock.yaml").exists());
}

#[test]
fn eject_respects_scope_and_only_changes_winning_selected_variants() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = ws.path();
    let file = root.join("scpk.yaml");
    let original = "name: app\nscala: [3.9.0, 2.13.18]\ncatalog: {g:a: 1.0.0}\ndependencies: {g:a: catalog}\ntestDependencies: {g:a: catalog}\nvariants:\n  '3':\n    dependencies:\n      g:a: catalog # pin this";
    fs::write(&file, original).unwrap();
    for (args, reason) in [
        (vec!["g:a"], "multiple scopes"),
        (vec!["g:a", "--test", "-F", "app@3"], "excluded variant"),
        (vec!["g:a@latest.release"], "range"),
        (vec!["g:a@catalog"], "exact version"),
        (vec!["g:a", "g:a@2.0.0"], "conflicting"),
        (vec!["g:a@2.0.0", "--provided"], "no matching"),
    ] {
        let out = scpk_cmd(root, cache.path()).args(["--json", "eject", "--no-install"]).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(error_message(&doc, "usage").contains(reason), "{doc}");
        assert_eq!(fs::read_to_string(&file).unwrap(), original);
    }
    let result = run(root, cache.path(), &["eject", "-F", "app@3", "g:a", "--compile", "--no-install"]);
    let change = &result["changes"][0];
    assert_eq!(change["path"], json!(["variants", "3", "dependencies"]));
    assert_eq!(change["from"], change["to"]);
    assert_eq!(change["variants"], json!(["app@jvm-3"]));
    assert_eq!(fs::read_to_string(&file).unwrap(), original.replace("catalog # pin", "1.0.0 # pin"));
    // A subsequent edit to the catalog follows only the remaining references.
    let pinned = fs::read_to_string(&file).unwrap();
    fs::write(&file, pinned.replace("g:a: 1.0.0}", "g:a: 2.0.0}")).unwrap();
    for variant in run(root, cache.path(), &["config"]).as_array().unwrap() {
        for dep in variant["dependencies"].as_array().unwrap() {
            let pinned = variant["id"] == "app@jvm-3" && dep["scope"] == "compile";
            assert_eq!(dep["version"], if pinned { "1.0.0" } else { "2.0.0" }, "{variant}");
            assert_eq!(dep["source"].as_array().unwrap().len(), if pinned { 1 } else { 2 });
        }
    }
}

#[test]
fn eject_batch_rejects_unsafe_owners_and_rolls_back_failed_installs() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = ws.path();
    let mut repo = Repo::default();
    repo.module("g:a:1.0.0", &[], None).module("g:a:2.0.0", &[], None);
    let server = Server::maven(repo.files, None);
    let settings = format!(
        "modules: [core, app, other]\nrepositories: [{{id: local, url: '{}'}}]\ncatalog: {{g:a: 1.0.0}}\npresets:\n  common:\n    dependencies: {{g:a: catalog}}\n",
        server.url("/maven")
    );
    fs::write(root.join("scpk-workspace.yaml"), &settings).unwrap();
    let original = "scala: none\ndependencies: {g:a: catalog}\n";
    let inherited = "scala: none\nextends: [common]\n";
    for name in ["core", "app", "other"] {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("scpk.yaml"), if name == "app" { inherited } else { original }).unwrap();
    }
    let core = root.join("core/scpk.yaml");
    let app = root.join("app/scpk.yaml");
    for (args, reason) in [(vec!["g:a"], "select modules"), (vec!["-F", "core", "-F", "app", "g:a"], "presets.common")]
    {
        let out = scpk_cmd(root, cache.path()).args(["--json", "eject"]).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains(reason), "{out:?}");
        assert_eq!(fs::read_to_string(&core).unwrap(), original);
        assert_eq!(fs::read_to_string(&app).unwrap(), inherited);
    }
    fs::write(&app, original).unwrap();
    run(root, cache.path(), &["install"]);
    let lock = root.join("scpk-lock.yaml");
    let before = fs::read(&lock).unwrap();
    let out = scpk_cmd(root, cache.path())
        .args(["--json", "eject", "-F", "core", "-F", "app", "g:a@9.9.9"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert_eq!(fs::read(&lock).unwrap(), before);
    for file in [&core, &app] {
        assert_eq!(fs::read_to_string(file).unwrap(), original);
    }
    let report = run(root, cache.path(), &["eject", "-F", "core", "-F", "app", "g:a@2.0.0"]);
    assert_eq!(report["changes"].as_array().unwrap().len(), 2);
    assert!(report["install"].is_object());
    assert_ne!(fs::read(&lock).unwrap(), before);
    for file in [&core, &app] {
        assert_eq!(fs::read_to_string(file).unwrap(), original.replace("catalog", "2.0.0"));
    }
    assert_eq!(fs::read_to_string(root.join("other/scpk.yaml")).unwrap(), original);
    assert_eq!(fs::read_to_string(root.join("scpk-workspace.yaml")).unwrap(), settings);
}

#[test]
fn eject_rejects_non_catalog_owners_without_touching_an_earlier_request() {
    let ws = tempfile::tempdir().unwrap();
    let manifest = ws.path().join("scpk.yaml");
    let original = "name: app\nscala: none\ncatalog: {g:a: 1.0.0, g:bom: 1.0.0}\ndependencies: {g:a: catalog}\nboms: {g:bom: catalog}\noverrides: {g:x: 1.0.0}\n";
    fs::write(&manifest, original).unwrap();
    for (coord, reason) in [("g:bom", "boms"), ("g:x", "overrides"), ("g:missing", "no matching")] {
        let opts =
            EjectOptions { dependencies: vec!["g:a".into(), coord.into()], no_install: true, ..Default::default() };
        let error = deps::eject(ws.path(), &opts).unwrap_err();
        assert!(matches!(error, deps::DepsError::Usage(_)), "{error}");
        assert!(error.to_string().contains(reason), "{error}");
        assert!(error.to_string().contains("requires a direct catalog reference"), "{error}");
        assert_eq!(fs::read_to_string(&manifest).unwrap(), original);
    }
}
