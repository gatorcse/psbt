//! `scpk compile` end to end: needs `cs`, a JDK, network access, and the worker jar built by
//! `sbt package` in worker/ (or SCPK_WORKER_JAR). Skipped with a message otherwise.

use std::fs;
use std::path::{Path, PathBuf};

use std::process::Command as StdCommand;

use assert_cmd::Command;
use serde_json::Value;

use crate::{fixture_lock, shared_daemon, support, test_cache};

/// Prerequisites of the daemon tests: also a platform the daemon runs on.
fn daemon_prerequisites() -> bool {
    scpk_jvm::daemon::SUPPORTED && prerequisites()
}

/// The compile worker and a JDK (no `cs` needed).
fn prerequisites() -> bool {
    use scpk_jvm::helpers::Helper;
    let has_worker = scpk_jvm::worker::helper_jar(Helper::CompileWorker).is_ok();
    let has_java = scpk_jvm::worker::java().is_ok();
    if !(has_worker && has_java) {
        support::skip("needs a JDK and the worker jar (run `sbt package` in worker/)");
        return false;
    }
    true
}

fn workspace() -> tempfile::TempDir {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/app");
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&src, dir.path());
    dir
}

/// Copies the `app` fixture and seeds a cached `scpk-lock.yaml` so tests that don't exercise
/// locking skip starting a cold resolver JVM.
fn locked_workspace() -> tempfile::TempDir {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/app");
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&src, dir.path());
    let cache = test_cache::coursier_cache();
    fixture_lock::seed_lock("app", &src, dir.path(), &cache);
    dir
}

