//! Compare planned version locations with the effective roots in a fresh load.
use std::fs;
use std::path::Path;

use serde_json::{Value, json};

use super::{Mcp, Repo, Server, json_out, scpm_cmd, scpm_process};

fn run(root: &Path, cache: &Path, args: &[&str]) -> Value {
    json_out(&scpm_cmd(root, cache).arg("--json").args(args).output().unwrap())
}

fn call(mcp: &mut Mcp, id: u64, name: &str, args: Value) -> Value {
    mcp.send(json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}}));
    mcp.read_until(id)["result"].clone()
}

#[test]
fn equal_shadowed_base_and_preset_overlay_cli_and_mcp() {
    let original = "name: core\nscala: '3.9.0'\npresets:\n  lib:\n    variants:\n      '3':\n        dependencies:\n          org.example:one: 1.0.0\nextends: [lib]\ndependencies:\n  org.example:one: 1.0.0\n";
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();
    let cache = tempfile::tempdir().unwrap();
    let file = root.join("scpm.yaml");
    fs::write(&file, original).unwrap();
    let dry = run(root, cache.path(), &["update", "org.example:one:1.2.0", "--no-install", "--dry-run"]);
    assert_eq!(fs::read_to_string(&file).unwrap(), original);
    assert_eq!(dry["changes"][0]["file"], "scpm.yaml");
    assert_eq!(dry["changes"][0]["path"], json!(["presets", "lib", "variants", "3", "dependencies"]));
    assert_eq!(dry["changes"][0]["variants"], json!(["core@jvm-3"]));
    let applied = run(root, cache.path(), &["update", "org.example:one:1.2.0", "--no-install"]);
    assert_eq!(dry["changes"], applied["changes"]);
    let expected = original.replacen("1.0.0", "1.2.0", 1);
    assert_eq!(fs::read_to_string(&file).unwrap(), expected);
    let config = run(root, cache.path(), &["config"]);
    let dep = &config[0]["dependencies"][0];
    assert_eq!(dep["version"], "1.2.0", "{config}");
    assert_eq!(dep["source"], json!([{"kind":"inline","declared":"1.2.0"}]));
    assert!(dep.get("declaration").is_none());

    fs::write(&file, original).unwrap();
    let mut mcp = Mcp::spawn(scpm_process(root, cache.path()));
    let mut args = json!({"dependencies":["org.example:one:1.2.0"], "noInstall":true,"dryRun":true});
    let preview = call(&mut mcp, 1, "update", args.clone());
    assert_eq!(preview["structuredContent"]["changes"], dry["changes"], "{preview}");
    args["dryRun"] = json!(false);
    args["targets"] = json!(["core"]);
    let blocked = call(&mut mcp, 2, "update", args.clone());
    assert_eq!(blocked["isError"], true, "{blocked}");
    assert!(blocked.to_string().contains("presets.lib"), "{blocked}");
    assert_eq!(fs::read_to_string(&file).unwrap(), original);
    args["targets"] = json!([]);
    let result = call(&mut mcp, 3, "update", args);
    assert_eq!(result["structuredContent"]["changes"], dry["changes"], "{result}");
    assert_eq!(fs::read_to_string(&file).unwrap(), expected);
    let reloaded = call(&mut mcp, 4, "config", json!({}));
    assert_eq!(reloaded["structuredContent"]["variants"], config, "{reloaded}");
}

#[test]
fn nested_presets_follow_first_selector_position_and_replace() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let file = ws.path().join("scpm.yaml");
    let base = "name: core
scala: 3.3.4
presets:
  parent:
    variants:
      jvm:
        dependencies:
          org.fix:lib: 1.0.0
  child:
    extends: [parent]
    variants:
      '3':
        dependencies: !replace
          org.fix:lib: 1.1.0 # child
extends: [child]
";
    for (replace, owner, comment) in [("", "presets.child", "child"), (" !replace", "core", "local")] {
        let original =
            format!("{base}variants:{replace}\n  jvm:\n    dependencies:\n      org.fix:lib: 1.0.0 # local\n");
        fs::write(&file, &original).unwrap();
        let update = run(ws.path(), cache.path(), &["update", "org.fix:lib:1.2.0", "--no-install"]);
        let c = &update["changes"][0];
        assert_eq!(c["source"], owner, "{update}");
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            original.replace(&format!("{} # {comment}", c["from"].as_str().unwrap()), &format!("1.2.0 # {comment}"))
        );
        assert_eq!(run(ws.path(), cache.path(), &["config"])[0]["dependencies"][0]["version"], "1.2.0");
    }
}

#[test]
fn filtered_updates_protect_named_catalog_and_excluded_variants() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let file = ws.path().join("scpm.yaml");
    let original = "name: core
scala: [3.3.4, 2.13.16]
catalogs:
  libs:
    org.fix:cat: 1.0.0
dependencies:
  org.fix:both: 1.0.0
variants: !replace
  3:
    dependencies:
      org.fix:local: 1.0.0
      org.fix:cat: catalog:libs
    testDependencies:
      org.fix:cat: catalog:libs
      org.fix:local: 1.1.0
