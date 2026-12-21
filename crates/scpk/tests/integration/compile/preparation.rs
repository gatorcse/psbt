//! Cold workspaces exercise preparation without inheriting a lock or build outputs.

use super::{Mcp, Path, StdCommand, Value, fs, test_cache};
use crate::support;
use scpk_api::build::{self, Execution, Operation};
use serde_json::json;

fn command(root: &Path, ci: bool) -> StdCommand {
    let mut cmd = StdCommand::new(assert_cmd::cargo::cargo_bin("scpk"));
    cmd.arg("-C")
        .arg(root)
        .env("SCPK_CONFIG", test_cache::empty_user_config())
        .env("CI", ci.to_string())
        .env_remove("GITHUB_ACTIONS")
        .env_remove("SCPK_NO_TESTKIT_NOTICE");
    if root.join("scpk-workspace.yaml").exists() {
        // Even an empty Java compile needs the compiler boot entries.
        cmd.env_remove("SCPK_TEST_SKIP_BOOT")
            .env("COURSIER_CACHE", test_cache::coursier_cache())
            .env("SCPK_WORKER_JAR", super::worker_jar())
            .envs(crate::shared_daemon::env());
    } else {
        cmd.env("SCPK_TEST_SKIP_BOOT", "1").env("COURSIER_CACHE", root.join("cache"));
    }
    cmd
}

fn cli(root: &Path, args: &[&str], code: i32) -> (Value, String) {
    let out = command(root, false).arg("--json").args(args).output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {out:?}"));
    assert_eq!(out.status.code(), Some(code), "{doc:#} {stderr}");
    (doc, stderr)
}

fn mcp(root: &Path, ci: bool, tool: &str, args: Value, error: bool) -> Value {
    super::mcp_tool(command(root, ci), tool, args, error)
}

#[test]
fn cancelling_a_queued_build_releases_the_mcp_server_without_installing() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    use std::time::Duration;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("scpk.yaml"), "name: core\nscala: none\nide: {metals: true}\n").unwrap();
    let _guard = scpk_resolve::install::InstallGuard::acquire(root, None).unwrap();
    let mut cmd = command(root, false);
    cmd.stderr(Stdio::piped());
    let mut server = Mcp::start(cmd);
    let stderr = server.child.stderr.take().unwrap();
    let (tx, waiting) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            if line.contains("waiting for another scpk install") {
                let _ = tx.send(());
            }
        }
    });
    server.send(json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"compile","arguments":{},"_meta":{"progressToken":"waiting"}}}));
    waiting.recv_timeout(Duration::from_secs(30)).expect("expected install contention");
    let line = server.lines.recv_timeout(Duration::from_secs(30)).expect("missing wait notification");
    let progress: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(progress["method"], "notifications/progress");
    assert_eq!(progress["params"]["progressToken"], "waiting");
    assert!(progress["params"]["message"].as_str().unwrap().contains("waiting for another scpk install"));
    server.send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}));
    // A second build must be able to select targets while we still hold the install lock.
    server.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"test","arguments":{"targets":["absent"]}}}));
    let line = server.lines.recv_timeout(Duration::from_secs(30)).expect("server still waiting for install");
    let reply: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(reply["id"], 2, "{reply}");
    support::error_message(&reply["result"]["structuredContent"], "usage");
    assert!(server.finish().success());
    assert!(!root.join("scpk-lock.yaml").exists());
    assert!(!root.join(".metals").exists());
    assert!(!root.join(".scpk/runs").exists());
}

#[test]
fn setup_failure_keeps_local_project_warning() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("scpk.yaml"), "name: core\nscala: none\ntoolchain: {jdk: '99'}\n").unwrap();
    // A directory where the writer lock file belongs reliably fails even with elevated privileges.
    fs::create_dir_all(root.join(".scpk").join("install.lock")).unwrap();
    let message = "toolchain.jdk in scpk.yaml requires JDK 99";
    for tool in ["compile", "test"] {
        let (doc, stderr) = cli(root, &[tool], 1);
        assert_eq!(stderr.matches(message).count(), 1, "{stderr}");
        let server = mcp(root, false, tool, json!({}), true);
        assert_eq!(server["warnings"].to_string().matches(message).count(), 1, "{server:#}");
        assert_eq!(server["error"], doc["error"]);
        assert!(support::error_message(&doc, "command").contains("install.lock"), "{doc:#}");
    }
}

