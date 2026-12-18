//! Dependency maintenance commands (`add`, `remove`, `update`, `outdated`, `dedupe`),
//! `policy.versionConflicts`, and MCP write tools against local HTTP Maven fixtures.

use std::collections::HashMap;
use std::fs;
use std::io::BufRead;
use std::path::Path;
use std::process::Command as StdCommand;
use std::sync::{Arc, RwLock};

use assert_cmd::Command;
use serde_json::Value;

use crate::support::{Reply, Server};

mod ownership;
mod transactions;
mod updates;
mod variants;
mod workspace_bundles;

fn run(root: &Path, cache: &Path, args: &[&str]) -> Value {
    json_out(&scpm_cmd(root, cache).arg("--json").args(args).output().unwrap())
}

fn call(mcp: &mut Mcp, id: u64, name: &str, args: Value) -> Value {
    mcp.send(
        serde_json::json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}}),
    );
    mcp.read_until(id)["result"].clone()
}

fn scpm_cmd(dir: &Path, cache: &Path) -> Command {
    Command::from_std(scpm_process(dir, cache))
}

fn scpm_process(dir: &Path, cache: &Path) -> StdCommand {
    let mut cmd = StdCommand::new(assert_cmd::cargo::cargo_bin("scpm"));
    let config = dir.join(".user-config.yaml");
    if !config.exists() {
        fs::write(&config, "").unwrap();
    }
    let daemon_dir = dir.join(".scpm-daemon");
    cmd.arg("-C")
        .arg(dir)
        .env("COURSIER_CACHE", cache)
        .env("SCPM_AOT_DIR", crate::test_cache::aot_dir())
        .env("SCPM_TEST_SKIP_BOOT", "1")
        .env("SCPM_CONFIG", &config)
        .env("SCPM_DAEMON_DIR", &daemon_dir)
        .env_remove("CI")
        .env_remove("COURSIER_CREDENTIALS");
    cmd
}

#[derive(Default)]
struct Repo {
    files: HashMap<String, Vec<u8>>,
    versions: HashMap<(String, String), Vec<String>>,
}

impl Repo {
    fn module(&mut self, coord: &str, deps: &[&str], scheme: Option<&str>) -> &mut Self {
        let [g, a, v] = coord.split(':').collect::<Vec<_>>()[..] else { panic!("{coord}") };
        let dep_xml = deps
            .iter()
            .map(|d| {
                let [dg, da, dv] = d.split(':').collect::<Vec<_>>()[..] else { panic!("{d}") };
                format!("<dependency><groupId>{dg}</groupId><artifactId>{da}</artifactId><version>{dv}</version></dependency>")
            })
            .collect::<String>();
        let props_xml = scheme
            .map(|s| format!("<properties><info.versionScheme>{s}</info.versionScheme></properties>"))
            .unwrap_or_default();
        let pom = format!(
            "<?xml version=\"1.0\"?><project><modelVersion>4.0.0</modelVersion><groupId>{g}</groupId><artifactId>{a}</artifactId><version>{v}</version>{props_xml}<dependencies>{dep_xml}</dependencies></project>"
        );
        let group_path = g.replace('.', "/");
        let base = format!("/maven/{group_path}/{a}/{v}/{a}-{v}");
        self.files.insert(format!("{base}.pom"), pom.into_bytes());
        self.files.insert(format!("{base}.jar"), format!("{coord} jar").into_bytes());

        let vers = self.versions.entry((g.to_string(), a.to_string())).or_default();
        if !vers.iter().any(|existing| existing == v) {
            vers.push(v.to_string());
        }
        let versions_xml = vers.iter().map(|ver| format!("<version>{ver}</version>")).collect::<String>();
        let latest = vers.last().map(String::as_str).unwrap_or(v);
        let metadata = format!(
            "<?xml version=\"1.0\"?><metadata><groupId>{g}</groupId><artifactId>{a}</artifactId><versioning><latest>{latest}</latest><release>{latest}</release><versions>{versions_xml}</versions></versioning></metadata>"
        );
        self.files.insert(format!("/maven/{group_path}/{a}/maven-metadata.xml"), metadata.into_bytes());
        self
    }
}

fn live_server(repo: Arc<RwLock<Repo>>) -> Server {
    Server::start(move |req, _| {
        let guard = repo.read().unwrap();
        match guard.files.get(&req.path) {
            Some(bytes) => Reply::Ok(bytes.clone()),
            None => Reply::Status(404, Vec::new()),
        }
    })
}

fn json_out(out: &std::process::Output) -> Value {
    assert!(
        out.status.success(),
        "command failed ({}):\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!("invalid JSON ({e}):\n{}", String::from_utf8_lossy(&out.stdout));
    })
}

struct Mcp {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    lines: std::sync::mpsc::Receiver<String>,
}

impl Mcp {
    const REPLY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

