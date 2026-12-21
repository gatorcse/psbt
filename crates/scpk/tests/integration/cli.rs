//! End-to-end tests of the `scpk` binary against fixture workspaces.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::Value;

use crate::{support, test_cache};

fn java_available() -> bool {
    let has_java = scpk_jvm::worker::java().is_ok();
    if !has_java {
        support::skip("needs a JDK");
        return false;
    }
    true
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

fn scpk(dir: &Path) -> Command {
    let mut cmd = Command::cargo_bin("scpk").unwrap();
    // Never the developer's own machine settings: an empty user config.
    let config = test_cache::empty_user_config();
    cmd.arg("-C").arg(dir).env("SCPK_CONFIG", config).env("SCPK_AOT_DIR", test_cache::aot_dir());
    cmd
}

fn stdout(dir: &Path, args: &[&str]) -> String {
    let out = scpk(dir).args(args).assert().success().get_output().stdout.clone();
    String::from_utf8(out).unwrap()
}

fn json(dir: &Path, args: &[&str]) -> Value {
    let mut all = vec!["--json"];
    all.extend_from_slice(args);
    serde_json::from_str(&stdout(dir, &all)).unwrap()
}

/// Writes `files` (path, contents) into a fresh temporary directory.
fn workspace(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (path, contents) in files {
        let path = dir.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }
    dir
}

/// Runs git in `dir`, asserting success.
fn git(dir: &Path, args: &[&str]) {
    let ok = StdCommand::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", dir)
        .output()
        .unwrap()
        .status
        .success();
    assert!(ok, "git {args:?}");
}

/// Makes `dir` a git repository with everything committed on `main`.
fn git_init(dir: &Path) {
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", "init"]);
}

/// Variant ids selected by `ls` with `args`, run in `dir`.
fn ls_ids(dir: &Path, args: &[&str]) -> Vec<String> {
    let mut all = vec!["ls"];
    all.extend_from_slice(args);
    json(dir, &all).as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap().to_string()).collect()
}

/// Runs scpk expecting a configuration error; returns stderr.
fn config_error(dir: &Path, args: &[&str]) -> String {
    let out = scpk(dir).args(args).assert().code(2).get_output().stderr.clone();
    String::from_utf8(out).unwrap()
}

const WS: &str = "toolchain: {scala: '3.9.0'}\nmodules: ['modules/*']\n";

#[test]
fn ls_lists_variants() {
    let out = stdout(&fixture("basic"), &["ls"]);
    assert_eq!(
        out,
        "\
cli@jvm-3      apps/cli
core@jvm-3     modules/core
core@jvm-2.13  modules/core
javalib@jvm    modules/javalib
util@jvm-3     modules/util
util@jvm-2.13  modules/util
"
    );
}

#[test]
fn ls_works_from_a_module_subdirectory() {
    let out = stdout(&fixture("basic").join("modules/core/src"), &["ls", "-F", "javalib"]);
    assert_eq!(out, "javalib@jvm  modules/javalib\n");
}

#[test]
fn graph_text_is_dependency_ordered() {
    let out = stdout(&fixture("basic"), &["graph", "-F", "cli..."]);
    assert_eq!(
        out,
        "\
javalib@jvm
util@jvm-3
core@jvm-3 → util@jvm-3
cli@jvm-3 → core@jvm-3, javalib@jvm, util@jvm-3 (test)
"
    );
}

#[test]
fn graph_dot_marks_test_edges() {
    let out = stdout(&fixture("basic"), &["graph", "--format", "dot", "-F", "cli..."]);
    assert!(out.contains("\"cli@jvm-3\" -> \"util@jvm-3\" [style=dashed];"), "{out}");
}

#[test]
fn config_applies_presets_catalogs_and_variant_overrides() {
    let v = json(&fixture("basic"), &["config", "core@jvm-2.13"]);
    let core = &v[0];
    assert_eq!(core["id"], "core@jvm-2.13");
    assert_eq!(core["scala"]["full"], "2.13.18");
    // strict extends library: library's options first, then strict's, then the variant's.
    assert_eq!(core["scalacOptions"], serde_json::json!(["-deprecation", "-feature", "-Werror", "-Xsource:3"]));
    let deps = core["dependencies"].as_array().unwrap();
    let find = |coord: &str| deps.iter().find(|d| d["coord"] == coord).unwrap_or_else(|| panic!("{coord} missing"));
    assert_eq!(find("org.typelevel::cats-core")["version"], "2.12.0");
    assert_eq!(
        find("org.typelevel::cats-core")["source"],
        serde_json::json!([
            {"kind": "inline", "declared": "catalog:scala213"},
            {"kind": "catalog", "name": "scala213", "declared": "2.12.0"}
        ])
    );
    assert_eq!(find("io.circe::circe-core")["version"], "0.14.10");
    assert_eq!(find("io.circe::circe-core")["source"], serde_json::json!([{"kind": "inline", "declared": "0.14.10"}]));
    assert_eq!(find("com.google.guava:guava")["exclude"], serde_json::json!(["com.google.code.findbugs:jsr305"]));
    assert_eq!(find("org.scalameta::munit")["scope"], "test");
    assert_eq!(core["workspaceDependencies"], serde_json::json!([{"scope": "compile", "module": "util"}]));
    assert!(
        core["sources"].as_array().unwrap().contains(&Value::from("modules/core/src/main/scala-2.13")),
        "existing version-specific source dirs are added: {}",
        core["sources"]
    );
    assert_eq!(core["publish"], true);
    assert_eq!(core["versionScheme"], "early-semver");

    let scala3 = json(&fixture("basic"), &["config", "core@jvm-3"]);
    assert_eq!(scala3[0]["scalacOptions"], serde_json::json!(["-deprecation", "-feature", "-Werror"]));
}

#[test]
fn java_only_modules_have_no_scala() {
    let v = json(&fixture("basic"), &["config", "javalib"]);
    assert_eq!(v[0]["id"], "javalib@jvm");
    assert_eq!(v[0]["scala"], Value::Null);
    assert_eq!(v[0]["javacOptions"], serde_json::json!(["-Xlint:all"]));
}

