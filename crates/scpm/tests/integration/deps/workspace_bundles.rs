//! Bundle expansion, owner-aware edits and resolver parity through public frontends.
use std::fs;
use std::path::Path;

use serde_json::{Value, json};

use super::{Mcp, Repo, Server, call, run, scpm_cmd, scpm_process};

fn module(root: &Path, name: &str, body: &str) {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("scpm.yaml"), format!("scala: none\n{body}")).unwrap();
}

#[test]
fn explicit_and_bundled_roots_lock_identically_and_only_selected_modules_change() {
    let mut repo = Repo::default();
    for artifact in ["a", "b", "c", "d"] {
        repo.module(&format!("org.fix:{artifact}:1.0.0"), &[], None);
    }
    let server = Server::maven(repo.files, None);
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();
    let cache = tempfile::tempdir().unwrap();
    let cli = |args: &[&str]| run(root, cache.path(), args);
    let settings =
        format!("modules: [one, two, other]\nrepositories:\n  - id: local\n    url: {}\n", server.url("/maven"));
    let manifest = root.join("scpm-workspace.yaml");
    fs::write(&manifest, &settings).unwrap();
    for name in ["one", "two"] {
        module(
            root,
            name,
            "dependencies:\n  org.fix:a: 1.0.0\n  org.fix:b: 1.0.0\n  org.fix:c: 1.0.0\ntestDependencies:\n  org.fix:d: 1.0.0\n",
        );
    }
    module(root, "other", "");
    cli(&["install"]);
    let lock = root.join("scpm-lock.yaml");
    let explicit = fs::read(&lock).unwrap();
    let cp = cli(&["classpath", "one"]);
    fs::write(&manifest, format!("{settings}catalog:\n  org.fix:b: 1.0.0\n  org.fix:d: 1.0.0\ncatalogs:\n  legacy:\n    org.fix:c: 1.0.0\nbundles:\n  utilities:\n    org.fix:a: 1.0.0\n    org.fix:b: catalog\n    org.fix:c: catalog:legacy\n  testing: [org.fix:d]\n")).unwrap();
    for name in ["one", "two"] {
        module(root, name, "dependencies:\n  bundles: [utilities]\ntestDependencies:\n  bundles: [testing]\n");
    }
    cli(&["install", "--frozen"]);
    assert_eq!(cli(&["classpath", "one"]), cp);
    fs::remove_file(&lock).unwrap();
    cli(&["install"]);
    assert_eq!(fs::read(&lock).unwrap(), explicit);
    let config = cli(&["config"]);
    for v in config.as_array().unwrap() {
        let deps = &v["dependencies"];
        if v["module"] == "other" {
            assert_eq!(deps, &json!([]));
            continue;
        }
        assert_eq!(deps[0]["source"], json!([{"kind":"bundle","name":"utilities","declared":"1.0.0"}]));
        assert_eq!(deps[1]["source"][1]["name"], "default");
        assert_eq!(deps[2]["source"][0]["declared"], "catalog:legacy");
        assert_eq!(deps[2]["source"][1]["name"], "legacy");
        assert_eq!(deps[3]["source"][0]["name"], "testing");
        assert_eq!(deps[3]["source"][1]["name"], "default");
        assert!(deps[0].get("declaration").is_none());
    }
}

