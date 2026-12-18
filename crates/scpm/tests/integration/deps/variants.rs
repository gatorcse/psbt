//! Variant selectors must describe a whole editable block inside every targeted module.
use std::fs;

use serde_json::{Value, json};

use super::{Mcp, Repo, Server, call, run, scpm_cmd, scpm_process};
use crate::support::error_message;

#[test]
fn unsafe_overlays_fail_before_lookup_or_writes_in_cli_and_mcp() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = ws.path();
    let server = Server::maven(Default::default(), None);
    let original = format!(
        "name: core\nscala: [3.9.0, 2.13.18]\nrepositories:\n  - id: local\n    url: {}\nvariants:\n  '2.13':\n    dependencies:\n      org.fix::only: 1.0.0\n  jvm:\n    dependencies:\n      org.fix::only: 1.1.0\n",
        server.url("/maven")
    );
    let file = root.join("scpm.yaml");
    let lock = root.join("scpm-lock.yaml");
    fs::write(&file, &original).unwrap();
    fs::write(&lock, "untouched\n").unwrap();
    let mut mcp = Mcp::spawn(scpm_process(root, cache.path()));
    let mut id = 0;
    for (selector, reason) in [
        ("2.13", "core@jvm-2.13"),
        ("jvm", "core@jvm-2.13"),
        ("native", "matches no variant"),
        ("jvm-*", "invalid variant selector"),
    ] {
        for (cmd, tool) in [("add", "add_dependency"), ("remove", "remove_dependency")] {
            for dry in [false, true] {
                let mut cli = scpm_cmd(root, cache.path());
                cli.args(["--json", cmd, "org.fix::only", "-F", "core@3", "--variant", selector, "--no-install"]);
                if dry {
                    cli.arg("--dry-run");
                }
                let out = cli.output().unwrap();
                assert_eq!(out.status.code(), Some(2), "{out:?}");
                let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
                let message = error_message(&doc, "usage");
                assert!(message.contains(reason), "{message}");
                id += 1;
                let args = json!({"dependencies":["org.fix::only"], "targets":["core@3"], "variant":selector, "dryRun":dry, "noInstall":true});
                let reply = call(&mut mcp, id, tool, args);
                assert_eq!(reply["isError"], true, "{reply}");
                assert_eq!(error_message(&reply["structuredContent"], "usage"), message);
                assert_eq!(fs::read_to_string(&file).unwrap(), original);
                assert_eq!(fs::read_to_string(&lock).unwrap(), "untouched\n");
            }
        }
    }
    assert!(scpm_fs::lock(&server.requests).is_empty());
    assert!(mcp.finish().success());
}