#[test]
fn filters_follow_the_graph() {
    let ids = |args: &[&str]| -> Vec<String> {
        let mut all = vec!["ls"];
        all.extend_from_slice(args);
        json(&fixture("basic"), &all)
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(ids(&["-F", "core^..."]), vec!["util@jvm-3", "util@jvm-2.13"]);
    assert_eq!(ids(&["-F", "...^util@jvm-3"]), vec!["cli@jvm-3", "core@jvm-3"]);
    assert_eq!(ids(&["-F", "{apps/cli}"]), vec!["cli@jvm-3"]);
    assert_eq!(ids(&["-F", "./modules/**", "-F", "!*@*-2.13", "-F", "!util"]), vec!["core@jvm-3", "javalib@jvm"]);
    assert_eq!(ids(&["-F", "*@*-2.13"]), vec!["core@jvm-2.13", "util@jvm-2.13"]);
}

#[test]
fn unmatched_filter_is_a_usage_error() {
    scpk(&fixture("basic"))
        .args(["ls", "-F", "nope"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("matches nothing"));
}

#[test]
fn config_preserves_scoped_versions() {
    let dir = workspace(&[
        (
            "scpk-workspace.yaml",
            "modules: ['modules/*']\ntoolchain:\n  scala: 3.9.0\ncatalog:\n  org.typelevel::cats-core: 2.13.0\n",
        ),
        (
            "modules/a/scpk.yaml",
            "dependencies:\n  org.typelevel::cats-core: catalog\ntestDependencies:\n  org.typelevel::cats-core: 2.12.0\n",
        ),
    ]);
    let cfg = json(dir.path(), &["config", "a@jvm-3"]);
    let deps = cfg[0]["dependencies"].as_array().unwrap();
    assert_eq!(deps.len(), 2);
    assert_eq!(deps[0]["scope"], "compile");
    assert_eq!(deps[0]["version"], "2.13.0");
    assert_eq!(deps[1]["scope"], "test");
    assert_eq!(deps[1]["version"], "2.12.0");
}

#[test]
fn why_rejects_invalid_filters_before_install() {
    let dir = workspace(&[("scpk.yaml", "name: lib\nscala: none\n")]);
    scpk(dir.path())
        .args(["why", "com.example:hello", "-F", "nope"])
        .env_remove("CI")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("matches nothing"));
    assert!(!dir.path().join(".scpk/install.lock").exists());
    assert!(!dir.path().join("scpk-lock.yaml").exists());
}

#[test]
fn classpath_targets_respect_the_global_filter() {
    // Both checks fail before anything is installed, so no coursier or network is needed.
    scpk(&fixture("basic"))
        .args(["classpath", "core@jvm-3", "-F", "!core"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("`core@jvm-3` is excluded by --filter"));
    // The filter narrows an ambiguous target to one variant, which then needs a lock (frozen in CI).
    scpk(&fixture("basic")).args(["classpath", "core", "-F", "!*@*-2.13"]).env("CI", "true").assert().code(1).stderr(
        predicate::str::contains("scpk-lock.yaml is out of date").and(predicate::str::contains("matches").not()),
    );
}

#[test]
fn ci_fails_on_a_stale_lock_and_names_the_variant() {
    if !java_available() {
        return;
    }
    let dir = workspace(&[
        ("scpk-workspace.yaml", "modules: ['modules/*']\n"),
        ("modules/a/scpk.yaml", "scala: none\n"),
        ("modules/b/scpk.yaml", "scala: none\n"),
    ]);
    let bin = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let ci_scpk = || {
        let mut cmd = scpk(dir.path());
        cmd.env("SCPK_TEST_SKIP_BOOT", "1")
            .env("COURSIER_CACHE", cache.path())
            .env_remove("CI")
            .env_remove("GITHUB_ACTIONS");
        cmd
    };
    // No lock at all: every variant is out of date, and `ci` never re-locks.
    ci_scpk().arg("ci").assert().code(1).stderr(
        predicate::str::contains("scpk-lock.yaml is out of date for: a@jvm, b@jvm")
            .and(predicate::str::contains("ci: FAILED")),
    );
    assert!(!dir.path().join("scpk-lock.yaml").exists());

    ci_scpk().arg("install").assert().success();
    fs::write(dir.path().join("modules/b/scpk.yaml"), "scala: none\ndependencies:\n  org.slf4j:slf4j-api: 2.0.17\n")
        .unwrap();
    let lock = fs::read_to_string(dir.path().join("scpk-lock.yaml")).unwrap();
    // A report left by an earlier run is cleared, so it's never taken for this run's.
    let old_report = dir.path().join(".scpk/out/a@jvm/test-reports/junit.xml");
    fs::create_dir_all(old_report.parent().unwrap()).unwrap();
    fs::write(&old_report, "<testsuites/>").unwrap();
    // Text: the error names only the stale variant, then the one summary line.
    ci_scpk().arg("ci").assert().code(1).stderr(
        predicate::str::contains("scpk-lock.yaml is out of date for: b@jvm\n")
            .and(predicate::str::contains("help: run `scpk install` and commit the result"))
            .and(predicate::str::contains("ci: FAILED")),
    );
    assert!(!old_report.exists(), "the last run's report is gone");
    // JSON: one summary document, with the error in it.
    let out = ci_scpk().args(["--json", "ci"]).assert().code(1).get_output().stdout.clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(doc["command"], "ci");
    assert_eq!(doc["ok"], false);
    assert!(support::error_message(&doc, "command").contains("out of date for: b@jvm\n"), "{doc:#}");
    assert_eq!(doc["tasks"], serde_json::json!([]), "nothing is compiled after a failed install");
    assert_eq!(doc["errors"], 0, "counts compiler diagnostics");
    assert!(doc["durationMs"].is_u64());
    assert_eq!(doc["tests"]["failed"], 0);
    let out = ci_scpk().args(["--json", "install", "--frozen"]).assert().code(1).get_output().stdout.clone();
    let install: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(install["error"], doc["error"]);
    // One run in the event log, and the lock is untouched.
    let log = fs::read_to_string(dir.path().join(".scpk/runs/latest.ndjson")).unwrap();
    let events: Vec<Value> = log.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(events.len(), 2, "{log}");
    assert_eq!(events[0]["t"], "run.start");
    assert_eq!(events[0]["command"], "ci");
    assert_eq!(events[1]["t"], "run.end");
    assert_eq!(fs::read_to_string(dir.path().join("scpk-lock.yaml")).unwrap(), lock);
    // With the lock up to date again, a run that fails after the install (here: no JDK) clears
    // the last run's report too.
    fs::write(dir.path().join("modules/b/scpk.yaml"), "scala: none\n").unwrap();
    fs::create_dir_all(old_report.parent().unwrap()).unwrap();
    fs::write(&old_report, "<testsuites/>").unwrap();
    let missing = bin.path().join("no-such-java");
    ci_scpk()
        .arg("ci")
        .env("SCPK_JAVA", &missing)
        .assert()
        .code(1)
        .stderr(predicate::str::contains("no-such-java").and(predicate::str::contains("ci: FAILED")));
    assert!(!old_report.exists(), "a run that fails after the install leaves no report from before");
}

#[cfg(unix)]
#[test]
fn ci_github_actions_emits_error_annotations_for_stale_and_missing_lock() {
    if !java_available() {
        return;
    }
    let dir = workspace(&[
        ("scpk-workspace.yaml", "modules: ['modules/*']\n"),
        ("modules/a/scpk.yaml", "scala: none\n"),
        ("modules/b/scpk.yaml", "scala: none\n"),
    ]);
    let cache = tempfile::tempdir().unwrap();
    let ci_scpk = |summary: &Path| {
        let mut cmd = scpk(dir.path());
        cmd.env("SCPK_TEST_SKIP_BOOT", "1")
            .env("COURSIER_CACHE", cache.path())
            .env("GITHUB_ACTIONS", "true")
            .env("GITHUB_STEP_SUMMARY", summary)
            .env_remove("GITHUB_WORKSPACE")
            .env_remove("CI");
        cmd
    };

    // 1. Missing lockfile: file-anchored ::error and mirrored summary.
    let missing_summary = dir.path().join("missing-summary.md");
    let out = ci_scpk(&missing_summary).arg("ci").assert().code(1).get_output().stdout.clone();
    let out = String::from_utf8_lossy(&out);
    assert!(
        out.contains("::error file=scpk-lock.yaml,title=scpk ci::scpk-lock.yaml is out of date for: a@jvm, b@jvm%0A"),
        "{out}"
    );
    let md = fs::read_to_string(&missing_summary).unwrap();
    assert!(md.contains("### scpk ci: ❌ failed"), "{md}");
    assert!(md.contains("**Error:** scpk-lock.yaml is out of date for: a@jvm, b@jvm"), "{md}");

    // 2. Stale lockfile: file-anchored ::error and mirrored summary.
    scpk(dir.path())
        .args(["install"])
        .env("SCPK_TEST_SKIP_BOOT", "1")
        .env("COURSIER_CACHE", cache.path())
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .assert()
        .success();
    fs::write(dir.path().join("modules/b/scpk.yaml"), "scala: none\ndependencies:\n  org.slf4j:slf4j-api: 2.0.17\n")
        .unwrap();
    let stale_summary = dir.path().join("stale-summary.md");
    let out = ci_scpk(&stale_summary).arg("ci").assert().code(1).get_output().stdout.clone();
    let out = String::from_utf8_lossy(&out);
    assert!(
        out.contains("::error file=scpk-lock.yaml,title=scpk ci::scpk-lock.yaml is out of date for: b@jvm%0A"),
        "{out}"
    );
    let md = fs::read_to_string(&stale_summary).unwrap();
    assert!(md.contains("### scpk ci: ❌ failed"), "{md}");
    assert!(md.contains("**Error:** scpk-lock.yaml is out of date for: b@jvm"), "{md}");

    // 3. --json stays clean JSON on stdout even with GITHUB_ACTIONS=true.
    let json_summary = dir.path().join("json-summary.md");
    let json_out = ci_scpk(&json_summary).args(["--json", "ci"]).assert().code(1).get_output().stdout.clone();
    let doc: Value = serde_json::from_slice(&json_out).unwrap();
    assert_eq!(doc["ok"], false);
    assert!(!String::from_utf8_lossy(&json_out).contains("::error"));
    assert!(!json_summary.exists(), "--json must not write GITHUB_STEP_SUMMARY");
}

#[test]
fn ci_github_actions_emits_error_annotations_for_config_diagnostics() {
    let repo = tempfile::tempdir().unwrap();
    let ws_dir = repo.path().join("packages/app");
    fs::create_dir_all(ws_dir.join("modules/a")).unwrap();
    fs::write(ws_dir.join("scpk-workspace.yaml"), "modules: ['modules/*']\n").unwrap();
    fs::write(ws_dir.join("modules/a/scpk.yaml"), "scala: 3.9.0\nscal: true\n").unwrap();

    let summary = repo.path().join("config-summary.md");
    let out = scpk(&ws_dir)
        .arg("ci")
        .env("GITHUB_ACTIONS", "true")
        .env("GITHUB_WORKSPACE", repo.path())
        .env("GITHUB_STEP_SUMMARY", &summary)
        .assert()
        .code(2)
        .stderr(predicate::str::contains("modules/a/scpk.yaml:2:1: unknown key `scal`"))
        .get_output()
        .stdout
        .clone();
    let out = String::from_utf8_lossy(&out);
    assert!(
        out.contains("::error file=packages/app/modules/a/scpk.yaml,line=2,col=1,endLine=2,endColumn=1,title=scpk ci::unknown key `scal`"),
        "{out}"
    );
    let md = fs::read_to_string(&summary).unwrap();
    assert!(md.contains("### scpk ci: ❌ failed"), "{md}");
    assert!(md.contains("`packages/app/modules/a/scpk.yaml:2:1`"), "{md}");
    assert!(md.contains("unknown key `scal`"), "{md}");

    // --json stays clean JSON on stdout even with GITHUB_ACTIONS=true.
    let json_summary = repo.path().join("config-json-summary.md");
    let json_out = scpk(&ws_dir)
        .args(["--json", "ci"])
        .env("GITHUB_ACTIONS", "true")
        .env("GITHUB_WORKSPACE", repo.path())
        .env("GITHUB_STEP_SUMMARY", &json_summary)
        .assert()
        .code(2)
        .get_output()
        .stdout
        .clone();
    let doc: Value = serde_json::from_slice(&json_out).unwrap();
    assert_eq!(doc["ok"], false);
    assert_eq!(doc["error"]["kind"], "config");
    assert!(!json_summary.exists(), "--json must not write GITHUB_STEP_SUMMARY");
}

#[cfg(unix)]
#[test]
fn ci_github_actions_emits_error_annotations_for_missing_jdk() {
    if !java_available() {
        return;
    }
    let dir = workspace(&[("scpk.yaml", "name: app\nscala: none\n")]);
    let bin = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    scpk(dir.path())
        .args(["install"])
        .env("SCPK_TEST_SKIP_BOOT", "1")
        .env("COURSIER_CACHE", cache.path())
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .assert()
        .success();

    // Missing explicit SCPK_JAVA.
    let summary = dir.path().join("jdk-summary.md");
    let missing = bin.path().join("no-such-java");
    let out = scpk(dir.path())
        .arg("ci")
        .env("SCPK_TEST_SKIP_BOOT", "1")
        .env("COURSIER_CACHE", cache.path())
        .env("SCPK_JAVA", &missing)
        .env("GITHUB_ACTIONS", "true")
        .env("GITHUB_STEP_SUMMARY", &summary)
        .env_remove("CI")
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let out = String::from_utf8_lossy(&out);
    assert!(out.contains("::error title=scpk ci::") && out.contains("no-such-java"), "{out}");
    let md = fs::read_to_string(&summary).unwrap();
    assert!(md.contains("### scpk ci: ❌ failed"), "{md}");
    assert!(md.contains("**Error:**") && md.contains("no-such-java"), "{md}");

    // Cleared PATH (with JAVA_HOME/SCPK_JAVA* unset): also emits ::error title=scpk ci::.
    let path_summary = dir.path().join("path-summary.md");
    let out = scpk(dir.path())
        .arg("ci")
        .env("SCPK_TEST_SKIP_BOOT", "1")
        .env("COURSIER_CACHE", cache.path())
        .env("PATH", "")
        .env("GITHUB_ACTIONS", "true")
        .env("GITHUB_STEP_SUMMARY", &path_summary)
        .env_remove("SCPK_JAVA")
        .env_remove("SCPK_JAVA_HOME")
        .env_remove("JAVA_HOME")
        .env_remove("CI")
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let out = String::from_utf8_lossy(&out);
    assert!(out.contains("::error title=scpk ci::"), "{out}");
    let md = fs::read_to_string(&path_summary).unwrap();
    assert!(md.contains("### scpk ci: ❌ failed") && md.contains("**Error:**"), "{md}");
}

#[test]
fn run_target_must_also_pass_the_global_filter() {
    // An include filter that doesn't cover the target excludes it (no union with the target).
    scpk(&fixture("basic"))
        .args(["-F", "javalib", "run", "util"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("`util` is excluded by --filter"));
    scpk(&fixture("basic"))
        .args(["-F", "!util", "run", "util"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("`util` is excluded by --filter"));
}

#[test]
fn console_target_validation_and_filter_errors() {
    // Omitting target in a multi-module workspace explains what to name.
    scpk(&fixture("basic"))
        .arg("console")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("name the one to start a console for"));

    // Ambiguous cross-built module lists matching variants.
    scpk(&fixture("basic"))
        .args(["console", "util"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("`util` matches 2 variants; name one: util@jvm-2.13, util@jvm-3"));

    // Global --filter excludes the target.
    scpk(&fixture("basic"))
        .args(["-F", "javalib", "console", "util"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("`util` is excluded by --filter"));
    scpk(&fixture("basic"))
        .args(["-F", "!core", "console", "core"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("`core` is excluded by --filter"));

    // Java-only modules (`scala: none`) have no Scala REPL (and emit usage JSON with --json).
    scpk(&fixture("basic"))
        .args(["console", "javalib"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("is a Java-only variant (`scala: none`) and has no Scala REPL"));

    let out = scpk(&fixture("basic")).args(["--json", "console", "javalib"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["ok"], false);
    assert_eq!(doc["error"]["kind"], "usage");
    assert!(doc["error"]["message"].as_str().unwrap().contains("scala: none"));
}

#[test]
fn single_module_project_without_workspace_file() {
    let dir = workspace(&[("scpk.yaml", "name: solo\nscala: '2.13.18'\n")]);
    assert_eq!(stdout(dir.path(), &["ls"]), "solo@jvm-2.13  .\n");
}

#[test]
fn since_filter_uses_git() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/a/scpk.yaml", "{}\n"),
        ("modules/b/scpk.yaml", "dependencies: {a: 'workspace:*'}\n"),
        ("modules/c/scpk.yaml", "{}\n"),
    ]);
    git_init(dir.path());
    fs::create_dir_all(dir.path().join("modules/a/src/main/scala")).unwrap();
    fs::write(dir.path().join("modules/a/src/main/scala/A.scala"), "object A\n").unwrap();
    assert_eq!(stdout(dir.path(), &["ls", "-F", "[main]"]), "a@jvm-3  modules/a\n");
    assert_eq!(stdout(dir.path(), &["ls", "-F", "...[main]"]), "a@jvm-3  modules/a\nb@jvm-3  modules/b\n");
}

#[test]
fn unknown_key_suggests_the_right_one() {
    let dir =
        workspace(&[("scpk-workspace.yaml", WS), ("modules/a/scpk.yaml", "dependecies:\n  org.foo:bar: '1.0'\n")]);
    let err = config_error(dir.path(), &["ls"]);
    assert_eq!(
        err.trim(),
        "error: modules/a/scpk.yaml:1:1: unknown key `dependecies`\n  help: did you mean `dependencies`?"
    );
}

#[test]
fn json_errors_are_structured() {
    let dir = workspace(&[("scpk-workspace.yaml", WS), ("modules/a/scpk.yaml", "platforms: [jmv]\n")]);
    let out = scpk(dir.path()).args(["--json", "ls"]).assert().code(2).get_output().stdout.clone();
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["ok"], false);
    support::cli_contract("error/v1.json").validate(&v).unwrap();
    let message = support::error_message(&v, "config");
    assert!(message.starts_with("modules/a/scpk.yaml:"), "{message}");
    assert!(message.contains("unknown value"));
    let d = &v["error"]["diagnostics"][0];
    assert_eq!(d["file"], "modules/a/scpk.yaml");
    assert_eq!(d["key"], "platforms[0]");
    assert_eq!(d["message"], "unknown value `jmv`");
    assert_eq!(d["help"], "did you mean `jvm`?");
}

#[test]
fn unquoted_float_versions_are_rejected() {
    let dir =
        workspace(&[("scpk-workspace.yaml", WS), ("modules/a/scpk.yaml", "dependencies:\n  org.foo:bar: 2.10\n")]);
    let err = config_error(dir.path(), &["ls"]);
    assert!(err.contains("modules/a/scpk.yaml:2:3: dependencies.org.foo:bar: versions must be quoted strings: YAML reads this unquoted number as `2.1`"), "{err}");
}

#[test]
fn reports_every_broken_module_at_once() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/a/scpk.yaml", "extends: [libary]\n"),
        ("modules/b/scpk.yaml", "dependencies: {c: 'workspace:*'}\n"),
        ("modules/d/scpk.yaml", "scala: none\ndependencies: {'org.typelevel::cats-core': '2.13.0'}\n"),
        ("modules/e/scpk.yaml", "variants: {'2.12': {scalacOptions: [-x]}}\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    for expected in [
        "modules/a/scpk.yaml: extends: unknown preset `libary`",
        "modules/b/scpk.yaml: dependencies.c: unknown workspace module `c`",
        "modules/d/scpk.yaml: dependencies.org.typelevel::cats-core: `org.typelevel::cats-core` needs a Scala version",
        "modules/e/scpk.yaml: variants.2.12: variant selector `2.12` matches no variant",
    ] {
        assert!(err.contains(expected), "missing `{expected}` in:\n{err}");
    }
}

#[test]
fn catalog_misses_point_to_other_catalogs() {
    let ws = "toolchain: {scala: '3.9.0'}\nmodules: ['modules/*']\ncatalogs:\n  spark:\n    org.apache.spark::spark-sql: 3.5.1\n";
    let dir = workspace(&[
        ("scpk-workspace.yaml", ws),
        ("modules/a/scpk.yaml", "dependencies: {'org.apache.spark::spark-sql': catalog}\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    assert!(
        err.contains("`org.apache.spark::spark-sql` is not in the default catalog\n  help: found in: catalog:spark"),
        "{err}"
    );
}

#[test]
fn compile_scope_cycles_are_errors() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/a/scpk.yaml", "dependencies: {b: 'workspace:*'}\n"),
        ("modules/b/scpk.yaml", "runtimeDependencies: {a: 'workspace:*'}\n"),
    ]);
    let err = config_error(dir.path(), &["graph"]);
    assert!(err.contains("dependency cycle: a@jvm-3 → b@jvm-3 → a@jvm-3"), "{err}");
}

#[test]
fn preset_cycles_are_errors() {
    let ws = format!("{WS}presets:\n  x: {{extends: [y]}}\n  y: {{extends: [x]}}\n");
    let dir = workspace(&[("scpk-workspace.yaml", &ws), ("modules/a/scpk.yaml", "extends: [x]\n")]);
    let err = config_error(dir.path(), &["ls"]);
    assert!(err.contains("preset cycle: x → y → x"), "{err}");
}

#[test]
fn replace_tag_and_matrix_keys() {
    let ws = format!("{WS}presets:\n  base:\n    scala: ['3.9.0', '2.13.18']\n    scalacOptions: [-a, -Werror]\n");
    let dir = workspace(&[
        ("scpk-workspace.yaml", &ws),
        ("modules/a/scpk.yaml", "extends: [base]\nscala: '2.13.18'\nscalacOptions: !replace [-a]\n"),
    ]);
    let v = json(dir.path(), &["config", "a"]);
    assert_eq!(v.as_array().unwrap().len(), 1, "module scala replaces the preset's list");
    assert_eq!(v[0]["scalacOptions"], serde_json::json!(["-a"]));
}

#[test]
fn later_phase_keys_say_not_supported_yet() {
    let ws = format!("{WS}versioning:\n  fixed: []\n");
    let dir = workspace(&[("scpk-workspace.yaml", &ws)]);
    let err = config_error(dir.path(), &["ls"]);
    assert!(err.contains("`versioning` is not supported yet (planned for Phase 4)"), "{err}");

    let legacy = format!("{WS}pipelines:\n  default: [compile]\n");
    let dir2 = workspace(&[("scpk-workspace.yaml", &legacy)]);
    let err2 = config_error(dir2.path(), &["ls"]);
    assert!(err2.contains("unknown key `pipelines`"), "{err2}");
    assert!(err2.contains("delegated to `mise`"), "{err2}");
}

#[test]
fn no_workspace_found() {
    let dir = tempfile::tempdir().unwrap();
    let err = config_error(dir.path(), &["ls"]);
    assert!(err.contains("no scpk-workspace.yaml or scpk.yaml found"), "{err}");
}

#[test]
fn committed_schemas_are_up_to_date() {
    for (kind, file) in [
        ("workspace", "workspace.json"),
        ("module", "module.json"),
        ("single-module", "single-module.json"),
        ("user-config", "user-config.json"),
    ] {
        let generated = stdout(&fixture("basic"), &["schema", kind]);
        let committed = fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schema").join(file))
            .unwrap_or_default();
        assert!(
            generated == committed,
            "schema/{file} is stale; regenerate with `cargo run -- schema {kind} > schema/{file}`"
        );
    }
}

#[test]
fn committed_cli_contracts_are_up_to_date() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schema/api");
    for (name, schema) in scpk_api::contracts::schemas() {
        let committed = fs::read_to_string(root.join(name)).unwrap();
        let generated = format!("{}\n", serde_json::to_string_pretty(&schema).unwrap());
        assert_eq!(committed, generated, "schema/api/{name} is stale, run mise run schemas");
    }
}

#[test]
fn rust_toolchain_matches_mise_toml() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mise = fs::read_to_string(root.join("mise.toml")).expect("read mise.toml");
    let toolchain = fs::read_to_string(root.join("rust-toolchain.toml")).expect("read rust-toolchain.toml");

    let quoted_after = |text: &str, marker: &str| -> Option<String> {
        let rest = text.split_once(marker)?.1;
        Some(rest.split_once('"')?.0.to_string())
    };

    let tools_start =
        mise.lines().position(|line| line.trim() == "[tools]").expect("mise.toml must have a `[tools]` table");
    let tools_lines: Vec<&str> =
        mise.lines().skip(tools_start + 1).take_while(|line| !line.trim_start().starts_with('[')).collect();

    let rust_line = tools_lines
        .iter()
        .copied()
        .find(|line| line.starts_with("rust = { version = \""))
        .expect("mise.toml: `[tools]` must have a `rust = { version = \"...\"` line for release.yml");
    let mise_version = quoted_after(rust_line, "version = \"").expect("mise.toml rust version");
    let mut mise_components: Vec<String> = quoted_after(rust_line, "components = \"")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    mise_components.sort();
    assert!(rust_line.contains("mr_boxington = true"), "mise.toml: `[tools].rust` must set `mr_boxington = true`");

    let mbx_version = tools_lines
        .iter()
        .copied()
        .find_map(|line| {
            let (k, v) = line.split_once('=')?;
            (k.trim() == "mr-boxington").then(|| v.trim().trim_matches('"').to_string())
        })
        .expect("mise.toml: `[tools]` must declare `mr-boxington`");
    let mbx_parts: Vec<&str> = mbx_version.split('.').collect();
    assert!(
        mbx_parts.len() == 3 && mbx_parts.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit())),
        "mise.toml: `[tools].mr-boxington` must be pinned to an exact x.y.z version (got `{mbx_version}`)"
    );

    let toolchain_channel = toolchain
        .lines()
        .find_map(|line| quoted_after(line.trim_start(), "channel = \""))
        .expect("rust-toolchain.toml must declare `channel = \"...\"`");
    let comps_block = toolchain
        .split_once("components = [")
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(inside, _)| inside)
        .unwrap_or_default();
    let mut toolchain_components = Vec::new();
    let mut parts = comps_block.split('"');
    let _ = parts.next();
    while let Some(item) = parts.next() {
        toolchain_components.push(item.to_string());
        let _ = parts.next();
    }
    toolchain_components.sort();

    assert_eq!(
        mise_version, toolchain_channel,
        "Rust version mismatch between mise.toml ({mise_version}) and rust-toolchain.toml ({toolchain_channel})"
    );
    assert_eq!(
        mise_components, toolchain_components,
        "Rust components mismatch between mise.toml ({mise_components:?}) and rust-toolchain.toml ({toolchain_components:?})"
    );
}