";
    fs::write(&file, original).unwrap();
    for (filter, dep, reason) in
        [("core", "org.fix:cat:1.2.0", "catalog:libs"), ("core@jvm-3", "org.fix:both:1.2.0", "core@jvm-2.13")]
    {
        let out = scpm_cmd(ws.path(), cache.path())
            .args(["--json", "update", "--no-install", "-F", filter, "org.fix:local:1.2.0", dep])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        let error: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(error["error"]["message"].as_str().unwrap().contains(reason), "{error}");
        assert_eq!(fs::read_to_string(&file).unwrap(), original);
    }
    let change = run(ws.path(), cache.path(), &["update", "--no-install", "-F", "core@jvm-3", "org.fix:local:1.2.0"]);
    assert_eq!(change["changes"].as_array().unwrap().len(), 2, "{change}");
    let cat = run(ws.path(), cache.path(), &["update", "--no-install", "org.fix:cat:1.3.0"]);
    assert_eq!(cat["changes"].as_array().unwrap().len(), 1, "{cat}");
    assert_eq!(cat["changes"][0]["path"], json!(["catalogs", "libs"]));
    let config = run(ws.path(), cache.path(), &["config"]);
    let deps = config[0]["dependencies"].as_array().unwrap();
    let catalogs: Vec<_> = deps.iter().filter(|d| d["version"] == "1.3.0").collect();
    assert_eq!(catalogs.len(), 2, "{config}");
    for dep in catalogs {
        assert_eq!(
            dep["source"],
            json!([{"kind":"inline","declared":"catalog:libs"},{"kind":"catalog","name":"libs","declared":"1.3.0"}])
        );
    }
    assert_eq!(deps.iter().filter(|d| d["version"] == "1.2.0").count(), 2);
    assert_eq!(config[1]["dependencies"][0]["version"], "1.0.0");
}

#[test]
fn dedupe_and_outdated_use_the_winning_preset_across_modules() {
    let mut r = Repo::default();
    r.module("org.fix:lib:1.0.0", &[], Some("early-semver")).module("org.fix:lib:1.2.0", &[], Some("early-semver"));
    let server = Server::maven(r.files, None);
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let settings = ws.path().join("scpm-workspace.yaml");
    let original = format!(
        "repositories:\n  - id: local\n    url: {}\nmodules: [a, b]\npresets:\n  shared:\n    variants:\n      jvm:\n        dependencies:\n          org.fix:lib: 1.0.0\n",
        server.url("/maven")
    );
    fs::write(&settings, &original).unwrap();
    let module = "scala: none\nextends: [shared]\ndependencies:\n  org.fix:lib: 1.0.0\ntestDependencies:\n  org.fix:lib: 1.2.0\n";
    for name in ["a", "b"] {
        let dir = ws.path().join(name);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("scpm.yaml"), module).unwrap();
    }
    let cli = |args: &[&str]| run(ws.path(), cache.path(), args);
    let out = cli(&["outdated", "-F", "a"]);
    assert_eq!(out["outdated"][0]["source"], "presets.shared", "{out}");
    assert_eq!(out["outdated"][0]["variants"], json!(["a@jvm"]));
    let skipped = cli(&["dedupe", "-F", "a", "--no-install"]);
    assert!(skipped["warnings"].to_string().contains("presets.shared"), "{skipped}");
    scpm_cmd(ws.path(), cache.path()).args(["dedupe", "-F", "a", "--check"]).assert().code(1);
    scpm_cmd(ws.path(), cache.path()).args(["dedupe", "-F", "a", "org.fix:lib", "--force"]).assert().code(2);
    assert_eq!(fs::read_to_string(&settings).unwrap(), original);
    for name in ["a", "b"] {
        assert_eq!(fs::read_to_string(ws.path().join(name).join("scpm.yaml")).unwrap(), module);
    }
    let dry = cli(&["dedupe", "--dry-run"]);
    assert_eq!(fs::read_to_string(&settings).unwrap(), original);
    let result = cli(&["dedupe", "--no-install"]);
    assert_eq!(dry["changes"], result["changes"]);
    assert_eq!(result["changes"][0]["variants"], json!(["a@jvm", "b@jvm"]));
    assert_eq!(result["changes"][0]["file"], "scpm-workspace.yaml");
    assert_eq!(fs::read_to_string(&settings).unwrap(), original.replace("1.0.0", "1.2.0"));
    for variant in cli(&["config"]).as_array().unwrap() {
        assert_eq!(variant["dependencies"][0]["version"], "1.2.0");
    }
    assert_eq!(fs::read_to_string(ws.path().join("a/scpm.yaml")).unwrap(), module);
}