#[test]
fn overlaps_reconcile_once_and_report_every_request() {
    let mut repo = Repo::default();
    for version in ["1.0.0", "1.1.0", "1.2.0"] {
        repo.module(&format!("org.fix:lib:{version}"), &[], Some("early-semver"));
    }
    let server = Server::maven(repo.files, None);
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();
    let cache = tempfile::tempdir().unwrap();
    let cli = |args: &[&str]| run(root, cache.path(), args);
    let manifest = format!(
        "name: app
scala: none
repositories:
  - id: local
    url: {}
catalog:
  org.fix:lib: 1.2.0
bundles:
  a:
    org.fix:lib: 1.0.0
  b: [org.fix:lib]
dependencies:
  bundles: [a, b]
  org.fix:lib: 1.1.0
",
        server.url("/maven")
    );
    let file = root.join("scpm.yaml");
    fs::write(&file, &manifest).unwrap();
    cli(&["install"]);
    let lock: Value = serde_yaml_ng::from_str(&fs::read_to_string(root.join("scpm-lock.yaml")).unwrap()).unwrap();
    assert_eq!(lock["variants"]["app@jvm"]["compileClasspath"], json!(["org.fix:lib:1.2.0"]));
    let why = cli(&["why", "org.fix:lib"]);
    let path = &why["paths"][0];
    assert_eq!(path["chain"], json!(["org.fix:lib:1.2.0"]), "{why}");
    let roots = path["rootRequests"].as_array().unwrap();
    assert_eq!(roots.len(), 3);
    assert_eq!(roots[0]["source"][0]["name"], "a");
    assert_eq!(roots[1]["source"][1]["name"], "default");
    assert_eq!(roots[2]["source"][0]["kind"], "inline");
    assert_eq!(path["evictions"].as_array().unwrap().len(), 2);
    let outdated = cli(&["outdated"]);
    assert!(
        outdated["outdated"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["source"] == "bundles.a" && d["bundles"] == json!(["a"])),
        "{outdated}"
    );
    let dry = cli(&["dedupe", "--dry-run"]);
    assert_eq!(dry["changes"].as_array().unwrap().len(), 2, "{dry}");
    let changed = cli(&["dedupe", "--no-install"]);
    assert_eq!(changed["changes"], dry["changes"]);
    let deps = &cli(&["config"])[0]["dependencies"];
    assert_eq!(deps.as_array().unwrap().len(), 3);
    assert!(deps.as_array().unwrap().iter().all(|d| d["version"] == "1.2.0"));
    cli(&["remove", "org.fix:lib", "--no-install"]);
    assert_eq!(cli(&["config"])[0]["dependencies"].as_array().unwrap().len(), 2);
}

#[test]
fn bundle_edits_protect_shared_owners_and_prune_only_unused_entries() {
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();
    let cache = tempfile::tempdir().unwrap();
    let cli = |args: &[&str]| run(root, cache.path(), args);
    let file = root.join("scpm-workspace.yaml");
    let original = "modules: [one, two, bundles]
catalog:
  org.fix:keep: 1.0.0
  org.fix:unused: 1.0.0
catalogs:
  legacy:
    org.fix:lib: 1.0.0
presets:
  shared:
    dependencies:
      bundles: [empty]
bundles:
  empty: {}
  unused: [org.fix:keep]
  common:
    org.fix:api: 1.0.0 # shared
    org.fix:lib: catalog:legacy
";
    fs::write(&file, original).unwrap();
    for name in ["one", "two"] {
        module(root, name, "dependencies:\n  bundles: [common]\n  org.fix:unused: catalog\n");
    }
    module(root, "bundles", "");
    let mut mcp = Mcp::spawn(scpm_process(root, cache.path()));
    for args in [
        vec!["update", "org.fix:api:1.1.0", "-F", "one"],
        vec!["update", "org.fix:lib:1.1.0", "-F", "one"],
        vec!["add", "--catalog=legacy", "org.fix:lib:1.1.0", "-F", "one", "-F", "two"],
        vec!["add", "bundles", "-F", "one"],
        vec!["remove", "bundles", "-F", "one"],
        vec!["remove", "org.fix:api", "-F", "one"],
    ] {
        scpm_cmd(root, cache.path()).args(&args).arg("--no-install").assert().code(2);
    }
    let blocked = call(
        &mut mcp,
        1,
        "remove_dependency",
        json!({"targets":["one"],"dependencies":["org.fix:api"],"noInstall":true}),
    );
    assert_eq!(blocked["isError"], true, "{blocked}");
    assert!(blocked.to_string().contains("common"));
    let shared = json!({"dependencies":["org.fix:api:1.1.0","org.fix:lib:1.1.0"],"noInstall":true,"dryRun":true});
    let dry = call(&mut mcp, 2, "update", shared);
    let changes = &dry["structuredContent"]["changes"];
    assert_eq!(changes.as_array().unwrap().len(), 2, "{dry}");
    assert!(
        changes
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["variants"] == json!(["one@jvm", "two@jvm"]) && c["bundles"] == json!(["common"]))
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), original);
    let applied = cli(&["update", "org.fix:api:1.1.0", "org.fix:lib:1.1.0", "--no-install"]);
    assert_eq!(applied["changes"], *changes);
    let expected = original
        .replace("org.fix:api: 1.0.0", "org.fix:api: 1.1.0")
        .replace("org.fix:lib: 1.0.0", "org.fix:lib: 1.1.0");
    assert_eq!(fs::read_to_string(&file).unwrap(), expected);
    cli(&["remove", "org.fix:unused", "-F", "one", "-F", "two", "--prune-catalog", "--no-install"]);
    assert_eq!(fs::read_to_string(&file).unwrap(), expected.replace("  org.fix:unused: 1.0.0\n", ""));
    let config = call(&mut mcp, 3, "config", json!({}));
    assert_eq!(config["structuredContent"]["variants"], cli(&["config"]));
    module(root, "one", "extends: [shared]\n");
    scpm_cmd(root, cache.path()).args(["add", "bundles", "-F", "one", "--no-install"]).assert().code(2);
    module(root, "one", "dependencies:\n  bundles: workspace:*\n");
    assert_eq!(cli(&["config", "-F", "one"])[0]["workspaceDependencies"][0]["module"], "bundles");
    cli(&["remove", "bundles", "-F", "one", "--no-install"]);
}