    fn spawn(mut cmd: StdCommand) -> Mcp {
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

    fn read_until(&mut self, id: u64) -> Value {
        let deadline = std::time::Instant::now() + Self::REPLY_TIMEOUT;
        loop {
            let line = match self.lines.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
                Ok(line) => line,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!("no reply to request {id} in time"),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => panic!("server closed stdout"),
            };
            let msg: Value = serde_json::from_str(&line).unwrap_or_else(|e| panic!("non-JSON on stdout ({e}): {line}"));
            assert_eq!(msg["jsonrpc"], "2.0", "{line}");
            if msg["id"] == id {
                return msg;
            }
        }
    }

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

impl Drop for Mcp {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

// An exact pin first contacts the repository during install, after all manifest writes.
// Synchronizing there keeps these tests independent of the placement of install.lock.
#[test]
fn rollback_cli_preserves_a_concurrent_save_and_restores_the_other_manifest() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::create_dir(ws.path().join("app")).unwrap();
    let app = ws.path().join("app/scpm.yaml");
    let path = app.clone();
    let server = Server::start(move |req, seen| {
        if req.path.ends_with("missing-1.0.0.pom") && seen == 0 {
            let edited = fs::read_to_string(&path).unwrap();
            assert!(edited.contains("org.fix:missing: catalog"));
            fs::write(&path, format!("{edited}# concurrent save\n")).unwrap();
        }
        Reply::Status(404, vec![])
    });
    let workspace = ws.path().join("scpm-workspace.yaml");
    let original = format!("modules: [app]\nrepositories:\n  - id: local\n    url: {}\n", server.url("/maven"));
    fs::write(&workspace, &original).unwrap();
    fs::write(&app, "scala: none\n").unwrap();
    let out = scpm_cmd(ws.path(), cache.path())
        .args(["--json", "add", "-F", "app", "--catalog", "org.fix:missing:1.0.0"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["error"]["kind"], "command", "{doc}");
    assert_eq!(fs::read_to_string(workspace).unwrap(), original);
    assert!(fs::read_to_string(app).unwrap().ends_with("# concurrent save\n"), "{doc}");
    let message = doc["error"]["message"].as_str().unwrap();
    for part in ["missing", "rollback", "scpm.yaml", "scpm install"] {
        assert!(message.contains(part), "{doc}");
    }
}

#[test]
fn rollback_cli_config_error_keeps_exit_two_and_restores_the_manifest() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let manifest = ws.path().join("scpm.yaml");
    let original = "name: app\nscala: none\ndependencies:\n  org.fix:lib: 1.0.0\n";
    fs::write(&manifest, original).unwrap();
    let out = scpm_cmd(ws.path(), cache.path())
        // Distinct versions across scopes are legal. A missing catalog entry still
        // fails workspace validation after the proposed edit has been written.
        .args(["--json", "add", "--test", "--no-install", "org.fix:missing:catalog"])
        .output()
        .unwrap();
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(2), "{doc}");
    assert!(crate::support::error_message(&doc, "config").contains("org.fix:missing"), "{doc}");
    assert_eq!(fs::read_to_string(manifest).unwrap(), original);
}

#[test]
fn rollback_cli_graph_error_keeps_exit_two_and_restores_the_manifest() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    // The edited manifest is valid YAML, but graph validation fails on reload.
    fs::write(ws.path().join("scpm-workspace.yaml"), "modules: [app, core]\n").unwrap();
    fs::create_dir(ws.path().join("app")).unwrap();
    fs::create_dir(ws.path().join("core")).unwrap();
    fs::write(ws.path().join("core/scpm.yaml"), "scala: none\ndependencies: {app: 'workspace:*'}\n").unwrap();
    let manifest = ws.path().join("app/scpm.yaml");
    let original = "scala: none\n";
    fs::write(&manifest, original).unwrap();
    let out = scpm_cmd(ws.path(), cache.path())
        .args(["--json", "add", "-F", "app", "--no-install", "core"])
        .output()
        .unwrap();
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(2), "{doc}");
    assert!(crate::support::error_message(&doc, "config").contains("dependency cycle"), "{doc}");
    assert_eq!(fs::read_to_string(manifest).unwrap(), original);
}

fn rollback_mcp_add(root: &Path, cache: &Path, server: &Server) -> (Mcp, String) {
    let original = format!("name: app\nscala: none\nrepositories:\n  - id: local\n    url: {}\n", server.url("/maven"));
    fs::write(root.join("scpm.yaml"), &original).unwrap();
    let mut cmd = scpm_process(root, cache);
    cmd.stderr(fs::File::create(root.join("server.log")).unwrap());
    let mut mcp = Mcp::spawn(cmd);
    mcp.send(serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"add_dependency","arguments":{"dependencies":["org.fix:lib:1.0.0"]}}}));
    (mcp, original)
}

#[test]
fn rollback_mcp_reports_a_concurrent_deletion_without_recreating_the_file() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let app = ws.path().join("scpm.yaml");
    let path = app.clone();
    let server = Server::start(move |req, seen| {
        if req.path.ends_with("lib-1.0.0.pom") && seen == 0 {
            fs::remove_file(&path).unwrap();
        }
        Reply::Status(404, vec![])
    });
    let (mut mcp, _) = rollback_mcp_add(ws.path(), cache.path(), &server);
    let reply = mcp.read_until(1);
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    assert!(!app.exists(), "{reply}");
    let message = crate::support::error_message(&reply["result"]["structuredContent"], "command");
    for part in ["lib", "rollback", "scpm.yaml", "scpm install"] {
        assert!(message.contains(part), "{reply}");
    }
    assert!(mcp.finish().success());
}

#[test]
fn rollback_mcp_cancellation_logs_a_conflict_and_keeps_the_save() {
    rollback_cancel_mcp_add(true);
}

#[test]
fn rollback_mcp_cancellation_is_quiet_after_successful_restore() {
    rollback_cancel_mcp_add(false);
}

fn rollback_cancel_mcp_add(concurrent_save: bool) {
    use std::sync::{Mutex, mpsc};
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let mut repo = Repo::default();
    repo.module("org.fix:lib:1.0.0", &[], None);
    let (ready, written) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let server = Server::start(move |req, seen| {
        if req.path.ends_with("lib-1.0.0.pom") && seen == 0 {
            ready.send(()).unwrap();
            scpm_fs::lock(&wait).recv_timeout(Mcp::REPLY_TIMEOUT).unwrap();
        }
        match repo.files.get(&req.path) {
            Some(bytes) => Reply::Ok(bytes.clone()),
            None => Reply::Status(404, vec![]),
        }
    });
    let (mut mcp, original) = rollback_mcp_add(ws.path(), cache.path(), &server);
    written.recv_timeout(Mcp::REPLY_TIMEOUT).unwrap();
    let app = ws.path().join("scpm.yaml");
    let edited = fs::read_to_string(&app).unwrap();
    assert!(edited.contains("org.fix:lib: 1.0.0"));
    let expected = if concurrent_save {
        let saved = format!("{edited}# concurrent save\n");
        fs::write(&app, &saved).unwrap();
        saved
    } else {
        original
    };
    mcp.send(serde_json::json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}));
    // Both messages are handled inline on the input thread, so ping acknowledges cancellation.
    mcp.send(serde_json::json!({"jsonrpc":"2.0","id":2,"method":"ping"}));
    mcp.read_until(2);
    resume.send(()).unwrap();
    assert!(mcp.finish().success());
    assert_eq!(fs::read_to_string(app).unwrap(), expected);
    assert!(!ws.path().join("scpm-lock.yaml").exists());
    let log = fs::read_to_string(ws.path().join("server.log")).unwrap();
    if concurrent_save {
        assert!(log.contains("rollback") && log.contains("scpm.yaml") && log.contains("cancelled"), "{log}");
    } else {
        assert!(!log.contains("cancelled") && !log.contains("rollback"), "{log}");
    }
}