/// Asserts `needle` occurs exactly once in `haystack`.
fn once(haystack: &str, needle: &str) {
    assert_eq!(haystack.matches(needle).count(), 1, "expected `{needle}` exactly once in:\n{haystack}");
}

const CROSS_WS: &str =
    "toolchain: {scala: '3.9.0'}\nmodules: ['modules/*']\npresets:\n  cross:\n    scala: ['3.9.0', '2.13.18']\n";

#[test]
fn filter_variant_part_uses_the_selector_grammar() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", CROSS_WS),
        ("modules/core/scpk.yaml", "extends: [cross]\n"),
        ("modules/javalib/scpk.yaml", "scala: none\n"),
    ]);
    let d = dir.path();
    assert_eq!(ls_ids(d, &["-F", "core@3"]), vec!["core@jvm-3"]);
    assert_eq!(ls_ids(d, &["-F", "core@2.13"]), vec!["core@jvm-2.13"]);
    assert_eq!(ls_ids(d, &["-F", "core@3.9.0"]), vec!["core@jvm-3"]);
    assert_eq!(ls_ids(d, &["-F", "core@2.13.18"]), vec!["core@jvm-2.13"]);
    assert_eq!(ls_ids(d, &["-F", "core@jvm-3"]), vec!["core@jvm-3"]);
    assert_eq!(ls_ids(d, &["-F", "core@jvm"]), vec!["core@jvm-3", "core@jvm-2.13"]);
    assert_eq!(ls_ids(d, &["-F", "core@jvm-*"]), vec!["core@jvm-3", "core@jvm-2.13"]);
    assert_eq!(ls_ids(d, &["-F", "*@*-2.13"]), vec!["core@jvm-2.13"]);
    // A Scala part never matches a Java-only variant; a platform part does.
    assert_eq!(ls_ids(d, &["-F", "*@3"]), vec!["core@jvm-3"]);
    assert_eq!(ls_ids(d, &["-F", "*@jvm"]), vec!["core@jvm-3", "core@jvm-2.13", "javalib@jvm"]);
    for bad in ["core@foo", "core@jvm-foo", "core@jvm-", "core@3.x"] {
        scpk(d)
            .args(["ls", "-F", bad])
            .assert()
            .code(2)
            .stderr(predicate::str::contains(format!("invalid selector `{bad}`")));
    }
    scpk(d).args(["ls", "-F", "core@js"]).assert().code(2).stderr(predicate::str::contains("matches nothing"));
}

#[test]
fn filters_with_only_exclusions_start_from_everything() {
    let out = stdout(&fixture("basic"), &["ls", "-F", "!core", "-F", "!util"]);
    assert_eq!(out, "cli@jvm-3    apps/cli\njavalib@jvm  modules/javalib\n");
}

#[test]
fn dependency_and_dependent_closures_without_self() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/a/scpk.yaml", "dependencies: {b: 'workspace:*'}\n"),
        ("modules/b/scpk.yaml", "dependencies: {c: 'workspace:*'}\n"),
        ("modules/c/scpk.yaml", "{}\n"),
        ("modules/d/scpk.yaml", "{}\n"),
    ]);
    let d = dir.path();
    assert_eq!(ls_ids(d, &["-F", "a^..."]), vec!["b@jvm-3", "c@jvm-3"]);
    assert_eq!(ls_ids(d, &["-F", "a..."]), vec!["a@jvm-3", "b@jvm-3", "c@jvm-3"]);
    assert_eq!(ls_ids(d, &["-F", "...^c"]), vec!["a@jvm-3", "b@jvm-3"]);
    assert_eq!(ls_ids(d, &["-F", "...c"]), vec!["a@jvm-3", "b@jvm-3", "c@jvm-3"]);
    assert_eq!(ls_ids(d, &["-F", "...^b", "-F", "d"]), vec!["a@jvm-3", "d@jvm-3"]);
}

#[test]
fn path_selectors_are_relative_to_the_invocation_directory() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("scpk.yaml", "name: root\n"),
        ("modules/a/scpk.yaml", "{}\n"),
        ("modules/b/scpk.yaml", "{}\n"),
    ]);
    let inside = dir.path().join("modules/a");
    assert_eq!(ls_ids(&inside, &["-F", "."]), vec!["a@jvm-3"]);
    assert_eq!(ls_ids(&inside, &["-F", "./"]), vec!["a@jvm-3"]);
    assert_eq!(ls_ids(&inside, &["-F", "../b"]), vec!["b@jvm-3"]);
    assert_eq!(ls_ids(&inside, &["-F", "{../b}"]), vec!["b@jvm-3"]);
    assert_eq!(ls_ids(&inside, &["-F", "../*"]), vec!["a@jvm-3", "b@jvm-3"]);
    assert_eq!(ls_ids(&inside, &["-F", "../.."]), vec!["root@jvm-3"]);
    let absolute = dir.path().join("modules/b");
    assert_eq!(ls_ids(&inside, &["-F", absolute.to_str().unwrap()]), vec!["b@jvm-3"]);
    assert_eq!(ls_ids(dir.path(), &["-F", "."]), vec!["root@jvm-3"]);
    assert_eq!(ls_ids(dir.path(), &["-F", "./modules/*"]), vec!["a@jvm-3", "b@jvm-3"]);
    // Relative `-C` directories work too.
    let out = Command::cargo_bin("scpk")
        .unwrap()
        .current_dir(dir.path())
        .args(["-C", "modules/b", "ls", "-F", "."])
        .env("SCPK_AOT_DIR", test_cache::aot_dir())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert_eq!(String::from_utf8(out).unwrap(), "b@jvm-3  modules/b\n");
}

#[test]
fn since_filter_handles_renames_non_ascii_paths_and_the_root_module() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("scpk.yaml", "name: root\ndependencies: {a: 'workspace:*'}\n"),
        ("README.md", "hi\n"),
        ("modules/a/scpk.yaml", "{}\n"),
        ("modules/a/src/main/scala/Moved.scala", "object Moved\n"),
        ("modules/b/scpk.yaml", "{}\n"),
        ("modules/ü/scpk.yaml", "name: u\n"),
        ("modules/ü/src/main/scala/Ä.scala", "object A\n"),
        ("modules/c/scpk.yaml", "{}\n"),
    ]);
    let d = dir.path();
    git_init(d);
    assert_eq!(ls_ids(d, &["-F", "[main]"]), Vec::<String>::new());
    // A rename counts for both the old and the new owner.
    fs::create_dir_all(d.join("modules/b/src/main/scala")).unwrap();
    git(d, &["mv", "modules/a/src/main/scala/Moved.scala", "modules/b/src/main/scala/Moved.scala"]);
    assert_eq!(ls_ids(d, &["-F", "[main]"]), vec!["a@jvm-3", "b@jvm-3"]);
    git(d, &["commit", "-q", "-am", "move"]);
    git(d, &["checkout", "-q", "-b", "next"]);
    git(d, &["branch", "-q", "-f", "main", "HEAD"]);
    // Non-ASCII paths, both modified and untracked.
    fs::write(d.join("modules/ü/src/main/scala/Ä.scala"), "object A2\n").unwrap();
    assert_eq!(ls_ids(d, &["-F", "[main]"]), vec!["u@jvm-3"]);
    git(d, &["checkout", "-q", "--", "."]);
    fs::write(d.join("modules/ü/src/main/scala/Ö.scala"), "object O\n").unwrap();
    assert_eq!(ls_ids(d, &["-F", "[main]"]), vec!["u@jvm-3"]);
    fs::remove_file(d.join("modules/ü/src/main/scala/Ö.scala")).unwrap();
    // Files outside every module directory belong to the root module.
    fs::write(d.join("README.md"), "changed\n").unwrap();
    assert_eq!(ls_ids(d, &["-F", "[main]"]), vec!["root@jvm-3"]);
    // ...and the root module is a dependent of `a`.
    git(d, &["checkout", "-q", "--", "."]);
    fs::write(d.join("modules/a/new.txt"), "x\n").unwrap();
    assert_eq!(ls_ids(d, &["-F", "[main]"]), vec!["a@jvm-3"]);
    assert_eq!(ls_ids(d, &["-F", "...[main]"]), vec!["a@jvm-3", "root@jvm-3"]);
}

