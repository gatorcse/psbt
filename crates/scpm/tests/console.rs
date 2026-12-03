//! Integration tests for `scpm console [target]` interactive Scala REPL (issue #47).

use std::fs;
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use serde_json::Value;

mod fixture_lock;
mod shared_daemon;
mod support;

fn prerequisites() -> bool {
    use scpm::helpers::Helper;
    let has_worker = scpm::worker::helper_jar(Helper::CompileWorker).is_ok();
    let has_resolver = scpm::helpers::jars(Helper::Resolver, None).is_ok();
    let has_java = scpm::worker::java().is_ok();
    if !(has_worker && has_resolver && has_java) {
        support::skip(
            "needs a JDK, the worker jar and the resolver (run `sbt \"package; resolver/stage\"` in worker/)",
        );
        return false;
    }
    true
}

fn worker_jar() -> PathBuf {
    scpm::worker::helper_jar(scpm::helpers::Helper::CompileWorker).expect("checked by prerequisites()")
}

fn copy_dir(from: &Path, to: &Path) {
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            fs::create_dir_all(&target).unwrap();
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn locked_workspace() -> tempfile::TempDir {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/app");
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&src, dir.path());
    let cache = Path::new(env!("CARGO_TARGET_TMPDIR")).join("coursier-cache");
    fixture_lock::seed_lock("app", &src, dir.path(), &cache);
    dir
}

fn scpm(dir: &Path) -> Command {
    let mut cmd = Command::cargo_bin("scpm").unwrap();
    cmd.arg("-C")
        .arg(dir)
        .env("COURSIER_CACHE", Path::new(env!("CARGO_TARGET_TMPDIR")).join("coursier-cache"))
        .env("SCPM_WORKER_JAR", worker_jar())
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .envs(shared_daemon::env())
        .timeout(std::time::Duration::from_secs(300));
    cmd
}

#[test]
fn console_evaluates_scala3_expressions_from_upstream_and_target_modules() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace();
    // Add a helper in the target module itself so we verify BOTH upstream (`util`, `javalib`) and
    // target (`app`) compiled classes are on the REPL classpath.
    fs::write(
        ws.path().join("modules/app/src/main/scala/app/AppHelper.scala"),
        "package app\n\nobject AppHelper:\n  def magic: String = \"from-app-target\"\n",
    )
    .unwrap();

    // Single compound expression so Scala 3.9's REPL-CtrlC-Monitor thread doesn't consume
    // subsequent buffered pipe lines while compiling the first line.
    let script = "{ import util.Greeting; import app.AppHelper; println(\"REPL_OUT=\" + javalib.Shout.shout(Greeting.hello(List(\"Scala3\"))) + \"|\" + AppHelper.magic) }\n";
    let out = scpm(ws.path()).args(["console", "app", "--", "-color:never"]).write_stdin(script).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "console failed:\nstdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.contains("REPL_OUT=HELLO, SCALA3!|from-app-target"),
        "expected REPL to evaluate upstream and target module code:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

#[test]
fn console_evaluates_scala213_variant_expressions() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace();
    let script = "\
println(\"REPL2_OUT=\" + util.Greeting.hello(List(\"Scala2\")) + \"|\" + util.Greeting.version)
:quit
";
    let out = scpm(ws.path()).args(["console", "util@jvm-2.13"]).write_stdin(script).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "Scala 2.13 console failed:\nstdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.contains("REPL2_OUT=Hello, Scala2!|scala 2.13"),
        "expected Scala 2.13 REPL evaluation:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

#[test]
fn console_with_test_flag_includes_test_classes_and_test_dependencies() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace();
    let script = "{ val s = new app.MainSuite(); println(\"TEST_REPL=\" + s.getClass.getName) }\n";
    let out =
        scpm(ws.path()).args(["console", "app", "--test", "--", "-color:never"]).write_stdin(script).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "console --test failed:\nstdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stdout.contains("TEST_REPL=app.MainSuite"),
        "expected --test REPL to load test classes and munit:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
}