#[test]
fn add_and_remove_preserve_comments_catalog_workspace_and_rollback() {
    let mut r = Repo::default();
    r.module("org.fix:lib:1.0.0", &[], Some("early-semver"))
        .module("org.fix:lib:1.2.0", &[], Some("early-semver"))
        .module("org.fix:testlib:1.0.0", &[], Some("early-semver"))
        .module("org.fix:catlib:1.0.0", &[], Some("early-semver"))
        .module("org.fix:keep:1.0.0", &[], Some("early-semver"));
    let server = Server::maven(r.files, None);

    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::create_dir_all(ws.path().join("modules/core")).unwrap();
    fs::create_dir_all(ws.path().join("modules/app")).unwrap();
    fs::write(
        ws.path().join("scpm-workspace.yaml"),
        format!(
            "# workspace header\nrepositories:\n  - id: local\n    url: {}\ncatalog:\n  org.fix:keep: 1.0.0\nmodules:\n  - modules/core\n  - modules/app\n",
            server.url("/maven")
        ),
    )
    .unwrap();
    fs::write(ws.path().join("modules/core/scpm.yaml"), "scala: none\n").unwrap();
    fs::write(
        ws.path().join("modules/app/scpm.yaml"),
        "# app manifest\nscala: none\ndependencies:\n  # keep this comment\n  org.fix:keep: catalog\n",
    )
    .unwrap();

    // Add bare coordinate -> resolves latest (1.2.0) and writes exact version.
    let added = json_out(
        &scpm_cmd(ws.path(), cache.path()).args(["--json", "add", "-F", "app", "org.fix:lib"]).output().unwrap(),
    );
    assert_eq!(added["ok"], true, "{added}");
    assert_eq!(added["changes"][0]["spec"], "1.2.0");
    let app_yaml = fs::read_to_string(ws.path().join("modules/app/scpm.yaml")).unwrap();
    assert!(app_yaml.contains("# app manifest"), "{app_yaml}");
    assert!(app_yaml.contains("# keep this comment"), "{app_yaml}");
    assert!(app_yaml.contains("org.fix:lib: 1.2.0"), "{app_yaml}");

    // Add test dep, catalog dep, and workspace module dep.
    json_out(
        &scpm_cmd(ws.path(), cache.path())
            .args(["--json", "add", "-F", "app", "--test", "org.fix:testlib:1.0.0"])
            .output()
            .unwrap(),
    );
    json_out(
        &scpm_cmd(ws.path(), cache.path())
            .args(["--json", "add", "-F", "app", "--catalog", "org.fix:catlib:1.0.0"])
            .output()
            .unwrap(),
    );
    json_out(&scpm_cmd(ws.path(), cache.path()).args(["--json", "add", "-F", "app", "core"]).output().unwrap());
    let ws_yaml = fs::read_to_string(ws.path().join("scpm-workspace.yaml")).unwrap();
    assert!(ws_yaml.contains("# workspace header"), "{ws_yaml}");
    assert!(ws_yaml.contains("org.fix:catlib: 1.0.0"), "{ws_yaml}");
    let app_yaml = fs::read_to_string(ws.path().join("modules/app/scpm.yaml")).unwrap();
    assert!(app_yaml.contains("testDependencies:"), "{app_yaml}");
    assert!(app_yaml.contains("org.fix:catlib: catalog"), "{app_yaml}");
    assert!(app_yaml.contains("core: workspace"), "{app_yaml}");

    // Reject range syntax before touching manifests (exit code 2).
    let before_app = fs::read_to_string(ws.path().join("modules/app/scpm.yaml")).unwrap();
    scpm_cmd(ws.path(), cache.path()).args(["add", "-F", "app", "org.fix:lib:^1.0.0"]).assert().code(2);
    assert_eq!(fs::read_to_string(ws.path().join("modules/app/scpm.yaml")).unwrap(), before_app);

    // Failed install rolls back both manifest and lockfile cleanly.
    let before_lock = fs::read_to_string(ws.path().join("scpm-lock.yaml")).unwrap();
    scpm_cmd(ws.path(), cache.path()).args(["add", "-F", "app", "org.fix:does-not-exist:9.9.9"]).assert().code(1);
    assert_eq!(fs::read_to_string(ws.path().join("modules/app/scpm.yaml")).unwrap(), before_app);
    assert_eq!(fs::read_to_string(ws.path().join("scpm-lock.yaml")).unwrap(), before_lock);

    // Remove test dep (prunes empty block) and catalog dep with --prune-catalog.
    json_out(
        &scpm_cmd(ws.path(), cache.path())
            .args(["--json", "remove", "-F", "app", "--test", "org.fix:testlib"])
            .output()
            .unwrap(),
    );
    json_out(
        &scpm_cmd(ws.path(), cache.path())
            .args(["--json", "remove", "-F", "app", "--prune-catalog", "org.fix:catlib"])
            .output()
            .unwrap(),
    );
    let app_after = fs::read_to_string(ws.path().join("modules/app/scpm.yaml")).unwrap();
    assert!(!app_after.contains("testDependencies:"), "{app_after}");
    assert!(!app_after.contains("org.fix:catlib"), "{app_after}");
    assert!(app_after.contains("# keep this comment"), "{app_after}");
    let ws_after = fs::read_to_string(ws.path().join("scpm-workspace.yaml")).unwrap();
    assert!(!ws_after.contains("org.fix:catlib"), "{ws_after}");
    assert!(ws_after.contains("org.fix:keep: 1.0.0"), "{ws_after}");
}

