//! Integration tests for dependency maintenance commands (`add`, `remove`, `update`, `outdated`,
//! `dedupe`), `versionScheme` conflict checks, MCP dependency tools, Renovate preset, and
//! lock-fixup GitHub Action (Issue #44).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use serde_json::{Value, json};

mod support;

use support::Server;

fn resolver_available() -> bool {
    let has_resolver = scpm::helpers::jars(scpm::helpers::Helper::Resolver, None).is_ok();
    let has_java = scpm::worker::java().is_ok();
    if !(has_resolver && has_java) {
        support::skip("needs a JDK and the resolver (run `sbt resolver/stage` in worker/)");
        return false;
    }
    true
}

fn scpm_cmd(dir: &Path, cache: &Path) -> Command {
    let mut cmd = Command::cargo_bin("scpm").unwrap();
    cmd.arg("-C")
        .arg(dir)
        .env("COURSIER_CACHE", cache)
        .env("SCPM_TEST_SKIP_BOOT", "1")
        .env_remove("CI")
        .env_remove("COURSIER_CREDENTIALS");
    let config = Path::new(env!("CARGO_TARGET_TMPDIR")).join("deps-empty-user-config.yaml");
    if !fs::metadata(&config).is_ok_and(|m| m.len() == 0) {
        fs::write(&config, "").unwrap();
    }
    cmd.env("SCPM_CONFIG", config);
    cmd
}

/// Builds a minimal Maven POM XML with optional dependencies and optional `info.versionScheme`.
fn pom_xml(group: &str, artifact: &str, version: &str, scheme: Option<&str>, deps: &[(&str, &str, &str)]) -> Vec<u8> {
    let props = match scheme {
        Some(s) => format!("  <properties>\n    <info.versionScheme>{s}</info.versionScheme>\n  </properties>\n"),
        None => String::new(),
    };
    let deps_xml = if deps.is_empty() {
        String::new()
    } else {
        let mut s = String::from("  <dependencies>\n");
        for (g, a, v) in deps {
            s.push_str(&format!(
                "    <dependency>\n      <groupId>{g}</groupId>\n      <artifactId>{a}</artifactId>\n      <version>{v}</version>\n    </dependency>\n"
            ));
        }
        s.push_str("  </dependencies>\n");
        s
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <groupId>{group}</groupId>
  <artifactId>{artifact}</artifactId>
  <version>{version}</version>
{props}{deps_xml}</project>
"#
    )
    .into_bytes()
}

fn metadata_xml(group: &str, artifact: &str, versions: &[&str]) -> Vec<u8> {
    let items: String = versions.iter().map(|v| format!("      <version>{v}</version>\n")).collect();
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<metadata>
  <groupId>{group}</groupId>
  <artifactId>{artifact}</artifactId>
  <versioning>
    <versions>
{items}    </versions>
  </versioning>
</metadata>
"#
    )
    .into_bytes()
}

fn add_artifact(
    files: &mut HashMap<String, Vec<u8>>,
    group: &str,
    artifact: &str,
    version: &str,
    scheme: Option<&str>,
    deps: &[(&str, &str, &str)],
) {
    let gpath = group.replace('.', "/");
    let base = format!("/maven/{gpath}/{artifact}/{version}/{artifact}-{version}");
    files.insert(format!("{base}.pom"), pom_xml(group, artifact, version, scheme, deps));
    files.insert(format!("{base}.jar"), format!("fake-jar-{group}:{artifact}:{version}").into_bytes());
}

fn add_metadata(files: &mut HashMap<String, Vec<u8>>, group: &str, artifact: &str, versions: &[&str]) {
    let gpath = group.replace('.', "/");
    files.insert(format!("/maven/{gpath}/{artifact}/maven-metadata.xml"), metadata_xml(group, artifact, versions));
}

fn repo_yaml(server: &Server) -> String {
    format!("repositories:\n  - id: local\n    url: {}\n", server.url("/maven/"))
}

