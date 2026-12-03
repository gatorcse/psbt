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
    assert!(ws.path().join("scpm-lock.yaml").is_file(), "warn install must write scpm-lock.yaml");

    // 2b. Tightening `warn` -> default (`error`) WITHOUT deleting scpm-lock.yaml must recheck and fail!
    fs::write(&manifest, &base).unwrap();
    let err = String::from_utf8(
        scpm_cmd(ws.path(), cache.path()).arg("install").assert().code(1).get_output().stderr.clone(),
    )
    .unwrap();
    assert!(err.contains("version conflict") && err.contains("com.example:leaf"), "{err}");

    // 3. `policy.versionConflicts: off`: succeeds with no conflict warning.
    fs::write(&manifest, format!("{base}policy:\n  versionConflicts: off\n")).unwrap();
    let out =
        scpm_cmd(ws.path(), cache.path()).args(["--json", "install"]).assert().success().get_output().stdout.clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    assert!(
        !doc["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap_or("").contains("version conflict")),
        "{doc}"
    );

    // 4. Default policy (`error`) + explicit `overrides:` pin: succeeds cleanly!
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
        let patterns = mgr["managerFilePatterns"].as_array().expect("managerFilePatterns");
        assert!(!patterns.is_empty());
        let exprs = mgr["matchStrings"].as_array().expect("matchStrings");
        assert!(!exprs.is_empty());
        for expr in exprs {
            let s = expr.as_str().expect("string matchString");
            assert!(s.contains("depName") && s.contains("currentValue"), "{s}");
            assert!(!s.contains("[0..1]"), "invalid JSONata slice syntax in {s}");
            // Verify balanced delimiters outside single-quoted string literals.
            let mut paren = 0i32;
            let mut brace = 0i32;
            let mut bracket = 0i32;
            let mut in_single = false;
            let mut prev_escape = false;
            for c in s.chars() {
                if in_single {
                    if prev_escape {
                        prev_escape = false;
                    } else if c == '\\' {
                        prev_escape = true;
                    } else if c == '\'' {
                        in_single = false;
                    }
                    continue;
                }
                match c {
                    '\'' => in_single = true,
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
            assert!(!in_single, "unclosed single-quoted literal in {s}");
            assert_eq!((paren, brace, bracket), (0, 0, 0), "unclosed delimiters in {s}");
        }
    }

    // If `node` + `jsonata` are available in the environment, evaluate the real JSONata expressions
    // against fixture documents covering `catalog:`, unknown Scala, JS/Native platforms, and multi-platform.
    let node_eval = std::process::Command::new("node")
        .arg("-e")
        .arg(
            r#"
            let jsonata;
            try { jsonata = require('jsonata'); } catch { process.exit(42); }
            const fs = require('fs');
            const assert = require('assert');
            const preset = JSON.parse(fs.readFileSync(process.argv[1], 'utf8'));
            const modExpr = jsonata(preset.customManagers[0].matchStrings[0]);
            const wsExpr = jsonata(preset.customManagers[1].matchStrings[0]);
            (async () => {
              // 1. `catalog:` (empty name) resolves to catalog.scala, JS platform emits `_sjs1_`.
              const r1 = await modExpr.evaluate({
                scala: 'catalog:',
                platforms: ['js'],
                catalog: { scala: '3.9.0' },
                dependencies: { 'org.typelevel::cats-core': '2.12.0', 'org.slf4j:slf4j-api': 2.0 },
                compilerPlugins: { 'org.scalameta:::plug': '1.0.0' },
              });
              const a1 = Array.isArray(r1) ? r1 : [r1];
              assert(a1.some(x => x.depName === 'org.typelevel:cats-core_sjs1_3' && x.currentValue === '2.12.0'));
              assert(a1.some(x => x.depName === 'org.slf4j:slf4j-api' && x.currentValue === '2'));
              assert(a1.some(x => x.depName === 'org.scalameta:plug_3.9.0' && x.currentValue === '1.0.0'));

              // 2. Module without local `scala` emits plain Java `:` deps and does NOT guess Scala 3 for `::`.
              const r2 = await modExpr.evaluate({
                dependencies: { 'org.typelevel::cats-core': '2.12.0', 'org.slf4j:slf4j-api': '2.0.16' },
              });
              const a2 = Array.isArray(r2) ? r2 : [r2];
              assert.deepStrictEqual(a2, [{ depName: 'org.slf4j:slf4j-api', currentValue: '2.0.16' }]);

              // 3. Multi-platform module skips ambiguous `::` deps while keeping plain Java deps.
              const r3 = await modExpr.evaluate({
                scala: '3.9.0',
                platforms: ['jvm', 'js'],
                dependencies: { 'org.typelevel::cats-core': '2.12.0', 'org.slf4j:slf4j-api': '2.0.16' },
              });
              const a3 = Array.isArray(r3) ? r3 : [r3];
              assert.deepStrictEqual(a3, [{ depName: 'org.slf4j:slf4j-api', currentValue: '2.0.16' }]);

              // 4. Workspace with `toolchain.scala: catalog:` and native preset.
              const r4 = await wsExpr.evaluate({
                toolchain: { scala: 'catalog:' },
                catalog: { scala: '2.13.16', 'org.typelevel::cats-core': '2.12.0' },
                presets: { nat: { platforms: ['native'], dependencies: { 'io.circe::circe-core': '0.14.10' } } },
              });
              const a4 = Array.isArray(r4) ? r4 : [r4];
              assert(a4.some(x => x.depName === 'org.typelevel:cats-core_2.13'));
              assert(a4.some(x => x.depName === 'io.circe:circe-core_native0.5_2.13'));
            })().catch(e => { console.error(e); process.exit(1); });
            "#,
        )
        .arg(&preset_path)
        .output();
    if let Ok(out) = node_eval
        && out.status.code() != Some(42)
    {
        assert!(
            out.status.success(),
            "JSONata evaluation failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Validate lock-fixup composite GitHub Action YAML structure and tag-ref rejection.
    let action_path = repo_root.join(".github/actions/lock-fixup/action.yml");
    let action_text = fs::read_to_string(&action_path).expect("action.yml exists");
    let action: serde_yaml_ng::Value = serde_yaml_ng::from_str(&action_text).expect("valid YAML");
    assert_eq!(action["runs"]["using"].as_str(), Some("composite"));
    let steps = action["runs"]["steps"].as_sequence().expect("steps sequence");
    assert!(steps.len() >= 3);
    assert!(action_text.contains("CI=false"), "must run scpm install with CI=false");
    assert!(action_text.contains("scpm-lock.yaml"));
    assert!(action_text.contains("HEAD:refs/heads/"), "must push explicit refspec for detached HEAD safety");

    // Exercise the guard step's bash script directly to verify tag refs are rejected.
    #[cfg(unix)]
    {
        let guard_script = steps[0]["run"].as_str().expect("guard step run script");
        let tmp = tempfile::tempdir().unwrap();
        let gh_out = tmp.path().join("gh-output");
        fs::write(&gh_out, "").unwrap();
        let status = std::process::Command::new("bash")
            .arg("-c")
            .arg(guard_script)
            .env("GITHUB_OUTPUT", &gh_out)
            .env("BRANCH_PREFIXES", "")
            .env("HEAD_REF", "")
            .env("REF_NAME", "v1.0.0")
            .env("REF_TYPE", "tag")
            .env("FULL_REF", "refs/tags/v1.0.0")
            .status()
            .expect("bash runs");
        assert!(status.success());
        let out_text = fs::read_to_string(&gh_out).unwrap();
        assert!(out_text.contains("allowed=false"), "tag ref must be rejected: {out_text}");
    }
}

#[test]
fn remove_prune_catalog_checks_all_consumers_and_matches_catalog_label() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("scpm-workspace.yaml"),
        "\
modules: ['modules/*']
toolchain:
  scala: 3.9.0
catalog:
  com.example:in-bom: 1.0.0
  com.example:in-preset: 1.0.0
  com.example:in-gen: 1.0.0
  com.example:dual: 1.0.0
catalogs:
  extra:
    com.example:dual: 1.0.0
presets:
  common:
    dependencies:
      com.example:in-preset: catalog
",
    )
    .unwrap();
    fs::create_dir_all(ws.path().join("modules/a")).unwrap();
    fs::create_dir_all(ws.path().join("modules/b")).unwrap();
    fs::write(
        ws.path().join("modules/a/scpm.yaml"),
        "\
dependencies:
  com.example:in-bom: catalog
  com.example:in-preset: catalog
  com.example:in-gen: catalog
  com.example:dual: catalog
testDependencies:
  com.example:dual: catalog:extra
boms:
  com.example:in-bom: catalog
generators:
  codegen:
    tool: com.example:in-gen:catalog
    run: echo hi
",
    )
    .unwrap();
    fs::write(ws.path().join("modules/b/scpm.yaml"), "dependencies:\n  com.example:dual: catalog\n").unwrap();

    // Removing in-bom, in-preset, in-gen with --prune-catalog must NOT prune any of them because
    // BOMs, presets, and generator tools still reference them (both dry-run and apply agree).
    let dry = scpm_cmd(ws.path(), cache.path())
        .args([
            "--json",
            "remove",
            "-m",
            "a",
            "com.example:in-bom",
            "com.example:in-preset",
            "com.example:in-gen",
            "com.example:dual",
            "--prune-catalog",
            "--dry-run",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let dry_doc: Value = serde_json::from_slice(&dry).unwrap();

    let applied = scpm_cmd(ws.path(), cache.path())
        .args([
            "--json",
            "remove",
            "-m",
            "a",
            "com.example:in-bom",
            "com.example:in-preset",
            "com.example:in-gen",
            "com.example:dual",
            "--prune-catalog",
            "--no-lock",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let app_doc: Value = serde_json::from_slice(&applied).unwrap();
    assert_eq!(dry_doc["removed"], app_doc["removed"], "dry-run and apply must match identically");

    let ws_yaml = fs::read_to_string(ws.path().join("scpm-workspace.yaml")).unwrap();
    assert!(ws_yaml.contains("com.example:in-bom: 1.0.0"), "BOM consumer must keep catalog entry: {ws_yaml}");
    assert!(ws_yaml.contains("com.example:in-preset: 1.0.0"), "preset consumer must keep catalog entry: {ws_yaml}");
    assert!(
        ws_yaml.contains("com.example:in-gen: 1.0.0"),
        "generator tool consumer must keep catalog entry: {ws_yaml}"
    );
    assert!(ws_yaml.contains("com.example:dual: 1.0.0"), "module b must keep default catalog entry: {ws_yaml}");
    assert!(!ws_yaml.contains("extra:"), "unused named catalog `extra` must be pruned: {ws_yaml}");

    // Only the `catalog:extra` removal gets `prunedCatalog: "extra"`; the default catalog removal gets none!
    let rows = app_doc["removed"].as_array().unwrap();
    let dual_compile = rows.iter().find(|r| r["coord"] == "com.example:dual" && r["scope"] == "compile").unwrap();
    let dual_test = rows.iter().find(|r| r["coord"] == "com.example:dual" && r["scope"] == "test").unwrap();
    assert!(dual_compile.get("prunedCatalog").is_none(), "default catalog was not pruned: {dual_compile}");
    assert_eq!(dual_test["prunedCatalog"], "extra");
}

#[test]
fn update_latest_updates_boms_respects_shared_catalog_consumers_and_manifest_baseline() {
    let mut files = HashMap::new();
    // Shared catalog dep: Scala 3 has 2.0.0, Scala 2.13 only goes up to 1.5.0.
    add_metadata(&mut files, "com.example", "shared_3", &["1.0.0", "1.5.0", "2.0.0"]);
    add_metadata(&mut files, "com.example", "shared_2.13", &["1.0.0", "1.5.0"]);
    add_metadata(&mut files, "com.example", "my-bom", &["1.0.0", "1.4.0"]);
    add_metadata(&mut files, "com.example", "ahead", &["1.0.0", "1.5.0"]);
    add_metadata(&mut files, "com.example", "preset-lib", &["1.0.0", "2.0.0"]);
    let server = Server::maven(files, None);

    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("scpm-workspace.yaml"),
        format!(
            "\
modules: ['modules/*']
{}
catalog:
  com.example::shared: 1.0.0
presets:
  base:
    dependencies:
      com.example:preset-lib: 1.0.0
",
            repo_yaml(&server)
        ),
    )
    .unwrap();
    fs::create_dir_all(ws.path().join("modules/a")).unwrap();
    fs::create_dir_all(ws.path().join("modules/b")).unwrap();
    fs::write(
        ws.path().join("modules/a/scpm.yaml"),
        "\
scala: 3.9.0
extends: [base]
dependencies:
  com.example::shared: catalog
  com.example:ahead: 2.0.0
boms:
  com.example:my-bom: 1.0.0
",
    )
    .unwrap();
    fs::write(
        ws.path().join("modules/b/scpm.yaml"),
        "\
scala: 2.13.16
dependencies:
  com.example::shared: catalog
",
    )
    .unwrap();
    // Stale lock says `ahead` was 1.0.0 while manifest is already 2.0.0.
    fs::write(
        ws.path().join("scpm-lock.yaml"),
        "\
lockfileVersion: 2
systems: [linux-x86_64]
jdk: '25'
variants:
  a@jvm-3:
    specifiers:
      com.example::shared:
        spec: catalog
        version: 1.0.0
      com.example:ahead:
        spec: 1.0.0
        version: 1.0.0
      com.example:my-bom:
        spec: 1.0.0
        version: 1.0.0
      com.example:preset-lib:
        spec: 1.0.0
        version: 1.0.0
    inputsHash: sha256:0
    compileClasspath: []
    runtimeClasspath: []
    testCompileClasspath: []
    testRuntimeClasspath: []
  b@jvm-2.13:
    specifiers:
      com.example::shared:
        spec: catalog
        version: 1.0.0
    inputsHash: sha256:0
    compileClasspath: []
    runtimeClasspath: []
    testCompileClasspath: []
    testRuntimeClasspath: []
artifacts: {}
",
    )
    .unwrap();

    // Run `update --latest --dry-run -F a`:
    let out = scpm_cmd(ws.path(), cache.path())
        .args(["--json", "update", "--latest", "--dry-run", "-F", "a"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    let updates = doc["updates"].as_array().unwrap();

    // 1. Shared catalog entry must choose 1.5.0 (common to BOTH `a@jvm-3` AND `b@jvm-2.13` outside `-F`), not 2.0.0!
    let shared = updates.iter().find(|u| u["coord"] == "com.example::shared").expect("shared update");
    assert_eq!(shared["to"], "1.5.0", "must pick highest common version across all consumers: {shared}");
    let shared_variants = shared["variants"].as_array().unwrap();
    assert!(shared_variants.iter().any(|v| v == "a@jvm-3") && shared_variants.iter().any(|v| v == "b@jvm-2.13"));

    // 2. Module BOM under `boms:` is planned and editable.
    let bom = updates.iter().find(|u| u["coord"] == "com.example:my-bom").expect("BOM update");
    assert_eq!(bom["to"], "1.4.0");
    assert!(bom["location"].as_str().unwrap().contains("boms"), "{bom}");

    // 3. `ahead` (manifest exact 2.0.0, stale lock 1.0.0, repo max 1.5.0) must NOT downgrade!
    assert!(!updates.iter().any(|u| u["coord"] == "com.example:ahead"), "must not downgrade ahead: {updates:?}");

    // 4. Preset-inherited `preset-lib` must NOT produce a fake "Updated" row; emits warning instead.
    assert!(!updates.iter().any(|u| u["coord"] == "com.example:preset-lib"), "preset dep is uneditable: {updates:?}");
    let warnings = doc["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| w.as_str().unwrap_or("").contains("com.example:preset-lib")),
        "expected uneditable warning: {warnings:?}"
    );
}

#[test]
fn dedupe_guards_ranged_catalog_supports_numeric_detailed_version_and_warns_corrupt_lock() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("scpm-workspace.yaml"),
        "\
modules: ['modules/*']
toolchain:
  scala: 3.9.0
catalog:
  com.example:ranged: '^1.0.0'
",
    )
    .unwrap();
    fs::create_dir_all(ws.path().join("modules/a")).unwrap();
    fs::create_dir_all(ws.path().join("modules/b")).unwrap();
    fs::write(
        ws.path().join("modules/a/scpm.yaml"),
        "\
dependencies:
  com.example:ranged: 2.0.0
  com.example:num:
    version: 2
    transitive: false
",
    )
    .unwrap();
    fs::write(
        ws.path().join("modules/b/scpm.yaml"),
        "\
dependencies:
  com.example:ranged: 1.2.0
  com.example:num: 3
",
    )
    .unwrap();
    // Corrupt lockfile must surface a warning, not silently return empty duplicates.
    fs::write(ws.path().join("scpm-lock.yaml"), "lockfileVersion: [invalid yaml\n").unwrap();

    let out = scpm_cmd(ws.path(), cache.path())
        .args(["--json", "dedupe", "--no-lock"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    let warnings = doc["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| w.as_str().unwrap_or("").contains("does not include `2.0.0`")),
        "expected catalog constraint conflict warning: {warnings:?}"
    );
    assert!(
        warnings.iter().any(|w| w.as_str().unwrap_or("").contains("cannot read scpm-lock.yaml")),
        "expected corrupt lockfile warning: {warnings:?}"
    );

    let a_yaml = fs::read_to_string(ws.path().join("modules/a/scpm.yaml")).unwrap();
    let b_yaml = fs::read_to_string(ws.path().join("modules/b/scpm.yaml")).unwrap();
    // Module A keeps its 2.0.0 direct pin (not downgraded to `^1.0.0`), while its detailed numeric `2` bumped to `3`!
    assert!(a_yaml.contains("com.example:ranged: 2.0.0"), "{a_yaml}");
    assert!(a_yaml.contains("version: 3"), "{a_yaml}");
    // Module B's 1.2.0 is inside `^1.0.0`, so it aligned to `catalog`.
    assert!(b_yaml.contains("com.example:ranged: catalog"), "{b_yaml}");
}

#[test]
fn add_requires_common_release_across_variants_and_surfaces_metadata_errors() {
    let mut files = HashMap::new();
    // Disjoint versions across 2.13 and 3: no common release exists.
    add_metadata(&mut files, "com.example", "disjoint_2.13", &["1.0.0"]);
    add_metadata(&mut files, "com.example", "disjoint_3", &["2.0.0"]);
    // Invalid XML triggers metadata read failure on 3 while 2.13 succeeds.
    add_metadata(&mut files, "com.example", "broken_2.13", &["1.0.0"]);
    files.insert("/maven/com/example/broken_3/maven-metadata.xml".into(), b"<metadata><unclosed".to_vec());
    let server = Server::maven(files, None);

    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(ws.path().join("scpm.yaml"), format!("name: cross\nscala: [2.13.16, 3.9.0]\n{}\n", repo_yaml(&server)))
        .unwrap();

    // Disjoint variants: must error instead of picking from the union.
    let err1 = String::from_utf8(
        scpm_cmd(ws.path(), cache.path())
            .args(["add", "com.example::disjoint", "--no-lock"])
            .assert()
            .code(1)
            .get_output()
            .stderr
            .clone(),
    )
    .unwrap();
    assert!(err1.contains("no common non-prerelease version"), "{err1}");

    // Metadata error on one variant: must fail with metadata lookup failure, not silently ignore that variant.
    let err2 = String::from_utf8(
        scpm_cmd(ws.path(), cache.path())
            .args(["add", "com.example::broken", "--no-lock"])
            .assert()
            .code(1)
            .get_output()
            .stderr
            .clone(),
    )
    .unwrap();
    assert!(err2.contains("metadata lookup failed"), "{err2}");
}

#[test]
fn outdated_keeps_named_catalogs_separate_and_reports_unchecked_dependencies() {
    let mut files = HashMap::new();
    add_metadata(&mut files, "com.example", "lib", &["1.0.0", "1.2.0"]);
    // `com.example:missing` intentionally has no metadata (404).
    let server = Server::maven(files, None);

    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("scpm-workspace.yaml"),
        format!(
            "\
modules: ['modules/*']
toolchain:
  scala: 3.9.0
{}
catalogs:
  c1:
    com.example:lib: 1.0.0
  c2:
    com.example:lib: 1.0.0
",
            repo_yaml(&server)
        ),
    )
    .unwrap();
    fs::create_dir_all(ws.path().join("modules/a")).unwrap();
    fs::create_dir_all(ws.path().join("modules/b")).unwrap();
    fs::write(
        ws.path().join("modules/a/scpm.yaml"),
        "dependencies:\n  com.example:lib: catalog:c1\n  com.example:missing: 0.1.0\n",
    )
    .unwrap();
    fs::write(ws.path().join("modules/b/scpm.yaml"), "dependencies:\n  com.example:lib: catalog:c2\n").unwrap();

    let out =
        scpm_cmd(ws.path(), cache.path()).args(["--json", "outdated"]).assert().success().get_output().stdout.clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    let rows = doc["outdated"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "c1 and c2 must not be merged: {rows:?}");
    assert!(rows.iter().any(|r| r["catalog"] == "c1"));
    assert!(rows.iter().any(|r| r["catalog"] == "c2"));

    let unchecked = doc["unchecked"].as_array().expect("unchecked array present");
    assert_eq!(unchecked.len(), 1);
    assert_eq!(unchecked[0]["coord"], "com.example:missing");

    let text = String::from_utf8(
        scpm_cmd(ws.path(), cache.path()).arg("outdated").assert().success().get_output().stdout.clone(),
    )
    .unwrap();
    assert!(text.contains("Unchecked dependencies") && text.contains("com.example:missing"), "{text}");
}

#[test]
fn outdated_reports_unlocked_ranges_as_unchecked() {
    let mut files = HashMap::new();
    add_metadata(&mut files, "com.example", "ranged", &["1.0.0", "1.2.0"]);
    add_metadata(&mut files, "com.example", "exact", &["1.0.0", "1.1.0"]);
    let server = Server::maven(files, None);

    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("scpm.yaml"),
        format!(
            "name: app\nscala: none\n{}\ndependencies:\n  com.example:ranged: '^1.0.0'\n  com.example:exact: 1.0.0\n",
            repo_yaml(&server)
        ),
    )
    .unwrap();

    // No scpm-lock.yaml: `com.example:ranged` has no locked version and must appear in `unchecked`.
    let out =
        scpm_cmd(ws.path(), cache.path()).args(["--json", "outdated"]).assert().success().get_output().stdout.clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    let unchecked = doc["unchecked"].as_array().expect("unchecked array present");
    assert_eq!(unchecked.len(), 1, "{doc}");
    assert_eq!(unchecked[0]["coord"], "com.example:ranged");
    assert!(unchecked[0].get("current").is_none(), "unlocked range must omit `current`: {unchecked:?}");
    assert!(
        unchecked[0]["reason"].as_str().unwrap_or("").contains("no locked version for this range"),
        "{unchecked:?}"
    );
}

#[test]
fn add_catalog_preserves_existing_pin_and_direct_stays_scoped_to_module() {
    let mut files = HashMap::new();
    add_metadata(&mut files, "com.example", "shared_3", &["1.0.0", "2.0.0"]);
    add_metadata(&mut files, "com.example", "shared_2.13", &["1.0.0"]);
    add_metadata(&mut files, "com.example", "direct_3", &["3.0.0"]);
    let server = Server::maven(files, None);

    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("scpm-workspace.yaml"),
        format!("modules: ['modules/*']\n{}\ncatalog:\n  com.example::shared: 1.0.0\n", repo_yaml(&server)),
    )
    .unwrap();
    fs::create_dir_all(ws.path().join("modules/a")).unwrap();
    fs::create_dir_all(ws.path().join("modules/b")).unwrap();
    fs::write(ws.path().join("modules/a/scpm.yaml"), "scala: 3.9.0\n").unwrap();
    fs::write(ws.path().join("modules/b/scpm.yaml"), "scala: 2.13.16\ndependencies:\n  com.example::shared: catalog\n")
        .unwrap();

    // Adding `com.example::shared --catalog` with omitted version must preserve the existing `1.0.0`
    // catalog pin instead of overwriting it with Scala-3-only `2.0.0`.
    scpm_cmd(ws.path(), cache.path())
        .args(["add", "-m", "a", "com.example::shared", "--catalog", "--no-lock"])
        .assert()
        .success();
    let ws_yaml = fs::read_to_string(ws.path().join("scpm-workspace.yaml")).unwrap();
    let a_yaml = fs::read_to_string(ws.path().join("modules/a/scpm.yaml")).unwrap();
    assert!(ws_yaml.contains("com.example::shared: 1.0.0"), "existing catalog pin must be preserved: {ws_yaml}");
    assert!(a_yaml.contains("com.example::shared: catalog"), "{a_yaml}");

    // Direct addition stays scoped to target module `a`.
    scpm_cmd(ws.path(), cache.path()).args(["add", "-m", "a", "com.example::direct", "--no-lock"]).assert().success();
    let a_yaml = fs::read_to_string(ws.path().join("modules/a/scpm.yaml")).unwrap();
    assert!(a_yaml.contains("com.example::direct: 3.0.0"), "{a_yaml}");
}

#[test]
fn update_provenance_wide_range_latest_and_filtered_shared_catalog() {
    let mut files = HashMap::new();
    add_metadata(&mut files, "com.example", "overridden_2.13", &["1.0.0", "1.5.0"]);
    add_metadata(&mut files, "com.example", "overridden_3", &["1.0.0", "1.5.0", "2.0.0"]);
    add_metadata(&mut files, "com.example", "wide", &["1.0.0", "2.0.0"]);
    add_artifact(&mut files, "com.example", "wide", "1.0.0", None, &[]);
    add_artifact(&mut files, "com.example", "wide", "2.0.0", None, &[]);
    add_metadata(&mut files, "com.example", "shared", &["1.0.0", "1.2.0"]);
    let server = Server::maven(files, None);

    // 1. Variant override provenance: `update --latest -F app@jvm-3` must NOT edit base `dependencies`.
    let ws1 = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(
        ws1.path().join("scpm.yaml"),
        format!(
            "\
name: app
scala: [2.13.16, 3.9.0]
{}
dependencies:
  com.example::overridden: 1.0.0
variants:
  '3':
    dependencies:
      com.example::overridden: 1.5.0
",
            repo_yaml(&server)
        ),
    )
    .unwrap();
    let out = scpm_cmd(ws1.path(), cache.path())
        .args(["--json", "update", "--latest", "--dry-run", "-F", "app@jvm-3"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    assert!(doc["updates"].as_array().unwrap().is_empty(), "variant override must not edit base: {doc}");
    assert!(
        doc["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap_or("").contains("variant override `3`")),
        "expected variant override warning: {doc}"
    );

    // 2. Wide range already permitting `--latest` version (`>=1.0.0 <3.0.0`, locked at 1.0.0, latest 2.0.0)
    // must plan a lockfile update instead of dropping it in `edited == prev`.
    let ws2 = tempfile::tempdir().unwrap();
    fs::write(
        ws2.path().join("scpm.yaml"),
        format!(
            "name: app\nscala: none\nlock:\n  systems: [linux-x86_64]\n{}\ndependencies:\n  com.example:wide: '>=1.0.0 <3.0.0'\n",
            repo_yaml(&server)
        ),
    )
    .unwrap();
    fs::write(
        ws2.path().join("scpm-lock.yaml"),
        "lockfileVersion: 2\nsystems: [linux-x86_64]\njdk: '25'\nvariants:\n  app@jvm:\n    specifiers:\n      com.example:wide:\n        spec: '>=1.0.0 <3.0.0'\n        version: 1.0.0\n    inputsHash: sha256:0\n    compileClasspath: []\n    runtimeClasspath: []\n    testCompileClasspath: []\n    testRuntimeClasspath: []\nartifacts: {}\n",
    )
    .unwrap();
    let out = scpm_cmd(ws2.path(), cache.path())
        .args(["--json", "update", "--latest", "--dry-run"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    let ups = doc["updates"].as_array().unwrap();
    assert_eq!(ups.len(), 1, "wide range must not be dropped: {doc}");
    assert_eq!(ups[0]["coord"], "com.example:wide");
    assert_eq!(ups[0]["to"], "2.0.0");

    if resolver_available() {
        let before_manifest = fs::read_to_string(ws2.path().join("scpm.yaml")).unwrap();
        scpm_cmd(ws2.path(), cache.path()).args(["update", "--latest"]).assert().success();
        assert_eq!(fs::read_to_string(ws2.path().join("scpm.yaml")).unwrap(), before_manifest);
        let lock_text = fs::read_to_string(ws2.path().join("scpm-lock.yaml")).unwrap();
        let lock: Value = serde_yaml_ng::from_str(&lock_text).unwrap();
        assert_eq!(lock["variants"]["app@jvm"]["specifiers"]["com.example:wide"]["version"], "2.0.0");
    }

    // 3. Filtered `scpm update -F a` (non-`--latest`) must not perturb unselected `b@jvm-3`
    // sharing the same catalog selection key.
    let ws3 = tempfile::tempdir().unwrap();
    fs::write(
        ws3.path().join("scpm-workspace.yaml"),
        format!(
            "modules: ['modules/*']\ntoolchain:\n  scala: 3.9.0\n{}\ncatalog:\n  com.example:shared: '^1.0.0'\n",
            repo_yaml(&server)
        ),
    )
    .unwrap();
    fs::create_dir_all(ws3.path().join("modules/a")).unwrap();
    fs::create_dir_all(ws3.path().join("modules/b")).unwrap();
    fs::write(ws3.path().join("modules/a/scpm.yaml"), "dependencies:\n  com.example:shared: catalog\n").unwrap();
    fs::write(ws3.path().join("modules/b/scpm.yaml"), "dependencies:\n  com.example:shared: catalog\n").unwrap();
    fs::write(
        ws3.path().join("scpm-lock.yaml"),
        "\
lockfileVersion: 2
systems: [linux-x86_64]
jdk: '25'
catalogs:
  default/com.example:shared@jvm-java:
    range: '^1.0.0'
    version: 1.0.0
variants:
  a@jvm-3:
    specifiers:
      com.example:shared:
        spec: catalog
        version: 1.0.0
    inputsHash: sha256:0
    compileClasspath: []
    runtimeClasspath: []
    testCompileClasspath: []
    testRuntimeClasspath: []
  b@jvm-3:
    specifiers:
      com.example:shared:
        spec: catalog
        version: 1.0.0
    inputsHash: sha256:0
    compileClasspath: []
    runtimeClasspath: []
    testCompileClasspath: []
    testRuntimeClasspath: []
artifacts: {}
",
    )
    .unwrap();
    let out = scpm_cmd(ws3.path(), cache.path())
        .args(["--json", "update", "--dry-run", "-F", "a"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    assert!(doc["updates"].as_array().unwrap().is_empty(), "shared catalog must not update unselected b@jvm-3: {doc}");
    assert!(
        doc["warnings"].as_array().unwrap().iter().any(|w| w.as_str().unwrap_or("").contains("b@jvm-3")),
        "expected warning naming unselected consumer b@jvm-3: {doc}"
    );
}

#[test]
fn repo_config_error_exits_2_with_config_json_kind_for_install_and_ci() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("scpm.yaml"),
        "\
name: badrepo
scala: none
repositories:
  - id: bad
    url: http://127.0.0.1:9/maven/
    credentials:
      user: env:TEST_USER
      password: env:TEST_PASS
",
    )
    .unwrap();

    for sub in ["install", "ci"] {
        let out = scpm_cmd(ws.path(), cache.path()).args(["--json", sub]).assert().code(2).get_output().stdout.clone();
        let doc: Value = serde_json::from_slice(&out).expect("single JSON error doc");
        assert_eq!(doc["ok"], false, "{sub}: {doc}");
        assert_eq!(doc["error"]["kind"], "config", "{sub}: {doc}");
    }
}