#[test]
fn bare_add_and_remove_report_only_the_edited_scala_line() {
    let mut repo = Repo::default();
    repo.module("org.fix:only_2.13:1.2.0", &[], None);
    let server = Server::maven(repo.files, None);
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();
    let cache = tempfile::tempdir().unwrap();
    let file = root.join("scpm.yaml");
    let original = format!(
        "name: core\nscala: [3.9.0, 2.13.18]\nrepositories:\n  - id: local\n    url: {}\nvariants:\n  3:\n    dependencies:\n      org.fix::keep: 1.0.0\n",
        server.url("/maven")
    );
    fs::write(&file, &original).unwrap();
    let cli = |args: &[&str]| run(root, cache.path(), args);
    let before = cli(&["config"]);
    let mut mcp = Mcp::spawn(scpm_process(root, cache.path()));
    for (cmd, tool, id) in [("add", "add_dependency", 1), ("remove", "remove_dependency", 2)] {
        let previous = fs::read_to_string(&file).unwrap();
        // No filter, then a broader module filter, then an exact match.
        let dry = cli(&[cmd, "org.fix::only", "--variant", "2.13", "--dry-run"]);
        let change = &dry["changes"][0];
        assert_eq!(change["module"], "core", "{dry}");
        assert_eq!(change["variant"], "2.13");
        assert_eq!(change["variants"], json!(["core@jvm-2.13"]));
        let args = json!({"dependencies":["org.fix::only"],"variant":"2.13","targets":["core"],"dryRun":true});
        let preview = call(&mut mcp, id, tool, args);
        assert_eq!(preview["structuredContent"]["changes"], dry["changes"], "{preview}");
        assert_eq!(fs::read_to_string(&file).unwrap(), previous);
        let result = if cmd == "add" {
            cli(&[cmd, "org.fix::only", "-F", "core@2.13", "--variant", "2.13", "--no-install"])
        } else {
            let args =
                json!({"dependencies":["org.fix::only"],"variant":"2.13","targets":["core@2.13"],"noInstall":true});
            call(&mut mcp, 3, tool, args)["structuredContent"].clone()
        };
        assert_eq!(result["changes"], dry["changes"]);
        let after = cli(&["config"]);
        assert_eq!(after[0], before[0]);
        if cmd == "add" {
            assert_eq!(after[1]["dependencies"][0]["version"], "1.2.0", "{after}");
        } else {
            assert_eq!(after, before);
        }
    }
    assert!(server.count("/maven/org/fix/only_2.13/maven-metadata.xml") > 0);
    assert_eq!(server.count("/maven/org/fix/only_3/maven-metadata.xml"), 0);
    assert!(mcp.finish().success());
}

#[test]
fn catalog_pins_cannot_change_an_excluded_consumer() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = ws.path();
    let file = root.join("scpm.yaml");
    let server = Server::maven(Default::default(), None);
    let original = format!(
        "name: core\nscala: [3.9.0, 2.13.18]\nrepositories:\n  - id: local\n    url: {}\ncatalogs:\n  libs:\n    org.fix:lib: 1.0.0\nvariants:\n  3:\n    testDependencies:\n      org.fix:lib: catalog:libs\n",
        server.url("/maven")
    );
    fs::write(&file, &original).unwrap();
    let add = ["add", "--variant", "2.13", "--catalog=libs", "--no-install"];
    let out = scpm_cmd(root, cache.path())
        .arg("--json")
        .args(add)
        .args(["org.fix:bare", "org.fix:lib:1.1.0"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(error_message(&doc, "usage").contains("core@jvm-3"), "{doc}");
    assert!(scpm_fs::lock(&server.requests).is_empty());
    assert_eq!(fs::read_to_string(&file).unwrap(), original);
    let ok = scpm_cmd(root, cache.path()).args(add).arg("org.fix:lib:1.0.0").output().unwrap();
    assert!(ok.status.success(), "{ok:?}");
    assert!(String::from_utf8_lossy(&ok.stdout).contains("variants.2.13.dependencies for core@jvm-2.13"));
    let config = run(root, cache.path(), &["config"]);
    for variant in config.as_array().unwrap() {
        assert_eq!(variant["dependencies"][0]["version"], "1.0.0");
    }
}

#[test]
fn implicit_module_selection_also_protects_other_catalog_consumers() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = ws.path();
    let settings = root.join("scpm-workspace.yaml");
    let original = "modules: [a, b]\ncatalog:\n  org.fix:lib: 1.0.0\n";
    fs::write(&settings, original).unwrap();
    let manifest = "scala: none\ndependencies:\n  org.fix:lib: catalog\n";
    for name in ["a", "b"] {
        fs::create_dir(root.join(name)).unwrap();
        fs::write(root.join(name).join("scpm.yaml"), manifest).unwrap();
    }
    let args = ["add", "--catalog", "org.fix:lib:1.1.0", "--no-install"];
    let out = scpm_cmd(&root.join("a"), cache.path()).arg("--json").args(args).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(error_message(&doc, "usage").contains("b@jvm"), "{doc}");
    assert_eq!(fs::read_to_string(&settings).unwrap(), original);
    assert_eq!(fs::read_to_string(root.join("a/scpm.yaml")).unwrap(), manifest);
    scpm_cmd(root, cache.path()).args(args).args(["-F", "*"]).assert().success();
    assert_eq!(fs::read_to_string(&settings).unwrap(), original.replace("1.0.0", "1.1.0"));
}