/// A private copy of the compiled Scala 3 app, its dependencies and its tests. Use only
/// when the initial build is setup. No runner, discovery cache, reports or run logs.
pub(super) fn compiled_app() -> tempfile::TempDir {
    use scpk_build::worktree::seed_out_dir;
    use scpk_model::out_layout::OutLayout;

    // Nextest gives each process in a run the same ID. Plain Cargo runs the tests
    // in one process, so one randomly named directory serves the same purpose.
    static RUN: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    let cache = Path::new(env!("CARGO_TARGET_TMPDIR")).join("compiled-apps");
    fs::create_dir_all(&cache).unwrap();
    let run = RUN.get_or_init(|| match std::env::var("NEXTEST_RUN_ID") {
        Ok(id) => cache.join(format!("run-{}", scpk_fs::fs_util::sha256_hex(id.as_bytes()))),
        Err(_) => tempfile::Builder::new().prefix("run-").tempdir_in(&cache).unwrap().keep(),
    });

    let ws = locked_workspace();
    // Protect publication, pruning and cloning, never the tests themselves.
    let lock =
        fs::File::options().create(true).truncate(false).read(true).write(true).open(cache.join("lock")).unwrap();
    lock.lock().unwrap();
    let out = run.join("out");
    if !out.is_dir() {
        // Keep overlapping runs independent. Reclaim old snapshots on a later run.
        for entry in fs::read_dir(&cache).unwrap().flatten() {
            if entry.file_name().to_string_lossy().starts_with("run-")
                && entry.path() != *run
                && let Ok(modified) = entry.metadata().and_then(|m| m.modified())
                && modified.elapsed().is_ok_and(|age| age > std::time::Duration::from_hours(24))
            {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
        let project = locked_workspace();
        scpk(project.path()).args(["compile", "--frozen", "--tests", "app"]).assert().success();
        seed_out_dir(&OutLayout::root(project.path()), &out).unwrap();
    }
    // As in scpk worktree add, preserve Zinc product mtimes and never hardlink.
    seed_out_dir(&out, &OutLayout::root(ws.path())).unwrap();
    ws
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

fn worker_jar() -> PathBuf {
    scpk_jvm::worker::helper_jar(scpk_jvm::helpers::Helper::CompileWorker).expect("checked by prerequisites()")
}

fn scpk(dir: &Path) -> Command {
    let mut cmd = Command::cargo_bin("scpk").unwrap();
    cmd.arg("-C")
        .arg(dir)
        .env("COURSIER_CACHE", test_cache::coursier_cache())
        .env("SCPK_WORKER_JAR", worker_jar())
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        // The shared warm daemon; tests of the daemon itself override this with their own.
        .envs(shared_daemon::env())
        .timeout(std::time::Duration::from_secs(300));
    cmd
}

/// `scpk` with its own cold worker and no daemon: the path that tests of the worker's start
/// (and a few others, to keep it covered) take.
fn cold_scpk(dir: &Path) -> Command {
    let mut cmd = scpk(dir);
    cmd.env("SCPK_NO_DAEMON", "1").env("SCPK_WORKER_HEAP", shared_daemon::HEAP);
    cmd
}

fn compile_json(dir: &Path, args: &[&str]) -> (bool, Value) {
    json_doc(scpk(dir), args)
}

fn cold_compile_json(dir: &Path, args: &[&str]) -> (bool, Value) {
    json_doc(cold_scpk(dir), args)
}

fn json_doc(mut cmd: Command, args: &[&str]) -> (bool, Value) {
    let out = cmd.args(["--json", "compile"]).args(args).output().unwrap();
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|_| {
        panic!("stdout: {}\nstderr: {}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
    });
    (out.status.success(), doc)
}

fn statuses(doc: &Value) -> Vec<(String, String)> {
    doc["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| (t["task"].as_str().unwrap().to_string(), t["status"].as_str().unwrap().to_string()))
        .collect()
}

#[test]
fn compiled_app_copies_are_private_and_up_to_date() {
    if !prerequisites() {
        return;
    }
    let first = compiled_app();
    let variant = ".scpk/out/app@jvm-3";
    let fingerprint = first.path().join(variant).join("test-fingerprint");
    // Overwrite in place to catch hard links, which deleting a file wouldn't detect.
    fs::write(fingerprint, "changed").unwrap();
    stale_junit_report(first.path());

    let second = compiled_app();
    let out = second.path().join(variant);
    assert!(out.join("analysis.zip").is_file() && out.join("test-analysis.zip").is_file());
    assert!(!out.join("test-reports").exists());
    assert!(!out.join("test-classes.json").exists());
    assert!(!second.path().join(".scpk/runs").exists());
    let (ok, doc) = compile_json(second.path(), &["--tests", "app"]);
    let tasks = statuses(&doc);
    assert!(ok && tasks.len() == 4 && tasks.iter().all(|(_, s)| s == "upToDate"), "{doc:#}");
}

#[test]
fn compiles_cross_built_and_java_modules_then_skips_unchanged_ones() {
    if !prerequisites() {
        return;
    }
    // Steps 1-2 run on the cold path on purpose (own worker JVM, no daemon, as in CI by default).
    let ws = workspace();
    let (ok, doc) = cold_compile_json(ws.path(), &["--tests"]);
    assert!(ok, "{doc:#}");
    let mut tasks = statuses(&doc);
    tasks.sort();
    let names: Vec<&str> = tasks.iter().map(|(t, _)| t.as_str()).collect();
    assert_eq!(
        names,
        [
            "app@jvm-3#compile",
            "app@jvm-3#test-compile",
            "javalib@jvm#compile",
            "util@jvm-2.13#compile",
            "util@jvm-3#compile"
        ]
    );
    assert!(ws.path().join(".scpk/out/util@jvm-2.13/classes/util/Platform$.class").is_file());
    assert!(ws.path().join(".scpk/out/app@jvm-3/test-classes/app/MainSuite.class").is_file());

    // Nothing changed: every task is up to date and no JVM is started (no new worker log).
    let log = ws.path().join(".scpk/logs/worker.log");
    let before = fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
    let (ok, doc) = cold_compile_json(ws.path(), &["--tests"]);
    assert!(ok);
    assert!(statuses(&doc).iter().all(|(_, s)| s == "upToDate"), "{doc:#}");
    assert_eq!(fs::metadata(&log).map(|m| m.len()).unwrap_or(0), before, "the worker must not start");

    // Changing a Scala 3-only source recompiles util@jvm-3 (and checks app) but not 2.13
    // (reusing shared_daemon to avoid a second cold Scala 3 JVM).
    let platform = ws.path().join("modules/util/src/main/scala-3/util/Platform.scala");
    fs::write(&platform, "package util\n\nobject Platform:\n  def name: String = \"scala 3!\"\n").unwrap();
    let (ok, doc) = compile_json(ws.path(), &[]);
    assert!(ok);
    let s = statuses(&doc);
    assert!(s.contains(&("util@jvm-3#compile".into(), "ok".into())), "{s:?}");
    assert!(s.contains(&("util@jvm-2.13#compile".into(), "upToDate".into())), "{s:?}");
}

#[test]
fn scala3_body_edits_across_worker_directories_preserve_the_downstream_api() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace();
    let root = ws.path();
    let greeting = root.join("modules/util/src/main/scala/util/Greeting.scala");
    let write = |method: &str, message: &str| {
        fs::write(
            &greeting,
            format!("package util\nobject Greeting {{ def {method}(names: List[String]): String = \"{message}\" }}\n"),
        )
        .unwrap();
    };
    write("hello", "first");
    let (ok, doc) = compile_json(root, &["app"]);
    assert!(ok, "{doc:#}");
    // The daemon runs outside the workspace. Start a one-shot worker inside it, keeping
    // the workspace, classpath and public API identical.
    write("hello", "second");
    let mut cmd = cold_scpk(root);
    cmd.current_dir(root);
    let (ok, doc) = json_doc(cmd, &["app"]);
    assert!(ok, "{doc:#}");
    let compiled = |task: &str| {
        let entry = doc["tasks"].as_array().unwrap().iter().find(|t| t["task"] == task).unwrap();
        entry["compiledSources"].as_u64().unwrap()
    };
    assert_eq!(compiled("util@jvm-3#compile"), 1, "{doc:#}");
    assert_eq!(compiled("app@jvm-3#compile"), 0, "{doc:#}");

    write("renamed", "third");
    let (ok, doc) = compile_json(root, &["app"]);
    assert!(!ok, "{doc:#}");
    assert!(statuses(&doc).contains(&("app@jvm-3#compile".into(), "failed".into())), "{doc:#}");
}

#[test]
fn reports_diagnostics_and_skips_dependents() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace();
    fs::write(
        ws.path().join("modules/util/src/main/scala-3/util/Broken.scala"),
        "package util\n\nval broken: Int = \"nope\"\n",
    )
    .unwrap();
    let (ok, doc) = compile_json(ws.path(), &["app"]);
    assert!(!ok);
    assert!(doc.get("error").is_none(), "{doc:#}");
    let d = &doc["diagnostics"][0];
    assert_eq!(d["file"], "modules/util/src/main/scala-3/util/Broken.scala");
    assert_eq!(d["severity"], "error");
    assert_eq!(d["code"], "E007");
    assert_eq!(d["range"]["start"], serde_json::json!({"line": 3, "col": 19}));
    assert!(d.get("rendered").is_none(), "JSON output stays compact");
    let s = statuses(&doc);
    assert!(s.contains(&("util@jvm-3#compile".into(), "failed".into())), "{s:?}");
    assert!(s.contains(&("app@jvm-3#compile".into(), "skipped".into())), "{s:?}");

    // The same run in GitHub Actions: workflow-command annotations and a step summary.
    let summary = ws.path().join("summary.md");
    let out = scpk(ws.path())
        .args(["compile", "app"])
        .env("GITHUB_ACTIONS", "true")
        .env("GITHUB_STEP_SUMMARY", &summary)
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let out = String::from_utf8_lossy(&out);
    assert!(out.contains("::error file=modules/util/src/main/scala-3/util/Broken.scala,line=3,col=19,"), "{out}");
    let md = fs::read_to_string(summary).unwrap();
    assert!(md.contains("❌ failed") && md.contains("`modules/util/src/main/scala-3/util/Broken.scala:3:19`"), "{md}");

    // Every run leaves an event log.
    let log = fs::read_to_string(ws.path().join(".scpk/runs/latest.ndjson")).unwrap();
    assert!(log.lines().any(|l| l.contains(r#""t":"diagnostic""#)));
    assert!(log.lines().last().unwrap().contains(r#""t":"run.end","ok":false"#));
}

/// Adds a `testkit` module used by app's tests, whose own tests use app: a test-scope cycle.
fn add_testkit(ws: &Path) {
    let dir = ws.join("modules/testkit");
    fs::create_dir_all(dir.join("src/main/scala/testkit")).unwrap();
    fs::write(dir.join("scpk.yaml"), "dependencies:\n  util: workspace:*\ntestDependencies:\n  app: workspace:*\n")
        .unwrap();
    fs::write(
        dir.join("src/main/scala/testkit/Fixtures.scala"),
        "package testkit\n\nobject Fixtures:\n  def names: List[String] = List(\"a\", \"b\")\n",
    )
    .unwrap();
    let app = ws.join("modules/app/scpk.yaml");
    let text = fs::read_to_string(&app).unwrap();
    fs::write(&app, text.replace("testDependencies:\n", "testDependencies:\n  testkit: workspace:*\n")).unwrap();
    fs::write(
        ws.join("modules/app/src/test/scala/app/KitSuite.scala"),
        "package app\n\nclass KitSuite extends munit.FunSuite:\n  test(\"kit\") { assertEquals(testkit.Fixtures.names.size, 2) }\n",
    )
    .unwrap();
}

#[test]
fn test_scope_cycles_compile_and_test_fingerprints_follow_test_dependencies() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace();
    add_testkit(ws.path());
    let (ok, doc) = compile_json(ws.path(), &["--tests"]);
    assert!(ok, "a test-scope cycle must not hang or fail: {doc:#}");

    // Renaming something only a test uses must recompile (and break) that test.
    fs::write(
        ws.path().join("modules/testkit/src/main/scala/testkit/Fixtures.scala"),
        "package testkit\n\nobject Fixtures:\n  def names2: List[String] = Nil\n",
    )
    .unwrap();
    let (ok, doc) = compile_json(ws.path(), &["--tests", "app"]);
    assert!(!ok);
    assert!(statuses(&doc).contains(&("app@jvm-3#test-compile".into(), "failed".into())), "{doc:#}");

    // Without --tests, a broken test-only dependency doesn't matter.
    let (ok, doc) = compile_json(ws.path(), &["app"]);
    assert!(ok, "{doc:#}");
    assert!(!statuses(&doc).iter().any(|(t, _)| t.starts_with("testkit")), "{doc:#}");
}

#[test]
fn deleting_every_source_clears_old_classes() {
    if !prerequisites() {
        return;
    }
    let ws = compiled_app();
    assert!(ws.path().join(".scpk/out/javalib@jvm/classes/javalib/Shout.class").is_file());
    fs::remove_file(ws.path().join("modules/javalib/src/main/java/javalib/Shout.java")).unwrap();
    let (ok, doc) = compile_json(ws.path(), &["app"]);
    assert!(!ok, "app uses javalib.Shout, which no longer exists: {doc:#}");
    assert!(!ws.path().join(".scpk/out/javalib@jvm/classes/javalib/Shout.class").exists());
}

#[test]
fn deleting_every_test_source_clears_old_test_classes() {
    if !prerequisites() {
        return;
    }
    let ws = compiled_app();
    let out = ws.path().join(".scpk/out/app@jvm-3");
    assert!(out.join("test-classes/app/MainSuite.class").is_file());
    let main = out.join("fingerprint.diagnostics.json");
    let test = out.join("test-fingerprint.diagnostics.json");
    let discovery = out.join("test-classes.json");
    let warning = r#"[{"task":"app@jvm-3#compile","severity":"warning","message":"keep me"}]"#;
    fs::write(&main, warning).unwrap();
    fs::write(&test, r#"[{"task":"app@jvm-3#test-compile","severity":"error","message":"obsolete"}]"#).unwrap();
    fs::write(&discovery, "{}").unwrap();
    fs::remove_file(ws.path().join("modules/app/src/test/scala/app/MainSuite.scala")).unwrap();
    let (ok, doc) = compile_json(ws.path(), &["--tests", "app"]);
    assert!(ok, "{doc:#}");
    assert!(!out.join("test-classes").exists());
    assert!(!out.join("test-analysis.zip").exists());
    assert!(!out.join("test-fingerprint").exists());
    assert!(!test.exists());
    assert!(!discovery.exists());
    assert_eq!(fs::read_to_string(main).unwrap(), warning);
}

#[test]
fn json_output_is_one_document_when_the_worker_cannot_start() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace();
    let out = cold_scpk(ws.path())
        .args(["--json", "compile", "app"])
        .env("SCPK_WORKER_JAR", "/nonexistent/worker.jar")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let doc: Value = serde_json::from_slice(&out.stdout).expect("exactly one JSON document");
    assert_eq!(doc["ok"], false);
    assert!(
        support::error_message(&doc, "command").contains("SCPK_WORKER_JAR points to /nonexistent/worker.jar"),
        "{doc:#}"
    );
}

/// A new, complete log was published, even if the previous command had the same outcome.
fn assert_latest_build(root: &Path, command: &str, ok: bool, previous: &str) -> String {
    let dir = root.join(".scpk/runs");
    let log = fs::read_to_string(dir.join("latest.ndjson")).unwrap();
    assert_ne!(log, previous);
    let events: Vec<Value> = log.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(events.first().unwrap()["t"], "run.start", "{log}");
    assert_eq!(events[0]["command"], command, "{log}");
    assert_eq!(events.last().unwrap()["t"], "run.end", "{log}");
    assert_eq!(events.last().unwrap()["ok"], ok, "{log}");
    for kind in ["run.start", "run.end"] {
        assert_eq!(events.iter().filter(|e| e["t"] == kind).count(), 1, "{log}");
    }
    let id = events[0]["run"].as_str().unwrap();
    assert_eq!(fs::read_to_string(dir.join(format!("{id}.ndjson"))).unwrap(), log);
    log
}

#[test]
fn launch_builds_publish_complete_logs_independently_of_preview_output() {
    if !prerequisites() {
        return;
    }
    let ws = compiled_app();
    let root = ws.path();
    scpk(root).args(["compile", "app"]).assert().success();
    let mut previous = assert_latest_build(root, "compile", true, "");
    for ok in [true, false] {
        if !ok {
            fs::write(root.join("modules/app/src/main/scala/app/Broken.scala"), "package app\nval x: Int = \"x\"\n")
                .unwrap();
        }
        for (command, preview, json) in [
            ("run", false, false),
            ("run", false, true),
            ("run", true, false),
            ("run", true, true),
            ("test", true, false),
            ("test", true, true),
        ] {
            let mut cli = scpk(root);
            cli.args([command, "app"]);
            if preview {
                cli.arg("--print-command");
            }
            if json {
                cli.arg("--json");
            }
            if !preview {
                cli.args(["--", "Ann"]);
            }
            let out = cli.output().unwrap();
            assert_eq!(out.status.code(), Some(if ok { 0 } else { 1 }), "{out:?}");
            if preview && json {
                let doc: Value = serde_json::from_slice(&out.stdout).expect("one preview or failure document");
                assert_eq!(doc["ok"], ok, "{doc}");
            } else if !preview && ok {
                assert_eq!(out.stdout, b"HELLO, ANN!\n");
            }
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!stderr.contains(&format!("{command}: ok in")), "{stderr}");
            assert!(!stderr.contains(&format!("{command}: FAILED in")), "{stderr}");
            previous = assert_latest_build(root, command, ok, &previous);
        }
    }
    // Setup fails inside the session before the first task. Only the command
    // error renderer may print the failure.
    for json in [false, true] {
        let mut cli = scpk(root);
        cli.args(["run", "app", "--print-command"]).env("SCPK_WORKER_JAR", "/nonexistent/worker.jar");
        if json {
            cli.arg("--json");
        }
        let out = cli.output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(stderr.matches("SCPK_WORKER_JAR points to").count(), usize::from(!json), "{stderr}");
        if json {
            let doc = serde_json::from_slice(&out.stdout).unwrap();
            assert!(support::error_message(&doc, "command").contains("SCPK_WORKER_JAR"));
        }
        previous = assert_latest_build(root, "run", false, &previous);
    }
}

#[test]
fn runs_tests_and_mains() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace();
    let out = scpk(ws.path()).args(["run", "app", "--", "Ann", "Bob"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "HELLO, ANN; HELLO, BOB!\n", "build output stays off stdout");
    // `run` intersects its target with the global --filter.
    for filter in ["!app", "util"] {
        let out = scpk(ws.path()).args(["-F", filter, "run", "app"]).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "-F {filter}: {out:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("`app` is excluded by --filter"), "{out:?}");
    }
    for filter in ["!util", "app"] {
        let out = scpk(ws.path()).args(["-F", filter, "run", "app", "--", "Ann"]).output().unwrap();
        assert!(out.status.success(), "-F {filter}: {}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "HELLO, ANN!\n");
    }

    let out = scpk(ws.path()).args(["--json", "test", "app"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["tests"]["passed"], 2);

    fs::write(
        ws.path().join("modules/app/src/test/scala/app/FailSuite.scala"),
        "package app\n\nclass FailSuite extends munit.FunSuite:\n  test(\"fails\") {\n    assertEquals(1 + 1, 3)\n  }\n",
    )
    .unwrap();
    let out = scpk(ws.path()).args(["--json", "test", "app", "--suite", "app.Fail*"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(doc.get("error").is_none(), "{doc:#}");
    assert_eq!(doc["tests"]["passed"], 0, "--suite filters suites");
    let f = &doc["tests"]["failures"][0];
    assert_eq!(f["suite"], "app.FailSuite");
    assert_eq!(f["failure"]["file"], "modules/app/src/test/scala/app/FailSuite.scala");
    assert_eq!(f["failure"]["line"], 5);
    assert!(!f["failure"]["message"].as_str().unwrap().contains('\u{1b}'), "no ANSI in JSON");
    let junit = fs::read_to_string(ws.path().join(".scpk/out/app@jvm-3/test-reports/junit.xml")).unwrap();
    assert!(junit.contains(r#"<testsuite name="app.FailSuite" tests="1" failures="1""#), "{junit}");
    assert!(!junit.contains('\u{1b}'));

    // A program's exit code passes through.
    fs::write(
        ws.path().join("modules/app/src/main/scala/app/Exit.scala"),
        "package app\n\n@main def Exit(): Unit = sys.exit(7)\n",
    )
    .unwrap();
    let out = scpk(ws.path()).args(["run", "app", "--main", "app.Exit"]).output().unwrap();
    assert_eq!(out.status.code(), Some(7));
}

fn task_names(doc: &Value) -> Vec<String> {
    let mut names: Vec<String> = statuses(doc).into_iter().map(|(t, _)| t).collect();
    names.sort();
    names
}

/// CI needs only a JDK: with an up-to-date lock, `scpk ci` restores from the lock and never
#[test]
fn ci_works_with_an_up_to_date_lock() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace();

    let out = scpk(ws.path()).args(["--json", "ci"]).output().unwrap();
    let doc: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|_| panic!("stderr: {}", String::from_utf8_lossy(&out.stderr)));
    assert!(out.status.success(), "{doc:#}\n{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(doc["command"], "ci");
    assert_eq!(doc["tests"]["passed"], 2, "{doc:#}");
    // The whole workspace, test sources included, then the tests.
    assert_eq!(
        task_names(&doc),
        [
            "app@jvm-3#compile",
            "app@jvm-3#test",
            "app@jvm-3#test-compile",
            "javalib@jvm#compile",
            "util@jvm-2.13#compile",
            "util@jvm-3#compile"
        ]
    );
    assert!(ws.path().join(".scpk/out/app@jvm-3/test-reports/junit.xml").is_file());
    // One run: a single start and end in the event log.
    let log = fs::read_to_string(ws.path().join(".scpk/runs/latest.ndjson")).unwrap();
    let starts: Vec<&str> = log.lines().filter(|l| l.contains(r#""t":"run.start""#)).collect();
    assert_eq!(starts.len(), 1, "{log}");
    assert!(starts[0].contains(r#""command":"ci""#), "{log}");
    assert_eq!(log.lines().filter(|l| l.contains(r#""t":"run.end""#)).count(), 1, "{log}");

    // Plain output too, still with up-to-date lock.
    scpk(ws.path()).args(["ci"]).assert().success().stderr(predicates::str::contains("ci: ok"));
}

#[test]
fn ci_builds_and_tests_only_what_the_filter_selects() {
    if !prerequisites() {
        return;
    }
    let ws = workspace();
    let out = scpk(ws.path()).args(["--json", "-F", "app", "ci"]).output().unwrap();
    // `ci` doesn't lock: the fixture has no lock yet.
    assert_eq!(out.status.code(), Some(1));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        support::error_message(&doc, "command").contains("scpk-lock.yaml is out of date for: app@jvm-3"),
        "{doc:#}"
    );
    assert!(!ws.path().join("scpk-lock.yaml").exists());

    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/app");
    fixture_lock::seed_lock("app", &src, ws.path(), &test_cache::coursier_cache());
    let out = scpk(ws.path()).args(["--json", "-F", "app", "ci"]).output().unwrap();
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(out.status.success(), "{doc:#}");
    // app and what it depends on; not util's Scala 2.13 variant.
    assert_eq!(
        task_names(&doc),
        ["app@jvm-3#compile", "app@jvm-3#test", "app@jvm-3#test-compile", "javalib@jvm#compile", "util@jvm-3#compile"]
    );
    assert!(!ws.path().join(".scpk/out/util@jvm-2.13").exists());

    // A selection without tests compiles only that, and passes.
    let out = scpk(ws.path()).args(["--json", "-F", "javalib", "ci"]).output().unwrap();
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(out.status.success(), "{doc:#}");
    assert_eq!(task_names(&doc), ["javalib@jvm#compile"]);
}

#[test]
fn ci_reports_test_failures_without_starting_a_daemon() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace();

    // Never the shared daemon, even with it on and no `CI=true`: nothing outlives the build.
    let daemons = tempfile::tempdir().unwrap();
    let out = scpk(ws.path())
        .env("SCPK_NO_DAEMON", "0")
        .env("SCPK_DAEMON_DIR", daemons.path())
        .env("SCPK_DAEMON_FALLBACK_DIR", daemons.path())
        .args(["--json", "-F", "javalib", "ci"])
        .output()
        .unwrap();
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(out.status.success(), "{doc:#}");
    assert_eq!(statuses(&doc), [("javalib@jvm#compile".to_string(), "ok".to_string())], "it compiled");
    assert_eq!(walk_files(daemons.path()), Vec::<PathBuf>::new(), "no daemon was started");

    // A failing test fails the run, and its JUnit report stays.
    fs::write(
        ws.path().join("modules/app/src/test/scala/app/FailSuite.scala"),
        "package app\n\nclass FailSuite extends munit.FunSuite:\n  test(\"fails\") {\n    assertEquals(1 + 1, 3)\n  }\n",
    )
    .unwrap();
    let out = scpk(ws.path()).args(["-F", "app", "ci"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("ci: FAILED") && err.contains("tests: 2 passed, 1 failed"), "{err}");
    let junit = fs::read_to_string(ws.path().join(".scpk/out/app@jvm-3/test-reports/junit.xml")).unwrap();
    assert!(junit.contains(r#"<testsuite name="app.FailSuite" tests="1" failures="1""#), "{junit}");
}

#[test]
fn run_compiles_runtime_only_dependencies() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace();
    let rt = ws.path().join("modules/rt");
    fs::create_dir_all(rt.join("src/main/java/rt")).unwrap();
    fs::write(rt.join("scpk.yaml"), "scala: none\n").unwrap();
    fs::write(
        rt.join("src/main/java/rt/Impl.java"),
        "package rt;\npublic class Impl { public String toString() { return \"rt!\"; } }\n",
    )
    .unwrap();
    let app = ws.path().join("modules/app/scpk.yaml");
    fs::write(&app, fs::read_to_string(&app).unwrap() + "runtimeDependencies:\n  rt: workspace:*\n").unwrap();
    fs::write(
        ws.path().join("modules/app/src/main/scala/app/Reflect.scala"),
        "package app\n\n@main def Reflect(): Unit = println(Class.forName(\"rt.Impl\").getDeclaredConstructor().newInstance())\n",
    )
    .unwrap();
    let out = scpk(ws.path()).args(["run", "app", "--main", "app.Reflect"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "rt!\n");
}

#[test]
fn test_failures_crashes_and_timeouts_are_reported() {
    if !prerequisites() {
        return;
    }
    let ws = compiled_app();
    let tests = ws.path().join("modules/app/src/test/scala/app");
    // A filter that matches nothing is an error, not a silent pass.
    let out = scpk(ws.path()).args(["--json", "test", "app", "--suite", "app.NoSuch*"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(support::error_message(&doc, "command").contains("no tests matched"), "{doc:#}");

    // System.exit in a test: crashed, and the JUnit report says so.
    fs::write(
        tests.join("ExitSuite.scala"),
        "package app\n\nclass ExitSuite extends munit.FunSuite:\n  test(\"exits\") { sys.exit(3) }\n",
    )
    .unwrap();
    let out = scpk(ws.path()).args(["--json", "test", "app", "--suite", "app.ExitSuite"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let task = doc["tasks"].as_array().unwrap().iter().find(|t| t["task"] == "app@jvm-3#test").unwrap().clone();
    assert_eq!(task["status"], "crashed", "{doc:#}");
    let junit = fs::read_to_string(ws.path().join(".scpk/out/app@jvm-3/test-reports/junit.xml")).unwrap();
    assert!(junit.contains("<error message="), "{junit}");
    fs::remove_file(tests.join("ExitSuite.scala")).unwrap();

    // A JVM that reports success but then exits nonzero (here from a shutdown hook) crashed.
    fs::write(
        tests.join("HaltSuite.scala"),
        "package app\n\nclass HaltSuite extends munit.FunSuite:\n  test(\"halts later\") { sys.addShutdownHook(Runtime.getRuntime.halt(7)) }\n",
    )
    .unwrap();
    let out = scpk(ws.path()).args(["--json", "test", "app", "--suite", "app.HaltSuite"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let task = doc["tasks"].as_array().unwrap().iter().find(|t| t["task"] == "app@jvm-3#test").unwrap().clone();
    assert_eq!(task["status"], "crashed", "{doc:#}");
    assert!(task["message"].as_str().unwrap().contains("exited with code 7"), "{doc:#}");
    let junit = fs::read_to_string(ws.path().join(".scpk/out/app@jvm-3/test-reports/junit.xml")).unwrap();
    assert!(junit.contains("<error message="), "{junit}");
}

#[test]
fn hung_test_suite_times_out_and_is_reported() {
    if !prerequisites() {
        return;
    }
    let ws = compiled_app();
    let tests = ws.path().join("modules/app/src/test/scala/app");
    // A hanging test whose grandchild keeps stdout open is killed at the timeout, grandchild too.
    let pid_file = ws.path().join("sleep.pid");
    fs::write(
        tests.join("HangSuite.scala"),
        format!(
            "package app\n\nclass HangSuite extends munit.FunSuite:\n  override def munitTimeout = scala.concurrent.duration.Duration.Inf\n  test(\"hangs\") {{\n    val p = new ProcessBuilder(\"sleep\", \"60\").inheritIO().start()\n    java.nio.file.Files.writeString(java.nio.file.Path.of({:?}), p.pid.toString)\n    Thread.sleep(60000)\n  }}\n",
            pid_file.to_str().unwrap()
        ),
    )
    .unwrap();
    let started = std::time::Instant::now();
    let out =
        scpk(ws.path()).args(["--json", "test", "app", "--suite", "app.HangSuite", "--timeout", "8"]).output().unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(75), "took {:?}", started.elapsed());
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let task = doc["tasks"].as_array().unwrap().iter().find(|t| t["task"] == "app@jvm-3#test").unwrap().clone();
    assert!(task["message"].as_str().unwrap().contains("timed out after 8s"), "{doc:#}");
    // The timeout must leave the test JVM time to start and reach the test body (slow CI runners
    // took over 5 s), or there is no grandchild to check.
    let pid = fs::read_to_string(&pid_file)
        .unwrap_or_else(|e| panic!("the test body never started before the timeout ({e}): {doc:#}"));
    let alive = || StdCommand::new("kill").args(["-0", pid.trim()]).status().is_ok_and(|s| s.success());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while alive() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if alive() {
        let _ = StdCommand::new("kill").args(["-9", pid.trim()]).status();
        panic!("the test's `sleep` (pid {}) outlived the timeout", pid.trim());
    }
}

// Cleanup only needs a previous report on disk. The MCP test also exercises the
// transition from a real runner-produced report to a failed test compile.
fn stale_junit_report(root: &Path) -> PathBuf {
    let reports = root.join(".scpk/out/app@jvm-3/test-reports");
    fs::create_dir(&reports).unwrap();
    let junit = reports.join("junit.xml");
    fs::write(&junit, r#"<testsuite name="app.MainSuite" tests="2" failures="0"/>"#).unwrap();
    junit
}

#[test]
fn a_test_compile_failure_leaves_no_stale_junit_report() {
    if !prerequisites() {
        return;
    }
    let ws = compiled_app();
    let junit = stale_junit_report(ws.path());
    fs::write(ws.path().join("modules/app/src/test/scala/app/Bad.scala"), "package app\n\nval bad: Int = \"x\"\n")
        .unwrap();
    let out = scpk(ws.path()).args(["test", "app"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(!junit.exists(), "the previous run's passing report must not survive a failed build");

    // A name filter that only skips cases is "no tests matched" too.
    fs::remove_file(ws.path().join("modules/app/src/test/scala/app/Bad.scala")).unwrap();
    let out = scpk(ws.path()).args(["--json", "test", "app", "-t", "no such test"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(support::error_message(&doc, "command").contains("no tests matched"), "{doc:#}");
}

/// An `scpk mcp` child driven by a test, with a deadline on every reply; a test that fails
/// (or times out) kills and reaps it.
struct Mcp {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    lines: std::sync::mpsc::Receiver<String>,
}

impl Mcp {
    const REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

    fn spawn(mut cmd: StdCommand) -> Mcp {
        cmd.stderr(std::process::Stdio::null());
        Self::start(cmd)
    }

    fn start(mut cmd: StdCommand) -> Mcp {
        use std::io::BufRead;
        let mut child =
            cmd.arg("mcp").stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
        let stdin = child.stdin.take();
        let stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Mcp { child, stdin, lines }
    }

    fn send(&mut self, msg: Value) {
        use std::io::Write;
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
    }

    /// Reads messages until the response with `id`; every stdout line must be JSON-RPC.
    fn read_until(&mut self, id: u64) -> (Value, Vec<Value>) {
        let deadline = std::time::Instant::now() + Self::REPLY_TIMEOUT;
        let mut others = Vec::new();
        loop {
            let line = match self.lines.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
                Ok(line) => line,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!("no reply to request {id} in time"),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => panic!("server closed stdout"),
            };
            let msg: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("non-JSON on stdout ({e}): {line}"));
            assert_eq!(msg["jsonrpc"], "2.0", "{line}");
            if msg["id"] == id {
                return (msg, others);
            }
            others.push(msg);
        }
    }

    /// Closes stdin and waits (with a deadline) for the server to exit.
    fn finish(mut self) -> std::process::ExitStatus {
        self.stdin.take();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(std::time::Instant::now() < deadline, "the MCP server did not exit");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}

pub(crate) fn mcp_tool(cmd: StdCommand, tool: &str, args: Value, error: bool) -> Value {
    let mut server = Mcp::spawn(cmd);
    server.send(
        serde_json::json!({"jsonrpc":"2.0", "id":1, "method":"tools/call", "params":{"name":tool,"arguments":args}}),
    );
    let (reply, _) = server.read_until(1);
    assert!(server.finish().success());
    assert_eq!(reply["result"]["isError"], error, "{reply:#}");
    reply["result"]["structuredContent"].clone()
}

impl Drop for Mcp {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[test]
fn mcp_diagnostics_pages_only_current_variants_without_building() {
    use serde_json::json;

    let pages = |order: [&str; 2]| {
        let ws = tempfile::tempdir().unwrap();
        fs::write(ws.path().join("scpk-workspace.yaml"), "modules: [b, a]\n").unwrap();
        let out = ws.path().join(".scpk/out");
        for name in order {
            let module = ws.path().join(name);
            fs::create_dir(&module).unwrap();
            fs::write(module.join("scpk.yaml"), "scala: none\n").unwrap();
            let variant = out.join(format!("{name}@jvm"));
            fs::create_dir_all(&variant).unwrap();
            // Failed compiles persist diagnostics without a successful fingerprint.
            let errors = json!([{
                "task": format!("{name}@jvm#compile"), "file": "src/A.java",
                "severity": "error", "message": name, "actions": [{"title":"fix"}]
            }]);
            fs::write(variant.join("fingerprint.diagnostics.json"), errors.to_string()).unwrap();
        }
        let tests = json!([
            {"task":"a@jvm#test-compile","severity":"warning","file":"src/A.java","message":"third"},
            {"task":"a@jvm#test-compile","severity":"error","file":"src/OtherA.java","message":"other"}
        ]);
        let source = ws.path().join("a/src/test/java/T.java");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, "class T {}").unwrap();
        let cache = out.join("a@jvm/test-fingerprint.diagnostics.json");
        fs::write(&cache, tests.to_string()).unwrap();
        let removed = out.join("old@jvm");
        fs::create_dir(&removed).unwrap();
        let stale = r#"[{"task":"old@jvm#compile","file":"old.java","message":"removed","severity":"error"}]"#;
        fs::write(removed.join("fingerprint.diagnostics.json"), stale).unwrap();

        let mut cmd = StdCommand::new(assert_cmd::cargo::cargo_bin("scpk"));
        cmd.current_dir(ws.path()).env("SCPK_JAVA", ws.path().join("missing-java"));
        let mut mcp = Mcp::spawn(cmd);
        let mut query = |id: u64, args: Value| {
            mcp.send(
                json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"diagnostics","arguments":args}}),
            );
            let result = mcp.read_until(id).0;
            assert_eq!(result["result"]["isError"], false, "{result}");
            result["result"]["structuredContent"].clone()
        };
        let all = query(1, json!({}));
        assert_eq!(all["total"], 4, "{all}");
        assert_eq!(all["diagnostics"][2]["message"], "other");
        assert_eq!(all["diagnostics"][3]["message"], "third");
        let first = query(2, json!({"file":"A.java","maxItems":1}));
        assert_eq!(first["total"], 3);
        assert_eq!(first["nextOffset"], 1);
        assert_eq!(first["diagnostics"][0]["message"], "a");
        assert!(first["diagnostics"][0].get("actions").is_none());
        let rest = query(3, json!({"file":"src/A.java","offset":1,"maxItems":2,"withActions":true}));
        assert_eq!(rest["total"], 3);
        assert_eq!(rest["nextOffset"], Value::Null);
        assert_eq!(rest["diagnostics"][0]["message"], "b");
        assert_eq!(rest["diagnostics"][0]["actions"][0]["title"], "fix");
        assert_eq!(rest["diagnostics"][1]["message"], "third");
        // The cache stays on disk until the next build, but the target is already gone.
        fs::remove_file(source).unwrap();
        let main = query(4, json!({}));
        assert_eq!(main["total"], 2, "{main}");
        assert_eq!(main["diagnostics"][0]["message"], "a");
        assert_eq!(main["diagnostics"][1]["message"], "b");
        assert_eq!(fs::read_to_string(&cache).unwrap(), tests.to_string());
        assert!(mcp.finish().success());
        assert!(!ws.path().join("scpk-lock.yaml").exists());
        assert!(!out.join(".lock").exists());
        assert_eq!(fs::read_to_string(removed.join("fingerprint.diagnostics.json")).unwrap(), stale);
        [all, first, rest]
    };
    assert_eq!(pages(["a", "b"]), pages(["b", "a"]));
}

#[test]
fn removing_every_test_clears_the_report_and_filters_still_must_match() {
    if !prerequisites() {
        return;
    }
    let ws = compiled_app();
    let junit = stale_junit_report(ws.path());
    fs::remove_dir_all(ws.path().join("modules/app/src/test")).unwrap();
    let out = scpk(ws.path()).args(["test", "app"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!junit.exists(), "a variant without tests keeps no old report");
    let out = scpk(ws.path()).args(["--json", "test", "app", "--suite", "app.*"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(support::error_message(&doc, "command").contains("no tests matched"), "{doc:#}");
}

#[test]
fn cli_and_mcp_decode_the_same_non_task_errors() {
    let dir = tempfile::tempdir().unwrap();
    let client = || {
        let mut process = StdCommand::new(assert_cmd::cargo::cargo_bin("scpk"));
        process
            .arg("-C")
            .arg(dir.path())
            .env("SCPK_CONFIG", test_cache::empty_user_config())
            .env("SCPK_NO_DAEMON", "1")
            .env("SCPK_TEST_SKIP_BOOT", "1");
        process
    };
    let mut mcp = Mcp::spawn(client());
    for (id, kind, manifest, args, tool, arguments) in [
        (
            1,
            "command",
            "name: app\nscala: none\n",
            &["install", "--frozen"][..],
            "install",
            serde_json::json!({"frozen":true}),
        ),
        (
            2,
            "usage",
            "name: app\nscala: none\n",
            &["compile", "missing"],
            "compile",
            serde_json::json!({"targets":["missing"]}),
        ),
        (3, "config", "name: app\nplatforms: [jmv]\n", &["install"], "install", serde_json::json!({})),
    ] {
        fs::write(dir.path().join("scpk.yaml"), manifest).unwrap();
        let out = client().arg("--json").args(args).output().unwrap();
        let cli: Value = serde_json::from_slice(&out.stdout).expect("one CLI document");
        assert_eq!(out.status.code(), Some(if kind == "command" { 1 } else { 2 }), "{cli:#}");
        assert_eq!(cli["ok"], false);
        support::error_message(&cli, kind);

        mcp.send(serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": tool, "arguments": arguments}
        }));
        let result = &mcp.read_until(id).0["result"];
        assert_eq!(result["isError"], true, "{result:#}");
        let doc = &result["structuredContent"];
        support::error_message(doc, kind);
        assert_eq!(doc["error"], cli["error"]);
        let text: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(&text, doc);
    }
    assert!(mcp.finish().success());
}

mod preparation;

mod explicit_install {
    use super::{Mcp as McpServer, Path, StdCommand, Value, fs, test_cache};
    use Client::{Cli, Mcp};
    use Mode::{Ci, Frozen, Local};

    #[derive(Clone, Copy)]
    enum Client {
        Cli,
        Mcp,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Mode {
        Local,
        Frozen,
        Ci,
    }

    // Keep stdin open until the MCP reply arrives. EOF cancels in-flight work.
    fn install(root: &Path, client: Client, mode: Mode) -> Result<Value, String> {
        let mut cmd = StdCommand::new(assert_cmd::cargo::cargo_bin("scpk"));
        cmd.arg("-C")
            .arg(root)
            .env("SCPK_CONFIG", test_cache::empty_user_config())
            .env("SCPK_TEST_SKIP_BOOT", "1")
            .env("COURSIER_CACHE", root.join("cache"))
            .env("CI", (mode == Ci).to_string())
            .env_remove("GITHUB_ACTIONS")
            .env_remove("SCPK_NO_TESTKIT_NOTICE");
        match client {
            Mcp => {
                let mut server = McpServer::spawn(cmd);
                server.send(serde_json::json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": "install", "arguments": {"frozen": mode == Frozen}}
                }));
                let (reply, _) = server.read_until(1);
                assert!(server.finish().success());
                let doc = &reply["result"]["structuredContent"];
                if reply["result"]["isError"].as_bool().unwrap() {
                    return Err(crate::support::error_message(doc, "command").into());
                }
                Ok(doc.clone())
            }
            Cli => {
                cmd.args(["--json", "install"]);
                if mode == Frozen {
                    cmd.arg("--frozen");
                }
                let out = cmd.output().unwrap();
                let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
                if !out.status.success() {
                    assert_eq!(out.status.code(), Some(1), "{doc:#}");
                    return Err(crate::support::error_message(&doc, "command").into());
                }
                Ok(doc)
            }
        }
    }

    #[test]
    fn project_jdk_precedes_lock_errors() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("scpk.yaml"), "name: core\nscala: none\ntoolchain: {jdk: '99'}\nlock: {jdk: '25'}\n")
            .unwrap();
        let message = "toolchain.jdk in scpk.yaml requires JDK 99";
        for current in [false, true] {
            if current {
                for client in [Cli, Mcp] {
                    let doc = install(root, client, Local).unwrap();
                    assert_eq!(doc["warnings"].to_string().matches(message).count(), 1, "{doc:#}");
                }
            }
            let request = scpk_api::InstallRequest { frozen: true, ..Default::default() };
            let error = scpk_api::install(root, request).unwrap_err();
            assert!(matches!(error, scpk_api::InstallError::ProjectJdk { ref file, .. } if file == "scpk.yaml"));
            assert!(error.to_string().contains(message));
            for mode in [Frozen, Ci] {
                for client in [Cli, Mcp] {
                    assert_eq!(install(root, client, mode).unwrap_err(), error.to_string());
                    assert_eq!(root.join("scpk-lock.yaml").exists(), current);
                }
            }
        }
    }

    #[test]
    fn workspace_jdk_and_notices() {
        let Ok(java) = scpk_jvm::jdk::java() else {
            crate::support::skip("needs a JDK for matching toolchain.jdk");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (module, deps) in [("core", ""), ("app", "testDependencies: {core: 'workspace:test'}\n")] {
            let path = root.join(module);
            fs::create_dir(&path).unwrap();
            fs::write(path.join("scpk.yaml"), format!("scala: none\n{deps}")).unwrap();
        }
        let settings = root.join("scpk-workspace.yaml");
        let workspace = |major| format!("modules: [core, app]\ntoolchain: {{jdk: 'temurin:{major}.0.1'}}\n");
        fs::write(&settings, workspace(99)).unwrap();
        for client in [Cli, Mcp] {
            let error = install(root, client, Frozen).unwrap_err();
            assert!(error.contains("toolchain.jdk in scpk-workspace.yaml requires JDK 99"), "{error}");
        }

        fs::write(&settings, workspace(java.major)).unwrap();
        let first = install(root, Cli, Local).unwrap();
        assert_eq!(first["notes"].to_string().matches("workspace:test").count(), 1, "{first:#}");
        for client in [Cli, Mcp] {
            let doc = install(root, client, Frozen).unwrap();
            assert_eq!(doc["notes"], first["notes"]);
            assert!(!doc["warnings"].to_string().contains("toolchain.jdk"), "{doc:#}");
        }
    }

    #[test]
    fn refresh_respects_ownership_and_frozen_mode() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let manifest = root.join("scpk.yaml");
        let mbt = root.join(".metals").join("mbt.json");
        let base = "name: core\nscala: none\n";
        fs::write(&manifest, base).unwrap();
        install(root, Cli, Local).unwrap();
        fs::write(&manifest, format!("{base}ide: {{metals: true}}\n")).unwrap();
        for client in [Cli, Mcp] {
            install(root, client, Frozen).unwrap();
            install(root, client, Ci).unwrap();
            assert!(!mbt.exists());
        }
        let doc = install(root, Mcp, Local).unwrap();
        assert!(mbt.is_file(), "{doc:#}");
        let generated = fs::read(&mbt).unwrap();
        let cli = install(root, Cli, Local).unwrap();
        assert_eq!(cli["warnings"], doc["warnings"]);
        assert_eq!(fs::read(&mbt).unwrap(), generated);

        // An importer owns the file even when generation is enabled explicitly.
        fs::write(root.join("scpk.mbt.sh"), "").unwrap();
        for client in [Cli, Mcp] {
            let doc = install(root, client, Local).unwrap();
            assert_eq!(doc["warnings"].to_string().matches("Metals runs the importer").count(), 1, "{doc:#}");
        }
        fs::remove_file(root.join("scpk.mbt.sh")).unwrap();
        fs::write(&manifest, format!("{base}javacOptions: [-Xlint:all]\n")).unwrap();
        fs::write(&mbt, "unmanaged").unwrap();
        for client in [Mcp, Cli] {
            install(root, client, Local).unwrap();
            assert_eq!(fs::read_to_string(&mbt).unwrap(), "unmanaged");
        }
    }
}

#[test]
fn mcp_cancel_while_waiting_for_output_lock_leaves_latest_and_frees_the_server() {
    use serde_json::json;
    use std::io::{BufRead, BufReader};
    use std::time::Duration;

    if !prerequisites() {
        return;
    }
    let ws = locked_workspace();
    let root = ws.path();
    scpk(root).args(["compile", "app"]).assert().success();
    let previous = assert_latest_build(root, "compile", true, "");
    // POSIX record locks are process-wide. Use a separate MCP process to
    // check contention with a real session, including its publication order.
    let guard = scpk_build::session::BuildSession::start(root, "test", scpk_build::report::Mode::Quiet, false).unwrap();
    let runs = root.join(".scpk/runs");
    let count = fs::read_dir(&runs).unwrap().count();
    let mut cmd = StdCommand::new(assert_cmd::cargo::cargo_bin("scpk"));
    cmd.arg("-C")
        .arg(root)
        .env("COURSIER_CACHE", test_cache::coursier_cache())
        .env("SCPK_WORKER_JAR", worker_jar())
        .envs(shared_daemon::env())
        .env_remove("CI")
        .stderr(std::process::Stdio::piped());
    let mut mcp = Mcp::start(cmd);
    let stderr = mcp.child.stderr.take().unwrap();
    let (tx, waiting) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if line.contains("waiting for another scpk command") {
                let _ = tx.send(());
            }
        }
    });
    let call = |id: u64, name: &str, args: Value| {
        json!({"jsonrpc":"2.0", "id":id, "method":"tools/call",
        "params":{"name":name,"arguments":args}})
    };
    mcp.send(call(1, "test", json!({"targets":["app"]})));
    waiting.recv_timeout(Duration::from_secs(60)).expect("no workspace lock contention");
    mcp.send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}));
    // Install needs the same server mutex but no workspace output lock. It
    // must finish before we release the guard, with no reply to request 1.
    mcp.send(call(2, "install", json!({"frozen":true})));
    let reply = mcp.lines.recv_timeout(Duration::from_secs(30)).expect("server still waiting for output lock");
    let reply: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(reply["id"], 2, "{reply}");
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(fs::read_to_string(root.join(".scpk/runs/latest.ndjson")).unwrap(), previous);
    assert_eq!(fs::read_dir(&runs).unwrap().count(), count);
    guard.finish(Ok(true));
    let previous = assert_latest_build(root, "test", true, &previous);
    mcp.send(call(3, "compile", json!({"targets":["app"]})));
    let (response, others) = mcp.read_until(3);
    assert_eq!(response["result"]["structuredContent"]["ok"], true, "{response}");
    assert!(others.is_empty(), "{others:?}");
    assert_latest_build(root, "compile", true, &previous);
    assert!(mcp.finish().success());
}

#[test]
fn mcp_server_compiles_and_reports() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace();
    fs::write(
        ws.path().join("modules/app/src/test/scala/app/LoudSuite.scala"),
        "package app\n\nclass LoudSuite extends munit.FunSuite:\n  test(\"loud\") {\n    println(\"to stdout\")\n    assertEquals(1, 2)\n  }\n",
    )
    .unwrap();
    let mut cmd = StdCommand::new(assert_cmd::cargo::cargo_bin("scpk"));
    cmd.arg("-C")
        .arg(ws.path())
        .env("COURSIER_CACHE", test_cache::coursier_cache())
        .env("SCPK_WORKER_JAR", worker_jar())
        .envs(shared_daemon::env())
        .env_remove("CI");
    let mut mcp = Mcp::spawn(cmd);
    let call = |id: u64, name: &str, args: Value| serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": args}});
    mcp.send(
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}}),
    );
    assert_eq!(mcp.read_until(1).0["result"]["serverInfo"]["name"], "scpk");

    // A ping sent while a compile runs is answered before the compile finishes.
    let mut compile = call(2, "compile", serde_json::json!({"targets": ["app"]}));
    compile["params"]["_meta"] = serde_json::json!({"progressToken": "p1"});
    mcp.send(compile);
    mcp.send(serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}));
    let (pong, before) = mcp.read_until(3);
    assert_eq!(pong["result"], serde_json::json!({}));
    assert!(!before.iter().any(|m| m["id"] == 2), "ping waited for the compile");
    let (ok, progress) = mcp.read_until(2);
    let r = &ok["result"]["structuredContent"];
    assert_eq!(r["ok"], true, "{ok:#}");
    assert_eq!(r["tasks"]["problems"], serde_json::json!([]), "a green compile lists no tasks");
    // Progress comes from the compile thread, so some may arrive before the ping's reply.
    assert!(
        before.iter().chain(&progress).any(|m| m["method"] == "notifications/progress"),
        "before: {before:?}; after: {progress:?}"
    );

    fs::write(
        ws.path().join("modules/app/src/main/scala/app/Broken.scala"),
        "package app\n\nval broken: Int = \"x\"\n",
    )
    .unwrap();
    mcp.send(call(4, "compile", serde_json::json!({"targets": ["app"]})));
    let r = mcp.read_until(4).0["result"]["structuredContent"].clone();
    assert_eq!(r["ok"], false);
    assert!(r.get("error").is_none(), "{r:#}");
    assert_eq!(r["diagnostics"][0]["file"], "modules/app/src/main/scala/app/Broken.scala");
    assert_eq!(r["tasks"]["problems"][0]["status"], "failed");

    mcp.send(call(5, "diagnostics", serde_json::json!({"file": "Broken.scala"})));
    let d = mcp.read_until(5).0["result"]["structuredContent"].clone();
    assert_eq!(d["diagnostics"][0]["code"], "E007", "{d:#}");
    fs::remove_file(ws.path().join("modules/app/src/main/scala/app/Broken.scala")).unwrap();

    // A failing test that prints to stdout: the result has the failure; stdout stays JSON.
    mcp.send(call(6, "test", serde_json::json!({"targets": ["app"], "suites": ["app.LoudSuite"]})));
    let t = mcp.read_until(6).0["result"].clone();
    assert_eq!(t["isError"], false, "{t:#}");
    assert!(t["structuredContent"].get("error").is_none(), "{t:#}");
    assert_eq!(t["structuredContent"]["tests"]["failed"], 1, "{t:#}");
    assert_eq!(
        t["structuredContent"]["tests"]["failures"][0]["failure"]["file"],
        "modules/app/src/test/scala/app/LoudSuite.scala"
    );

    // A test call whose compile fails clears the old report, as `scpk test` does.
    let junit = ws.path().join(".scpk/out/app@jvm-3/test-reports/junit.xml");
    assert!(junit.is_file());
    fs::write(ws.path().join("modules/app/src/test/scala/app/Bad.scala"), "package app\n\nval bad: Int = \"x\"\n")
        .unwrap();
    mcp.send(call(16, "test", serde_json::json!({"targets": ["app"]})));
    let t = mcp.read_until(16).0["result"]["structuredContent"].clone();
    assert_eq!(t["ok"], false, "{t:#}");
    assert!(!junit.exists(), "a stale report survived a failed test compile");
    fs::remove_file(ws.path().join("modules/app/src/test/scala/app/Bad.scala")).unwrap();

    // As in the CLI, a module without tests passes unless filters asked for tests.
    mcp.send(call(17, "test", serde_json::json!({"targets": ["javalib"]})));
    let t = mcp.read_until(17).0["result"].clone();
    assert_eq!(t["isError"], false, "{t:#}");
    assert_eq!(t["structuredContent"]["ok"], true, "{t:#}");
    mcp.send(call(18, "test", serde_json::json!({"targets": ["javalib"], "suites": ["*"]})));
    let t = mcp.read_until(18).0["result"].clone();
    assert_eq!(t["isError"], true, "{t:#}");
    assert!(support::error_message(&t["structuredContent"], "command").contains("no tests matched"), "{t:#}");

    assert_eq!(t["structuredContent"]["command"], "test");
    assert!(t["structuredContent"]["durationMs"].is_u64());
    assert_eq!(t["structuredContent"]["tests"]["failed"], 0);

    // Every tool returns an object as structuredContent; bad arguments are tool errors.
    for (id, name, args) in [
        (7, "ls", serde_json::json!({})),
        (8, "config", serde_json::json!({"targets": ["javalib"]})),
        (9, "why", serde_json::json!({"artifact": "cats-kernel", "targets": ["util@jvm-3"]})),
        (10, "classpath", serde_json::json!({"target": "app"})),
        (11, "graph", serde_json::json!({})),
    ] {
        mcp.send(call(id, name, args));
        let r = mcp.read_until(id).0;
        assert!(r["result"]["structuredContent"].is_object(), "{name}: {r:#}");
    }
    mcp.send(call(12, "compile", serde_json::json!({"targets": "app"})));
    let bad = mcp.read_until(12).0;
    assert_eq!(bad["result"]["isError"], true);
    support::error_message(&bad["result"]["structuredContent"], "usage");

    // A call cancelled while it waits behind a running build is never answered.
    mcp.send(call(13, "test", serde_json::json!({"targets": ["app"], "suites": ["app.MainSuite"]})));
    mcp.send(call(14, "compile", serde_json::json!({"targets": ["app"]})));
    mcp.send(serde_json::json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 14}}));
    let (_, before13) = mcp.read_until(13);
    mcp.send(serde_json::json!({"jsonrpc": "2.0", "id": 15, "method": "ping"}));
    let (_, before15) = mcp.read_until(15);
    assert!(!before13.iter().chain(&before15).any(|m| m["id"] == 14), "cancelled request 14 was answered");

    assert!(mcp.finish().success());
}

/// A private daemon directory with a short path, whatever `TMPDIR` is: a long one would
/// fall back to the user's shared `/tmp/scpk-<uid>` (tests also point the fallback here).
fn daemon_dir() -> tempfile::TempDir {
    tempfile::Builder::new().prefix("scpk-d").tempdir_in("/tmp").unwrap()
}

/// Stops the test's private daemons even if an assertion fails.
struct DaemonGuard(PathBuf);

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = Command::cargo_bin("scpk")
            .unwrap()
            .args(["daemon", "stop"])
            .env("SCPK_DAEMON_DIR", &self.0)
            .env("SCPK_DAEMON_FALLBACK_DIR", &self.0)
            .output();
    }
}

#[test]
fn shared_daemon_serves_compiles_and_routes_diagnostics() {
    if !daemon_prerequisites() {
        return;
    }
    let ws = locked_workspace();
    let daemons = daemon_dir();
    let _guard = DaemonGuard(daemons.path().to_path_buf());
    let with_daemon = |args: &[&str]| {
        let mut cmd = scpk(ws.path());
        cmd.env_remove("SCPK_NO_DAEMON")
            .env("SCPK_DAEMON_DIR", daemons.path())
            .env("SCPK_DAEMON_FALLBACK_DIR", daemons.path())
            .env("SCPK_DAEMON_IDLE_SECS", "60")
            .env("SCPK_DAEMON_HEAP", shared_daemon::HEAP);
        cmd.args(args).output().unwrap()
    };
    let status = || -> Value {
        let out = Command::cargo_bin("scpk")
            .unwrap()
            .args(["--json", "daemon", "ls"])
            .env("SCPK_DAEMON_DIR", daemons.path())
            .env("SCPK_DAEMON_FALLBACK_DIR", daemons.path())
            .output()
            .unwrap();
        serde_json::from_slice(&out.stdout).unwrap()
    };

    let out = with_daemon(&["--json", "compile", "javalib"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let first = status();
    assert_eq!(first.as_array().unwrap().len(), 1, "{first:#}");
    let pid = first[0]["pid"].clone();
    let requests = first[0]["requests"].as_u64().unwrap();
    assert!(requests >= 1);
    assert!(
        first[0]["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| ws.path().canonicalize().unwrap() == Path::new(w.as_str().unwrap()))
    );

    // A diagnostic produced inside the daemon reaches the right client.
    fs::write(
        ws.path().join("modules/javalib/src/main/java/javalib/Broken.java"),
        "package javalib;\n\npublic class Broken { int x = \"x\"; }\n",
    )
    .unwrap();
    let out = with_daemon(&["--json", "compile", "javalib"]);
    assert_eq!(out.status.code(), Some(1));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["diagnostics"][0]["file"], "modules/javalib/src/main/java/javalib/Broken.java", "{doc:#}");
    assert_eq!(doc["diagnostics"][0]["severity"], "error", "{doc:#}");
    let second = status();
    assert_eq!(second[0]["pid"], pid, "the same daemon served both");
    assert!(second[0]["requests"].as_u64().unwrap() > requests);

    // --no-daemon bypasses it.
    fs::remove_file(ws.path().join("modules/javalib/src/main/java/javalib/Broken.java")).unwrap();
    let before = status()[0]["requests"].as_u64().unwrap();
    let out = with_daemon(&["--no-daemon", "compile", "javalib"]);
    assert!(out.status.success());
    assert_eq!(status()[0]["requests"].as_u64().unwrap(), before);

    let out = Command::cargo_bin("scpk")
        .unwrap()
        .args(["daemon", "stop"])
        .env("SCPK_DAEMON_DIR", daemons.path())
        .env("SCPK_DAEMON_FALLBACK_DIR", daemons.path())
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "stopped 1 daemon");
    assert_eq!(status(), serde_json::json!([]));
}

/// A private daemon directory for one test, and helpers to use it.
struct Daemons {
    // Fields drop in order: stop the daemons before their directory goes away.
    _guard: DaemonGuard,
    dir: tempfile::TempDir,
}

impl Daemons {
    fn new() -> Daemons {
        let dir = daemon_dir();
        let guard = DaemonGuard(dir.path().to_path_buf());
        Daemons { _guard: guard, dir }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    /// `scpk` in `ws`, using this test's daemons.
    fn scpk(&self, ws: &Path) -> Command {
        let mut cmd = scpk(ws);
        cmd.env_remove("SCPK_NO_DAEMON")
            .env("SCPK_DAEMON_DIR", self.path())
            .env("SCPK_DAEMON_FALLBACK_DIR", self.path())
            .env("SCPK_DAEMON_IDLE_SECS", "60")
            .env("SCPK_DAEMON_HEAP", shared_daemon::HEAP);
        cmd
    }

    /// The same as a `std::process::Command`, for processes the test drives itself.
    fn std_scpk(&self, ws: &Path) -> StdCommand {
        let mut cmd = StdCommand::new(assert_cmd::cargo::cargo_bin("scpk"));
        cmd.arg("-C")
            .arg(ws)
            .env("COURSIER_CACHE", test_cache::coursier_cache())
            .env("SCPK_AOT_DIR", test_cache::aot_dir())
            .env("SCPK_WORKER_JAR", worker_jar())
            .env_remove("CI")
            .env_remove("GITHUB_ACTIONS")
            .env_remove("SCPK_NO_DAEMON")
            .env("SCPK_DAEMON_DIR", self.path())
            .env("SCPK_DAEMON_FALLBACK_DIR", self.path())
            .env("SCPK_DAEMON_IDLE_SECS", "60")
            .env("SCPK_DAEMON_HEAP", shared_daemon::HEAP)
            .env("SCPK_WORKER_HEAP", shared_daemon::HEAP);
        cmd
    }

    fn ls(&self) -> Value {
        daemon_ls(self.path())
    }
}

fn daemon_ls(dir: &Path) -> Value {
    let out = Command::cargo_bin("scpk")
        .unwrap()
        .args(["--json", "daemon", "ls"])
        .env("SCPK_DAEMON_DIR", dir)
        .env("SCPK_DAEMON_FALLBACK_DIR", dir)
        .output()
        .unwrap();
    serde_json::from_slice(&out.stdout).unwrap_or_else(|_| panic!("{}", String::from_utf8_lossy(&out.stderr)))
}

/// Waits up to `limit` for `cond`; returns whether it held.
fn wait_for(limit: std::time::Duration, mut cond: impl FnMut() -> bool) -> bool {
    let started = std::time::Instant::now();
    while started.elapsed() < limit {
        if cond() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    cond()
}

fn active_requests(ls: &Value) -> u64 {
    ls.as_array().unwrap().iter().filter_map(|d| d["activeRequests"].as_u64()).sum()
}

fn alive(pid: u64) -> bool {
    StdCommand::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Files of [`add_slow_sources`]: a cold compile of them takes well over a minute.
const SLOW_FILES: usize = 150;

/// How long a cancelled compile may take to stop. The compiler checks for cancellation
/// between units and phases; while it is still loading (slow on a loaded machine) it can't.
const CANCEL_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Sources that keep util@jvm-3 compiling for a while (many units, so a cancel takes effect
/// between them).
fn add_slow_sources(ws: &Path) {
    add_slow_sources_n(ws, SLOW_FILES);
}

fn add_slow_sources_n(ws: &Path, files: usize) {
    let dir = ws.join("modules/util/src/main/scala-3/util");
    for o in 0..files {
        let mut src = format!("package util\n\nobject Slow{o}:\n");
        for i in 0..250 {
            src.push_str(&format!(
                "  def f{i}(xs: List[Int]): Map[String, List[(Int, String)]] = xs.map(x => (x + {i}, s\"v$x-{i}\")).groupBy(_._2.take(2)).map((k, v) => k -> v.sortBy(_._1).reverse)\n"
            ));
        }
        fs::write(dir.join(format!("Slow{o}.scala")), src).unwrap();
    }
}

fn remove_slow_sources(ws: &Path) {
    remove_slow_sources_n(ws, SLOW_FILES);
}

fn remove_slow_sources_n(ws: &Path, files: usize) {
    for o in 0..files {
        let _ = fs::remove_file(ws.join(format!("modules/util/src/main/scala-3/util/Slow{o}.scala")));
    }
}

#[test]
fn concurrent_daemon_clients_only_see_their_own_diagnostics() {
    if !daemon_prerequisites() {
        return;
    }
    let daemons = Daemons::new();
    let (a, b) = (locked_workspace(), locked_workspace());
    fs::write(
        a.path().join("modules/javalib/src/main/java/javalib/BrokenA.java"),
        "package javalib;\n\npublic class BrokenA { int x = \"a\"; }\n",
    )
    .unwrap();
    fs::write(
        b.path().join("modules/javalib/src/main/java/javalib/BrokenB.java"),
        "package javalib;\n\npublic class BrokenB { int x = \"b\"; }\n",
    )
    .unwrap();
    let run = |ws: &Path| {
        let out = daemons.scpk(ws).args(["--json", "compile", "javalib"]).output().unwrap();
        assert!(!String::from_utf8_lossy(&out.stderr).contains("without the shared daemon"));
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let (doc_a, doc_b) = std::thread::scope(|s| {
        let ta = s.spawn(|| run(a.path()));
        let tb = s.spawn(|| run(b.path()));
        (ta.join().unwrap(), tb.join().unwrap())
    });
    let files = |doc: &Value| -> Vec<String> {
        doc["diagnostics"].as_array().unwrap().iter().map(|d| d["file"].as_str().unwrap_or("").to_string()).collect()
    };
    assert_eq!(files(&doc_a), ["modules/javalib/src/main/java/javalib/BrokenA.java"], "{doc_a:#}");
    assert_eq!(files(&doc_b), ["modules/javalib/src/main/java/javalib/BrokenB.java"], "{doc_b:#}");
    let ls = daemons.ls();
    assert_eq!(ls.as_array().unwrap().len(), 1, "{ls:#}");
    assert_eq!(ls[0]["workspaces"].as_array().unwrap().len(), 2, "{ls:#}");
}

#[test]
fn a_client_killed_mid_compile_has_its_compile_cancelled() {
    if !daemon_prerequisites() {
        return;
    }
    let daemons = Daemons::new();
    let ws = locked_workspace();
    assert!(daemons.scpk(ws.path()).args(["compile", "javalib"]).output().unwrap().status.success());
    add_slow_sources(ws.path());
    let mut client = daemons
        .std_scpk(ws.path())
        .args(["compile", "util@jvm-3"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    assert!(wait_for(std::time::Duration::from_secs(60), || active_requests(&daemons.ls()) > 0), "never started");
    std::thread::sleep(std::time::Duration::from_secs(1));
    client.kill().unwrap();
    client.wait().unwrap();
    let killed = std::time::Instant::now();
    assert!(
        wait_for(CANCEL_LIMIT, || active_requests(&daemons.ls()) == 0),
        "the daemon kept compiling for a dead client: {:#}",
        daemons.ls()
    );
    eprintln!("cancelled in {:?}", killed.elapsed());
    assert_eq!(daemons.ls()[0]["clients"], 0);
}

#[test]
fn mcp_cancel_reaches_the_daemon_and_leaves_no_stale_diagnostics() {
    if !daemon_prerequisites() {
        return;
    }
    let daemons = Daemons::new();
    let ws = locked_workspace();
    add_slow_sources(ws.path());
    let broken = ws.path().join("modules/util/src/main/scala-3/util/Broken.scala");
    fs::write(&broken, "package util\n\nval broken: Int = \"x\"\n").unwrap();
    let mut mcp = Mcp::spawn(daemons.std_scpk(ws.path()));
    let call = |id: u64, args: Value| serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "compile", "arguments": args}});
    mcp.send(
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}}),
    );
    mcp.read_until(1);

    // A long compile, cancelled while the daemon runs it.
    mcp.send(call(2, serde_json::json!({"targets": ["util@jvm-3"]})));
    assert!(wait_for(std::time::Duration::from_secs(120), || active_requests(&daemons.ls()) > 0), "never started");
    let pid = daemons.ls()[0]["pid"].clone();
    std::thread::sleep(std::time::Duration::from_secs(2));
    mcp.send(serde_json::json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 2}}));
    // The same daemon stays up with nothing running (an empty list would also count as zero).
    assert!(
        wait_for(CANCEL_LIMIT, || {
            let ls = daemons.ls();
            ls.as_array().unwrap().len() == 1 && ls[0]["pid"] == pid && ls[0]["activeRequests"] == 0
        }),
        "the cancel did not reach the daemon: {:#}",
        daemons.ls()
    );
    let requests = daemons.ls()[0]["requests"].as_u64().unwrap();

    // The next call reports only its own diagnostics.
    remove_slow_sources(ws.path());
    fs::remove_file(&broken).unwrap();
    mcp.send(call(3, serde_json::json!({"targets": ["util@jvm-3"]})));
    let r = mcp.read_until(3).0["result"]["structuredContent"].clone();
    assert_eq!(r["ok"], true, "{r:#}");
    assert_eq!(r["diagnostics"], serde_json::json!([]), "{r:#}");
    let ls = daemons.ls();
    assert_eq!(ls.as_array().unwrap().len(), 1);
    assert_eq!(ls[0]["pid"], pid, "the original daemon served the next call: {ls:#}");
    assert!(ls[0]["requests"].as_u64().unwrap() > requests, "{ls:#}");

    assert!(mcp.finish().success());
}

#[test]
fn a_too_long_daemon_dir_falls_back_to_a_short_one() {
    if !daemon_prerequisites() {
        return;
    }
    // A private stand-in for /tmp/scpk-<uid>, short enough for socket paths.
    let short = tempfile::Builder::new().prefix("scpk-t").tempdir_in("/tmp").unwrap();
    let base = tempfile::tempdir().unwrap();
    let long = base.path().join("d".repeat(60)).join("e".repeat(40));
    struct Stop(PathBuf, PathBuf);
    impl Drop for Stop {
        fn drop(&mut self) {
            let _ = Command::cargo_bin("scpk")
                .unwrap()
                .args(["daemon", "stop"])
                .env("SCPK_DAEMON_DIR", &self.0)
                .env("SCPK_DAEMON_FALLBACK_DIR", &self.1)
                .output();
        }
    }
    let _stop = Stop(long.clone(), short.path().to_path_buf());
    let ws = locked_workspace();
    let started = std::time::Instant::now();
    let out = scpk(ws.path())
        .args(["compile", "javalib"])
        .env_remove("SCPK_NO_DAEMON")
        .env("SCPK_DAEMON_DIR", &long)
        .env("SCPK_DAEMON_FALLBACK_DIR", short.path())
        .env("SCPK_DAEMON_IDLE_SECS", "60")
        .env("SCPK_DAEMON_HEAP", shared_daemon::HEAP)
        .output()
        .unwrap();
    let elapsed = started.elapsed();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(!stderr.contains("without the shared daemon"), "{stderr}");
    // Only a hang guard: a cold compile includes JVM start, which takes 25 s+ on a loaded CI
    // runner. Correctness is the daemon being used at the short path (no fallback warning).
    assert!(elapsed < std::time::Duration::from_secs(120), "took {elapsed:?}");
    let out = Command::cargo_bin("scpk")
        .unwrap()
        .args(["--json", "daemon", "ls"])
        .env("SCPK_DAEMON_DIR", &long)
        .env("SCPK_DAEMON_FALLBACK_DIR", short.path())
        .output()
        .unwrap();
    let ls: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(ls.as_array().unwrap().len(), 1, "{ls:#}");
    assert!(Path::new(ls[0]["socket"].as_str().unwrap()).starts_with(short.path()), "{ls:#}");
    assert!(!long.exists(), "the long directory is not used");
}

#[test]
fn a_slow_terminal_does_not_get_a_client_disconnected() {
    if !daemon_prerequisites() {
        return;
    }
    let daemons = Daemons::new();
    let ws = locked_workspace();
    assert!(daemons.scpk(ws.path()).args(["compile", "javalib"]).output().unwrap().status.success());
    let mut src = String::from("package util\n\nobject Noisy:\n");
    for i in 0..3000 {
        src.push_str(&format!("  def f{i}: Int = {{ {i}; {i} + 1 }}\n"));
    }
    fs::write(ws.path().join("modules/util/src/main/scala-3/util/Noisy.scala"), src).unwrap();
    // Nobody reads the output for longer than the daemon's write timeout (`| less`).
    let child = daemons
        .std_scpk(ws.path())
        .args(["compile", "util@jvm-3"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_secs(15));
    let out = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{}", &stderr[stderr.len().saturating_sub(2000)..]);
    assert!(stderr.matches("A pure expression does nothing").count() >= 3000, "warnings were lost");
}

#[test]
fn a_compile_during_a_graceful_stop_does_not_disable_the_daemon() {
    if !daemon_prerequisites() {
        return;
    }
    let daemons = Daemons::new();
    let (busy, other) = (locked_workspace(), locked_workspace());
    assert!(daemons.scpk(busy.path()).args(["compile", "javalib"]).output().unwrap().status.success());
    add_slow_sources_n(busy.path(), 6);
    let mut compile = daemons
        .std_scpk(busy.path())
        .args(["compile", "util@jvm-3"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    assert!(wait_for(std::time::Duration::from_secs(60), || active_requests(&daemons.ls()) > 0), "never started");
    // A graceful stop waits for the active compile; meanwhile another workspace compiles.
    let mut stop = StdCommand::new(assert_cmd::cargo::cargo_bin("scpk"))
        .args(["daemon", "stop"])
        .env("SCPK_DAEMON_DIR", daemons.path())
        .env("SCPK_DAEMON_FALLBACK_DIR", daemons.path())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    assert!(
        wait_for(std::time::Duration::from_secs(10), || daemons
            .ls()
            .as_array()
            .unwrap()
            .iter()
            .all(|d| d["state"] != "running")),
        "{:#}",
        daemons.ls()
    );
    let out = daemons.scpk(other.path()).args(["compile", "javalib"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let failed =
        |d: &Path| fs::read_dir(d).unwrap().flatten().any(|e| e.path().extension().is_some_and(|x| x == "failed"));
    assert!(!failed(daemons.path()), "a stopping daemon is not a failed start");
    stop.wait().unwrap();
    compile.wait().unwrap();

    // The daemon is used again right away.
    fs::write(
        other.path().join("modules/javalib/src/main/java/javalib/Extra.java"),
        "package javalib;\npublic class Extra {}\n",
    )
    .unwrap();
    let out = daemons.scpk(other.path()).args(["compile", "javalib"]).output().unwrap();
    assert!(out.status.success());
    assert_eq!(daemons.ls()[0]["state"], "running");
    assert!(!String::from_utf8_lossy(&out.stderr).contains("without the shared daemon"));
    assert!(!failed(daemons.path()));
}

#[test]
#[cfg(unix)]
fn a_worker_slower_to_start_than_the_rpc_timeout_still_gets_the_daemon() {
    if !daemon_prerequisites() {
        return;
    }
    // A JDK whose `java` takes 7 s to start the worker (but answers `-version` at once).
    let real = scpk_jvm::worker::java().unwrap().path;
    let real = if real.components().count() > 1 {
        real
    } else {
        std::env::split_paths(&std::env::var_os("PATH").unwrap()).map(|d| d.join(&real)).find(|p| p.is_file()).unwrap()
    };
    let home = tempfile::tempdir().unwrap();
    fs::create_dir_all(home.path().join("bin")).unwrap();
    let java = home.path().join("bin/java");
    fs::write(
        &java,
        format!("#!/bin/sh\ncase \"$1\" in -version) ;; *) sleep 7 ;; esac\nexec '{}' \"$@\"\n", real.display()),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&java, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let daemons = Daemons::new();
    let ws = locked_workspace();
    let out = daemons
        .scpk(ws.path())
        .args(["compile", "javalib"])
        .env("SCPK_JAVA_HOME", home.path())
        .env("SCPK_NO_AOT", "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(!stderr.contains("without the shared daemon"), "{stderr}");
    let ls = daemons.ls();
    assert_eq!(ls.as_array().unwrap().len(), 1, "{ls:#}");
    assert_eq!(ls[0]["state"], "running", "{ls:#}");
}

#[cfg(unix)]
#[test]
fn a_java_symlinked_to_a_differently_named_launcher_gets_the_daemon() {
    if !daemon_prerequisites() {
        return;
    }
    // `<home>/bin/java` -> `<custom>/bin/java.real`: there is no `<custom>/bin/java`.
    let real = scpk_jvm::worker::java().unwrap().path;
    let real = if real.components().count() > 1 {
        real
    } else {
        std::env::split_paths(&std::env::var_os("PATH").unwrap()).map(|d| d.join(&real)).find(|p| p.is_file()).unwrap()
    };
    let custom = tempfile::tempdir().unwrap();
    fs::create_dir_all(custom.path().join("bin")).unwrap();
    let launcher = custom.path().join("bin/java.real");
    fs::write(&launcher, format!("#!/bin/sh\nexec '{}' \"$@\"\n", real.display())).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let home = tempfile::tempdir().unwrap();
    fs::create_dir_all(home.path().join("bin")).unwrap();
    std::os::unix::fs::symlink(&launcher, home.path().join("bin/java")).unwrap();
    let daemons = Daemons::new();
    let ws = locked_workspace();
    let out = daemons
        .scpk(ws.path())
        .args(["compile", "javalib"])
        .env("SCPK_JAVA_HOME", home.path())
        .env("SCPK_NO_AOT", "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(!stderr.contains("without the shared daemon"), "{stderr}");
    assert_eq!(daemons.ls()[0]["state"], "running");
}

#[test]
#[cfg(unix)]
fn a_non_executable_java_earlier_on_path_is_skipped() {
    if !daemon_prerequisites() {
        return;
    }
    // `java` found on PATH (no JAVA_HOME), behind a non-executable file of that name.
    let real = scpk_jvm::worker::java().unwrap().path;
    let real = scpk_jvm::worker::find_on_path(&real).unwrap_or(real).canonicalize().unwrap();
    let decoy = tempfile::tempdir().unwrap();
    fs::write(decoy.path().join("java"), "not a program").unwrap();
    let mut dirs = vec![decoy.path().to_path_buf(), real.parent().unwrap().to_path_buf()];
    dirs.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
    let path = std::env::join_paths(dirs).unwrap();
    let daemons = Daemons::new();
    let ws = locked_workspace();
    let out = daemons
        .scpk(ws.path())
        .args(["compile", "javalib"])
        .env("PATH", &path)
        .env("SCPK_NO_AOT", "1")
        .env_remove("JAVA_HOME")
        .env_remove("SCPK_JAVA_HOME")
        .env_remove("SCPK_JAVA")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert!(!stderr.contains("without the shared daemon"), "{stderr}");
    assert_eq!(daemons.ls().as_array().unwrap().len(), 1);
}

#[test]
fn parallel_cold_starts_share_one_daemon() {
    if !daemon_prerequisites() {
        return;
    }
    let daemons = Daemons::new();
    let workspaces: Vec<_> = (0..4).map(|_| locked_workspace()).collect();
    std::thread::scope(|s| {
        for ws in &workspaces {
            let daemons = &daemons;
            s.spawn(move || {
                let out = daemons.scpk(ws.path()).args(["compile", "javalib"]).output().unwrap();
                let stderr = String::from_utf8_lossy(&out.stderr);
                assert!(out.status.success(), "{stderr}");
                assert!(!stderr.contains("without the shared daemon"), "{stderr}");
            });
        }
    });
    let ls = daemons.ls();
    assert_eq!(ls.as_array().unwrap().len(), 1, "{ls:#}");
    assert_eq!(ls[0]["workspaces"].as_array().unwrap().len(), 4, "{ls:#}");

    // The race's losers exited at once: after a stop, no lingering `serve` replaces it.
    let out = daemons.std_scpk(workspaces[0].path()).args(["daemon", "stop"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    std::thread::sleep(std::time::Duration::from_millis(1500));
    assert_eq!(daemons.ls(), serde_json::json!([]), "a daemon came back after stop");
}

#[test]
fn an_idle_daemon_exits() {
    if !daemon_prerequisites() {
        return;
    }
    let daemons = Daemons::new();
    let ws = locked_workspace();
    let out = daemons.scpk(ws.path()).args(["compile", "javalib"]).env("SCPK_DAEMON_IDLE_SECS", "1").output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(wait_for(std::time::Duration::from_secs(15), || daemons.ls() == serde_json::json!([])), "still running");
    let sockets =
        fs::read_dir(daemons.path()).unwrap().flatten().filter(|e| e.path().extension().is_some_and(|x| x == "sock"));
    assert_eq!(sockets.count(), 0);
}

#[test]
fn daemon_stop_terminates_a_daemon_that_does_not_answer() {
    if !daemon_prerequisites() {
        return;
    }
    let daemons = Daemons::new();
    let ws = locked_workspace();
    assert!(daemons.scpk(ws.path()).args(["compile", "javalib"]).output().unwrap().status.success());
    let ls = daemons.ls();
    let (pid, worker) = (ls[0]["pid"].as_u64().unwrap(), ls[0]["workerPid"].as_u64().unwrap());
    assert!(StdCommand::new("kill").args(["-STOP", &pid.to_string()]).status().unwrap().success());
    let started = std::time::Instant::now();
    let out = Command::cargo_bin("scpk")
        .unwrap()
        .args(["daemon", "stop"])
        .env("SCPK_DAEMON_DIR", daemons.path())
        .env("SCPK_DAEMON_FALLBACK_DIR", daemons.path())
        .timeout(std::time::Duration::from_secs(60))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "stopped 1 daemon", "{stderr}");
    assert!(started.elapsed() < std::time::Duration::from_secs(30), "took {:?}", started.elapsed());
    assert!(wait_for(std::time::Duration::from_secs(5), || !alive(pid) && !alive(worker)), "daemon or worker survived");
    assert_eq!(daemons.ls(), serde_json::json!([]));

    // A command afterwards starts a fresh daemon (a changed source, so it compiles).
    fs::write(
        ws.path().join("modules/javalib/src/main/java/javalib/Extra.java"),
        "package javalib;\npublic class Extra {}\n",
    )
    .unwrap();
    let out = daemons.scpk(ws.path()).args(["compile", "javalib"]).output().unwrap();
    assert!(out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("without the shared daemon"));
    let ls = daemons.ls();
    assert_eq!(ls.as_array().unwrap().len(), 1, "{ls:#}");
    assert_ne!(ls[0]["pid"], pid, "{ls:#}");
    assert!(ls[0]["requests"].as_u64().unwrap() >= 1, "{ls:#}");
}

#[cfg(unix)]
#[test]
fn switching_scpk_java_invalidates_the_fingerprint() {
    if !prerequisites() {
        return;
    }
    let real = scpk_jvm::worker::java().unwrap().path;
    let real = if real.components().count() > 1 {
        real
    } else {
        std::env::split_paths(&std::env::var_os("PATH").unwrap()).map(|d| d.join(&real)).find(|p| p.is_file()).unwrap()
    };
    // Two launchers for the same JDK at different paths: different JDK identities.
    let dirs: Vec<tempfile::TempDir> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let launchers: Vec<PathBuf> = dirs
        .iter()
        .map(|d| {
            let l = d.path().join("java");
            fs::write(&l, format!("#!/bin/sh\nexec '{}' \"$@\"\n", real.display())).unwrap();
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&l, fs::Permissions::from_mode(0o755)).unwrap();
            l
        })
        .collect();
    let ws = locked_workspace();
    let compile = |java: &Path| -> Vec<(String, String)> {
        let out = cold_scpk(ws.path())
            .args(["--json", "compile", "javalib"])
            .env("SCPK_JAVA", java)
            .env("SCPK_NO_AOT", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        statuses(&serde_json::from_slice(&out.stdout).unwrap())
    };
    compile(&launchers[0]);
    assert!(compile(&launchers[0]).iter().all(|(_, s)| s == "upToDate"));
    let after_switch = compile(&launchers[1]);
    assert!(after_switch.iter().any(|(_, s)| s != "upToDate"), "{after_switch:?}");

    // A bare `SCPK_JAVA=java` is identified by what PATH resolves it to.
    let path = std::env::var_os("PATH").unwrap();
    let bare = |dir: &Path| -> Vec<(String, String)> {
        let mut dirs = vec![dir.to_path_buf()];
        dirs.extend(std::env::split_paths(&path));
        let out = cold_scpk(ws.path())
            .args(["--json", "compile", "javalib"])
            .env("SCPK_JAVA", "java")
            .env("SCPK_NO_AOT", "1")
            .env("PATH", std::env::join_paths(dirs).unwrap())
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        statuses(&serde_json::from_slice(&out.stdout).unwrap())
    };
    bare(dirs[0].path());
    assert!(bare(dirs[0].path()).iter().all(|(_, s)| s == "upToDate"));
    let after_path_switch = bare(dirs[1].path());
    assert!(after_path_switch.iter().any(|(_, s)| s != "upToDate"), "{after_path_switch:?}");
}

/// What `scpk init` writes runs and tests as it is on Scala 3, and a library module it adds can
/// be depended on. (Scala 2.13 init/run/test/add-module is covered by
/// [`a_single_module_project_runs_tests_and_converts_with_its_lock`].)
#[test]
fn an_initialized_workspace_runs_and_tests() {
    if !prerequisites() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    scpk(tmp.path()).args(["init", "hello", "--workspace"]).assert().success();
    let ws = tmp.path().join("hello");
    let out = scpk(&ws).args(["run", "app", "--", "scpk"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "Hello, scpk!\n");

    scpk(&ws).args(["init", "modules/json-codec"]).assert().success();
    let app = ws.join("modules/app/scpk.yaml");
    let yaml = fs::read_to_string(&app).unwrap();
    fs::write(&app, yaml.replacen("# dependencies:\n", "dependencies:\n  json-codec: workspace:*\n", 1)).unwrap();
    let main = ws.join("modules/app/src/main/scala/app/Main.scala");
    let code = fs::read_to_string(&main).unwrap();
    fs::write(&main, code.replace("println(greeting(", "println(json_codec.JsonCodec.greeting(")).unwrap();
    let out = scpk(&ws).args(["run", "app", "--", "lib"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "Hello, lib!\n");

    let out = scpk(&ws).args(["--json", "test"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["tests"]["passed"], 2);
}

#[test]
fn a_single_module_project_runs_tests_and_converts_with_its_lock() {
    if !prerequisites() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    scpk(tmp.path()).args(["init", "hello", "--scala", "2.13.18"]).assert().success();
    let root = tmp.path().join("hello");
    let out = scpk(&root).args(["run", "--", "scpk"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "Hello, scpk!\n");
    let out = scpk(&root).args(["--json", "test"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(serde_json::from_slice::<Value>(&out.stdout).unwrap()["tests"]["passed"], 1);
    let lock = fs::read_to_string(root.join("scpk-lock.yaml")).unwrap();

    scpk(&root).args(["convert", "workspace"]).assert().success();
    // Nothing the lock records changed: a frozen install accepts it as it is.
    scpk(&root).args(["install", "--frozen"]).assert().success();
    assert_eq!(fs::read_to_string(root.join("scpk-lock.yaml")).unwrap(), lock);
    scpk(&root).args(["init", "modules/json-codec", "--scala", "2.13.18"]).assert().success();
    let app = root.join("modules/hello/scpk.yaml");
    let yaml = fs::read_to_string(&app).unwrap();
    fs::write(&app, yaml.replacen("# dependencies:\n", "dependencies:\n  json-codec: workspace:*\n", 1)).unwrap();
    let main = root.join("modules/hello/src/main/scala/hello/Main.scala");
    let code = fs::read_to_string(&main).unwrap();
    fs::write(&main, code.replace("println(greeting(", "println(json_codec.JsonCodec.greeting(")).unwrap();
    let out = scpk(&root).args(["run", "hello", "--", "lib"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "Hello, lib!\n");
    let out = scpk(&root).args(["--json", "test"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(serde_json::from_slice::<Value>(&out.stdout).unwrap()["tests"]["passed"], 1);
}

/// Without `SCPK_WORKER_JAR` and `SCPK_TEST_RUNNER_JAR`, a development build uses the checkout's
/// own helper jars (`worker/target/out/jvm`), and `scpk install --verify` works cleanly.
#[test]
fn dev_build_discovers_local_worker_and_test_runner_jars() {
    if !prerequisites() {
        return;
    }
    if scpk_jvm::helpers::checkout_build(scpk_jvm::helpers::Helper::CompileWorker).is_none()
        || scpk_jvm::helpers::checkout_build(scpk_jvm::helpers::Helper::TestRunner).is_none()
    {
        support::skip("needs both compile-worker and test-runner jars built in worker/ (run `sbt package` in worker/)");
        return;
    }
    let ws = locked_workspace();
    let run = |args: &[&str]| {
        let mut cmd = cold_scpk(ws.path());
        cmd.env_remove("SCPK_WORKER_JAR").env_remove("SCPK_TEST_RUNNER_JAR");
        let out = cmd.args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        out
    };
    let out = run(&["--json", "test", "app"]);
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["tests"]["passed"], 2, "{doc:#}");

    let out = run(&["--json", "install", "--verify"]);
    let install_doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(install_doc["warnings"].as_array().unwrap().is_empty(), "{install_doc:#}");

    let out = run(&["--json", "compile", "--tests", "app"]);
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let tasks = statuses(&doc);
    assert!(!tasks.is_empty() && tasks.iter().all(|(_, s)| s == "upToDate"), "{doc:#}");
}

#[test]
fn compile_worker_leyden_aot_trains_reuses_and_recovers_from_corrupt_cache() {
    if !prerequisites() {
        return;
    }
    let Ok(java) = scpk_jvm::worker::java() else {
        support::skip("no JDK available");
        return;
    };
    if java.major < scpk_jvm::aot::MIN_JAVA {
        support::skip(&format!("JDK {} < {}", java.major, scpk_jvm::aot::MIN_JAVA));
        return;
    }

    let ws = locked_workspace();
    let aot_dir = tempfile::tempdir().unwrap();
    let aot_files = |dir: &Path| -> Vec<PathBuf> {
        fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "aot"))
            .collect()
    };

    // Run 1: compile trains compile-worker-<key>.aot and keeps stdout/stderr clean.
    let out = cold_scpk(ws.path())
        .env("SCPK_AOT_DIR", aot_dir.path())
        .env_remove("SCPK_NO_AOT")
        .args(["--json", "compile", "javalib"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!err.contains("AOTCache") && !err.contains("AOTConfiguration"), "unexpected AOT noise on stderr: {err}");
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["ok"], true, "{doc:#}");

    let files = aot_files(aot_dir.path());
    assert_eq!(files.len(), 1, "expected one compile-worker .aot cache: {files:?}");
    let aot_file = files[0].clone();
    assert!(aot_file.file_name().unwrap().to_string_lossy().starts_with("compile-worker-"));

    // Corrupt the .aot cache, touch a source file to force worker launch, and verify clean fallback.
    fs::write(&aot_file, b"corrupt-worker-aot").unwrap();
    fs::write(
        ws.path().join("modules/javalib/src/main/java/javalib/Touch.java"),
        "package javalib;\npublic class Touch {}\n",
    )
    .unwrap();
    let out = cold_scpk(ws.path())
        .env("SCPK_AOT_DIR", aot_dir.path())
        .env_remove("SCPK_NO_AOT")
        .args(["--json", "compile", "javalib"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["ok"], true, "{doc:#}");
    assert!(!aot_file.exists(), "corrupt compile-worker AOT cache should have been removed");

    // test-runner must never create an AOT cache.
    let out = cold_scpk(ws.path())
        .env("SCPK_AOT_DIR", aot_dir.path())
        .env_remove("SCPK_NO_AOT")
        .args(["--json", "test", "app"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(
        !aot_files(aot_dir.path()).iter().any(|p| p.file_name().unwrap().to_string_lossy().starts_with("test-runner-")),
        "test-runner must never use AOT"
    );
}

#[test]
fn toolchain_jdk_warns_locally_on_compile_and_errors_when_frozen() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace();
    let ws_file = ws.path().join("scpk-workspace.yaml");
    let yaml = fs::read_to_string(&ws_file).unwrap();
    // Preserve `lock.jdk: 25` (the fixture lock context) and keep `javalib`'s target `--release 17`
    // while declaring an unmatched `toolchain.jdk`.
    let updated = yaml.replace("toolchain:\n", "toolchain:\n  jdk: '99'\n") + "\nlock:\n  jdk: 25\n";
    fs::write(&ws_file, updated).unwrap();
    fs::write(ws.path().join("modules/javalib/scpk.yaml"), "scala: none\nrelease: 17\n").unwrap();

    // Local (non-frozen) compile warns on stderr and continues.
    let out = cold_scpk(ws.path()).args(["--json", "compile", "javalib"]).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("warning: toolchain.jdk in scpk-workspace.yaml requires JDK 99"), "{stderr}");
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["ok"], true, "{doc:#}");

    // Frozen compile fails with a single JSON error document naming scpk-workspace.yaml and mise.
    let out = cold_scpk(ws.path()).args(["--json", "compile", "--frozen", "javalib"]).output().unwrap();
    assert!(!out.status.success());
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["ok"], false, "{doc:#}");
    let msg = doc["error"]["message"].as_str().unwrap_or("");
    assert!(msg.contains("toolchain.jdk in scpk-workspace.yaml requires JDK 99") && msg.contains("mise"), "{doc:#}");
}

#[test]
fn daemon_protocol_and_top_snapshots() {
    if !daemon_prerequisites() {
        return;
    }
    let daemons = Daemons::new();
    let empty_text = Command::cargo_bin("scpk")
        .unwrap()
        .args(["daemon", "top", "--once"])
        .env("SCPK_DAEMON_DIR", daemons.path())
        .env("SCPK_DAEMON_FALLBACK_DIR", daemons.path())
        .output()
        .unwrap();
    assert!(empty_text.status.success());
    assert!(String::from_utf8_lossy(&empty_text.stdout).contains("no running scpk daemons"));

    let empty_json = Command::cargo_bin("scpk")
        .unwrap()
        .args(["--json", "daemon", "top"])
        .env("SCPK_DAEMON_DIR", daemons.path())
        .env("SCPK_DAEMON_FALLBACK_DIR", daemons.path())
        .output()
        .unwrap();
    assert!(empty_json.status.success());
    let snap: Value = serde_json::from_slice(&empty_json.stdout).unwrap();
    assert_eq!(snap["daemons"], serde_json::json!([]));

    // Start a daemon via compile, then inspect with `daemon top --once` and `--json`.
    let ws = locked_workspace();
    assert!(daemons.scpk(ws.path()).args(["compile", "javalib"]).output().unwrap().status.success());

    let running_text = Command::cargo_bin("scpk")
        .unwrap()
        .args(["daemon", "top", "--once"])
        .env("SCPK_DAEMON_DIR", daemons.path())
        .env("SCPK_DAEMON_FALLBACK_DIR", daemons.path())
        .output()
        .unwrap();
    assert!(running_text.status.success());
    let table = String::from_utf8_lossy(&running_text.stdout);
    assert!(table.contains("running") && table.contains("KEY"), "{table}");

    let running_json = Command::cargo_bin("scpk")
        .unwrap()
        .args(["--json", "daemon", "top"])
        .env("SCPK_DAEMON_DIR", daemons.path())
        .env("SCPK_DAEMON_FALLBACK_DIR", daemons.path())
        .output()
        .unwrap();
    assert!(running_json.status.success());
    let snap: Value = serde_json::from_slice(&running_json.stdout).unwrap();
    assert_eq!(snap["daemons"].as_array().unwrap().len(), 1, "{snap:#}");
    let d0 = &snap["daemons"][0];
    assert_eq!(d0["state"], "running", "{snap:#}");
    assert!(d0["heapUsedBytes"].as_u64().is_some_and(|n| n > 0), "{snap:#}");
    assert!(d0["heapMaxBytes"].as_u64().is_some_and(|max| max >= d0["heapUsedBytes"].as_u64().unwrap()), "{snap:#}");
    let data_line = table.lines().nth(1).expect("daemon top data row");
    let heap_col = data_line.split_whitespace().nth(5).expect("HEAP column");
    let (used_part, max_part) = heap_col
        .split_once('/')
        .unwrap_or_else(|| panic!("expected used/max in HEAP column, got {heap_col:?} in:\n{table}"));
    assert!(
        used_part.chars().next().is_some_and(|c| c.is_ascii_digit())
            && max_part.chars().next().is_some_and(|c| c.is_ascii_digit()),
        "expected numeric used/max in HEAP column, got {heap_col:?} in:\n{table}"
    );

    // Polling `daemon top` / `daemon/status` must not reset the daemon's idle timer.
    let idle_before = d0["idleSeconds"].as_u64().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(1200));
    let running_json_later = Command::cargo_bin("scpk")
        .unwrap()
        .args(["--json", "daemon", "top"])
        .env("SCPK_DAEMON_DIR", daemons.path())
        .env("SCPK_DAEMON_FALLBACK_DIR", daemons.path())
        .output()
        .unwrap();
    assert!(running_json_later.status.success());
    let snap_later: Value = serde_json::from_slice(&running_json_later.stdout).unwrap();
    let idle_after = snap_later["daemons"][0]["idleSeconds"].as_u64().unwrap();
    assert!(idle_after > idle_before, "polling daemon top must not reset idle timer: {idle_before} -> {idle_after}");

    #[cfg(unix)]
    {
        use std::io::{BufRead, BufReader, Write};
        let sock = snap["daemons"][0]["socket"].as_str().unwrap();
        let mut conn = std::os::unix::net::UnixStream::connect(sock).unwrap();
        conn.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
        for (id, version) in [(1, serde_json::json!(99)), (2, serde_json::Value::Null)] {
            writeln!(
                conn,
                "{}",
                serde_json::json!({"id": id, "method": "initialize", "params": {"protocolVersion": version}})
            )
            .unwrap();
        }
        writeln!(conn, "{}", serde_json::json!({"id": 3, "method": "initialize", "params": {"protocolVersion": 1}}))
            .unwrap();
        let mut reader = BufReader::new(conn);
        let mut replies = Vec::new();
        while replies.len() < 3 {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("id").is_some() {
                replies.push(v);
            }
        }
        assert_eq!(replies[0]["error"]["code"], "unsupported_protocol", "{replies:#?}");
        assert_eq!(replies[1]["error"]["code"], "unsupported_protocol", "{replies:#?}");
        assert_eq!(replies[2]["result"]["protocolVersion"], 1, "{replies:#?}");
    }

    // Invalid --interval returns usage exit 2.
    for value in ["0", "NaN", "inf"] {
        let bad = Command::cargo_bin("scpk")
            .unwrap()
            .args(["daemon", "top", "--interval", value])
            .env("SCPK_DAEMON_DIR", daemons.path())
            .env("SCPK_DAEMON_FALLBACK_DIR", daemons.path())
            .output()
            .unwrap();
        assert_eq!(bad.status.code(), Some(2), "{value}");
    }
}

#[test]
fn console_runs_scala_3_repl_with_upstream_modules_and_fails_on_compile_error() {
    if !prerequisites() {
        return;
    }
    let ws = compiled_app();
    scpk(ws.path()).args(["compile", "app"]).assert().success();
    let previous = assert_latest_build(ws.path(), "compile", true, "");
    let home = tempfile::tempdir().unwrap();
    let home_opt = format!("-Duser.home={}", home.path().display());

    // Single-line expression on stdin: JLine 4's DumbTerminal buffers piped lines aggressively.
    let out = scpk(ws.path())
        .args(["console", "app", "--frozen", "--jvm-opt", &home_opt])
        .write_stdin("javalib.Shout.shout(util.Greeting.hello(List(\"repl\"))) + \" \" + util.Greeting.version\n")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stdout.contains("HELLO, REPL! scala 3"), "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(!stderr.contains("Use --enable-native-access=ALL-UNNAMED"), "stderr:\n{stderr}");

    assert!(!stderr.contains("console: ok in"), "{stderr}");
    let mut previous = assert_latest_build(ws.path(), "console", true, &previous);

    // A compile error in an upstream module aborts before launching the REPL.
    fs::write(
        ws.path().join("modules/util/src/main/scala-3/util/Broken.scala"),
        "package util\n\nval broken: Int = \"nope\"\n",
    )
    .unwrap();
    for json in [false, true] {
        let mut console = scpk(ws.path());
        if json {
            console.arg("--json");
        }
        let broken_out =
            console.args(["console", "app", "--jvm-opt", &home_opt]).write_stdin("1 + 1\n").output().unwrap();
        assert_eq!(broken_out.status.code(), Some(1));
        previous = assert_latest_build(ws.path(), "console", false, &previous);
        assert!(!String::from_utf8_lossy(&broken_out.stdout).contains("Welcome to Scala"));
    }
}

#[test]
fn console_runs_scala_2_13_repl() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace();
    scpk(ws.path()).args(["compile", "util@jvm-2.13"]).assert().success();
    let previous = assert_latest_build(ws.path(), "compile", true, "");
    let home = tempfile::tempdir().unwrap();
    let home_opt = format!("-Duser.home={}", home.path().display());

    let out = scpk(ws.path())
        .args(["--json", "console", "util@jvm-2.13", "--jvm-opt", &home_opt])
        .write_stdin("util.Greeting.hello(List(\"s2\")) + \" \" + util.Greeting.version\n:quit\n")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Hello, s2! scala 2.13"), "stdout:\n{stdout}");
    assert_latest_build(ws.path(), "console", true, &previous);
}

#[test]
fn console_tests_flag_includes_test_classpath_and_handles_modules_without_tests() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace();
    let home = tempfile::tempdir().unwrap();
    let home_opt = format!("-Duser.home={}", home.path().display());

    let out = scpk(ws.path())
        .args(["console", "app", "--tests", "--jvm-opt", &home_opt])
        .write_stdin("classOf[munit.FunSuite].getName + \"|\" + new app.MainSuite().getClass.getName\n")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("munit.FunSuite|app.MainSuite"), "stdout:\n{stdout}");

    // `util@jvm-3` has no test sources (so `test-classes` does not exist), yet `--tests` succeeds.
    let no_tests_out = scpk(ws.path())
        .args(["console", "util@jvm-3", "--tests", "--jvm-opt", &home_opt])
        .write_stdin("util.Greeting.version\n")
        .output()
        .unwrap();
    assert!(
        no_tests_out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&no_tests_out.stdout),
        String::from_utf8_lossy(&no_tests_out.stderr)
    );
    assert!(String::from_utf8_lossy(&no_tests_out.stdout).contains("scala 3"));
}

#[test]
fn console_single_module_omits_target_inherits_cwd_and_loads_provided_and_runtime_deps() {
    if !prerequisites() {
        return;
    }
    let ws = tempfile::tempdir().unwrap();
    fs::create_dir_all(ws.path().join("src/main/scala/solo")).unwrap();
    fs::write(
        ws.path().join("scpk.yaml"),
        concat!(
            "name: solo\n",
            "scala: '3.9.0'\n",
            "providedDependencies:\n",
            "  org.slf4j:slf4j-api: 2.0.17\n",
            "runtimeDependencies:\n",
            "  org.typelevel::cats-core: 2.13.0\n",
        ),
    )
    .unwrap();
    fs::write(
        ws.path().join("src/main/scala/solo/Info.scala"),
        "package solo\nobject Info:\n  def marker: String = \"solo-ok\"\n",
    )
    .unwrap();

    let caller_dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let home_opt = format!("-Duser.home={}", home.path().display());

    let out = scpk(ws.path())
        .current_dir(caller_dir.path())
        .args(["console", "--jvm-opt", &home_opt])
        .write_stdin(
            "solo.Info.marker + \"|\" + classOf[org.slf4j.Logger].getName + \"|\" + cats.Eval.now(42).value + \"|\" + new java.io.File(\".\").getCanonicalPath\n",
        )
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let expected_cwd = caller_dir.path().canonicalize().unwrap();
    assert!(stdout.contains(&format!("solo-ok|org.slf4j.Logger|42|{}", expected_cwd.display())), "stdout:\n{stdout}");
}

#[test]
fn test_get_resource_root_resolves_test_resources_and_updates_incrementally() {
    if !prerequisites() {
        return;
    }
    let ws = compiled_app();
    let app_dir = ws.path().join("modules/app");
    let mut app_yaml = fs::read_to_string(app_dir.join("scpk.yaml")).unwrap();
    app_yaml.push_str("testResources:\n  - src/test/resources\n  - src/test/extra-resources\n");
    fs::write(app_dir.join("scpk.yaml"), app_yaml).unwrap();
    fs::create_dir_all(app_dir.join("src/test/resources")).unwrap();
    fs::create_dir_all(app_dir.join("src/test/extra-resources")).unwrap();
    fs::write(app_dir.join("src/test/resources/testresource.txt"), "hello-root").unwrap();
    fs::write(app_dir.join("src/test/extra-resources/extra.txt"), "hello-extra").unwrap();
    fs::write(
        app_dir.join("src/test/scala/app/ResourceRootSuite.scala"),
        concat!(
            "package app\n",
            "import java.nio.file.{Files, Paths}\n",
            "class ResourceRootSuite extends munit.FunSuite:\n",
            "  test(\"getResource('/') resolves testResources\") {\n",
            "    val url = getClass.getResource(\"/\")\n",
            "    assert(url != null)\n",
            "    val root = Paths.get(url.toURI)\n",
            "    val expected = sys.props(\"expected.res\")\n",
            "    assertEquals(Files.readString(root.resolve(\"testresource.txt\")), expected)\n",
            "    assertEquals(Files.readString(root.resolve(\"extra.txt\")), \"hello-extra\")\n",
            "    val urls = scala.jdk.CollectionConverters.EnumerationHasAsScala(getClass.getClassLoader.getResources(\"testresource.txt\")).asScala.toList\n",
            "    assertEquals(urls.size, 1, s\"expected no duplicate classpath resources: $urls\")\n",
            "  }\n",
        ),
    )
    .unwrap();

    scpk(ws.path())
        .args(["test", "app@jvm-3", "--suite", "app.ResourceRootSuite", "--jvm-opt", "-Dexpected.res=hello-root"])
        .assert()
        .success();

    // Edit only a resource file (Scala sources unchanged); `scpk test` must sync it on UpToDate.
    fs::write(app_dir.join("src/test/resources/testresource.txt"), "hello-updated").unwrap();
    scpk(ws.path())
        .args(["test", "app@jvm-3", "--suite", "app.ResourceRootSuite", "--jvm-opt", "-Dexpected.res=hello-updated"])
        .assert()
        .success();
}

#[test]
fn test_working_dir_defaults_to_module_and_supports_workspace_root() {
    if !prerequisites() {
        return;
    }
    let ws = compiled_app();
    let app_dir = ws.path().join("modules/app");
    fs::write(ws.path().join("ws-marker.txt"), "root").unwrap();
    fs::write(app_dir.join("mod-marker.txt"), "module").unwrap();
    fs::write(
        app_dir.join("src/test/scala/app/CwdSuite.scala"),
        concat!(
            "package app\n",
            "import java.nio.file.{Files, Path}\n",
            "class CwdSuite extends munit.FunSuite:\n",
            "  test(\"working directory\") {\n",
            "    val expected = Path.of(sys.props(\"expected.cwd\")).toRealPath()\n",
            "    val actual = Path.of(\".\").toRealPath()\n",
            "    assertEquals(actual, expected)\n",
            "    val marker = sys.props(\"expected.marker\")\n",
            "    assert(Files.isRegularFile(Path.of(marker)), s\"missing $marker in $actual\")\n",
            "  }\n",
        ),
    )
    .unwrap();

    // Default (`module`): `scpk config --json` reports `module` and `scpk test` runs in `modules/app`.
    let cfg_out =
        scpk(ws.path()).args(["--json", "config", "app@jvm-3"]).assert().success().get_output().stdout.clone();
    let cfg: Value = serde_json::from_slice(&cfg_out).unwrap();
    assert_eq!(cfg[0]["testWorkingDir"], "module");

    let mod_real = app_dir.canonicalize().unwrap();
    scpk(ws.path())
        .args([
            "test",
            "app@jvm-3",
            "--suite",
            "app.CwdSuite",
            "--jvm-opt",
            &format!("-Dexpected.cwd={}", mod_real.display()),
            "--jvm-opt",
            "-Dexpected.marker=mod-marker.txt",
        ])
        .assert()
        .success();

    // Opt-in (`workspace`): `scpk config --json` reports `workspace` and `scpk test` runs in workspace root.
    let mut app_yaml = fs::read_to_string(app_dir.join("scpk.yaml")).unwrap();
    app_yaml.push_str("testWorkingDir: workspace\n");
    fs::write(app_dir.join("scpk.yaml"), app_yaml).unwrap();

    let cfg_out2 =
        scpk(ws.path()).args(["--json", "config", "app@jvm-3"]).assert().success().get_output().stdout.clone();
    let cfg2: Value = serde_json::from_slice(&cfg_out2).unwrap();
    assert_eq!(cfg2[0]["testWorkingDir"], "workspace");

    let ws_real = ws.path().canonicalize().unwrap();
    scpk(ws.path())
        .args([
            "test",
            "app@jvm-3",
            "--suite",
            "app.CwdSuite",
            "--jvm-opt",
            &format!("-Dexpected.cwd={}", ws_real.display()),
            "--jvm-opt",
            "-Dexpected.marker=ws-marker.txt",
        ])
        .assert()
        .success();
}

#[test]
fn weaver_global_resources_parallel_suites_and_framework_args() {
    if !prerequisites() {
        return;
    }
    let ws = tempfile::tempdir().unwrap();
    fs::create_dir_all(ws.path().join("src/test/scala/demo")).unwrap();
    fs::write(
        ws.path().join("scpk.yaml"),
        concat!(
            "name: weaver-demo\n",
            "scala: '3.9.0'\n",
            "testParallelism: 2\n",
            "testDependencies:\n",
            "  org.typelevel::weaver-cats: 0.13.0\n",
        ),
    )
    .unwrap();
    fs::write(
        ws.path().join("src/test/scala/demo/SharedResources.scala"),
        concat!(
            "package demo\n\n",
            "import cats.effect.{IO, Resource}\n",
            "import cats.effect.std.CountDownLatch\n",
            "import weaver.{GlobalResource, GlobalWrite}\n\n",
            "final case class SharedState(tag: String, latch: CountDownLatch[IO])\n\n",
            "object SharedResources extends GlobalResource:\n",
            "  override def sharedResources(global: GlobalWrite): Resource[IO, Unit] =\n",
            "    for\n",
            "      latch <- Resource.eval(CountDownLatch[IO](2))\n",
            "      _ <- global.putR(SharedState(\"shared-ready\", latch))\n",
            "    yield ()\n",
        ),
    )
    .unwrap();
    fs::write(
        ws.path().join("src/test/scala/demo/FirstSuite.scala"),
        concat!(
            "package demo\n\n",
            "import cats.effect.IO\n",
            "import scala.concurrent.duration.*\n",
            "import weaver.{GlobalRead, IOSuite}\n\n",
            "class FirstSuite(global: GlobalRead) extends IOSuite:\n",
            "  override type Res = SharedState\n",
            "  override def sharedResource = global.getOrFailR[SharedState]()\n\n",
            "  test(\"passes with shared resource\") { state =>\n",
            "    IO.pure(expect.eql(state.tag, \"shared-ready\"))\n",
            "  }\n\n",
            "  test(\"runs concurrently across suites\") { state =>\n",
            "    (state.latch.release *> state.latch.await).timeout(5.seconds).as(success)\n",
            "  }\n\n",
            "  test(\"fails with source location\") { _ =>\n",
            "    IO.pure(expect.eql(1 + 1, 3))\n",
            "  }\n",
        ),
    )
    .unwrap();
    fs::write(
        ws.path().join("src/test/scala/demo/SecondSuite.scala"),
        concat!(
            "package demo\n\n",
            "import cats.effect.IO\n",
            "import scala.concurrent.duration.*\n",
            "import weaver.{GlobalRead, IOSuite}\n\n",
            "class SecondSuite(global: GlobalRead) extends IOSuite:\n",
            "  override type Res = SharedState\n",
            "  override def sharedResource = global.getOrFailR[SharedState]()\n\n",
            "  test(\"uses shared resource\") { state =>\n",
            "    IO.pure(expect.eql(state.tag, \"shared-ready\"))\n",
            "  }\n\n",
            "  test(\"coordinates with first suite\") { state =>\n",
            "    (state.latch.release *> state.latch.await).timeout(5.seconds).as(success)\n",
            "  }\n",
        ),
    )
    .unwrap();

    // 1. `testParallelism: 2` runs FirstSuite and SecondSuite concurrently so their shared
    //    CountDownLatch(2) succeeds, and Weaver's macro SourceLocation normalizes to workspace-relative.
    let out = scpk(ws.path()).args(["--json", "test"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["tests"]["passed"], 4, "{doc:#}");
    assert_eq!(doc["tests"]["failed"], 1, "{doc:#}");
    let f = &doc["tests"]["failures"][0];
    assert_eq!(f["suite"], "demo.FirstSuite");
    assert_eq!(f["name"], "fails with source location");
    assert_eq!(f["failure"]["file"], "src/test/scala/demo/FirstSuite.scala");
    assert_eq!(f["failure"]["line"], 20);
    let junit = fs::read_to_string(ws.path().join(".scpk/out/weaver-demo@jvm-3/test-reports/junit.xml")).unwrap();
    assert!(junit.contains(r#"<testsuite name="demo.FirstSuite" tests="3" failures="1""#), "{junit}");
    assert!(junit.contains(r#"<testsuite name="demo.SecondSuite" tests="2" failures="0""#), "{junit}");

    // 2. `--suite` preserves `GlobalResource`, and `-t` translates to Weaver's `-o`.
    let out = scpk(ws.path())
        .args(["--json", "test", "--suite", "*.SecondSuite", "-t", "uses shared resource"])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["tests"]["passed"], 1, "{doc:#}");
    assert_eq!(doc["tests"]["failed"], 0, "{doc:#}");

    // 3. `-- <frameworkArgs>` and `--suite-parallelism` pass through cleanly.
    let out = scpk(ws.path())
        .args(["--json", "test", "--suite-parallelism", "1", "--suite", "*.SecondSuite", "--", "-o", "*uses shared*"])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["tests"]["passed"], 1, "{doc:#}");
}

#[test]
fn parallel_hung_suite_flushes_buffered_logs_on_timeout() {
    if !prerequisites() {
        return;
    }
    let ws = compiled_app();
    let tests = ws.path().join("modules/app/src/test/scala/app");
    fs::write(
        tests.join("HungBufferedSuite.scala"),
        concat!(
            "package app\n\n",
            "class HungBufferedSuite extends munit.FunSuite:\n",
            "  override def munitTimeout = scala.concurrent.duration.Duration.Inf\n",
            "  test(\"logs before hanging\") {\n",
            "    println(\"buffered-hung-marker\")\n",
            "    Thread.sleep(60000)\n",
            "  }\n",
        ),
    )
    .unwrap();

    let out =
        scpk(ws.path()).args(["--json", "test", "app", "--suite-parallelism", "2", "--timeout", "8"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    let task = doc["tasks"].as_array().unwrap().iter().find(|t| t["task"] == "app@jvm-3#test").unwrap().clone();
    assert!(task["message"].as_str().unwrap_or_default().contains("timed out after 8s"), "{doc:#}");
    let run_log = fs::read_to_string(ws.path().join(".scpk/runs/latest.ndjson")).unwrap();
    assert!(run_log.contains("buffered-hung-marker"), "expected buffered log flushed on timeout:\n{run_log}");
}

fn walk_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let p = entry.path();
        if p.is_dir() {
            out.extend(walk_files(&p));
        } else {
            out.push(p);
        }
    }
    out.sort();
    out
}