#[test]
fn root_module_can_be_a_dependency() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("scpk.yaml", "name: base\n"),
        ("modules/a/scpk.yaml", "dependencies: {base: 'workspace:*'}\n"),
    ]);
    assert_eq!(stdout(dir.path(), &["graph"]), "base@jvm-3\na@jvm-3 → base@jvm-3\n");
    assert_eq!(ls_ids(dir.path(), &["-F", "...^base"]), vec!["a@jvm-3"]);
}

#[test]
fn duplicate_module_names_are_errors() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/a/scpk.yaml", "name: same\n"),
        ("modules/b/scpk.yaml", "name: same\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    assert!(err.contains("module name `same` is used by both modules/a and modules/b"), "{err}");
}

#[test]
fn self_dependencies_are_errors() {
    let dir =
        workspace(&[("scpk-workspace.yaml", WS), ("modules/a/scpk.yaml", "testDependencies: {a: 'workspace:*'}\n")]);
    let err = config_error(dir.path(), &["ls"]);
    once(&err, "modules/a/scpk.yaml: testDependencies.a: module `a` cannot depend on itself");
}

#[test]
fn preset_variants_do_not_break_modules_without_that_variant() {
    let ws = format!(
        "{WS}presets:\n  lib:\n    variants:\n      '2.13': {{scalacOptions: [-Xsource:3]}}\n      js: {{scalacOptions: [-x]}}\n"
    );
    let dir = workspace(&[("scpk-workspace.yaml", &ws), ("modules/a/scpk.yaml", "extends: [lib]\n")]);
    assert_eq!(ls_ids(dir.path(), &[]), vec!["a@jvm-3"]);

    // Syntax is still checked, in the workspace file.
    let ws = format!("{WS}presets:\n  lib:\n    variants:\n      jvm-banana: {{scalacOptions: [-x]}}\n");
    let dir = workspace(&[("scpk-workspace.yaml", &ws), ("modules/a/scpk.yaml", "extends: [lib]\n")]);
    let err = config_error(dir.path(), &["ls"]);
    once(&err, "scpk-workspace.yaml: presets.lib.variants.jvm-banana: invalid variant selector `jvm-banana`");
}

#[test]
fn module_variant_selectors_use_the_grammar() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", CROSS_WS),
        (
            "modules/a/scpk.yaml",
            "extends: [cross]\nvariants:\n  3: {scalacOptions: [-three]}\n  jvm-2.13: {scalacOptions: [-two]}\n  2.13.18: {javacOptions: [-full]}\n  jvm: {jvmOptions: [-all]}\n",
        ),
    ]);
    let v = json(dir.path(), &["config", "a"]);
    assert_eq!(v[0]["id"], "a@jvm-3");
    assert_eq!(v[0]["scalacOptions"], serde_json::json!(["-three"]));
    assert_eq!(v[0]["jvmOptions"], serde_json::json!(["-all"]));
    assert_eq!(v[1]["scalacOptions"], serde_json::json!(["-two"]));
    assert_eq!(v[1]["javacOptions"], serde_json::json!(["-full"]));

    let dir = workspace(&[
        ("scpk-workspace.yaml", CROSS_WS),
        ("modules/a/scpk.yaml", "extends: [cross]\nvariants:\n  2.13: {scalacOptions: [-x]}\n  foo: {}\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    assert!(err.contains("variants.2.13: unquoted variant selector"), "{err}");
    assert!(err.contains("help: quote variant selectors, e.g. '2.13'"), "{err}");
    assert!(err.contains("variants.foo: invalid variant selector `foo`"), "{err}");
}

#[test]
fn ide_settings_are_validated() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", &format!("{WS}ide: {{metals: true, idea: false}}\n")),
        ("modules/a/scpk.yaml", "scala: ['3.9.0', '2.13.18']\nide: {primary: '2.12'}\n"),
        ("modules/b/scpk.yaml", "ide: {primary: 'jvm-'}\n"),
        ("modules/c/scpk.yaml", "variants:\n  '3':\n    ide: {primary: '3'}\n"),
        ("modules/d/scpk.yaml", "ide: {primery: '3'}\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    once(&err, "modules/a/scpk.yaml: ide.primary: `ide.primary` selector `2.12` matches no variant");
    assert!(err.contains("this module's variants: a@jvm-3, a@jvm-2.13"), "{err}");
    once(&err, "modules/b/scpk.yaml: ide.primary: invalid variant selector `jvm-`");
    once(&err, "modules/c/scpk.yaml: variants.3: `ide` cannot be set in a variant override");
    assert!(err.contains("modules/d/scpk.yaml") && err.contains("primery"), "{err}");

    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/a/scpk.yaml", "scala: ['3.9.0', '2.13.18']\nide: {primary: '2.13'}\n"),
    ]);
    let ws = json(dir.path(), &["config", "a"]);
    assert_eq!(ws.as_array().unwrap().len(), 2, "both variants still exist");
}

#[test]
fn forbidden_keys_inside_variants() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/a/scpk.yaml", "variants:\n  '3':\n    scala: '3.8.0'\n    extends: [x]\n    name: b\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    for key in ["scala", "extends", "name"] {
        once(&err, &format!("modules/a/scpk.yaml: variants.3: `{key}` cannot be set in a variant override"));
    }
    let ws = format!("{WS}presets:\n  p:\n    variants:\n      jvm: {{platforms: [jvm]}}\n");
    let dir = workspace(&[("scpk-workspace.yaml", &ws)]);
    let err = config_error(dir.path(), &["ls"]);
    once(&err, "scpk-workspace.yaml: presets.p.variants.jvm: `platforms` cannot be set in a variant override");
}

#[test]
fn presets_are_applied_once() {
    let ws = format!(
        "{WS}presets:\n  base: {{scalacOptions: [-base], boms: {{'a:b': '1'}}}}\n  a: {{extends: [base], scalacOptions: [-a]}}\n  b: {{extends: [base, base], scalacOptions: [-b]}}\n"
    );
    let dir = workspace(&[("scpk-workspace.yaml", &ws), ("modules/m/scpk.yaml", "extends: [a, b, a]\n")]);
    let v = json(dir.path(), &["config", "m"]);
    assert_eq!(v[0]["scalacOptions"], serde_json::json!(["-base", "-a", "-b"]));
}

#[test]
fn empty_keys_do_not_wipe_inherited_values() {
    let ws = format!("{WS}presets:\n  lib:\n    dependencies: {{'org.foo:bar': '1.0'}}\n    scalacOptions: [-x]\n");
    let dir = workspace(&[
        ("scpk-workspace.yaml", &ws),
        ("modules/a/scpk.yaml", "extends: [lib]\ndependencies:\nscalacOptions:\nvariants:\n  '3':\n"),
    ]);
    let v = json(dir.path(), &["config", "a"]);
    assert_eq!(v[0]["dependencies"][0]["coord"], "org.foo:bar");
    assert_eq!(v[0]["scalacOptions"], serde_json::json!(["-x"]));
}

#[test]
fn integers_are_valid_versions() {
    let ws = format!("{WS}lock: {{jdk: 25}}\n");
    let dir = workspace(&[("scpk-workspace.yaml", &ws), ("modules/a/scpk.yaml", "release: 17\n")]);
    let v = json(dir.path(), &["config", "a"]);
    assert_eq!(v[0]["release"], "17");
}

#[test]
fn workspace_errors_are_reported_once_in_the_workspace_file() {
    let ws =
        "toolchain: {scala: '3.9'}\nmodules: ['modules/*']\nboms: {nope: '1'}\npresets:\n  x: {extends: [missing]}\n";
    let dir = workspace(&[
        ("scpk-workspace.yaml", ws),
        ("modules/a/scpk.yaml", "{}\n"),
        ("modules/b/scpk.yaml", "{}\n"),
        ("modules/c/scpk.yaml", "scala: '2.13.18'\nextends: [x]\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    once(&err, "scpk-workspace.yaml: toolchain.scala: `3.9` is not a full Scala version");
    once(&err, "is not a full Scala version");
    once(&err, "scpk-workspace.yaml: boms.nope: invalid coordinate `nope`");
    once(&err, "scpk-workspace.yaml: presets.x.extends: unknown preset `missing`");
    once(&err, "unknown preset");
}

#[test]
fn scala_errors_point_at_the_file_that_set_scala() {
    let ws = format!("{WS}presets:\n  old: {{scala: ['2.11.12']}}\n");
    let dir = workspace(&[
        ("scpk-workspace.yaml", &ws),
        ("modules/a/scpk.yaml", "extends: [old]\n"),
        ("modules/b/scpk.yaml", "scala: '4.0.0'\n"),
        ("modules/c/scpk.yaml", "scala: []\n"),
        ("modules/d/scpk.yaml", "scala: '3.9'\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    once(&err, "scpk-workspace.yaml: presets.old.scala: Scala 2.11 is not supported");
    once(&err, "Scala 2.11 is not supported");
    once(&err, "modules/b/scpk.yaml: scala: Scala 4.0 is not supported");
    once(&err, "modules/c/scpk.yaml: scala: `scala` lists no versions");
    once(&err, "modules/d/scpk.yaml: scala: `3.9` is not a full Scala version");
}

#[test]
fn cross_built_errors_are_reported_once() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", CROSS_WS),
        ("modules/a/scpk.yaml", "extends: [cross]\ndependencies: {'bad coord:x': '1.0'}\n"),
        ("modules/c/scpk.yaml", "extends: [cross]\ndependencies: {b: 'workspace:*'}\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    once(&err, "invalid coordinate `bad coord:x`");
    once(&err, "unknown workspace module `b`");
}

#[test]
fn every_preset_is_validated_even_if_unused() {
    let ws = format!(
        "{WS}presets:\n  a: {{extends: [b]}}\n  b: {{extends: [a]}}\n  c: {{scala: banana, generators: {{gen: {{run: x, args: [a]}}}}, platforms: [js]}}\n  d: {{name: d}}\n"
    );
    let dir = workspace(&[("scpk-workspace.yaml", &ws)]);
    let err = config_error(dir.path(), &["ls"]);
    once(&err, "scpk-workspace.yaml: presets.a: preset cycle: a → b → a");
    once(&err, "preset cycle");
    once(&err, "scpk-workspace.yaml: presets.c.scala: `banana` is not a full Scala version");
    once(&err, "scpk-workspace.yaml: presets.c.generators.gen.args: `args` applies only to `tool` generators");
    once(
        &err,
        "scpk-workspace.yaml: presets.c.platforms: the `js` platform is not supported yet (planned for Phase 2)",
    );
    once(&err, "scpk-workspace.yaml: presets.d.name: presets cannot set `name`");
}

#[test]
fn later_phase_module_keys_say_not_supported_yet() {
    let ws =
        format!("{WS}scpk: '0.1.0'\npolicy:\n  minimumReleaseAgeExclude: [org.foo:bar]\n  securityBypass: 'off'\n");
    let dir = workspace(&[("scpk-workspace.yaml", &ws), ("modules/a/scpk.yaml", "platforms: [jvm, native]\n")]);
    let err = config_error(dir.path(), &["ls"]);
    for expected in [
        "scpk-workspace.yaml: scpk: `scpk` is not supported yet (planned for Phase 3)",
        "scpk-workspace.yaml: policy.minimumReleaseAgeExclude: `policy.minimumReleaseAgeExclude` is not supported yet (planned for Phase 3)",
        "scpk-workspace.yaml: policy.securityBypass: `policy.securityBypass` is not supported yet (planned for Phase 3)",
        "modules/a/scpk.yaml: platforms: the `native` platform is not supported yet (planned for Phase 2)",
    ] {
        once(&err, expected);
    }

    let legacy_tasks = workspace(&[("scpk-workspace.yaml", WS), ("modules/b/scpk.yaml", "tasks: {gen: {run: x}}\n")]);
    let legacy_tasks_err = config_error(legacy_tasks.path(), &["ls"]);
    once(&legacy_tasks_err, "unknown key `tasks`");
    once(&legacy_tasks_err, "use `generators:` for module-level code generation");

    let legacy_gen = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/c/scpk.yaml", "variants:\n  jvm: {generatedSources: [gen]}\n"),
    ]);
    let legacy_gen_err = config_error(legacy_gen.path(), &["ls"]);
    once(&legacy_gen_err, "unknown key `generatedSources`");
    once(&legacy_gen_err, ".scpk/gen/");

    let legacy_single = workspace(&[("scpk.yaml", "scala: none\nvariants:\n  jvm: {generatedSources: [gen]}\n")]);
    let legacy_single_err = config_error(legacy_single.path(), &["ls"]);
    once(&legacy_single_err, "unknown key `generatedSources`");
    once(&legacy_single_err, ".scpk/gen/");
}

#[test]
fn policy_version_conflicts_valid_and_invalid() {
    for mode in ["error", "warn", "off"] {
        let ws = format!("{WS}policy:\n  versionConflicts: {mode}\n");
        let dir = workspace(&[("scpk-workspace.yaml", &ws), ("modules/a/scpk.yaml", "{}\n")]);
        stdout(dir.path(), &["ls"]);
    }
    let ws = format!("{WS}policy:\n  versionConflicts: ignore\n");
    let dir = workspace(&[("scpk-workspace.yaml", &ws), ("modules/a/scpk.yaml", "{}\n")]);
    let err = config_error(dir.path(), &["ls"]);
    once(&err, "versionConflicts");
}

#[test]
fn unknown_yaml_tags_are_errors_and_replace_works_on_scalars() {
    let dir = workspace(&[("scpk-workspace.yaml", WS), ("modules/a/scpk.yaml", "scalacOptions: [-a, !foo -b]\n")]);
    let err = config_error(dir.path(), &["ls"]);
    assert!(err.contains("modules/a/scpk.yaml: scalacOptions[1]: unknown YAML tag `!foo`"), "{err}");

    let ws = format!("{WS}presets:\n  lib: {{release: '11', scalacOptions: [-a]}}\n");
    let dir = workspace(&[
        ("scpk-workspace.yaml", &ws),
        ("modules/a/scpk.yaml", "extends: [lib]\nrelease: !replace '17'\nscalacOptions: !replace [-b]\n"),
    ]);
    let v = json(dir.path(), &["config", "a"]);
    assert_eq!(v[0]["release"], "17");
    assert_eq!(v[0]["scalacOptions"], serde_json::json!(["-b"]));
}

#[test]
fn replace_inside_variants_entries_replaces() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/a/scpk.yaml", "scalacOptions: [-a, -Werror]\nvariants:\n  '3': {scalacOptions: !replace [-a]}\n"),
    ]);
    let v = json(dir.path(), &["config", "a"]);
    assert_eq!(v[0]["scalacOptions"], serde_json::json!(["-a"]));
}

#[test]
fn replace_null_and_replace_variants() {
    let ws = format!(
        "{WS}presets:\n  lib:\n    release: '17'\n    javacOptions: [-Xlint]\n    env: {{A: x, B: y}}\n    variants: {{'3': {{scalacOptions: [-Werror]}}, jvm: {{jvmOptions: [-x]}}}}\n"
    );
    let dir = workspace(&[
        ("scpk-workspace.yaml", &ws),
        (
            "modules/a/scpk.yaml",
            "extends: [lib]\nrelease: !replace null\nvariants: !replace\n  3: {scalacOptions: [-deprecation]}\n",
        ),
        ("modules/b/scpk.yaml", "extends: [lib]\nrelease: ~\n"),
        ("modules/c/scpk.yaml", "extends: [lib]\njavacOptions: !replace null\nenv: {A: !replace ~}\n"),
    ]);
    let c = json(dir.path(), &["config", "c"]);
    assert_eq!(c[0]["javacOptions"], serde_json::json!([]), "a cleared list loads as empty");
    assert_eq!(c[0]["env"], serde_json::json!({"B": "y"}));
    let v = json(dir.path(), &["config", "a", "b"]);
    assert_eq!(v[0]["release"], Value::Null, "!replace null clears");
    assert_eq!(v[0]["scalacOptions"], serde_json::json!(["-deprecation"]));
    assert_eq!(v[0]["jvmOptions"], Value::Null, "inherited variant entries are dropped");
    assert_eq!(v[1]["release"], "17", "a plain null inherits");
    assert_eq!(v[1]["scalacOptions"], serde_json::json!(["-Werror"]));
}

#[test]
fn integer_variant_keys_with_replace_scalars() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/a/scpk.yaml", "release: !replace '17'\nvariants:\n  3: {scalacOptions: [-three]}\n"),
    ]);
    let v = json(dir.path(), &["config", "a"]);
    assert_eq!(v[0]["release"], "17");
    assert_eq!(v[0]["scalacOptions"], serde_json::json!(["-three"]));

    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/a/scpk.yaml", "release: !replace '17'\nvariants:\n  2.13: {scalacOptions: [-x]}\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    assert!(err.contains("unquoted variant selector"), "{err}");
}