#[test]
fn failed_testkit_install_restores_staged_files_and_manifests() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = ws.path();
    let server = Server::maven(HashMap::new(), None);
    let original = format!("modules: [core]\nrepositories: [{{id: local, url: '{}'}}]\n", server.url("/maven"));
    let core = "scala: none\ntestDependencies:\n  org.fix:missing: 1.0.0\n";
    let helper = root.join("core/src/test/java/Helper.java");
    fs::create_dir_all(helper.parent().unwrap()).unwrap();
    fs::write(root.join("scpm-workspace.yaml"), &original).unwrap();
    fs::write(root.join("core/scpm.yaml"), core).unwrap();
    fs::write(&helper, "class Helper {}\n").unwrap();
    let out = scpm_cmd(root, cache.path()).args(["--json", "convert", "testkit", "core", "--all"]).output().unwrap();
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(1), "{doc}");
    assert!(doc["error"]["message"].as_str().unwrap().contains("missing"), "{doc}");
    assert_eq!(fs::read_to_string(root.join("scpm-workspace.yaml")).unwrap(), original);
    assert_eq!(fs::read_to_string(root.join("core/scpm.yaml")).unwrap(), core);
    assert_eq!(fs::read_to_string(helper).unwrap(), "class Helper {}\n");
    assert!(!root.join("core-testkit").exists());
    assert!(!root.join("scpm-lock.yaml").exists());
}

#[test]
fn pinned_update_preview_matches_across_api_cli_and_mcp() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let path = ws.path().join("scpm.yaml");
    let original = "name: app\nscala: none\ndependencies:\n  org.fix:lib: '1.0'\n";
    fs::write(&path, original).unwrap();
    let pin = "org.fix:lib@2.0";
    let request = scpm_api::deps::UpdateOptions { dependencies: vec![pin.into()], dry_run: true, ..Default::default() };
    let api = serde_json::to_value(scpm_api::deps::update(ws.path(), &request).unwrap()).unwrap();
    assert_eq!(api["changes"][0]["to"], "2.0");
    assert_eq!(run(ws.path(), cache.path(), &["update", pin, "--dry-run"]), api);
    let mut mcp = Mcp::spawn(scpm_process(ws.path(), cache.path()));
    let response = call(&mut mcp, 1, "update", serde_json::json!({"dependencies":[pin],"dryRun":true}));
    assert_eq!(response["structuredContent"], api, "{response}");
    assert!(mcp.finish().success());
    assert_eq!(fs::read_to_string(path).unwrap(), original);
    assert!(!ws.path().join("scpm-lock.yaml").exists());
}

#[test]
fn single_module_add_outdated_update_remove() {
    let mut r = Repo::default();
    r.module("org.fix:solo:1.0.0", &[], Some("early-semver"))
        .module("org.fix:solo:1.2.0", &[], Some("early-semver"))
        .module("org.fix:solo:2.0.0", &[], Some("early-semver"));
    let server = Server::maven(r.files, None);

    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("scpm.yaml"),
        format!("name: soloapp\nscala: none\nrepositories:\n  - id: local\n    url: {}\n", server.url("/maven")),
    )
    .unwrap();

    json_out(&scpm_cmd(ws.path(), cache.path()).args(["--json", "add", "org.fix:solo:1.0.0"]).output().unwrap());
    let outdated = json_out(&scpm_cmd(ws.path(), cache.path()).args(["--json", "outdated"]).output().unwrap());
    assert_eq!(outdated["outdated"][0]["compatible"], "1.2.0", "{outdated}");
    assert_eq!(outdated["outdated"][0]["latest"], "2.0.0", "{outdated}");

    let updated = json_out(&scpm_cmd(ws.path(), cache.path()).args(["--json", "update"]).output().unwrap());
    assert_eq!(updated["changes"][0]["to"], "1.2.0", "{updated}");
    let manifest = fs::read_to_string(ws.path().join("scpm.yaml")).unwrap();
    assert!(manifest.contains("org.fix:solo: 1.2.0"), "{manifest}");

    json_out(&scpm_cmd(ws.path(), cache.path()).args(["--json", "remove", "org.fix:solo"]).output().unwrap());
    let manifest = fs::read_to_string(ws.path().join("scpm.yaml")).unwrap();
    assert!(!manifest.contains("org.fix:solo"), "{manifest}");
}

#[test]
fn outdated_and_update_respect_version_scheme_pre_and_refresh() {
    let repo = Arc::new(RwLock::new(Repo::default()));
    {
        let mut r = repo.write().unwrap();
        r.module("org.fix:lib:1.1.0", &[], Some("early-semver"))
            .module("org.fix:lib:1.2.0", &[], Some("early-semver"))
            .module("org.fix:lib:2.0.0-M1", &[], Some("early-semver"))
            .module("org.fix:lib:2.0.0", &[], Some("early-semver"))
            .module("org.fix:zero:0.1.0", &[], Some("early-semver"))
            .module("org.fix:zero:0.1.5", &[], Some("early-semver"))
            .module("org.fix:zero:0.2.0", &[], Some("early-semver"))
            .module("org.fix:strictlib:1.0.0", &[], Some("strict"))
            .module("org.fix:strictlib:1.0.1", &[], Some("strict"));
    }
    let server = live_server(repo.clone());

    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::create_dir_all(ws.path().join("modules/app")).unwrap();
    fs::write(
        ws.path().join("scpm-workspace.yaml"),
        format!("repositories:\n  - id: local\n    url: {}\nmodules: [modules/app]\n", server.url("/maven")),
    )
    .unwrap();
    fs::write(
        ws.path().join("modules/app/scpm.yaml"),
        "scala: none\ndependencies:\n  # detailed entry\n  org.fix:lib:\n    version: 1.1.0\n    exclude:\n      - org.unused:junk\n  org.fix:zero: 0.1.0\n  org.fix:strictlib: 1.0.0\n",
    )
    .unwrap();
    json_out(&scpm_cmd(ws.path(), cache.path()).args(["--json", "install"]).output().unwrap());

    // Add 1.2.1 AFTER initial install so refresh: true must bypass cached maven-metadata.xml.
    repo.write().unwrap().module("org.fix:lib:1.2.1", &[], Some("early-semver"));

    let out = json_out(&scpm_cmd(ws.path(), cache.path()).args(["--json", "outdated"]).output().unwrap());
    let entries = out["outdated"].as_array().unwrap();
    let find =
        |coord: &str| entries.iter().find(|e| e["coord"] == coord).unwrap_or_else(|| panic!("missing {coord}: {out}"));

    assert_eq!(find("org.fix:lib")["compatible"], "1.2.1", "{out}");
    assert_eq!(find("org.fix:lib")["latest"], "2.0.0", "{out}");
    assert_eq!(find("org.fix:zero")["compatible"], "0.1.5", "{out}");
    assert_eq!(find("org.fix:zero")["latest"], "0.2.0", "{out}");
    // strict allows no automatic compatible bump even for patch 1.0.1.
    assert!(find("org.fix:strictlib").get("compatible").is_none(), "{out}");
    assert_eq!(find("org.fix:strictlib")["latest"], "1.0.1", "{out}");

    // Compatible update bumps lib -> 1.2.1, zero -> 0.1.5, skips strictlib, preserves exclude + comment.
    let upd = json_out(&scpm_cmd(ws.path(), cache.path()).args(["--json", "update"]).output().unwrap());
    assert_eq!(upd["changes"].as_array().unwrap().len(), 2, "{upd}");
    let app_yaml = fs::read_to_string(ws.path().join("modules/app/scpm.yaml")).unwrap();
    assert!(app_yaml.contains("# detailed entry"), "{app_yaml}");
    assert!(app_yaml.contains("version: 1.2.1"), "{app_yaml}");
    assert!(app_yaml.contains("org.unused:junk"), "{app_yaml}");
    assert!(app_yaml.contains("org.fix:zero: 0.1.5"), "{app_yaml}");
    assert!(app_yaml.contains("org.fix:strictlib: 1.0.0"), "{app_yaml}");

    // Latest update on lib bumps to 2.0.0 (and --pre with 2.1.0-M1 would include prerelease).
    repo.write().unwrap().module("org.fix:lib:2.1.0-M1", &[], Some("early-semver"));
    let pre_out = json_out(
        &scpm_cmd(ws.path(), cache.path()).args(["--json", "outdated", "--pre", "org.fix:lib"]).output().unwrap(),
    );
    assert_eq!(find("org.fix:lib")["latest"], "2.0.0"); // sanity on previous var
    assert_eq!(pre_out["outdated"][0]["latest"], "2.1.0-M1", "{pre_out}");

    let latest_upd = json_out(
        &scpm_cmd(ws.path(), cache.path()).args(["--json", "update", "--latest", "org.fix:lib"]).output().unwrap(),
    );
    assert_eq!(latest_upd["changes"][0]["to"], "2.0.0", "{latest_upd}");
}