#[test]
fn add_and_remove_preserve_comments_and_support_scopes_catalog_dry_run_and_json() {
    let mut files = HashMap::new();
    add_metadata(&mut files, "com.example", "lib_3", &["1.0.0", "1.2.0", "2.0.0-RC1"]);
    add_artifact(&mut files, "com.example", "lib_3", "1.0.0", None, &[]);
    add_artifact(&mut files, "com.example", "lib_3", "1.2.0", None, &[]);
    add_metadata(&mut files, "com.example", "testlib_3", &["0.5.0"]);
    add_artifact(&mut files, "com.example", "testlib_3", "0.5.0", None, &[]);
    let server = Server::maven(files, None);

    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let manifest = ws.path().join("scpm.yaml");
    fs::write(
        &manifest,
        format!(
            "# Top-level project comment\nname: demo\nscala: 3.9.0\n{}\n# Existing deps\ndependencies:\n  com.example:base: 1.0.0 # keep me\n",
            repo_yaml(&server)
        ),
    )
    .unwrap();

    // 1. Add without version: resolves latest non-prerelease `1.2.0` (skips `2.0.0-RC1`), exact by default.
    let out = scpm_cmd(ws.path(), cache.path())
        .args(["--json", "add", "com.example::lib", "--no-lock"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let doc: Value = serde_json::from_slice(&out).expect("single JSON doc");
    assert_eq!(doc["module"], "demo");
    assert_eq!(doc["added"][0]["version"], "1.2.0");
    assert_eq!(doc["added"][0]["manifestSpec"], "1.2.0");
    let text = fs::read_to_string(&manifest).unwrap();
    assert!(text.contains("# Top-level project comment"));
    assert!(text.contains("com.example:base: 1.0.0 # keep me"));
    assert!(text.contains("com.example::lib: 1.2.0"));

    // 2. Add to testDependencies with `--save-range`.
    scpm_cmd(ws.path(), cache.path())
        .args(["add", "com.example::testlib", "--test", "--save-range", "--no-lock"])
        .assert()
        .success();
    let text = fs::read_to_string(&manifest).unwrap();
    assert!(text.contains("testDependencies:\n  com.example::testlib: '^0.5.0'"), "{text}");

    // 3. Dry run does not modify scpm.yaml.
    let before_dry = fs::read_to_string(&manifest).unwrap();
    let out = scpm_cmd(ws.path(), cache.path())
        .args(["--json", "add", "com.example::lib@1.0.0", "--dry-run"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(doc["dryRun"], true);
    assert_eq!(fs::read_to_string(&manifest).unwrap(), before_dry);

    // 4. Add via default catalog in single-module scpm.yaml.
    scpm_cmd(ws.path(), cache.path())
        .args(["add", "com.example::lib@1.2.0", "--catalog", "--no-lock"])
        .assert()
        .success();
    let text = fs::read_to_string(&manifest).unwrap();
    assert!(text.contains("catalog:\n  com.example::lib: 1.2.0"), "{text}");
    assert!(text.contains("com.example::lib: catalog"), "{text}");

    // 5. Remove with `--prune-catalog` removes both dependency and unused catalog entry.
    let out = scpm_cmd(ws.path(), cache.path())
        .args(["--json", "remove", "com.example::lib", "--prune-catalog", "--no-lock"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(doc["removed"][0]["coord"], "com.example::lib");
    assert_eq!(doc["removed"][0]["prunedCatalog"], "default");
    let text = fs::read_to_string(&manifest).unwrap();
    assert!(!text.contains("com.example::lib"), "{text}");
    assert!(!text.contains("\ncatalog:"), "{text}");
    assert!(text.contains("com.example:base: 1.0.0 # keep me"));
}

#[test]
fn add_and_remove_multi_module_with_named_catalog_and_cwd_inference() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(ws.path().join("scpm-workspace.yaml"), "modules: ['modules/*']\ntoolchain:\n  scala: 3.9.0\n").unwrap();
    fs::create_dir_all(ws.path().join("modules/core")).unwrap();
    fs::create_dir_all(ws.path().join("modules/app")).unwrap();
    fs::write(ws.path().join("modules/core/scpm.yaml"), "# core manifest\n").unwrap();
    fs::write(ws.path().join("modules/app/scpm.yaml"), "# app manifest\n").unwrap();

    // At root without --module: exit 2 usage error.
    scpm_cmd(ws.path(), cache.path()).args(["add", "com.example:util@1.0.0", "--no-lock"]).assert().code(2);

    // From inside modules/core: infers `core`, writes named catalog `shared` in scpm-workspace.yaml.
    scpm_cmd(&ws.path().join("modules/core"), cache.path())
        .args(["add", "com.example:util@1.0.0", "--catalog", "shared", "--no-lock"])
        .assert()
        .success();
    let ws_yaml = fs::read_to_string(ws.path().join("scpm-workspace.yaml")).unwrap();
    let core_yaml = fs::read_to_string(ws.path().join("modules/core/scpm.yaml")).unwrap();
    assert!(ws_yaml.contains("catalogs:\n  shared:\n    com.example:util: 1.0.0"), "{ws_yaml}");
    assert!(core_yaml.contains("com.example:util: catalog:shared"), "{core_yaml}");

    // Explicit -m app --runtime.
    scpm_cmd(ws.path(), cache.path())
        .args(["add", "com.example:log@2.10", "-m", "app", "--runtime", "--no-lock"])
        .assert()
        .success();
    let app_yaml = fs::read_to_string(ws.path().join("modules/app/scpm.yaml")).unwrap();
    assert!(app_yaml.contains("runtimeDependencies:\n  com.example:log: '2.10'"), "{app_yaml}");

    // Remove from core with --prune-catalog cleans catalogs.shared.
    scpm_cmd(ws.path(), cache.path())
        .args(["remove", "com.example:util", "-m", "core", "--prune-catalog", "--no-lock"])
        .assert()
        .success();
    let ws_yaml = fs::read_to_string(ws.path().join("scpm-workspace.yaml")).unwrap();
    assert!(!ws_yaml.contains("catalogs:"), "{ws_yaml}");
}

#[test]
fn add_locks_and_rolls_back_cleanly_on_failed_resolution() {
    if !resolver_available() {
        return;
    }
    let mut files = HashMap::new();
    add_metadata(&mut files, "com.example", "hello", &["1.0.0"]);
    add_artifact(&mut files, "com.example", "hello", "1.0.0", None, &[]);
    let server = Server::maven(files, None);

    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let manifest = ws.path().join("scpm.yaml");
    fs::write(
        &manifest,
        format!("name: javaapp\nscala: none\nlock:\n  systems: [linux-x86_64]\n{}\n", repo_yaml(&server)),
    )
    .unwrap();

    // Successful add locks scpm-lock.yaml.
    scpm_cmd(ws.path(), cache.path()).args(["add", "com.example:hello"]).assert().success();
    assert!(ws.path().join("scpm-lock.yaml").is_file());
    let before = fs::read_to_string(&manifest).unwrap();
    assert!(before.contains("com.example:hello: 1.0.0"));

    // Failing add (missing artifact 9.9.9) rolls back scpm.yaml to its exact previous content!
    scpm_cmd(ws.path(), cache.path()).args(["add", "com.example:missing@9.9.9"]).assert().code(1);
    assert_eq!(fs::read_to_string(&manifest).unwrap(), before, "failed lock must roll back scpm.yaml");
}

#[test]
fn outdated_reports_current_wanted_latest_and_prereleases() {
    let mut files = HashMap::new();
    add_metadata(&mut files, "com.example", "alpha_3", &["1.0.0", "1.2.0", "2.0.0", "2.1.0-RC1"]);
    add_metadata(&mut files, "com.example", "beta", &["0.14.1", "0.14.5", "0.15.0"]);
    add_metadata(&mut files, "com.example", "current", &["3.0.0"]);
    let server = Server::maven(files, None);

    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("scpm.yaml"),
        format!(
            "name: app\nscala: 3.9.0\n{}\ndependencies:\n  com.example::alpha: '^1.0.0'\n  com.example:beta: 0.14.1\n  com.example:current: 3.0.0\n",
            repo_yaml(&server)
        ),
    )
    .unwrap();
    // Seed a minimal v2 lockfile with alpha locked at 1.0.0.
    fs::write(
        ws.path().join("scpm-lock.yaml"),
        "lockfileVersion: 2\nsystems: [linux-x86_64]\njdk: '25'\nvariants:\n  app@jvm-3:\n    specifiers:\n      com.example::alpha:\n        spec: '^1.0.0'\n        version: 1.0.0\n      com.example:beta:\n        spec: 0.14.1\n        version: 0.14.1\n      com.example:current:\n        spec: 3.0.0\n        version: 3.0.0\n    inputsHash: sha256:0\n    compileClasspath: []\n    runtimeClasspath: []\n    testCompileClasspath: []\n    testRuntimeClasspath: []\nartifacts: {}\n",
    )
    .unwrap();

    // JSON output without --prerelease.
    let out =
        scpm_cmd(ws.path(), cache.path()).args(["--json", "outdated"]).assert().success().get_output().stdout.clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(doc["upToDate"], 1);
    let rows = doc["outdated"].as_array().unwrap();
    assert_eq!(rows.len(), 2);

    let alpha = rows.iter().find(|r| r["coord"] == "com.example::alpha").unwrap();
    assert_eq!(alpha["current"], "1.0.0");
    assert_eq!(alpha["wanted"], "1.2.0");
    assert_eq!(alpha["latest"], "2.0.0");
    assert_eq!(alpha["compatible"], false);

    let beta = rows.iter().find(|r| r["coord"] == "com.example:beta").unwrap();
    assert_eq!(beta["current"], "0.14.1");
    assert_eq!(beta["wanted"], "0.14.1");
    assert_eq!(beta["latest"], "0.15.0");
    assert_eq!(beta["compatible"], false);

    // With --prerelease: alpha latest becomes 2.1.0-RC1.
    let out = scpm_cmd(ws.path(), cache.path())
        .args(["--json", "outdated", "--prerelease"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    let alpha = doc["outdated"].as_array().unwrap().iter().find(|r| r["coord"] == "com.example::alpha").unwrap();
    assert_eq!(alpha["latest"], "2.1.0-RC1");

    // Text table output.
    let text = String::from_utf8(
        scpm_cmd(ws.path(), cache.path()).arg("outdated").assert().success().get_output().stdout.clone(),
    )
    .unwrap();
    assert!(text.contains("Coordinate") && text.contains("com.example::alpha") && text.contains("1.2.0"), "{text}");
}

#[test]
fn update_reresolves_ranges_and_latest_bumps_manifests() {
    let mut files = HashMap::new();
    add_metadata(&mut files, "com.example", "alpha", &["1.0.0", "1.2.0", "2.0.0"]);
    add_artifact(&mut files, "com.example", "alpha", "1.0.0", None, &[]);
    add_artifact(&mut files, "com.example", "alpha", "1.2.0", None, &[]);
    add_artifact(&mut files, "com.example", "alpha", "2.0.0", None, &[]);
    add_metadata(&mut files, "com.example", "pinned", &["1.0.0", "1.5.0"]);
    add_artifact(&mut files, "com.example", "pinned", "1.0.0", None, &[]);
    add_artifact(&mut files, "com.example", "pinned", "1.5.0", None, &[]);
    let server = Server::maven(files, None);

    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let manifest = ws.path().join("scpm.yaml");
    fs::write(
        &manifest,
        format!(
            "# Update test\nname: app\nscala: none\nlock:\n  systems: [linux-x86_64]\n{}\ndependencies:\n  com.example:alpha: '^1.0.0'\n  com.example:pinned: 1.0.0 # pinned comment\n",
            repo_yaml(&server)
        ),
    )
    .unwrap();
    // Initial lock with alpha at 1.0.0.
    fs::write(
        ws.path().join("scpm-lock.yaml"),
        "lockfileVersion: 2\nsystems: [linux-x86_64]\njdk: '25'\nvariants:\n  app@jvm:\n    specifiers:\n      com.example:alpha:\n        spec: '^1.0.0'\n        version: 1.0.0\n      com.example:pinned:\n        spec: 1.0.0\n        version: 1.0.0\n    inputsHash: sha256:0\n    compileClasspath: []\n    runtimeClasspath: []\n    testCompileClasspath: []\n    testRuntimeClasspath: []\nartifacts: {}\n",
    )
    .unwrap();

    // 1. Default `update --dry-run`: updates in-range `alpha` (1.0.0 -> 1.2.0), leaves `pinned` alone.
    let out = scpm_cmd(ws.path(), cache.path())
        .args(["--json", "update", "--dry-run"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(doc["dryRun"], true);
    let updates = doc["updates"].as_array().unwrap();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0]["coord"], "com.example:alpha");
    assert_eq!(updates[0]["from"], "1.0.0");
    assert_eq!(updates[0]["to"], "1.2.0");

    // 2. `--latest --dry-run` for `pinned`: plans bumping 1.0.0 -> 1.5.0.
    let out = scpm_cmd(ws.path(), cache.path())
        .args(["--json", "update", "--latest", "--dry-run", "com.example:pinned"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(doc["updates"][0]["coord"], "com.example:pinned");
    assert_eq!(doc["updates"][0]["to"], "1.5.0");

    // 3. Real `scpm update` + `scpm update --latest` with resolver sidecar.
    if !resolver_available() {
        return;
    }
    scpm_cmd(ws.path(), cache.path()).args(["update"]).assert().success();
    let lock_text = fs::read_to_string(ws.path().join("scpm-lock.yaml")).unwrap();
    let lock: Value = serde_yaml_ng::from_str(&lock_text).unwrap();
    assert_eq!(lock["variants"]["app@jvm"]["specifiers"]["com.example:alpha"]["version"], "1.2.0");

    scpm_cmd(ws.path(), cache.path()).args(["update", "--latest", "com.example:pinned"]).assert().success();
    let updated_manifest = fs::read_to_string(&manifest).unwrap();
    assert!(updated_manifest.contains("com.example:pinned: 1.5.0 # pinned comment"), "{updated_manifest}");
}

#[test]
fn dedupe_aligns_diverging_versions_and_catalog_references() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("scpm-workspace.yaml"),
        "modules: ['modules/*']\ntoolchain:\n  scala: 3.9.0\ncatalog:\n  com.example:shared: 1.0.0\n",
    )
    .unwrap();
    fs::create_dir_all(ws.path().join("modules/a")).unwrap();
    fs::create_dir_all(ws.path().join("modules/b")).unwrap();
    fs::write(
        ws.path().join("modules/a/scpm.yaml"),
        "# module a\ndependencies:\n  com.example:shared: 1.2.0 # direct override\n  com.example:dup: 2.0.0\n",
    )
    .unwrap();
    fs::write(
        ws.path().join("modules/b/scpm.yaml"),
        "# module b\ndependencies:\n  com.example:shared: catalog\n  com.example:dup: 2.3.0\n",
    )
    .unwrap();

    // Dry run reports actions without writing files.
    let out = scpm_cmd(ws.path(), cache.path())
        .args(["--json", "dedupe", "--dry-run"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(doc["dryRun"], true);
    assert_eq!(doc["actions"].as_array().unwrap().len(), 3);

    // Apply dedupe (--no-lock).
    let out = scpm_cmd(ws.path(), cache.path())
        .args(["--json", "dedupe", "--no-lock"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(doc["dryRun"], false);
    assert_eq!(doc["actions"].as_array().unwrap().len(), 3);

    let ws_yaml = fs::read_to_string(ws.path().join("scpm-workspace.yaml")).unwrap();
    let a_yaml = fs::read_to_string(ws.path().join("modules/a/scpm.yaml")).unwrap();
    assert!(ws_yaml.contains("com.example:shared: 1.2.0"), "{ws_yaml}");
    assert!(a_yaml.contains("com.example:shared: catalog # direct override"), "{a_yaml}");
    assert!(a_yaml.contains("com.example:dup: 2.3.0"), "{a_yaml}");
}

#[test]
fn version_scheme_conflict_policy_error_warn_off_and_override() {
    // Validate config error for unknown policy.versionConflicts value (runs without resolver).
    let bad = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(bad.path().join("scpm.yaml"), "name: bad\nscala: none\npolicy:\n  versionConflicts: bogus\n").unwrap();
    let err =
        String::from_utf8(scpm_cmd(bad.path(), cache.path()).arg("ls").assert().code(2).get_output().stderr.clone())
            .unwrap();
    assert!(err.contains("unknown `policy.versionConflicts` value `bogus`"), "{err}");

    if !resolver_available() {
        return;
    }
    let mut files = HashMap::new();
    add_artifact(&mut files, "com.example", "leaf", "1.0.0", Some("early-semver"), &[]);
    add_artifact(&mut files, "com.example", "leaf", "2.0.0", Some("early-semver"), &[]);
    add_artifact(&mut files, "com.example", "mid", "1.0.0", None, &[("com.example", "leaf", "1.0.0")]);
    let server = Server::maven(files, None);

    let ws = tempfile::tempdir().unwrap();
    let manifest = ws.path().join("scpm.yaml");
    let base = format!(
        "name: conflict\nscala: none\nlock:\n  systems: [linux-x86_64]\n{}\ndependencies:\n  com.example:mid: 1.0.0\n  com.example:leaf: 2.0.0\n",
        repo_yaml(&server)
    );

    // 1. Default policy (`error`): fails with readable diff suggesting `overrides:` in `scpm.yaml`, no lock written.
    fs::write(&manifest, &base).unwrap();
    let err = String::from_utf8(
        scpm_cmd(ws.path(), cache.path()).arg("install").assert().code(1).get_output().stderr.clone(),
    )
    .unwrap();
    assert!(
        err.contains("version conflict") && err.contains("com.example:leaf") && err.contains("early-semver"),
        "{err}"
    );
    assert!(err.contains("overrides:") && err.contains("scpm.yaml"), "{err}");
    assert!(!ws.path().join("scpm-lock.yaml").exists());

    // 2. `policy.versionConflicts: warn`: succeeds with warning.
    fs::write(&manifest, format!("{base}policy:\n  versionConflicts: warn\n")).unwrap();
    let out =
        scpm_cmd(ws.path(), cache.path()).args(["--json", "install"]).assert().success().get_output().stdout.clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    assert!(
        doc["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap_or("").contains("version conflict")),
        "{doc}"
    );

    // 3. `policy.versionConflicts: off`: succeeds with no conflict warning.
    let _ = fs::remove_file(ws.path().join("scpm-lock.yaml"));
    fs::write(&manifest, format!("{base}policy:\n  versionConflicts: off\n")).unwrap();
    let out =
        scpm_cmd(ws.path(), cache.path()).args(["--json", "install"]).assert().success().get_output().stdout.clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    assert!(
        !doc["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap_or("").contains("version conflict")),
        "{doc}"
    );

    // 4. Default policy (`error`) + explicit `overrides:` pin: succeeds cleanly!
    let _ = fs::remove_file(ws.path().join("scpm-lock.yaml"));
    fs::write(&manifest, format!("{base}overrides:\n  com.example:leaf: 2.0.0\n")).unwrap();
    scpm_cmd(ws.path(), cache.path()).arg("install").assert().success();
}

#[test]
fn mcp_dependency_tools_add_remove_outdated_and_update() {
    let mut files = HashMap::new();
    add_metadata(&mut files, "com.example", "alpha_3", &["1.0.0", "1.3.0"]);
    let server = Server::maven(files, None);

    let ws = tempfile::tempdir().unwrap();
    let manifest = ws.path().join("scpm.yaml");
    fs::write(&manifest, format!("# MCP workspace\nname: mcpapp\nscala: 3.9.0\n{}\n", repo_yaml(&server))).unwrap();

    let srv = scpm::mcp::Server::new(ws.path().to_path_buf());

    // tools/list advertises all four new tools.
    let list = srv.handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})).unwrap();
    let names: Vec<&str> =
        list["result"]["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    for expected in ["add_dependency", "remove_dependency", "update", "outdated"] {
        assert!(names.contains(&expected), "missing MCP tool `{expected}` in {names:?}");
    }

    // add_dependency (noLock)
    let reply = srv
        .handle(&json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": "add_dependency", "arguments": {"coord": "com.example::alpha", "version": "1.0.0", "noLock": true}}
        }))
        .unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(reply["result"]["structuredContent"]["added"][0]["version"], "1.0.0");
    assert!(fs::read_to_string(&manifest).unwrap().contains("# MCP workspace"));

    // outdated
    let reply = srv
        .handle(&json!({
            "jsonrpc": "2.0", "id": 3, "method": "tools/call",
            "params": {"name": "outdated", "arguments": {}}
        }))
        .unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(reply["result"]["structuredContent"]["outdated"][0]["latest"], "1.3.0");

    // update (latest + dryRun)
    let reply = srv
        .handle(&json!({
            "jsonrpc": "2.0", "id": 4, "method": "tools/call",
            "params": {"name": "update", "arguments": {"latest": true, "dryRun": true}}
        }))
        .unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(reply["result"]["structuredContent"]["updates"][0]["to"], "1.3.0");

    // remove_dependency (noLock)
    let reply = srv
        .handle(&json!({
            "jsonrpc": "2.0", "id": 5, "method": "tools/call",
            "params": {"name": "remove_dependency", "arguments": {"coord": "com.example::alpha", "noLock": true}}
        }))
        .unwrap();
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert!(!fs::read_to_string(&manifest).unwrap().contains("com.example::alpha"));
}

#[test]
fn renovate_preset_and_lock_fixup_action_are_valid() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");

    // Validate Renovate preset JSON structure and JSONata expressions.
    let preset_path = repo_root.join("integrations/renovate/default.json");
    let preset_text = fs::read_to_string(&preset_path).expect("integrations/renovate/default.json exists");
    let preset: Value = serde_json::from_str(&preset_text).expect("valid JSON");
    assert_eq!(preset["$schema"], "https://docs.renovatebot.com/renovate-schema.json");
    let managers = preset["customManagers"].as_array().expect("customManagers array");
    assert_eq!(managers.len(), 2);
    for mgr in managers {
        assert_eq!(mgr["customType"], "jsonata");
        assert_eq!(mgr["fileFormat"], "yaml");
        assert_eq!(mgr["datasourceTemplate"], "maven");
        let exprs = mgr["matchStrings"].as_array().expect("matchStrings");
        assert!(!exprs.is_empty());
        for expr in exprs {
            let s = expr.as_str().expect("string matchString");
            assert!(s.contains("depName") && s.contains("currentValue"), "{s}");
            // Verify balanced parentheses and braces in the JSONata expression.
            let mut paren = 0i32;
            let mut brace = 0i32;
            let mut bracket = 0i32;
            for c in s.chars() {
                match c {
                    '(' => paren += 1,
                    ')' => paren -= 1,
                    '{' => brace += 1,
                    '}' => brace -= 1,
                    '[' => bracket += 1,
                    ']' => bracket -= 1,
                    _ => {}
                }
                assert!(paren >= 0 && brace >= 0 && bracket >= 0, "unbalanced in {s}");
            }
            assert_eq!((paren, brace, bracket), (0, 0, 0), "unclosed delimiters in {s}");
        }
    }

    // Validate lock-fixup composite GitHub Action YAML structure.
    let action_path = repo_root.join(".github/actions/lock-fixup/action.yml");
    let action_text = fs::read_to_string(&action_path).expect("action.yml exists");
    let action: serde_yaml_ng::Value = serde_yaml_ng::from_str(&action_text).expect("valid YAML");
    assert_eq!(action["runs"]["using"].as_str(), Some("composite"));
    let steps = action["runs"]["steps"].as_sequence().expect("steps sequence");
    assert!(steps.len() >= 3);
    assert!(action_text.contains("CI=false"), "must run scpm install with CI=false");
    assert!(action_text.contains("scpm-lock.yaml"));
}