#[test]
fn variant_keys_that_normalize_to_the_same_selector_are_errors() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/a/scpk.yaml", "variants:\n  3: {scalacOptions: [-deprecation]}\n  '3': {javacOptions: [-Xlint]}\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    assert!(err.contains("variants.3: variant selector `3` is written twice"), "{err}");
}

#[test]
fn tags_on_keys_and_redeclared_core_handle_are_errors() {
    let dir = workspace(&[("scpk-workspace.yaml", WS), ("modules/a/scpk.yaml", "env: {!typo FOO: x}\n")]);
    let err = config_error(dir.path(), &["ls"]);
    assert!(err.contains("env.FOO: unknown YAML tag `!typo`"), "{err}");

    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/a/scpk.yaml", "%TAG !! tag:yaml.org,2002:\n---\nscalacOptions: !!replace [-a]\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    assert!(err.contains("scalacOptions: unknown YAML tag `!!replace`"), "{err}");
}

#[test]
fn workspace_dependencies_reject_artifact_options() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/a/scpk.yaml", "{}\n"),
        ("modules/b/scpk.yaml", "dependencies:\n  a: {version: 'workspace:*', transitive: false}\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    assert!(err.contains("dependencies.a: `exclude`, `classifier`, `type` and `transitive` apply only"), "{err}");

    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/a/scpk.yaml", "{}\n"),
        ("modules/b/scpk.yaml", "dependencies:\n  a: {version: 'workspace:*'}\n"),
    ]);
    assert_eq!(ls_ids(dir.path(), &[]), vec!["a@jvm-3", "b@jvm-3"]);
}

#[test]
fn write_errors_fail_the_command() {
    // `/dev/full` fails every write (Linux).
    if !Path::new("/dev/full").exists() {
        return;
    }
    let dir = workspace(&[("scpk-workspace.yaml", WS), ("modules/a/scpk.yaml", "{}\n")]);
    // The last case is a JSON usage error: its write failure is reported, its exit code kept.
    let cases: [(&[&str], i32); 5] = [
        (&["ls"], 1),
        (&["--json", "ls"], 1),
        (&["config", "a"], 1),
        (&["graph", "--format", "dot"], 1),
        (&["--json", "ls", "-F", "nope"], 2),
    ];
    for (args, code) in cases {
        let out = StdCommand::new(assert_cmd::cargo::cargo_bin("scpk"))
            .arg("-C")
            .arg(dir.path())
            .args(args)
            .env("SCPK_AOT_DIR", test_cache::aot_dir())
            .stdout(fs::File::create("/dev/full").unwrap())
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(code), "{args:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("cannot write output"), "{args:?}");
    }
}

#[test]
fn module_discovery_needs_a_manifest_file() {
    let dir = workspace(&[("scpk-workspace.yaml", WS), ("modules/a/scpk.yaml", "{}\n")]);
    fs::create_dir_all(dir.path().join("modules/b/scpk.yaml")).unwrap();
    assert_eq!(ls_ids(dir.path(), &[]), vec!["a@jvm-3"]);
}

#[cfg(unix)]
#[test]
fn module_discovery_skips_unreadable_directories_with_warning_unless_named_directly() {
    use std::os::unix::fs::PermissionsExt;
    if unsafe { libc::geteuid() == 0 } {
        return;
    }
    struct Restore(Vec<PathBuf>);
    impl Drop for Restore {
        fn drop(&mut self) {
            for p in &self.0 {
                let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o755));
            }
        }
    }
    let dir =
        workspace(&[("scpk-workspace.yaml", WS), ("modules/a/scpk.yaml", "{}\n"), ("modules/b/c/scpk.yaml", "{}\n")]);
    fs::create_dir_all(dir.path().join("modules/a/sub")).unwrap();
    let locked_sub = dir.path().join("modules/a/sub");
    let locked_b = dir.path().join("modules/b");
    let _guard = Restore(vec![locked_sub.clone(), locked_b.clone()]);
    fs::set_permissions(&locked_sub, fs::Permissions::from_mode(0o000)).unwrap();
    fs::set_permissions(&locked_b, fs::Permissions::from_mode(0o000)).unwrap();
    // Root or sandboxes may ignore permissions; only check when the permission bites.
    if fs::read_dir(&locked_b).is_ok() {
        return;
    }

    // Globs skip unreadable nested directories with a warning and still discover valid modules.
    let out = scpk(dir.path()).args(["--json", "ls"]).assert().success().get_output().clone();
    let rows: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows, serde_json::json!([{"id": "a@jvm-3", "module": "a", "dir": "modules/a"}]));
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("warning:") && stderr.contains("modules/b"), "{stderr}");
    assert!(stderr.contains("warning:") && stderr.contains("modules/a/sub"), "{stderr}");

    // The discovery warning also explains why a build selector failed to match.
    let out = scpk(dir.path()).args(["--json", "compile", "c"]).assert().code(2).get_output().clone();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(stderr.matches("modules/b").count(), 1, "{stderr}");
    support::error_message(&serde_json::from_slice(&out.stdout).unwrap(), "usage");

    // `config explain --json` carries the discovery warnings in its JSON `warnings` field.
    let explain = json(dir.path(), &["config", "explain"]);
    let warnings = explain["warnings"].as_array().unwrap();
    assert!(warnings.iter().any(|w| w.as_str().is_some_and(|s| s.contains("modules/b"))), "{explain:#}");

    // The same warning must survive a later graph error in the Rust API and the MCP tool.
    let manifest = dir.path().join("modules/a/scpk.yaml");
    let other = dir.path().join("modules/other");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("scpk.yaml"), "dependencies: {a: 'workspace:*'}\n").unwrap();
    fs::write(&manifest, "dependencies: {other: 'workspace:*'}\n").unwrap();
    let failure = scpk_api::query::graph(dir.path(), Default::default()).unwrap_err();
    assert!(failure.error.message.contains("cycle"), "{failure:?}");
    assert!(failure.messages.warnings.iter().any(|w| w.contains("modules/b")));
    let mut cmd = std::process::Command::new(assert_cmd::cargo::cargo_bin("scpk"));
    cmd.arg("-C").arg(dir.path()).env("SCPK_CONFIG", test_cache::empty_user_config());
    let reply = crate::compile::mcp_tool(cmd, "graph", serde_json::json!({}), true);
    assert_eq!(reply["warnings"], serde_json::json!(failure.messages.warnings));
    assert!(support::error_message(&reply, "config").contains("cycle"));
    fs::write(&manifest, "{}\n").unwrap();
    fs::remove_file(other.join("scpk.yaml")).unwrap();

    // `!modules/b` alone leaves `modules/b/c` included, so the warning still appears.
    let ws = "toolchain: {scala: '3.9.0'}\nmodules: ['modules/**', '!modules/b']\n";
    fs::write(dir.path().join("scpk-workspace.yaml"), ws).unwrap();
    let out = scpk(dir.path()).args(["--json", "ls"]).assert().success().get_output().clone();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("modules/b"), "{stderr}");

    // Finite-depth exclusions leave deeper module directories included.
    let ws = "toolchain: {scala: '3.9.0'}\nmodules: ['modules/**', '!modules/b', '!modules/b/*', '!modules/b/*/*', '!modules/b/*/*/*']\n";
    fs::write(dir.path().join("scpk-workspace.yaml"), ws).unwrap();
    let out = scpk(dir.path()).args(["--json", "ls"]).assert().success().get_output().clone();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("modules/b"), "{stderr}");

    // A fully excluded subtree's errors don't matter and produce no warning for it.
    let ws = "toolchain: {scala: '3.9.0'}\nmodules: ['modules/**', '!modules/b', '!modules/b/**']\n";
    fs::write(dir.path().join("scpk-workspace.yaml"), ws).unwrap();
    let out = scpk(dir.path()).args(["--json", "ls"]).assert().success().get_output().clone();
    let rows: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rows, serde_json::json!([{"id": "a@jvm-3", "module": "a", "dir": "modules/a"}]));
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(!stderr.contains("modules/b"), "{stderr}");

    // A `modules:` entry naming an unreadable directory directly fails with a clear error.
    let ws = "toolchain: {scala: '3.9.0'}\nmodules: ['modules/a', 'modules/b']\n";
    fs::write(dir.path().join("scpk-workspace.yaml"), ws).unwrap();
    let err = config_error(dir.path(), &["ls"]);
    assert!(err.contains("modules/b"), "{err}");
    let out = scpk(dir.path()).args(["--json", "ls"]).assert().code(2).get_output().stdout.clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(doc["ok"], false);
    assert_eq!(doc["error"]["kind"], "config");
    assert!(doc["error"]["diagnostics"].to_string().contains("modules/b"), "{doc:#}");
}

#[test]
fn module_discovery_ignores_gitignore() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        (".gitignore", "modules/b/\n"),
        (".ignore", "modules/c/\n"),
        ("modules/a/scpk.yaml", "{}\n"),
        ("modules/b/scpk.yaml", "{}\n"),
        ("modules/c/scpk.yaml", "{}\n"),
        ("modules/target/scpk.yaml", "{}\n"),
        ("modules/.hidden/scpk.yaml", "{}\n"),
    ]);
    git(dir.path(), &["init", "-q", "-b", "main"]);
    assert_eq!(ls_ids(dir.path(), &[]), vec!["a@jvm-3", "b@jvm-3", "c@jvm-3"]);
}