#[test]
fn dedupe_aligns_compatible_versions_and_blocks_incompatible_without_force() {
    let mut r = Repo::default();
    r.module("org.fix:shared:1.0.0", &[], Some("early-semver"))
        .module("org.fix:shared:1.2.0", &[], Some("early-semver"))
        .module("org.fix:breaking:1.0.0", &[], Some("early-semver"))
        .module("org.fix:breaking:2.0.0", &[], Some("early-semver"));
    let server = Server::maven(r.files, None);

    // Compatible mismatch: 1.0.0 vs 1.2.0
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::create_dir_all(ws.path().join("modules/a")).unwrap();
    fs::create_dir_all(ws.path().join("modules/b")).unwrap();
    fs::write(
        ws.path().join("scpm-workspace.yaml"),
        format!("repositories:\n  - id: local\n    url: {}\nmodules: [modules/a, modules/b]\n", server.url("/maven")),
    )
    .unwrap();
    fs::write(ws.path().join("modules/a/scpm.yaml"), "scala: none\ndependencies:\n  org.fix:shared: 1.0.0\n").unwrap();
    fs::write(ws.path().join("modules/b/scpm.yaml"), "scala: none\ndependencies:\n  org.fix:shared: 1.2.0\n").unwrap();

    // --check fails when duplicates exist.
    scpm_cmd(ws.path(), cache.path()).args(["dedupe", "--check"]).assert().code(1);

    let deduped = json_out(&scpm_cmd(ws.path(), cache.path()).args(["--json", "dedupe"]).output().unwrap());
    assert_eq!(deduped["ok"], true, "{deduped}");
    assert_eq!(deduped["changes"][0]["to"], "1.2.0", "{deduped}");
    assert!(fs::read_to_string(ws.path().join("modules/a/scpm.yaml")).unwrap().contains("org.fix:shared: 1.2.0"));
    scpm_cmd(ws.path(), cache.path()).args(["dedupe", "--check"]).assert().success();

    // Incompatible mismatch: 1.0.0 vs 2.0.0 requires --force.
    let ws2 = tempfile::tempdir().unwrap();
    fs::create_dir_all(ws2.path().join("modules/a")).unwrap();
    fs::create_dir_all(ws2.path().join("modules/b")).unwrap();
    fs::write(
        ws2.path().join("scpm-workspace.yaml"),
        format!("repositories:\n  - id: local\n    url: {}\nmodules: [modules/a, modules/b]\n", server.url("/maven")),
    )
    .unwrap();
    fs::write(ws2.path().join("modules/a/scpm.yaml"), "scala: none\ndependencies:\n  org.fix:breaking: 1.0.0\n")
        .unwrap();
    fs::write(ws2.path().join("modules/b/scpm.yaml"), "scala: none\ndependencies:\n  org.fix:breaking: 2.0.0\n")
        .unwrap();

    let blocked = scpm_cmd(ws2.path(), cache.path()).args(["--json", "dedupe"]).output().unwrap();
    assert!(!blocked.status.success());
    assert!(fs::read_to_string(ws2.path().join("modules/a/scpm.yaml")).unwrap().contains("1.0.0"));

    let forced = json_out(&scpm_cmd(ws2.path(), cache.path()).args(["--json", "dedupe", "--force"]).output().unwrap());
    assert_eq!(forced["ok"], true, "{forced}");
    assert!(fs::read_to_string(ws2.path().join("modules/a/scpm.yaml")).unwrap().contains("org.fix:breaking: 2.0.0"));
}