#[test]
fn mixed_bundle_preserves_bom_management_on_load_resolution_and_edits() {
    let mut repo = Repo::default();
    for name in ["managed", "catalogued", "literal"] {
        repo.module(&format!("org.fix:{name}:1.0.0"), &[], None);
    }
    repo.files.insert(
        "/maven/org/fix/platform/1/platform-1.pom".into(),
        br#"<project xmlns="http://maven.apache.org/POM/4.0.0">
          <modelVersion>4.0.0</modelVersion>
          <groupId>org.fix</groupId><artifactId>platform</artifactId><version>1</version><packaging>pom</packaging>
          <dependencyManagement><dependencies><dependency>
            <groupId>org.fix</groupId><artifactId>managed</artifactId><version>1.0.0</version>
          </dependency></dependencies></dependencyManagement>
        </project>"#
            .to_vec(),
    );
    let server = Server::maven(repo.files, None);
    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();
    let cache = tempfile::tempdir().unwrap();
    let cli = |args: &[&str]| run(root, cache.path(), args);
    let file = root.join("scpm-workspace.yaml");
    let settings = format!(
        "modules: [app]
repositories:
  - id: local
    url: {}
catalog:
  org.fix:catalogued: 1.0.0
bundles:
  mixed:
    org.fix:managed: bom
    org.fix:catalogued: catalog
    org.fix:literal: 1.0.0
",
        server.url("/maven")
    );
    module(root, "app", "dependencies:\n  bundles: [mixed]\n  org.fix:extra: 1.0.0\n");
    fs::write(&file, &settings).unwrap();
    let err = scpm_cmd(root, cache.path()).arg("config").assert().code(2);
    let message = String::from_utf8_lossy(&err.get_output().stderr);
    assert!(message.contains("bundles.mixed.org.fix:managed") && message.contains("scpm-workspace.yaml"), "{message}");
    let original = format!("{settings}boms:\n  org.fix:platform: 1\n");
    fs::write(&file, &original).unwrap();
    let app = root.join("app").join("scpm.yaml");
    let initial = fs::read(&app).unwrap();
    let config = cli(&["config"]);
    let source = json!([{"kind":"bundle","name":"mixed","declared":"bom"}, {"kind":"bom","declared":"bom"}]);
    assert_eq!(config[0]["dependencies"][0]["source"], source);
    for args in [["add", "org.fix:new:1.0.0"], ["remove", "org.fix:extra"]] {
        cli(&[args[0], args[1], "-F", "app", "--dry-run", "--no-install"]);
    }
    let err = scpm_cmd(root, cache.path()).args(["update", "org.fix:managed:2.0.0", "--no-install"]).assert().code(2);
    assert!(String::from_utf8_lossy(&err.get_output().stderr).contains("BOM-managed"));
    let out = cli(&["outdated", "org.fix:managed"]);
    assert_eq!(out["checked"], 0);
    assert!(out["warnings"].to_string().contains("BOM-managed"));
    let dry = cli(&["dedupe", "org.fix:managed", "--dry-run"]);
    assert_eq!(dry["changes"], json!([]));
    assert!(dry["warnings"].to_string().contains("BOM-managed"));
    assert_eq!(fs::read(&app).unwrap(), initial);
    assert_eq!(fs::read_to_string(&file).unwrap(), original);
    cli(&["remove", "org.fix:extra", "-F", "app", "--no-install"]);
    cli(&["install"]);
    let why = cli(&["why", "org.fix:managed"]);
    let request = &why["paths"][0]["rootRequests"][0];
    assert_eq!(request["requested"], "1.0.0", "{why}");
    assert_eq!(request["source"], source);
}