#[cfg(unix)]
#[test]
fn module_discovery_follows_symlinks_and_tolerates_loops() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", "toolchain: {scala: '3.9.0'}\nmodules: ['modules/*', 'linked/**']\n"),
        ("modules/a/scpk.yaml", "{}\n"),
        ("elsewhere/b/scpk.yaml", "{}\n"),
    ]);
    std::os::unix::fs::symlink(dir.path().join("elsewhere/b"), dir.path().join("modules/b")).unwrap();
    fs::create_dir_all(dir.path().join("linked")).unwrap();
    std::os::unix::fs::symlink(dir.path().join("linked"), dir.path().join("linked/loop")).unwrap();
    assert_eq!(ls_ids(dir.path(), &[]), vec!["a@jvm-3", "b@jvm-3"]);
}

#[test]
fn module_name_errors_show_the_value() {
    let dir = workspace(&[("scpk-workspace.yaml", WS), ("modules/My_Mod/scpk.yaml", "{}\n")]);
    let err = config_error(dir.path(), &["ls"]);
    assert!(
        err.contains("modules/My_Mod/scpk.yaml: invalid module name `My_Mod` (taken from the directory name)"),
        "{err}"
    );

    let dir = workspace(&[("scpk-workspace.yaml", WS), ("modules/a/scpk.yaml", "name: Bad Name\n")]);
    let err = config_error(dir.path(), &["ls"]);
    assert!(err.contains("modules/a/scpk.yaml: name: invalid module name `Bad Name`"), "{err}");
}

#[test]
fn source_directories_may_point_anywhere_inside_the_workspace() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/a/scpk.yaml", "sources: [src, ../shared, ../../common]\ntestResources: [./res]\n"),
    ]);
    let v = json(dir.path(), &["config", "a"]);
    assert_eq!(v[0]["sources"], serde_json::json!(["modules/a/src", "modules/shared", "common"]));
    assert_eq!(v[0]["testResources"], serde_json::json!(["modules/a/res"]));

    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/a/scpk.yaml", "sources: [src, ../../../outside]\ntestResources: [/etc]\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    once(&err, "modules/a/scpk.yaml: sources[1]: `../../../outside` is outside the workspace");
    once(&err, "modules/a/scpk.yaml: testResources[0]: `/etc` is an absolute path");

    // A preset's directories are checked against each module that uses it.
    let ws = format!("{WS}presets:\n  lib: {{resources: ['../res']}}\n");
    let dir = workspace(&[
        ("scpk-workspace.yaml", &ws),
        ("scpk.yaml", "name: root\nextends: [lib]\n"),
        ("modules/a/scpk.yaml", "extends: [lib]\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    once(&err, "scpk.yaml: resources: `../res` (from a preset) is outside the workspace for this module");
    assert!(!err.contains("modules/a/scpk.yaml"), "{err}");
}

#[test]
fn graph_errors_point_at_modules() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/a/scpk.yaml", "dependencies: {b: 'workspace:*'}\n"),
        ("modules/b/scpk.yaml", "runtimeDependencies: {a: 'workspace:*'}\n"),
    ]);
    let err = config_error(dir.path(), &["graph"]);
    assert!(err.contains("modules/a/scpk.yaml: dependency cycle: a@jvm-3 → b@jvm-3 → a@jvm-3"), "{err}");

    let dir = workspace(&[
        ("scpk-workspace.yaml", CROSS_WS),
        ("modules/a/scpk.yaml", "extends: [cross]\nprovidedDependencies: {b: 'workspace:*'}\n"),
        ("modules/b/scpk.yaml", "{}\n"),
    ]);
    let err = config_error(dir.path(), &["graph"]);
    assert!(
        err.contains(
            "modules/a/scpk.yaml: providedDependencies.b: a@jvm-2.13 depends on `b`, which has no matching variant"
        ),
        "{err}"
    );
}