#[test]
fn scoped_versions_reconcile_per_classpath() {
    let mut repo = Repo::default();
    for v in ["1.9.0", "1.10.0", "1.11.0"] {
        repo.module(&format!("org.fix:lib:{v}"), &[], Some("early-semver"));
    }
    let server = Server::maven(repo.files, None);
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("scpm.yaml"),
        format!(
            "name: app\nscala: none\nrepositories:\n  - id: local\n    url: {}\n\
             dependencies:\n  org.fix:lib: 1.9.0\nruntimeDependencies:\n  org.fix:lib: 1.10.0\n\
             testDependencies:\n  org.fix:lib: 1.11.0\n",
            server.url("/maven")
        ),
    )
    .unwrap();

    scpm_cmd(ws.path(), cache.path()).arg("install").assert().success();
    let lock: Value = serde_yaml_ng::from_str(&fs::read_to_string(ws.path().join("scpm-lock.yaml")).unwrap()).unwrap();
    let app = &lock["variants"]["app@jvm"];
    assert_eq!(app["compileClasspath"], serde_json::json!(["org.fix:lib:1.9.0"]));
    assert_eq!(app["runtimeClasspath"], serde_json::json!(["org.fix:lib:1.10.0"]));
    assert_eq!(app["testCompileClasspath"], serde_json::json!(["org.fix:lib:1.11.0"]));
    assert_eq!(app["testRuntimeClasspath"], serde_json::json!(["org.fix:lib:1.11.0"]));

    let why = json_out(&scpm_cmd(ws.path(), cache.path()).args(["--json", "why", "org.fix:lib"]).output().unwrap());
    let evictions = why["paths"][0]["evictions"].as_array().unwrap();
    assert_eq!(evictions.len(), 2);
    assert_eq!(evictions[0]["requested"], "1.9.0");
    assert_eq!(evictions[1]["requested"], "1.10.0");
    assert!(evictions.iter().all(|e| e["resolved"] == "1.11.0"));
}

#[test]
fn policy_version_conflicts_error_warn_off_and_overrides() {
    let mut r = Repo::default();
    r.module("org.fix:leaf:1.0.0", &[], Some("early-semver"))
        .module("org.fix:leaf:2.0.0", &[], Some("early-semver"))
        .module("org.fix:mid:1.0.0", &["org.fix:leaf:1.0.0"], None);
    let server = Server::maven(r.files, None);

    let setup = |policy_yaml: &str, overrides_yaml: &str| {
        let ws = tempfile::tempdir().unwrap();
        fs::create_dir_all(ws.path().join("modules/a")).unwrap();
        fs::write(
            ws.path().join("scpm-workspace.yaml"),
            format!(
                "repositories:\n  - id: local\n    url: {}\n{policy_yaml}{overrides_yaml}modules: [modules/a]\n",
                server.url("/maven")
            ),
        )
        .unwrap();
        fs::write(
            ws.path().join("modules/a/scpm.yaml"),
            "scala: none\ndependencies:\n  org.fix:mid: 1.0.0\n  org.fix:leaf: 2.0.0\n",
        )
        .unwrap();
        ws
    };

    let cache = tempfile::tempdir().unwrap();

    // Default (`error`): rejects incompatible eviction 1.0.0 -> 2.0.0.
    let ws_err = setup("", "");
    let fail = scpm_cmd(ws_err.path(), cache.path()).arg("install").assert().code(1);
    let stderr = String::from_utf8_lossy(&fail.get_output().stderr);
    assert!(stderr.contains("versionScheme conflicts") && stderr.contains("org.fix:leaf"), "{stderr}");
    assert!(!ws_err.path().join("scpm-lock.yaml").exists());

    // `warn`: installs and emits conflict warning.
    let ws_warn = setup("policy:\n  versionConflicts: warn\n", "");
    let warn_json = json_out(&scpm_cmd(ws_warn.path(), cache.path()).args(["--json", "install"]).output().unwrap());
    let warnings = warn_json["warnings"].to_string();
    assert!(warnings.contains("org.fix:leaf") && warnings.contains("early-semver"), "{warn_json}");

    // `off`: installs with no conflict warning.
    let ws_off = setup("policy:\n  versionConflicts: off\n", "");
    let off_json = json_out(&scpm_cmd(ws_off.path(), cache.path()).args(["--json", "install"]).output().unwrap());
    assert!(off_json["warnings"].as_array().is_none_or(|w| w.is_empty()), "{off_json}");

    // Forced override clears the conflict even under `error`.
    let ws_override = setup("", "overrides:\n  org.fix:leaf: 2.0.0\n");
    json_out(&scpm_cmd(ws_override.path(), cache.path()).args(["--json", "install"]).output().unwrap());
}