#[test]
fn shared_catalog_uses_one_common_update_with_scope_specific_consumers() {
    let mut r = Repo::default();
    for artifact in ["lib_3", "lib_2.13"] {
        for version in ["1.0.0", "1.1.0"] {
            r.module(&format!("org.fix:{artifact}:{version}"), &[], None);
        }
    }
    r.module("org.fix:lib_3:1.2.0", &[], None);
    let server = Server::maven(r.files, None);
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let manifest = format!(
        "name: core
scala: [3.3.4, 2.13.16]
repositories:
  - id: local
    url: {}
catalog:
  org.fix::lib: 1.0.0
variants:
  3:
    dependencies:
      org.fix::lib: catalog
  '2.13':
    testDependencies:
      org.fix::lib: catalog
",
        server.url("/maven")
    );
    let file = ws.path().join("scpm.yaml");
    fs::write(&file, &manifest).unwrap();
    let cli = |args: &[&str]| run(ws.path(), cache.path(), args);
    let out = cli(&["outdated", "--scheme", "early-semver"]);
    assert_eq!(out["outdated"][0]["scope"], "dependencies", "{out}");
    assert_eq!(out["outdated"][0]["mavenModules"], json!(["org.fix:lib_3"]));
    assert_eq!(out["outdated"][1]["scope"], "testDependencies");
    assert_eq!(out["outdated"][1]["mavenModules"], json!(["org.fix:lib_2.13"]));
    scpm_cmd(ws.path(), cache.path())
        .args(["update", "-F", "core", "--scheme", "early-semver", "org.fix::lib", "--dry-run"])
        .assert()
        .code(2);
    let update = cli(&["update", "--scheme", "early-semver", "--no-install"]);
    assert_eq!(update["changes"].as_array().unwrap().len(), 1, "{update}");
    assert_eq!(update["changes"][0]["variants"], json!(["core@jvm-2.13", "core@jvm-3"]));
    assert_eq!(fs::read_to_string(&file).unwrap(), manifest.replace("1.0.0", "1.1.0"));
    let noop = cli(&["update", "-F", "core", "--scheme", "early-semver", "org.fix::lib", "--dry-run"]);
    assert_eq!(noop["changes"], json!([]), "{noop}");
}

#[test]
fn dedupe_does_not_propagate_an_unavailable_single_artifact_version() {
    let mut r = Repo::default();
    r.module("org.fix:lib:1.0.0", &[], Some("early-semver"));
    let server = Server::maven(r.files, None);
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("scpm-workspace.yaml"),
        format!("modules: [a, b]\nrepositories:\n  - id: local\n    url: {}\n", server.url("/maven")),
    )
    .unwrap();
    let original = "scala: none\ndependencies:\n  org.fix:lib: 1.0.0\n";
    for (name, version) in [("a", "1.0.0"), ("b", "1.1.0")] {
        let dir = ws.path().join(name);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("scpm.yaml"), original.replace("1.0.0", version)).unwrap();
    }
    let result = scpm_cmd(ws.path(), cache.path()).args(["--json", "dedupe", "--no-install"]).output().unwrap();
    assert_eq!(result.status.code(), Some(1), "{result:?}");
    assert!(String::from_utf8_lossy(&result.stdout).contains("available for all affected artifacts"), "{result:?}");
    assert_eq!(fs::read_to_string(ws.path().join("a/scpm.yaml")).unwrap(), original);
}

#[test]
fn dedupe_requires_a_common_version_for_overlapping_artifacts() {
    for (scala, missing) in [("2.13.16", false), ("3.3.4", false), ("3.3.4", true)] {
        let mut r = Repo::default();
        for artifact in ["lib_2.13", "lib_3"] {
            r.module(&format!("org.fix:{artifact}:1.0.0"), &[], Some("early-semver"));
            if !missing || artifact == "lib_3" {
                r.module(&format!("org.fix:{artifact}:1.1.0"), &[], Some("early-semver"));
            }
        }
        let server = Server::maven(r.files, None);
        let ws = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        fs::write(
            ws.path().join("scpm-workspace.yaml"),
            format!("modules: [a, b]\nrepositories:\n  - id: local\n    url: {}\n", server.url("/maven")),
        )
        .unwrap();
        let shared = "scala: [2.13.16, 3.3.4]\ndependencies:\n  org.fix::lib: 1.0.0\n";
        let single = format!("scala: {scala}\ndependencies:\n  org.fix::lib: 1.1.0\n");
        for (name, text) in [("a", shared), ("b", single.as_str())] {
            let dir = ws.path().join(name);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("scpm.yaml"), text).unwrap();
        }
        let result = scpm_cmd(ws.path(), cache.path()).args(["--json", "dedupe", "--no-install"]).output().unwrap();
        if missing {
            assert_eq!(result.status.code(), Some(1), "{result:?}");
            assert!(String::from_utf8_lossy(&result.stdout).contains("lib_2.13"));
            assert_eq!(fs::read_to_string(ws.path().join("a/scpm.yaml")).unwrap(), shared);
        } else {
            let report = json_out(&result);
            let change = &report["changes"][0];
            assert_eq!(change["file"], "a/scpm.yaml", "{report}");
            assert_eq!(change["variants"], json!(["a@jvm-2.13", "a@jvm-3"]));
            assert_eq!(change["to"], "1.1.0");
        }
    }
}