#[test]
fn mismatched_jdk_precedes_missing_current_and_stale_lock_checks() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let manifest = root.join("scpk.yaml");
    let lock = root.join("scpk-lock.yaml");
    let yaml = "name: core\nscala: none\ntoolchain: {jdk: '99'}\nlock: {jdk: '25'}\n";
    fs::write(&manifest, yaml).unwrap();
    for state in ["missing", "current", "stale"] {
        match state {
            "current" => {
                cli(root, &["install"], 0);
                assert!(lock.exists());
            }
            "stale" => fs::write(&manifest, yaml.replace("name: core", "name: renamed")).unwrap(),
            _ => assert!(!lock.exists()),
        }
        let before = fs::read(&lock).ok();
        let ci = build::execute(root, &[], Operation::Ci { timeout_seconds: 0 }, Execution::default()).unwrap();
        let error = ci.outcome.result.unwrap_err();
        assert_eq!(error.kind, scpk_api::ErrorKind::Command);
        assert_eq!(error.file.as_deref(), Some("scpk.yaml"));
        assert!(error.message.contains("99"), "{error:?}");
        for tool in ["compile", "test"] {
            let (doc, _) = cli(root, &[tool, "--frozen"], 1);
            let server = mcp(root, true, tool, json!({}), true);
            for result in [doc, server] {
                assert_eq!(support::error_message(&result, "command"), error.message, "{state}: {result:#}");
            }
        }
        assert_eq!(fs::read(&lock).ok(), before);
    }
    // The previous lock really is stale once the project check passes.
    fs::write(&manifest, "name: renamed\nscala: none\nlock: {jdk: '25'}\n").unwrap();
    let doc = mcp(root, true, "compile", json!({}), true);
    assert!(support::error_message(&doc, "command").contains("out of date"), "{doc:#}");
}