#[test]
fn mcp_write_tools_and_outdated() {
    let mut r = Repo::default();
    r.module("org.fix:lib:1.0.0", &[], Some("early-semver"))
        .module("org.fix:lib:1.2.0", &[], Some("early-semver"))
        .module("org.fix:lib:2.0.0", &[], Some("early-semver"));
    let server = Server::maven(r.files, None);

    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::write(
        ws.path().join("scpm.yaml"),
        format!("name: mcpapp\nscala: none\nrepositories:\n  - id: local\n    url: {}\n", server.url("/maven")),
    )
    .unwrap();

    let mut mcp = Mcp::spawn(scpm_process(ws.path(), cache.path()));

    mcp.send(serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": {"name": "test", "version": "1.0"}}}));
    assert_eq!(mcp.read_until(1)["result"]["serverInfo"]["name"], "scpm");

    let call = |id: u64, name: &str, arguments: Value| serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": arguments}});

    mcp.send(call(2, "add_dependency", serde_json::json!({"dependencies": ["org.fix:lib:1.0.0"]})));
    let add_res = mcp.read_until(2);
    assert_eq!(add_res["result"]["structuredContent"]["ok"], true, "{add_res}");

    mcp.send(call(3, "outdated", serde_json::json!({})));
    let out_res = mcp.read_until(3);
    assert_eq!(out_res["result"]["structuredContent"]["outdated"][0]["compatible"], "1.2.0", "{out_res}");

    mcp.send(call(4, "update", serde_json::json!({})));
    let upd_res = mcp.read_until(4);
    assert_eq!(upd_res["result"]["structuredContent"]["changes"][0]["to"], "1.2.0", "{upd_res}");
    assert!(fs::read_to_string(ws.path().join("scpm.yaml")).unwrap().contains("org.fix:lib: 1.2.0"));

    mcp.send(call(5, "remove_dependency", serde_json::json!({"dependencies": ["org.fix:lib"]})));
    let rem_res = mcp.read_until(5);
    assert_eq!(rem_res["result"]["structuredContent"]["ok"], true, "{rem_res}");
    assert!(!fs::read_to_string(ws.path().join("scpm.yaml")).unwrap().contains("org.fix:lib"));

    assert!(mcp.finish().success());
}

#[test]
fn renovate_preset_and_lock_fixup_action_parse() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let renovate: Value =
        serde_json::from_str(&fs::read_to_string(root.join("renovate/default.json")).unwrap()).unwrap();
    let managers = renovate["customManagers"].as_array().unwrap();
    assert!(!managers.is_empty(), "{renovate}");
    assert_eq!(managers[0]["customType"], "jsonata");
    let extract = managers[0]["matchStrings"][0].as_str().unwrap();
    assert!(extract.contains("$each(bundles,") && extract.contains("$extract($members,"));
    for marker in ["bom", "catalog"] {
        assert!(extract.contains(&format!(r#"$verStr != "{marker}""#)), "Renovate must skip {marker}");
    }

    let action: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(&fs::read_to_string(root.join(".github/actions/lock-fixup/action.yml")).unwrap())
            .unwrap();
    assert!(action.get("runs").is_some(), "{action:?}");
}

#[test]
fn policy_version_conflicts_change_invalidates_existing_lock() {
    let mut r = Repo::default();
    r.module("org.fix:leaf:1.0.0", &[], Some("early-semver"))
        .module("org.fix:leaf:2.0.0", &[], Some("early-semver"))
        .module("org.fix:mid:1.0.0", &["org.fix:leaf:1.0.0"], None);
    let server = Server::maven(r.files, None);

    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::create_dir_all(ws.path().join("modules/a")).unwrap();
    let ws_file = ws.path().join("scpm-workspace.yaml");
    fs::write(
        &ws_file,
        format!(
            "repositories:\n  - id: local\n    url: {}\npolicy:\n  versionConflicts: off\nmodules: [modules/a]\n",
            server.url("/maven")
        ),
    )
    .unwrap();
    fs::write(
        ws.path().join("modules/a/scpm.yaml"),
        "scala: none\ndependencies:\n  org.fix:mid: 1.0.0\n  org.fix:leaf: 2.0.0\n",
    )
    .unwrap();

    json_out(&scpm_cmd(ws.path(), cache.path()).args(["--json", "install"]).output().unwrap());

    // Switching only `policy.versionConflicts` from `off` -> `error` must invalidate `inputsHash`.
    let updated_ws = fs::read_to_string(&ws_file).unwrap().replace("versionConflicts: off", "versionConflicts: error");
    fs::write(&ws_file, updated_ws).unwrap();
    let fail = scpm_cmd(ws.path(), cache.path()).arg("install").assert().code(1);
    let stderr = String::from_utf8_lossy(&fail.get_output().stderr);
    assert!(stderr.contains("versionScheme conflicts") && stderr.contains("org.fix:leaf"), "{stderr}");
}

#[test]
fn prune_keeps_catalog_references_in_another_modules_tagged_numeric_variant() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = ws.path();
    let settings = root.join("scpm-workspace.yaml");
    fs::write(&settings, "modules: [a, b]\ncatalog:\n  org.fix:unused: 1.0.0\n  org.fix:live: 2.0.0\n").unwrap();
    fs::create_dir(root.join("a")).unwrap();
    fs::create_dir(root.join("b")).unwrap();
    fs::write(root.join("a/scpm.yaml"), "scala: none\ndependencies:\n  org.fix:unused: catalog\n").unwrap();
    let other =
        "scala: 3.3.4\nrelease: !replace '17'\nvariants: !replace\n  3:\n    dependencies: { org.fix:live: catalog }\n";
    fs::write(root.join("b/scpm.yaml"), other).unwrap();

    let run = |args: &[&str]| json_out(&scpm_cmd(root, cache.path()).args(args).output().unwrap());
    let preview = run(&["remove", "-F", "a", "--prune-catalog", "org.fix:unused", "--dry-run", "--json"]);
    assert_eq!(preview["changes"].as_array().unwrap().len(), 2, "{preview}");
    let applied = run(&["remove", "-F", "a", "--prune-catalog", "org.fix:unused", "--no-install", "--json"]);
    assert_eq!(applied["changes"], preview["changes"]);
    assert_eq!(fs::read_to_string(&settings).unwrap(), "modules: [a, b]\ncatalog:\n  org.fix:live: 2.0.0\n");
    assert_eq!(fs::read_to_string(root.join("b/scpm.yaml")).unwrap(), other);
    let reloaded = run(&["config", "-F", "b", "--json"]);
    assert_eq!(reloaded[0]["dependencies"][0]["version"], "2.0.0");
}

#[test]
fn edit_numeric_variant_and_replacement_dependencies_then_reload() {
    for (manifest, selector) in [
        (
            "variants:\n  3: # selector\n    dependencies:\n      org.fix:one: 1.0.0 # version\n",
            &["--variant", "3"][..],
        ),
        ("dependencies: !replace # intentional\n  org.fix:one: 1.0.0 # version\n", &[][..]),
        ("dependencies: !replace { org.fix:one: 1.0.0 } # intentional\n", &[][..]),
    ] {
        let ws = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let path = ws.path().join("scpm.yaml");
        let preset = if selector.is_empty() {
            "presets:\n  lib:\n    dependencies:\n      org.fix:hidden: 3.0.0\nextends: [lib]\n"
        } else {
            ""
        };
        let src = format!("name: core\nscala: 3.3.4\n{preset}{manifest}# trailing comment\n");
        fs::write(&path, &src).unwrap();
        let edit = |cmd: &str, dep: &str, args: &[&str]| {
            json_out(
                &scpm_cmd(ws.path(), cache.path())
                    .args([cmd, dep, "--no-install", "--json"])
                    .args(args)
                    .output()
                    .unwrap(),
            )
        };
        let deps = || {
            let config = json_out(&scpm_cmd(ws.path(), cache.path()).args(["config", "--json"]).output().unwrap());
            config[0]["dependencies"].as_array().unwrap().clone()
        };
        let updated = edit("update", "org.fix:one:1.2.0", &[]);
        assert_eq!(updated["changes"][0]["to"], "1.2.0", "{updated}");
        assert_eq!(fs::read_to_string(&path).unwrap(), src.replace("1.0.0", "1.2.0"));
        assert_eq!(deps()[0]["version"], "1.2.0");
        edit("add", "org.fix:two:2.0.0", selector);
        assert_eq!(deps().len(), 2);
        edit("remove", "org.fix:one", selector);
        assert_eq!(deps()[0]["coord"], "org.fix:two");
        edit("remove", "org.fix:two", selector);
        assert!(deps().is_empty());
        let contents = fs::read_to_string(&path).unwrap();
        assert!(contents.ends_with("# trailing comment\n"), "{contents}");
        if selector.is_empty() {
            assert!(contents.contains("dependencies: !replace {} # intentional"), "{contents}");
        } else {
            assert!(!contents.contains("variants:"), "{contents}");
        }
    }
}

#[test]
fn workspace_boms_presets_variants_and_ambiguous_remove_handling() {
    let mut r = Repo::default();
    r.module("org.fix:bom:1.0.0", &[], Some("early-semver"))
        .module("org.fix:bom:1.2.0", &[], Some("early-semver"))
        .module("org.fix:catbom:1.0.0", &[], Some("early-semver"))
        .module("org.fix:plib:1.0.0", &[], Some("early-semver"))
        .module("org.fix:plib:1.2.0", &[], Some("early-semver"))
        .module("org.fix:temp:1.0.0", &[], Some("early-semver"));
    let server = Server::maven(r.files, None);

    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    fs::create_dir_all(ws.path().join("modules/a")).unwrap();
    fs::create_dir_all(ws.path().join("modules/b")).unwrap();
    let ws_file = ws.path().join("scpm-workspace.yaml");
    fs::write(
        &ws_file,
        format!(
            "repositories:\n  - id: local\n    url: {}\ncatalog:\n  org.fix:catbom: 1.0.0\n  org.fix:temp: 1.0.0\nboms:\n  org.fix:bom: 1.0.0\n  org.fix:catbom: catalog\npresets:\n  used:\n    dependencies:\n      org.fix:plib: 1.0.0\n  unused:\n    dependencies:\n      org.fix:plib: 1.0.0\nmodules: [modules/a, modules/b]\n",
            server.url("/maven")
        ),
    )
    .unwrap();
    fs::write(
        ws.path().join("modules/a/scpm.yaml"),
        "scala: none\nextends: [used]\ndependencies:\n  org.fix:temp: catalog\n",
    )
    .unwrap();
    fs::write(ws.path().join("modules/b/scpm.yaml"), "scala: none\n").unwrap();

    // A scoped bulk update skips even single-consumer workspace settings.
    let before = fs::read_to_string(&ws_file).unwrap();
    let scoped = json_out(&scpm_cmd(ws.path(), cache.path()).args(["--json", "update", "-F", "a"]).output().unwrap());
    assert_eq!(scoped["changes"], serde_json::json!([]), "{scoped}");
    for source in ["workspace.boms", "catalog", "presets.used"] {
        assert!(scoped["warnings"].to_string().contains(source), "{scoped}");
    }
    assert_eq!(fs::read_to_string(&ws_file).unwrap(), before);
    let upd = json_out(&scpm_cmd(ws.path(), cache.path()).args(["--json", "update"]).output().unwrap());
    assert_eq!(upd["ok"], true, "{upd}");
    let bom = upd["changes"].as_array().unwrap().iter().find(|c| c["coord"] == "org.fix:bom").unwrap();
    assert_eq!(bom["variants"], serde_json::json!(["a@jvm", "b@jvm"]));
    let ws_after = fs::read_to_string(&ws_file).unwrap();
    assert!(ws_after.contains("org.fix:bom: 1.2.0"), "{ws_after}");
    assert!(ws_after.contains("used:\n    dependencies:\n      org.fix:plib: 1.2.0"), "{ws_after}");
    assert!(ws_after.contains("unused:\n    dependencies:\n      org.fix:plib: 1.0.0"), "{ws_after}");

    // `remove --prune-catalog` keeps `org.fix:catbom` (used by workspace `boms:`), removes `org.fix:temp`.
    json_out(
        &scpm_cmd(ws.path(), cache.path())
            .args(["--json", "remove", "-F", "a", "--prune-catalog", "org.fix:temp"])
            .output()
            .unwrap(),
    );
    let ws_pruned = fs::read_to_string(&ws_file).unwrap();
    assert!(ws_pruned.contains("org.fix:catbom: 1.0.0"), "{ws_pruned}");
    assert!(!ws_pruned.contains("org.fix:temp"), "{ws_pruned}");

    // Variant filter isolation + differing variant pins in `--no-install` mode, and ambiguous `org:name` remove.
    let ws2 = tempfile::tempdir().unwrap();
    fs::create_dir_all(ws2.path().join("modules/multi")).unwrap();
    fs::write(
        ws2.path().join("scpm-workspace.yaml"),
        format!("repositories:\n  - id: local\n    url: {}\nmodules: [modules/multi]\n", server.url("/maven")),
    )
    .unwrap();
    fs::write(
        ws2.path().join("modules/multi/scpm.yaml"),
        "scala: [3.3.4, 2.13.16]\nvariants:\n  '3':\n    dependencies:\n      org.fix::dup: 1.0.0\n  '2.13':\n    dependencies:\n      org.fix::dup: 1.1.0\ndependencies:\n  org.fix::ambig: 1.0.0\n  org.fix:::ambig: 1.0.0\n",
    )
    .unwrap();
    let upd_v3 = json_out(
        &scpm_cmd(ws2.path(), cache.path())
            .args(["--json", "update", "-F", "multi@jvm-3", "--no-install", "org.fix::dup:1.2.0"])
            .output()
            .unwrap(),
    );
    assert_eq!(upd_v3["changes"][0]["to"], "1.2.0", "{upd_v3}");
    let multi_yaml = fs::read_to_string(ws2.path().join("modules/multi/scpm.yaml")).unwrap();
    assert!(multi_yaml.contains("'3':\n    dependencies:\n      org.fix::dup: 1.2.0"), "{multi_yaml}");
    assert!(multi_yaml.contains("'2.13':\n    dependencies:\n      org.fix::dup: 1.1.0"), "{multi_yaml}");

    // Updating both variants in the same file reports both distinct version-bump rows.
    let upd_both = json_out(
        &scpm_cmd(ws2.path(), cache.path())
            .args(["--json", "update", "-F", "multi", "--no-install", "org.fix::dup:1.3.0"])
            .output()
            .unwrap(),
    );
    assert_eq!(upd_both["changes"].as_array().unwrap().len(), 2, "{upd_both}");

    scpm_cmd(ws2.path(), cache.path())
        .args(["remove", "-F", "multi", "--no-install", "org.fix:ambig"])
        .assert()
        .code(2);
}