#[test]
fn remove_hint_only_mentions_inherited_dependencies_in_the_target_scope_and_variant() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(ws.path().join("scpm.yaml"),
        "name: core\nscala: [3.9.0, 2.13.18]\npresets:\n  shared:\n    variants:\n      3:\n        testDependencies:\n          org.fix:lib: 1.0.0\nextends: [shared]\n"
    ).unwrap();
    for (selector, scope, hint) in [("2.13", "--test", false), ("3", "--runtime", false), ("3", "--test", true)] {
        let out = scpm_cmd(ws.path(), cache.path())
            .args(["--json", "remove", "org.fix:lib", "--variant", selector, scope, "--dry-run"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
        let message = error_message(&doc, "usage");
        assert!(message.contains("`org.fix:lib` is not declared in the selected module"), "{doc}");
        assert_eq!(message.contains("inherited from a preset"), hint, "{doc}");
    }
}

#[test]
fn a_valid_first_module_cannot_hide_a_disjoint_second_module() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = ws.path();
    fs::write(root.join("scpm-workspace.yaml"), "modules: [a, b]\n").unwrap();
    let original = "scala: [3.9.0, 2.13.18]\nvariants:\n  3:\n    dependencies:\n      org.fix:lib: 1.0.0\n";
    for name in ["a", "b"] {
        fs::create_dir(root.join(name)).unwrap();
        fs::write(root.join(name).join("scpm.yaml"), original).unwrap();
    }
    for (cmd, dep) in [("add", "org.fix:lib:1.1.0"), ("remove", "org.fix:lib")] {
        let out = scpm_cmd(root, cache.path())
            .args(["--json", cmd, dep, "-F", "a", "-F", "b@2.13", "--variant", "3", "--no-install"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(error_message(&doc, "usage").contains("b@jvm-3"), "{doc}");
        for name in ["a", "b"] {
            assert_eq!(fs::read_to_string(root.join(name).join("scpm.yaml")).unwrap(), original);
        }
    }
}

#[test]
fn repeated_catalog_args_have_one_unambiguous_planned_pin() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = ws.path();
    let file = root.join("scpm.yaml");
    let original = "name: app\nscala: none\ncatalog:\n  org.fix:lib: 1.0.0\n";
    fs::write(&file, original).unwrap();
    let pin = "org.fix:lib:1.1.0";
    for args in [[pin, "org.fix:lib"], ["org.fix:lib", pin], [pin, pin]] {
        let preview =
            super::run(root, cache.path(), &["add", "--catalog", args[0], args[1], "--no-install", "--dry-run"]);
        let rows = preview["changes"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{preview}");
        assert!(rows.iter().all(|r| r["resolvedVersion"] == "1.1.0"), "{preview}");
    }
    for args in [[pin, "org.fix:lib:bom"], ["org.fix:lib:bom", pin]] {
        let err =
            scpm_cmd(root, cache.path()).args(["add", "--catalog", args[0], args[1], "--no-install"]).assert().code(2);
        assert!(String::from_utf8_lossy(&err.get_output().stderr).contains("cannot use `bom` with `--catalog`"));
    }
    scpm_cmd(root, cache.path()).args(["add", "--catalog", pin, "org.fix:lib:1.0.0", "--no-install"]).assert().code(2);
    assert_eq!(fs::read_to_string(&file).unwrap(), original);
    super::run(root, cache.path(), &["add", "--catalog", pin, "org.fix:lib", "--no-install"]);
    assert_eq!(super::run(root, cache.path(), &["config"])[0]["dependencies"][0]["version"], "1.1.0");
}