#[test]
fn local_warnings_test_notices_and_managed_refresh() {
    if !super::prerequisites() {
        return;
    }
    let Ok(java) = scpk_jvm::jdk::java() else {
        support::skip("matching project JDK requires Java");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for (module, deps) in [("core", ""), ("app", "testDependencies: {core: 'workspace:test'}\n")] {
        let path = root.join(module);
        fs::create_dir(&path).unwrap();
        fs::write(path.join("scpk.yaml"), format!("scala: none\nrelease: 17\n{deps}")).unwrap();
    }
    let settings = root.join("scpk-workspace.yaml");
    let workspace = |major| {
        format!(
            "modules: [core, app]\ntoolchain: {{jdk: 'temurin:{major}.0.1'}}\nlock: {{jdk: '25'}}\nide: {{metals: true}}\n"
        )
    };
    fs::write(&settings, workspace(99)).unwrap();
    let mbt = root.join(".metals").join("mbt.json");
    let mismatch = "toolchain.jdk in scpk-workspace.yaml requires JDK 99";
    let bad = mcp(root, false, "compile", json!({"targets":["typo"]}), true);
    assert!(support::error_message(&bad, "usage").contains("typo"));
    assert!(bad["notes"].is_null(), "{bad:#}");
    let bad_test = mcp(root, false, "test", json!({"targets":["typo"]}), true);
    assert!(bad_test["notes"].to_string().contains("workspace:test"), "{bad_test:#}");
    for (args, expected) in [
        (&["compile", "--tests"][..], 1),
        (&["test"], 1),
        (&["ci"], 1),
        (&["compile"], 0),
        (&["test", "--print-command"], 0),
        (&["--json", "test"], 0),
    ] {
        let out = command(root, false).args(["-F", "typo"]).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(stderr.matches("scpk convert testkit").count(), expected, "{args:?}: {stderr}");
    }
    assert!(!root.join("scpk-lock.yaml").exists());
    let strict = mcp(root, true, "test", json!({}), true);
    assert!(support::error_message(&strict, "command").contains(mismatch));
    assert!(!mbt.exists());
    for tool in ["compile", "test"] {
        let doc = mcp(root, false, tool, json!({}), false);
        assert_eq!(doc["warnings"].to_string().matches(mismatch).count(), 1, "{doc:#}");
        assert_eq!(doc["notes"].is_array(), tool == "test", "{doc:#}");
        assert!(mbt.is_file(), "{doc:#}");
        let (_, stderr) = cli(root, &[tool], 0);
        assert_eq!(stderr.matches(mismatch).count(), 1, "{stderr}");
        fs::remove_file(&mbt).unwrap();
    }
    fs::write(&settings, workspace(java.major)).unwrap();
    let (preview, _) = cli(root, &["test", "--print-command"], 1);
    assert!(support::error_message(&preview, "command").contains("no test sources"), "{preview:#}");
    assert!(!mbt.exists());
    for tool in ["compile", "test"] {
        let doc = mcp(root, true, tool, json!({}), false);
        assert!(!doc["warnings"].to_string().contains("toolchain.jdk"), "{doc:#}");
        let (_, stderr) = cli(root, &[tool, "--frozen"], 0);
        assert!(!stderr.contains("toolchain.jdk"), "{stderr}");
        assert!(!mbt.exists());
    }
    fs::write(root.join("scpk.mbt.sh"), "").unwrap();
    let doc = mcp(root, false, "compile", json!({"tests":true}), false);
    assert_eq!(doc["warnings"].to_string().matches("Metals runs the importer").count(), 1, "{doc:#}");
    assert_eq!(doc["notes"].to_string().matches("workspace:test").count(), 1, "{doc:#}");
    assert!(!mbt.exists());
}

#[test]
fn query_adapters_share_results_and_honor_refresh_policy() {
    use scpk_api::query::{self, Selection};
    if !super::prerequisites() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for (module, deps) in [("core", ""), ("app", "dependencies: {core: 'workspace:*'}\n")] {
        let path = root.join(module);
        fs::create_dir(&path).unwrap();
        fs::write(path.join("scpk.yaml"), format!("scala: none\nrelease: 17\n{deps}")).unwrap();
    }
    fs::write(root.join("scpk-workspace.yaml"), "modules: [core, app]\nide: {metals: true}\n").unwrap();
    let selected = ["app".to_owned()];
    let selection = || Selection { selectors: &selected };
    let graph = query::graph(root, selection()).unwrap();
    assert_eq!(graph.value.order, ["app@jvm"]);
    assert!(graph.value.edges.is_empty());
    let config = query::config(root, selection()).unwrap();
    let variants = query::list(root, selection()).unwrap();
    assert_eq!(variants.value[0].id, config.value[0].id);
    let targets = json!({"targets":["app"]});
    assert_eq!(json!(graph.value), cli(root, &["-F", "app", "graph"], 0).0);
    assert_eq!(json!(graph.value), mcp(root, false, "graph", targets.clone(), false));
    assert_eq!(json!(config.value), cli(root, &["config", "app"], 0).0);
    assert_eq!(json!(config.value), mcp(root, false, "config", targets.clone(), false)["variants"]);
    assert_eq!(json!(variants.value), cli(root, &["-F", "app", "ls"], 0).0);
    assert_eq!(mcp(root, false, "ls", targets, false)["variants"], json!([{"id":"app@jvm","dir":"app"}]));
    assert!(!root.join("scpk-lock.yaml").exists());

    let mbt = root.join(".metals").join("mbt.json");
    assert!(query::latest_run(root).unwrap().is_empty());
    let log = root.join(".scpk").join("runs").join("latest.ndjson");
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(log, "{}\n").unwrap();
    let mut resource = Mcp::spawn(command(root, false));
    resource.send(json!({"jsonrpc":"2.0","id":1,"method":"resources/read","params":{"uri":"scpk://run/latest"}}));
    let (reply, _) = resource.read_until(1);
    assert!(resource.finish().success());
    assert_eq!(reply["result"]["contents"][0]["text"], query::latest_run(root).unwrap());
    let mcp_paths = mcp(root, false, "classpath", json!({"target":"app"}), false);
    assert!(!mbt.exists());
    let frozen = cli(root, &["classpath", "app", "--frozen"], 0).0;
    assert_eq!(frozen, mcp_paths["paths"]);
    assert!(!mbt.exists());
    let why = mcp(root, false, "why", json!({"artifact":"not-present"}), false);
    assert_eq!(why, cli(root, &["why", "not-present"], 0).0);
    assert!(!mbt.exists());
    assert_eq!(frozen, cli(root, &["classpath", "app"], 0).0);
    assert!(mbt.is_file());
}

/// Exercise the public Rust interface in a separate process so we can capture
/// both streams and isolate the client's environment even under cargo test.
#[test]
fn quiet_rust_client_installs_updates_and_tests() {
    const CHILD: &str = "SCPK_TEST_RUST_CLIENT";
    if std::env::var_os(CHILD).is_some() {
        println!("client-begin");
        run_rust_client();
        println!("client-end");
        return;
    }
    if !super::prerequisites() {
        return;
    }
    let Ok(runner) = scpk_jvm::worker::helper_jar(scpk_jvm::helpers::Helper::TestRunner) else {
        support::skip("needs the test runner jar");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let daemon = dir.path().join("daemon");
    let out = assert_cmd::Command::new(std::env::current_exe().unwrap())
        .timeout(std::time::Duration::from_secs(300))
        .args(["--exact", "compile::preparation::quiet_rust_client_installs_updates_and_tests", "--nocapture"])
        .env(CHILD, "1")
        .env("SCPK_CONFIG", test_cache::empty_user_config())
        .env("COURSIER_CACHE", test_cache::coursier_cache())
        .env("SCPK_AOT_DIR", test_cache::aot_dir())
        .env("SCPK_WORKER_JAR", super::worker_jar())
        .env("SCPK_WORKER_HEAP", crate::shared_daemon::HEAP)
        .env("SCPK_TEST_RUNNER_JAR", runner)
        .env("SCPK_NO_DAEMON", "1")
        .env("SCPK_DAEMON_DIR", &daemon)
        .env("SCPK_DAEMON_FALLBACK_DIR", &daemon)
        .env_remove("CI")
        .env_remove("GITHUB_ACTIONS")
        .env_remove("SCPK_TEST_SKIP_BOOT")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    // Exclude libtest's own progress text but require the child to actually run.
    assert!(String::from_utf8_lossy(&out.stdout).contains("client-begin\nclient-end"), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    assert!(!daemon.exists());
}

fn run_rust_client() {
    use scpk_api::build::{self, Execution, Operation, TestRequest};
    use scpk_api::deps::{self, UpdateOptions};

    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let manifest = root.join("scpk.yaml");
    let lock = root.join("scpk-lock.yaml");
    fs::write(&manifest, "name: app\nscala: 3.9.0\ntestDependencies:\n  org.scalameta::munit: 1.2.0\n").unwrap();
    let sources = root.join("src/test/scala");
    fs::create_dir_all(&sources).unwrap();
    fs::write(
        sources.join("ClientSuite.scala"),
        r#"class ClientSuite extends munit.FunSuite:
  test("client") {
    println("output from the test JVM")
    System.err.println("diagnostic from the test JVM")
    assertEquals(1 + 1, 2)
  }
"#,
    )
    .unwrap();

    let installed = scpk_api::install(root, Default::default()).unwrap();
    assert!(installed.summary.lockfile_written);
    assert!(fs::read_to_string(&lock).unwrap().contains("org.scalameta:munit_3:1.2.0"));

    let pin = UpdateOptions { dependencies: vec!["org.scalameta::munit@1.2.1".into()], ..Default::default() };
    let updated = deps::update(root, &pin).unwrap();
    assert!(updated.install.unwrap().lockfile_written);
    let [change] = &updated.changes[..] else { panic!("unexpected changes: {:?}", updated.changes) };
    assert_eq!((change.from.as_str(), change.to.as_str()), ("1.2.0", "1.2.1"));
    assert!(fs::read_to_string(&manifest).unwrap().contains("org.scalameta::munit: 1.2.1"));
    let committed = fs::read_to_string(&lock).unwrap();
    assert!(committed.contains("org.scalameta:munit_3:1.2.1"));
    assert!(!committed.contains("org.scalameta:munit_3:1.2.0"));

    let op = Operation::Test(TestRequest { frozen: true, ..Default::default() });
    let report = build::execute(root, &[], op, Execution::default()).unwrap();
    let summary = report.outcome.summary();
    assert!(report.outcome.ok(), "{summary}");
    assert_eq!(summary["tests"]["passed"], 1, "{summary}");
    assert_eq!(fs::read_to_string(lock).unwrap(), committed);
}