#[test]
fn console_rejects_java_only_respects_filters_and_preserves_json_invariant() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace();

    // 1. Java-only module is rejected with exit code 2 and a clear error.
    let out = scpm(ws.path()).args(["console", "javalib"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("Java-only") && stderr.contains("scala: none"), "{stderr}");

    // 2. `-F` filter intersection rejects excluded target with usage error.
    for filter in ["!app", "util"] {
        let out = scpm(ws.path()).args(["-F", filter, "console", "app"]).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "-F {filter}: {out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("`app` is excluded by --filter"), "{out:?}");
    }

    // 3. `--json` without `--print-command` fails cleanly with ONE JSON document (exit 2).
    let out = scpm(ws.path()).args(["--json", "console", "app"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let doc: Value = serde_json::from_slice(&out.stdout).expect("single JSON error document");
    assert_eq!(doc["ok"], false);
    assert_eq!(doc["error"]["kind"], "usage");

    // 4. `--json --print-command` compiles cleanly and prints ONE JSON command spec.
    let out = scpm(ws.path()).args(["--json", "console", "app", "--print-command"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let spec: Value = serde_json::from_slice(&out.stdout).expect("single JSON spec document");
    assert_eq!(spec["variant"], "app@jvm-3");
    assert_eq!(spec["mainClass"], "dotty.tools.repl.Main");
    assert_eq!(spec["test"], false);
    let cp = spec["classpath"].as_array().unwrap();
    assert!(cp.iter().any(|p| p.as_str().unwrap().contains("app@jvm-3")), "{spec:#}");
    assert!(cp.iter().any(|p| p.as_str().unwrap().contains("util@jvm-3")), "{spec:#}");

    // 5. Omitting target in a multi-module workspace gives a clear usage error (exit 2).
    let out = scpm(ws.path()).args(["console", "--print-command"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("3 modules"), "{out:?}");
}

#[test]
fn console_omits_target_in_single_module_project() {
    if !prerequisites() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    scpm(dir.path()).args(["init", "--name", "solo"]).assert().success();
    let out = scpm(dir.path()).args(["--json", "console", "--print-command"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let spec: Value = serde_json::from_slice(&out.stdout).expect("single JSON spec document");
    assert_eq!(spec["variant"], "solo@jvm-3");
    assert_eq!(spec["mainClass"], "dotty.tools.repl.Main");
    assert_eq!(
        PathBuf::from(spec["cwd"].as_str().unwrap()).canonicalize().unwrap(),
        dir.path().canonicalize().unwrap(),
        "{spec:#}"
    );
}

#[test]
fn console_runs_in_effective_dir_selected_by_dash_c_and_default_cwd() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace();
    let elsewhere = tempfile::tempdir().unwrap();
    let expected_ws = ws.path().canonicalize().unwrap();

    // 1. Invoking from `elsewhere` with `-C <ws>` runs the REPL inside `<ws>`.
    let script = "{ println(\"REPL_CWD=\" + new java.io.File(\".\").getCanonicalPath) }\n";
    let out = scpm(ws.path())
        .current_dir(elsewhere.path())
        .args(["console", "app", "--", "-color:never"])
        .write_stdin(script)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "console -C failed:\nstdout:\n{stdout}\nstderr:\n{stderr}");
    let reported_cwd = stdout
        .lines()
        .find_map(|line| line.split_once("REPL_CWD=").map(|(_, rest)| rest))
        .unwrap_or_else(|| panic!("missing REPL_CWD line:\nstdout:\n{stdout}\nstderr:\n{stderr}"));
    assert_eq!(
        PathBuf::from(reported_cwd.trim()).canonicalize().unwrap(),
        expected_ws,
        "expected REPL to run in -C directory:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );

    // 2. Without `-C`, `--print-command --json` records the caller's current working directory.
    let sub = ws.path().join("modules").join("app");
    let expected_sub = sub.canonicalize().unwrap();
    let out = Command::cargo_bin("scpm")
        .unwrap()
        .current_dir(&sub)
        .env("COURSIER_CACHE", Path::new(env!("CARGO_TARGET_TMPDIR")).join("coursier-cache"))
        .env("SCPM_WORKER_JAR", worker_jar())
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .envs(shared_daemon::env())
        .timeout(std::time::Duration::from_secs(300))
        .args(["--json", "console", "app", "--print-command"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let spec: Value = serde_json::from_slice(&out.stdout).expect("single JSON spec document");
    assert_eq!(PathBuf::from(spec["cwd"].as_str().unwrap()).canonicalize().unwrap(), expected_sub, "{spec:#}");
}