#[test]
fn modules_that_fail_to_load_are_not_unknown_to_their_dependents() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/b/scpk.yaml", "platforms: [js]\n"),
        ("modules/a/scpk.yaml", "dependencies: {b: 'workspace:*'}\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    once(&err, "modules/b/scpk.yaml: platforms: the `js` platform is not supported yet (planned for Phase 2)");
    assert!(!err.contains("unknown workspace module"), "{err}");

    // The name comes from `name:` when the file has one, even if the file doesn't validate.
    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/b/scpk.yaml", "name: lib\nscalacOptoins: [-x]\n"),
        ("modules/a/scpk.yaml", "dependencies: {lib: 'workspace:*'}\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    once(&err, "modules/b/scpk.yaml");
    assert!(!err.contains("unknown workspace module"), "{err}");
}

#[test]
fn unknown_workspace_modules_never_suggest_the_depending_module() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/core/scpk.yaml", "dependencies: {cor: 'workspace:*'}\n"),
        ("modules/util/scpk.yaml", "{}\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    once(&err, "modules/core/scpk.yaml: dependencies.cor: unknown workspace module `cor`");
    assert!(!err.contains("did you mean"), "{err}");
}

#[test]
fn scpk_version_pin_is_not_supported_yet() {
    let ws = format!("scpk: 0.4.2\n{WS}");
    let dir = workspace(&[("scpk-workspace.yaml", &ws), ("modules/a/scpk.yaml", "{}\n")]);
    let err = config_error(dir.path(), &["ls"]);
    once(&err, "scpk-workspace.yaml: scpk: `scpk` is not supported yet (planned for Phase 3)");
}

#[test]
fn version_ranges_are_rejected_at_load_time() {
    for r in [
        "'^0.14.10'",
        "'~1.2.3'",
        "'>=1.2 <2'",
        "'[1.0,2.0)'",
        "1.2.+",
        "1.2.x",
        "'*'",
        "LATEST",
        "RELEASE",
        "latest.release",
        "latest.integration",
        "latest.stable",
    ] {
        let dir = workspace(&[
            ("scpk-workspace.yaml", WS),
            ("modules/a/scpk.yaml", &format!("dependencies:\n  org.foo:bar: {r}\n")),
        ]);
        let err = config_error(dir.path(), &["ls"]);
        assert!(err.contains("version range"), "{r}: {err}");
    }

    let dir = workspace(&[
        (
            "scpk-workspace.yaml",
            &format!(
                "{WS}catalog:\n  org.foo:cat: '^1.0'\nboms:\n  org.foo:bom: '~2.0'\noverrides:\n  org.foo:ov: '>=1.0'\n"
            ),
        ),
        ("modules/a/scpk.yaml", "dependencies:\n  org.foo:baz: 1.0.0+build.5\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    once(&err, "scpk-workspace.yaml: catalog.org.foo:cat: `^1.0` looks like a version range");
    once(&err, "scpk-workspace.yaml: boms.org.foo:bom: `~2.0` looks like a version range");
    once(&err, "scpk-workspace.yaml: overrides.org.foo:ov: `>=1.0` looks like a version range");

    // SemVer build metadata (`+` not at the end) is accepted as an exact version.
    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/a/scpk.yaml", "dependencies:\n  org.foo:baz: 1.0.0+build.5\n"),
    ]);
    let v = json(dir.path(), &["config", "a"]);
    assert_eq!(v[0]["dependencies"][0]["version"], "1.0.0+build.5");
}

#[test]
fn double_bang_tags_are_errors() {
    let ws = format!("{WS}presets:\n  lib: {{scalacOptions: [-a, -Werror]}}\n");
    let dir = workspace(&[
        ("scpk-workspace.yaml", &ws),
        ("modules/a/scpk.yaml", "extends: [lib]\nscalacOptions: !!replace [-a]\nrelease: !!str 17\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    once(
        &err,
        "modules/a/scpk.yaml: scalacOptions: unknown YAML tag `!!replace`\n  help: write `!replace` with a single `!`",
    );
    once(&err, "modules/a/scpk.yaml: release: unknown YAML tag `!!str`");

    // Also when the file starts with a document marker.
    let dir =
        workspace(&[("scpk-workspace.yaml", &ws), ("modules/a/scpk.yaml", "---\nscalacOptions: !!replace [-a]\n")]);
    let err = config_error(dir.path(), &["ls"]);
    once(&err, "modules/a/scpk.yaml: scalacOptions: unknown YAML tag `!!replace`");
}

#[test]
fn lone_scala_majors_other_than_3_are_invalid_selectors() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", CROSS_WS),
        ("modules/core/scpk.yaml", "extends: [cross]\nvariants:\n  '2': {scalacOptions: [-x]}\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    once(
        &err,
        "modules/core/scpk.yaml: variants.2: invalid variant selector `2`: `2` is not a Scala binary version\n  help: use a binary version such as 2.12 or 2.13",
    );

    let dir = workspace(&[("scpk-workspace.yaml", CROSS_WS), ("modules/core/scpk.yaml", "extends: [cross]\n")]);
    scpk(dir.path()).args(["ls", "-F", "core@2"]).assert().code(2).stderr(predicate::str::contains(
        "invalid selector `core@2`: `2` is not a Scala binary version; use a binary version such as 2.12 or 2.13",
    ));
    assert_eq!(ls_ids(dir.path(), &["-F", "core@3"]), vec!["core@jvm-3"]);
}

#[test]
fn failed_replace_fallback_reports_the_real_error() {
    let ws = format!("{WS}presets:\n  lib: {{release: '11'}}\n");
    let module_error = |text: &str| {
        let dir = workspace(&[("scpk-workspace.yaml", &ws), ("modules/a/scpk.yaml", text)]);
        config_error(dir.path(), &["ls"])
    };

    // The `!replace` scalar comes first and is valid: the error is the typo after it.
    let err = module_error("extends: [lib]\nrelease: !replace 17\nscalacOption: [-z]\n");
    assert!(
        err.contains("modules/a/scpk.yaml: unknown key `scalacOption`\n  help: did you mean `scalacOptions`?"),
        "{err}"
    );
    assert!(!err.contains("release"), "{err}");

    // … or a value of the wrong type after it (no position: it's from the untagged value).
    let err = module_error("extends: [lib]\nrelease: !replace 17\nmainClass: [x]\n");
    assert!(err.contains("modules/a/scpk.yaml: mainClass: invalid type"), "{err}");
    assert!(!err.contains("release"), "{err}");

    // The same key in both parses keeps the original position.
    let err = module_error("extends: [lib]\nmainClass: [x]\nrelease: !replace '17'\n");
    assert!(err.contains("modules/a/scpk.yaml:2:12: mainClass: invalid type"), "{err}");
}

#[test]
fn drive_letter_source_directories_are_absolute_everywhere() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/a/scpk.yaml", "sources: ['C:/src']\nresources: ['c:\\res']\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    once(&err, "modules/a/scpk.yaml: sources[0]: `C:/src` is an absolute path");
    once(&err, "modules/a/scpk.yaml: resources[0]: `c:\\res` is an absolute path");
}

#[cfg(unix)]
#[test]
fn module_discovery_walks_only_the_glob_prefixes() {
    let dir = workspace(&[("scpk-workspace.yaml", WS), ("modules/a/scpk.yaml", "{}\n")]);
    // Outside `modules/`: a tree of symlinks that takes 8^8 steps to walk with links followed.
    let fan = dir.path().join("fan");
    for level in 0..=8 {
        fs::create_dir_all(fan.join(format!("d{level}"))).unwrap();
    }
    for level in 0..8 {
        for i in 0..8 {
            let link = fan.join(format!("d{level}/l{i}"));
            std::os::unix::fs::symlink(fan.join(format!("d{}", level + 1)), link).unwrap();
        }
    }
    scpk(dir.path())
        .args(["ls"])
        .timeout(std::time::Duration::from_secs(20))
        .assert()
        .success()
        .stdout("a@jvm-3  modules/a\n");
}

#[test]
fn config_explain_shows_machine_settings_and_ignored_sources() {
    let ws = "toolchain: {scala: '3.9.0'}\nmodules: ['modules/*']\nrepositories:\n  - central\n  - {id: acme, url: 'https://acme.example/maven', credentials: 'env:ACME_TOKEN'}\n";
    let dir = workspace(&[("scpk-workspace.yaml", ws), ("modules/a/scpk.yaml", "{}\n")]);
    let config = dir.path().join("user-config.yaml");
    fs::write(
        &config,
        "mirrors:\n  - {url: 'https://nexus.example/m', mirrorOf: [central]}\n\
         credentials:\n  - {url: 'https://nexus.example', token: 'env:NEXUS_TOKEN'}\n",
    )
    .unwrap();
    let maven = dir.path().join("m2");
    fs::create_dir_all(&maven).unwrap();
    fs::write(
        maven.join("settings.xml"),
        "<settings><mirrors><mirror><id>corp</id><mirrorOf>*</mirrorOf><url>https://corp/m</url></mirror></mirrors></settings>",
    )
    .unwrap();
    let explain = |json: bool| {
        let mut cmd = scpk(dir.path());
        cmd.env("SCPK_CONFIG", &config)
            .env("MAVEN_HOME", &maven)
            .env("NEXUS_TOKEN", "s3cret-token")
            .env_remove("ACME_TOKEN")
            .env_remove("COURSIER_MAVEN_SETTINGS")
            .env_remove("HTTPS_PROXY")
            .env_remove("https_proxy");
        if json {
            cmd.arg("--json");
        }
        let out = cmd.args(["config", "explain"]).assert().success().get_output().stdout.clone();
        String::from_utf8(out).unwrap()
    };
    let text = explain(false);
    assert!(!text.contains("s3cret-token"), "{text}");
    assert!(text.contains("central  https://repo1.maven.org/maven2/\n"), "{text}");
    assert!(text.contains("via mirror https://nexus.example/m/  (user config, mirrorOf central)"), "{text}");
    assert!(text.contains("credentials: bearer token from env NEXUS_TOKEN  (user config)"), "{text}");
    assert!(text.contains("credentials: bearer token from env ACME_TOKEN (not set)  (scpk-workspace.yaml)"), "{text}");
    assert!(
        text.contains(
            "m2/settings.xml (MAVEN_HOME): mirror \"corp\" for * (https://corp) (would apply to central, acme)"
        ),
        "{text}"
    );

    let json: serde_json::Value = serde_json::from_str(&explain(true)).unwrap();
    assert_eq!(json["repositories"][0]["effectiveUrl"], "https://nexus.example/m/");
    assert_eq!(
        json["repositories"][1]["credentials"]["secret"],
        serde_json::json!({"from": "env", "name": "ACME_TOKEN", "set": false})
    );
    assert!(json["ignored"].as_array().unwrap().iter().any(|i| i["setting"].as_str().unwrap().contains("corp")));
    assert_eq!(json["userConfig"]["exists"], true);

    // `config` with targets still prints variants.
    let out = scpk(dir.path()).args(["config", "a"]).assert().success().get_output().stdout.clone();
    assert!(String::from_utf8_lossy(&out).contains("a@jvm-3"));
}

#[test]
fn direct_bom_requests_retain_their_source_and_require_an_import() {
    let dir = workspace(&[("scpk.yaml", "name: app\nscala: none\n")]);
    let file = dir.path().join("scpk.yaml");
    for (invalid, expected) in [
        ("dependencies:\n  a:lib: bom", "imports no applicable BOM"),
        ("overrides:\n  a:lib: bom", "overrides must be exact versions"),
        ("catalog:\n  a:lib: bom", "catalog entries must be exact versions"),
        ("boms:\n  a:platform: bom", "a BOM import requires an exact version or catalog reference"),
        (
            "boms: {a:platform: 1}\ncatalog: {a:lib: bom}\ndependencies: {a:lib: catalog}",
            "catalog entries must be exact versions",
        ),
        (
            "boms: {a:platform: 1}\ncatalogs: {legacy: {a:lib: bom}}\ndependencies: {a:lib: catalog:legacy}",
            "catalog entries must be exact versions",
        ),
    ] {
        fs::write(&file, format!("name: app\nscala: none\n{invalid}\n")).unwrap();
        let error = config_error(dir.path(), &["config"]);
        assert!(error.contains(expected), "{invalid}: {error}");
    }
    fs::write(&file, "name: app\nscala: none\nboms:\n  a:platform: 1\n").unwrap();
    scpk(dir.path()).args(["add", "a:lib@bom", "--no-install"]).assert().success();
    let cfg = json(dir.path(), &["config"]);
    let dep = &cfg[0]["dependencies"][0];
    assert_eq!(dep["version"], "bom");
    assert_eq!(dep["source"], serde_json::json!([{"kind":"bom","declared":"bom"}]));
    let before = fs::read(&file).unwrap();
    for arg in ["a:lib@2", "a:lib:2"] {
        scpk(dir.path())
            .args(["update", arg, "--no-install"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("BOM-managed request"));
    }
    for action in ["outdated", "dedupe"] {
        let report = json(dir.path(), &[action, "a:lib"]);
        assert!(report["warnings"][0].as_str().unwrap().contains("BOM-managed request"), "{report}");
    }
    assert_eq!(fs::read(&file).unwrap(), before);
}

#[test]
fn bom_versions_resolve_through_catalogs() {
    let ws = format!(
        "{WS}catalog:\n  a:bom: '1.0'\ncatalogs:\n  x:\n    b:bom: '2.0'\nboms:\n  a:bom: catalog\n  b:bom: catalog:x\n"
    );
    let dir =
        workspace(&[("scpk-workspace.yaml", &ws), ("modules/m/scpk.yaml", "boms:\n  a:bom: '1.5'\n  c:bom: '3'\n")]);
    let boms = &json(dir.path(), &["config", "m"])[0]["boms"];
    // Workspace BOMs first; the module's `a:bom` replaces the workspace one in place.
    let got: Vec<(String, Value, Value)> = boms
        .as_array()
        .unwrap()
        .iter()
        .map(|b| (b["coord"].as_str().unwrap().into(), b["version"].clone(), b["source"].clone()))
        .collect();
    assert_eq!(
        got,
        vec![
            ("a:bom".into(), serde_json::json!("1.5"), serde_json::json!([{"kind": "inline", "declared": "1.5"}])),
            (
                "b:bom".into(),
                serde_json::json!("2.0"),
                serde_json::json!([
                    {"kind": "inline", "declared": "catalog:x"},
                    {"kind": "catalog", "name": "x", "declared": "2.0"}
                ])
            ),
            ("c:bom".into(), serde_json::json!("3"), serde_json::json!([{"kind": "inline", "declared": "3"}])),
        ]
    );
}

#[test]
fn bom_errors() {
    let dir = workspace(&[
        ("scpk-workspace.yaml", &format!("{WS}catalogs:\n  x: {{}}\n")),
        ("modules/m/scpk.yaml", "scala: ['3.9.0', '2.13.18']\nboms:\n  a:bom: catalog:nope\n  d:bom: catalog\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    once(&err, "modules/m/scpk.yaml: boms.a:bom: unknown catalog `nope`");
    once(&err, "modules/m/scpk.yaml: boms.d:bom: `d:bom` is not in the default catalog");

    // The old list form points at the map form.
    let dir = workspace(&[("scpk-workspace.yaml", WS), ("modules/m/scpk.yaml", "boms:\n  - a:bom:1\n")]);
    let err = config_error(dir.path(), &["ls"]);
    assert!(err.contains("`boms` is a map of coordinate to version"), "{err}");
}

#[test]
fn java_only_modules_and_scala_boms() {
    // A workspace `org::name` BOM is skipped for a Java-only module; its own is an error.
    let ws = format!("{WS}boms:\n  'org.x::s-bom': '1'\n  'org.x:j-bom': '2'\n");
    let dir = workspace(&[("scpk-workspace.yaml", &ws), ("modules/j/scpk.yaml", "scala: none\n")]);
    let boms = &json(dir.path(), &["config", "j"])[0]["boms"];
    assert_eq!(boms.as_array().unwrap().len(), 1, "{boms}");
    assert_eq!(boms[0]["coord"], "org.x:j-bom");

    let dir = workspace(&[
        ("scpk-workspace.yaml", WS),
        ("modules/j/scpk.yaml", "scala: none\nboms:\n  'org.x::s-bom': '1'\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    once(&err, "modules/j/scpk.yaml: boms.org.x::s-bom: `org.x::s-bom` needs a Scala version");
}

#[test]
fn workspace_bom_errors_are_reported_once() {
    let ws = format!("{WS}boms:\n  a:bom: catalog\n");
    let dir = workspace(&[
        ("scpk-workspace.yaml", &ws),
        ("modules/a/scpk.yaml", "{}\n"),
        ("modules/b/scpk.yaml", "scala: ['3.9.0', '2.13.18']\n"),
    ]);
    let err = config_error(dir.path(), &["ls"]);
    once(&err, "scpk-workspace.yaml: boms.a:bom: `a:bom` is not in the default catalog");
}

#[test]
fn init_writes_a_workspace_that_loads_then_adds_a_module() {
    let tmp = tempfile::tempdir().unwrap();
    // DIR is relative to -C (and is not mistaken for -C itself). The space makes the hint quote.
    let report = json(tmp.path(), &["init", "my ws/hello", "--workspace"]);
    assert_eq!(report["kind"], "workspace");
    assert_eq!(report["variants"], serde_json::json!(["app@jvm-3"]));
    let root = tmp.path().join("my ws/hello");
    assert!(root.join("scpk-workspace.yaml").is_file());
    assert!(!root.join("hello").exists());
    assert_eq!(stdout(&root, &["ls"]).split_whitespace().collect::<Vec<_>>(), ["app@jvm-3", "modules/app"]);

    // The hint names the root unless scpk runs there: `-C` alone doesn't move the user.
    let hint = String::from_utf8(
        scpk(&root)
            .args(["init", "modules/core"])
            .current_dir(tmp.path())
            .assert()
            .success()
            .get_output()
            .stdout
            .clone(),
    )
    .unwrap();
    let quoted = format!("'{}'", root.canonicalize().unwrap().display().to_string().replace('\'', r"'\''"));
    assert!(hint.contains(&format!("then `scpk -C {quoted} compile`")), "{hint}");
    fs::remove_dir_all(root.join("modules/core")).unwrap();
    let text = String::from_utf8(
        scpk(&root).args(["init", "modules/core"]).current_dir(&root).assert().success().get_output().stdout.clone(),
    )
    .unwrap();
    assert!(text.starts_with("Added module `core` (core@jvm-3)"), "{text}");
    assert!(text.contains("depend on it with `core: workspace:*`, then `scpk compile`"), "{text}");
    scpk(&root)
        .args(["init", "."])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("is already a workspace: it has an scpk-workspace.yaml"));
}

#[test]
fn init_makes_a_single_module_project_that_converts_to_a_workspace() {
    let tmp = tempfile::tempdir().unwrap();
    let report = json(tmp.path(), &["init", "My Proj"]);
    assert_eq!(report["kind"], "single-module");
    assert_eq!(report["module"], "my-proj");
    let root = tmp.path().join("My Proj");
    assert_eq!(stdout(&root, &["ls"]).split_whitespace().collect::<Vec<_>>(), ["my-proj@jvm-3", "."]);
    let text =
        String::from_utf8(scpk(&root).args(["init", "--name", "x", "y"]).current_dir(&root).output().unwrap().stderr)
            .unwrap();
    assert!(text.contains("inside the single-module project"), "{text}");
    let yaml = fs::read_to_string(root.join("scpk.yaml")).unwrap();
    fs::write(root.join("scpk.yaml"), yaml + "\n# Shared versions.\ncatalog:\n  org.scalameta::munit: 1.2.1\n")
        .unwrap();

    // Run from inside the module's sources: the project is found from there.
    let report = json(&root.join("src/main"), &["convert", "workspace"]);
    assert_eq!(report["moduleDir"], "modules/my-proj");
    assert_eq!(report["workspaceKeys"], serde_json::json!(["catalog"]));
    assert_eq!(report["newModuleScala"], "3.9.0");
    assert!(fs::read_to_string(root.join("scpk-workspace.yaml")).unwrap().contains("# Shared versions.\ncatalog:"));
    assert_eq!(stdout(&root, &["ls"]).split_whitespace().collect::<Vec<_>>(), ["my-proj@jvm-3", "modules/my-proj"]);
    let text = String::from_utf8(
        scpk(&root).args(["init", "modules/lib", "--scala", "3.9.0"]).current_dir(&root).output().unwrap().stdout,
    )
    .unwrap();
    assert!(text.starts_with("Added module `lib`"), "{text}");
    scpk(&root)
        .args(["run"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("the workspace has 2 modules; name the one to run: lib, my-proj"));
    scpk(&root)
        .args(["convert", "workspace"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("is already a workspace"));
}

#[test]
fn convert_config_error_keeps_context_and_location() {
    let dir = workspace(&[("scpk.yaml", "name: app\nplatforms: [jmv]\n")]);
    let summary = "the project does not load, so nothing was changed";
    let err = config_error(dir.path(), &["convert", "workspace"]);
    once(&err, summary);
    let out = scpk(dir.path()).args(["--json", "convert", "workspace"]).assert().code(2);
    let doc: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    let message = support::error_message(&doc, "config");
    assert!(message.starts_with(&format!("{summary}\nscpk.yaml:")), "{message}");
    assert_eq!(doc["error"]["diagnostics"][0]["file"], "scpk.yaml");
}

#[test]
fn invalid_toolchain_jdk_is_a_config_error() {
    let dir = workspace(&[("scpk.yaml", "name: app\nscala: none\ntoolchain:\n  jdk: temurin\n")]);
    let err = config_error(dir.path(), &["ls"]);
    once(&err, "scpk.yaml: toolchain.jdk: `temurin` is not a valid JDK specification");
}

#[cfg(unix)]
#[test]
fn toolchain_jdk_enforcement_errors_in_ci_and_frozen_install() {
    if !java_available() {
        return;
    }
    let dir = workspace(&[("scpk.yaml", "name: app\nscala: none\ntoolchain:\n  jdk: '99'\nlock:\n  jdk: '25'\n")]);
    let cache = tempfile::tempdir().unwrap();

    // Non-frozen install warns locally and still succeeds.
    let out = scpk(dir.path())
        .args(["--json", "install"])
        .env("SCPK_TEST_SKIP_BOOT", "1")
        .env("COURSIER_CACHE", cache.path())
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let install_doc: Value = serde_json::from_slice(&out).unwrap();
    assert!(
        install_doc["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().is_some_and(|s| s.contains("toolchain.jdk in scpk.yaml requires JDK 99"))),
        "{install_doc:#}"
    );

    // Frozen install fails with actionable guidance naming scpk.yaml and mise / SCPK_JAVA_HOME.
    scpk(dir.path())
        .args(["install", "--frozen"])
        .env("SCPK_TEST_SKIP_BOOT", "1")
        .env("COURSIER_CACHE", cache.path())
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .assert()
        .code(1)
        .stderr(
            predicate::str::contains("toolchain.jdk in scpk.yaml requires JDK 99")
                .and(predicate::str::contains("mise"))
                .and(predicate::str::contains("SCPK_JAVA_HOME")),
        );

    // `scpk ci` fails with file-anchored GitHub annotation and valid single-document JSON under --json.
    let summary = dir.path().join("ci-summary.md");
    let gh_out = scpk(dir.path())
        .arg("ci")
        .env("SCPK_TEST_SKIP_BOOT", "1")
        .env("COURSIER_CACHE", cache.path())
        .env("GITHUB_ACTIONS", "true")
        .env("GITHUB_STEP_SUMMARY", &summary)
        .env_remove("CI")
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let gh_out = String::from_utf8_lossy(&gh_out);
    assert!(gh_out.contains("::error file=scpk.yaml,title=scpk ci::"), "{gh_out}");

    let json_out = scpk(dir.path())
        .args(["--json", "ci"])
        .env("SCPK_TEST_SKIP_BOOT", "1")
        .env("COURSIER_CACHE", cache.path())
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let ci_doc: Value = serde_json::from_slice(&json_out).unwrap();
    assert_eq!(ci_doc["ok"], false);
    assert!(
        support::error_message(&ci_doc, "command").contains("toolchain.jdk in scpk.yaml requires JDK 99"),
        "{ci_doc:#}"
    );
}

#[cfg(unix)]
#[test]
fn doctor_reports_workspace_outside_and_warnings() {
    if scpk_jvm::worker::java().is_err() {
        support::skip("needs a JDK");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let cache = home.path().join("coursier");
    let daemon_dir = home.path().join("daemons");
    let doctor_json = |dir: &Path, expect_ok: bool| -> Value {
        let assert = scpk(dir)
            .args(["--json", "doctor"])
            .env("HOME", home.path())
            .env("XDG_CACHE_HOME", home.path().join(".cache"))
            .env("COURSIER_CACHE", &cache)
            .env("SCPK_AOT_DIR", home.path().join("aot"))
            .env("SCPK_DAEMON_DIR", &daemon_dir)
            .env("SCPK_DAEMON_FALLBACK_DIR", home.path().join("daemon-fb"))
            .assert();
        let assert = if expect_ok { assert.success() } else { assert.code(1) };
        let out = assert.get_output().stdout.clone();
        serde_json::from_slice(&out)
            .unwrap_or_else(|e| panic!("expected single JSON doc ({e}): {}", String::from_utf8_lossy(&out)))
    };

    // Outside a workspace: machine checks run and workspace check is cleanly skipped.
    let empty = tempfile::tempdir().unwrap();
    let outside = doctor_json(empty.path(), true);
    assert_eq!(outside["ok"], true, "{outside:#}");
    assert!(!daemon_dir.exists(), "doctor must not create missing daemon dir");
    assert!(!home.path().join("daemon-fb").exists(), "doctor must not create missing fallback daemon dir");
    let checks = outside["checks"].as_array().unwrap();
    for id in ["jdk", "jdk.arch", "aot", "cache.coursier", "cache.helpers", "cache.aot", "daemons", "workspace"] {
        assert!(checks.iter().any(|c| c["id"] == id), "missing {id}: {outside:#}");
    }
    assert!(
        checks.iter().any(|c| c["id"] == "workspace"
            && c["status"] == "ok"
            && c["message"].as_str().is_some_and(|m| m.contains("no workspace found"))),
        "{outside:#}"
    );

    // Inside a healthy workspace: workspace, lockfile, credentials, and Metals v2 floor pass.
    let healthy = workspace(&[
        ("scpk-workspace.yaml", "modules: ['modules/*']\ntoolchain:\n  scala: '3.9.0'\nrepositories:\n  - central\n"),
        ("modules/app/scpk.yaml", "{}\n"),
        (
            "scpk-lock.yaml",
            "lockfileVersion: 1\nsystems: [linux-x86_64]\ndefaultSystems: 1\njdk: '25'\nvariants: {}\nboot: {}\n",
        ),
    ]);
    let broken_graphs = workspace(&[
        ("scpk.yaml", "name: app\nscala: none\n"),
        ("scpk-lock.yaml", "lockfileVersion: 2\nsystems: [linux-x86_64]\njdk: '25'\ngraphs: {format: 1}\n"),
    ]);
    let broken = doctor_json(broken_graphs.path(), false);
    let check = broken["checks"].as_array().unwrap().iter().find(|c| c["id"] == "lockfile").unwrap();
    assert_eq!(check["status"], "error");
    assert!(check["help"].as_str().unwrap().contains("restore a valid v2 lock"));
    let report = doctor_json(healthy.path(), true);
    assert_eq!(report["ok"], true, "{report:#}");
    assert_eq!(report["summary"]["errors"], 0, "{report:#}");
    let checks = report["checks"].as_array().unwrap();
    for id in ["workspace", "lockfile", "credentials", "metals.scala3"] {
        assert!(checks.iter().any(|c| c["id"] == id && c["status"] == "ok"), "expected {id} ok: {report:#}");
    }

    // Warn on toolchain.jdk mismatch, Scala 3 below Metals v2 floor, and unset credential env var.
    let warned = workspace(&[
        (
            "scpk-workspace.yaml",
            "modules: ['modules/*']\ntoolchain:\n  scala: '3.3.6'\n  jdk: '99'\nrepositories:\n  - id: priv\n    url: https://repo.example/maven\n    credentials:\n      user: env:MISSING_DOCTOR_USER\n      password: env:MISSING_DOCTOR_TOKEN\n",
        ),
        ("modules/app/scpk.yaml", "{}\n"),
    ]);
    let warn_report = scpk(warned.path())
        .args(["--json", "doctor"])
        .env_remove("MISSING_DOCTOR_USER")
        .env_remove("MISSING_DOCTOR_TOKEN")
        .env("HOME", home.path())
        .env("XDG_CACHE_HOME", home.path().join(".cache"))
        .env("COURSIER_CACHE", &cache)
        .env("SCPK_AOT_DIR", home.path().join("aot"))
        .env("SCPK_DAEMON_DIR", &daemon_dir)
        .env("SCPK_DAEMON_FALLBACK_DIR", home.path().join("daemon-fb"))
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let warn_doc: Value = serde_json::from_slice(&warn_report).unwrap();
    assert_eq!(warn_doc["ok"], true, "{warn_doc:#}");
    let warn_checks = warn_doc["checks"].as_array().unwrap();
    for (id, needle) in [
        ("jdk.toolchain", "JDK 99"),
        ("metals.scala3", "Metals v2"),
        ("credentials", "MISSING_DOCTOR_TOKEN"),
        ("lockfile", "not found"),
    ] {
        let found = warn_checks.iter().find(|c| c["id"] == id).unwrap_or_else(|| panic!("missing {id}: {warn_doc:#}"));
        assert_eq!(found["status"], "warn", "{found:#}");
        let haystack = format!("{} {}", found["message"], found["detail"]);
        assert!(haystack.contains(needle), "expected {needle} in {found:#}");
    }

    // Missing explicit SCPK_JAVA fails `doctor` with exit code 1 and valid single-document JSON.
    let out = scpk(empty.path())
        .args(["--json", "doctor"])
        .env("HOME", home.path())
        .env("XDG_CACHE_HOME", home.path().join(".cache"))
        .env("COURSIER_CACHE", &cache)
        .env("SCPK_AOT_DIR", home.path().join("aot"))
        .env("SCPK_DAEMON_DIR", &daemon_dir)
        .env("SCPK_DAEMON_FALLBACK_DIR", home.path().join("daemon-fb"))
        .env("SCPK_JAVA", home.path().join("missing-java"))
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let err_doc: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(err_doc["ok"], false, "{err_doc:#}");
    assert!(err_doc["summary"]["errors"].as_u64().unwrap() >= 1, "{err_doc:#}");
    assert!(
        err_doc["checks"].as_array().unwrap().iter().any(|c| c["id"] == "jdk" && c["status"] == "error"),
        "{err_doc:#}"
    );

    // Doctor preserves daemon directory permissions and leftover files while still reporting failures.
    // Match `daemon::existing_dir()` fallback selection when `daemon_dir`'s socket probe > 100 bytes.
    use std::os::unix::fs::PermissionsExt;
    let effective_daemon_dir = if daemon_dir.join(format!("{}.sock", "0".repeat(16))).as_os_str().len() > 100 {
        home.path().join("daemon-fb")
    } else {
        daemon_dir.clone()
    };
    fs::create_dir_all(&effective_daemon_dir).unwrap();
    fs::set_permissions(&effective_daemon_dir, fs::Permissions::from_mode(0o755)).unwrap();
    let stale_info = effective_daemon_dir.join("dead000000000000.json");
    let failed_marker = effective_daemon_dir.join("dead000000000000.failed");
    fs::write(&stale_info, "{}").unwrap();
    fs::write(&failed_marker, "boom").unwrap();
    let daemon_doc = doctor_json(empty.path(), true);
    assert_eq!(fs::metadata(&effective_daemon_dir).unwrap().permissions().mode() & 0o777, 0o755);
    assert!(stale_info.exists(), "doctor must not remove stale daemon files");
    assert!(failed_marker.exists(), "doctor must not remove daemon failure markers");
    assert!(
        daemon_doc["checks"].as_array().unwrap().iter().any(|c| c["id"] == "daemons" && c["status"] == "warn"),
        "{daemon_doc:#}"
    );
}

#[test]
fn include_rejects_ambiguous_partial_and_unowned_settings() {
    for (declaration, content, why) in [
        ("include: {a.yaml: [catalog]}\ncatalog: {}", "catalog: {}", "defined inline"),
        ("include: {a.yaml: [boms]}\nboms: {}", "boms: {}", "defined inline"),
        ("include: {a.yaml: [catalogs.x]}\ncatalogs: {x: {}}", "catalogs: {x: {}}", "defined inline"),
        ("include: {a.yaml: [catalogs], b.yaml: [catalogs.x]}", "catalogs: {}", "overlapping"),
        ("include: {a.yaml: [catalogs.x], b.yaml: [catalogs]}", "catalogs: {}", "overlapping"),
        ("include: {a.yaml: [catalog, catalog]}", "catalog: {}", "overlapping"),
        ("include: {a.yaml: [catalog], ./a.yaml: [policy]}", "catalog: {}", "must appear once"),
        ("include: {a.yaml: [catalog.org:name]}", "catalog: {}", "whole workspace keys"),
        ("include: {a.yaml: [catalogs.x.y]}", "catalogs: {}", "whole workspace keys"),
        ("include: {a.yaml: ['*']}", "catalog: {}", "explicit workspace key"),
        ("include: {a.yaml: [scpk]}", "scpk: 1", "must stay"),
        ("include: {a.yaml: [modules]}", "modules: []", "must stay"),
        ("include: {a.yaml: [catalog]}", "include: {a.yaml: [catalog]}", "recursive"),
        ("include: {a.yaml: [catalog]}", "catalog: {}\npolicy: {}", "not delegated"),
        ("include: {a.yaml: [catalogs.x]}", "catalogs: {x: {}, y: {}}", "catalogs.y"),
        ("include: {a.yaml: [catalog, policy]}", "policy: {}", "missing"),
        ("include: {a.yaml: [catalog]}", "catalog: {a:lib: bom}", "exact versions"),
        ("include: {a.yaml: [repositories]}", "repositories: [central, central]", "duplicate repository id"),
        ("include: {a.yaml: [toolchain]}", "toolchain: {jdk: invalid}", "valid JDK"),
    ] {
        let dir = workspace(&[
            ("scpk.yaml", &format!("scala: none\n{declaration}\n")),
            ("a.yaml", content),
            ("b.yaml", "catalogs: {}"),
        ]);
        let err = config_error(dir.path(), &["config"]);
        assert!(err.contains(why) && err.contains("a.yaml"), "{declaration}: {err}");
    }
}

#[test]
fn include_only_allows_local_files_below_the_root() {
    for path in [
        "../outside.yaml",
        "/etc/scpk.yaml",
        "C:/config.yaml",
        "https://example.org/config.yaml",
        "*.yaml",
        "missing.yaml",
        "scpk.yaml",
    ] {
        let ws = workspace(&[("scpk.yaml", &format!("scala: none\ninclude: {{'{path}': [catalog]}}\n"))]);
        let msg = config_error(ws.path(), &["config"]);
        assert!(msg.contains("cannot include") && msg.contains(path), "{msg}");
    }
}

#[cfg(unix)]
#[test]
fn include_rejects_symlinks_in_directories_and_leaf_files() {
    for (from, to) in [("real", "linked"), ("real/config.yaml", "linked/config.yaml")] {
        let ws = workspace(&[
            ("scpk.yaml", "scala: none\ninclude: {linked/config.yaml: [catalog]}\n"),
            ("real/config.yaml", "catalog: {}"),
        ]);
        let dest = ws.path().join(to);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(ws.path().join(from), dest).unwrap();
        assert!(config_error(ws.path(), &["config"]).contains("symlink traversal"));
    }
}

#[test]
fn include_separates_workspace_and_module_settings() {
    let ws = workspace(&[
        (
            "scpk.yaml",
            "name: core\nscala: ['3.9.0', '2.13.18']\nide: {primary: '2.13'}\ninclude: {config.yaml: [ide]}\n",
        ),
        ("config.yaml", "ide: {semanticdb: true}\n"),
    ]);
    assert_eq!(json(ws.path(), &["config"]).as_array().unwrap().len(), 2);
    fs::write(ws.path().join("config.yaml"), "$schema: local\nide: {}\n").unwrap();
    let err = config_error(ws.path(), &["config"]);
    assert!(err.contains("$schema") && err.contains("not delegated"), "{err}");

    let ws = workspace(&[
        ("scpk-workspace.yaml", "modules: [app]\ninclude: {app/scpk.yaml: [catalog]}\n"),
        ("app/scpk.yaml", "name: app\nscala: none\n"),
    ]);
    let err = config_error(ws.path(), &["config"]);
    assert!(err.contains("module manifest cannot also be an included file"), "{err}");
}
