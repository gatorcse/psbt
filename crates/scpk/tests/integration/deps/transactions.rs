//! Cross-process dependency transactions. The test holds install.lock until the
//! commands report contention, so the ordering does not depend on process startup.
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use serde_json::{Value, json};

use super::{Mcp, Reply, Repo, Server, json_out, scpk_cmd, scpk_process};

const TIMEOUT: Duration = Duration::from_secs(30);

fn hold_lock(root: &Path) -> fs::File {
    let dir = root.join(".scpk");
    fs::create_dir_all(&dir).unwrap();
    let file = fs::File::create(dir.join("install.lock")).unwrap();
    file.lock().unwrap();
    file
}

fn wait_for_contention(child: &mut Child) {
    let stderr = child.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            eprintln!("{line}");
            if line.contains("waiting for another scpk install") {
                let _ = tx.send(());
            }
        }
    });
    rx.recv_timeout(TIMEOUT).expect("writer never waited for the install lock");
}

fn queued_cli(root: &Path, cache: &Path, args: &[&str]) -> Child {
    let mut child = scpk_process(root, cache)
        .arg("--json")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_contention(&mut child);
    child
}

fn queued_mcp_add(root: &Path, cache: &Path, args: Value) -> Mcp {
    let mut cmd = scpk_process(root, cache);
    cmd.stderr(Stdio::piped());
    let mut mcp = Mcp::spawn(cmd);
    mcp.send(json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"add_dependency","arguments":args}}));
    wait_for_contention(&mut mcp.child);
    mcp
}

fn assert_queued_classpath_conflict(change: impl FnOnce(&Path)) {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let manifest = ws.path().join("scpk.yaml");
    fs::write(&manifest, "name: lib\nscala: none\n").unwrap();
    let guard = scpk_resolve::install::InstallGuard::acquire(ws.path(), None).unwrap();
    let cli = queued_cli(ws.path(), cache.path(), &["classpath", "lib", "-F", "lib"]);
    change(ws.path());
    drop(guard);
    let out = cli.wait_with_output().unwrap();
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(2), "{doc}");
    let message = crate::support::error_message(&doc, "config");
    assert!(message.contains("workspace changed while waiting"), "{doc}");
    assert!(!ws.path().join("scpk-lock.yaml").exists());
}

#[test]
fn selected_classpath_conflicts_if_workspace_changes_while_waiting() {
    // Same targets and dependencies, different compiler settings absent from the lock input hash.
    assert_queued_classpath_conflict(|root| {
        fs::write(root.join("scpk.yaml"), "name: lib\nscala: none\njavacOptions: [-g]\n").unwrap();
    });
}

#[test]
fn selected_classpath_conflicts_if_a_platform_source_directory_appears_while_waiting() {
    // A newly discovered source root changes the expanded variant without a manifest edit.
    assert_queued_classpath_conflict(|root| {
        fs::create_dir_all(root.join("src").join("main").join("scala-jvm")).unwrap();
    });
}

#[test]
fn conversions_wait_before_staging_files_even_without_install() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = ws.path();
    let helper = root.join("src/test/java/Helper.java");
    fs::create_dir_all(helper.parent().unwrap()).unwrap();
    fs::write(&helper, "class Helper {}\n").unwrap();
    fs::write(root.join("scpk.yaml"), "name: core\nscala: none\n").unwrap();

    let guard = hold_lock(root);
    let cli = queued_cli(root, cache.path(), &["convert", "workspace"]);
    assert!(helper.is_file());
    assert!(!root.join("scpk-workspace.yaml").exists());
    drop(guard);
    json_out(&cli.wait_with_output().unwrap());

    let helper = root.join("modules/core/src/test/java/Helper.java");
    let guard = hold_lock(root);
    let cli = queued_cli(root, cache.path(), &["convert", "testkit", "core", "--all", "--no-install"]);
    assert!(helper.is_file());
    assert!(!root.join("modules/core-testkit").exists());
    drop(guard);
    json_out(&cli.wait_with_output().unwrap());
    assert!(!helper.exists());
    assert!(root.join("modules/core-testkit/src/main/java/Helper.java").is_file());
}

#[test]
fn cli_and_mcp_cannot_overwrite_each_others_shared_catalog_edits() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = ws.path();
    let settings = root.join("scpk-workspace.yaml");
    let original = "modules: [a, b]\ncatalog:\n  org.fix:keep: 1.0.0\n";
    fs::write(&settings, original).unwrap();
    for module in ["a", "b"] {
        fs::create_dir(root.join(module)).unwrap();
        fs::write(root.join(module).join("scpk.yaml"), "scala: none\n").unwrap();
    }

    let lock = hold_lock(root);
    let cli = queued_cli(root, cache.path(), &["add", "-F", "a", "--no-install", "--catalog", "org.fix:one:1.0.0"]);
    let mut mcp = queued_mcp_add(
        root,
        cache.path(),
        json!({
            "dependencies":["org.fix:two:2.0.0"], "catalog":"default", "targets":["b"], "noInstall":true
        }),
    );
    assert_eq!(fs::read_to_string(&settings).unwrap(), original);
    drop(lock);

    let out = cli.wait_with_output().unwrap();
    let reply = mcp.read_until(1);
    assert!(mcp.finish().success());
    let cli_won = out.status.success();
    assert_eq!(reply["result"]["isError"] == true, cli_won, "{reply}");
    let conflict = if cli_won {
        json_out(&out);
        reply["result"].to_string()
    } else {
        assert_eq!(reply["result"]["structuredContent"]["ok"], true, "{reply}");
        let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
        doc["error"]["message"].as_str().unwrap().to_owned()
    };
    // The winner changed both its module and the catalog. Either can be detected first.
    assert!(conflict.contains("dependency edit conflict") && conflict.contains(".yaml"), "{conflict}");
    let catalog = fs::read_to_string(settings).unwrap();
    assert!(catalog.contains("org.fix:keep"));
    for (module, key, won) in [("a", "org.fix:one", cli_won), ("b", "org.fix:two", !cli_won)] {
        assert_eq!(catalog.contains(key), won);
        let manifest = fs::read_to_string(root.join(module).join("scpk.yaml")).unwrap();
        assert_eq!(manifest.contains(key), won);
    }
    assert!(!root.join("scpk-lock.yaml").exists());
}

#[test]
fn update_checks_shared_settings_even_when_only_a_module_would_be_written() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = ws.path();
    let settings = root.join("scpk-workspace.yaml");
    let original = "modules: [app]\npresets:\n  library:\n    scala: none\n";
    let module = "extends: [library]\ndependencies:\n  org.fix:lib: 1.0.0\n";
    fs::create_dir(root.join("app")).unwrap();
    let manifest = root.join("app/scpk.yaml");
    fs::write(&settings, original).unwrap();
    fs::write(&manifest, module).unwrap();
    let lock = hold_lock(root);
    let update = queued_cli(root, cache.path(), &["update", "org.fix:lib:2.0.0", "--no-install"]);
    let changed = format!("{original}boms:\n  org.fix:bom: 1.0.0\n");
    fs::write(&settings, &changed).unwrap();
    drop(lock);
    let out = update.wait_with_output().unwrap();
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!out.status.success() && doc.to_string().contains("scpk-workspace.yaml"), "{doc}");
    assert_eq!(fs::read_to_string(settings).unwrap(), changed);
    assert_eq!(fs::read_to_string(manifest).unwrap(), module);
}

#[test]
fn pruning_rechecks_unedited_and_newly_discovered_modules_before_any_write() {
    for new_module in [false, true] {
        let ws = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let root = ws.path();
        let original = "modules: ['modules/*']\ncatalog:\n  org.fix:lib: 1.0.0\n";
        let settings = root.join("scpk-workspace.yaml");
        fs::write(&settings, original).unwrap();
        let a = root.join("modules/a");
        let b = root.join("modules/b");
        let uses_lib = "scala: none\ndependencies:\n  org.fix:lib: catalog\n";
        fs::create_dir_all(&a).unwrap();
        fs::write(a.join("scpk.yaml"), uses_lib).unwrap();
        if !new_module {
            fs::create_dir(&b).unwrap();
            fs::write(b.join("scpk.yaml"), "scala: none\n").unwrap();
        }

        let lock = hold_lock(root);
        let cli =
            queued_cli(root, cache.path(), &["remove", "-F", "a", "--prune-catalog", "--no-install", "org.fix:lib"]);
        fs::create_dir_all(&b).unwrap();
        fs::write(b.join("scpk.yaml"), uses_lib).unwrap();
        drop(lock);
        let out = cli.wait_with_output().unwrap();
        let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(!out.status.success() && doc.to_string().contains("dependency edit conflict"), "{doc}");
        assert_eq!(fs::read_to_string(settings).unwrap(), original);
        for dir in [a, b] {
            assert_eq!(fs::read_to_string(dir.join("scpk.yaml")).unwrap(), uses_lib);
        }
    }
}

#[test]
fn mcp_cancel_while_queued_frees_the_server_before_unlock() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let manifest = ws.path().join("scpk.yaml");
    let original = "name: app\nscala: none\n";
    fs::write(&manifest, original).unwrap();
    let lock = hold_lock(ws.path());
    let mut mcp = queued_mcp_add(
        ws.path(),
        cache.path(),
        json!({
            "dependencies":["org.fix:one:1.0.0"], "noInstall":true
        }),
    );
    mcp.send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}));
    // A second write tool must acquire the server's build mutex, but dry run
    // must never need the install lock still held by the test.
    mcp.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
        "name":"add_dependency","arguments":{"dependencies":["org.fix:two:1.0.0"],"dryRun":true}
    }}));
    let reply = mcp.read_until(2);
    assert_eq!(reply["result"]["structuredContent"]["dryRun"], true, "{reply}");
    assert!(mcp.finish().success());
    drop(lock);
    assert_eq!(fs::read_to_string(manifest).unwrap(), original);
    assert!(!ws.path().join("scpk-lock.yaml").exists());
}

fn paused_repo(path: &'static str) -> (Server, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (ready, reached) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let mut repo = Repo::default();
    repo.module("org.fix:lib:1.0.0", &[], None);
    let server = Server::start(move |req, seen| {
        if req.path.ends_with(path) && seen == 0 {
            ready.send(()).unwrap();
            scpk_fs::lock(&wait).recv_timeout(TIMEOUT).unwrap();
        }
        match repo.files.get(&req.path) {
            Some(bytes) => Reply::Ok(bytes.clone()),
            None => Reply::Status(404, vec![]),
        }
    });
    (server, reached, resume)
}

#[test]
fn version_lookup_does_not_block_a_writer_or_allow_a_stale_plan() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let (server, reached, resume) = paused_repo("maven-metadata.xml");
    let manifest = ws.path().join("scpk.yaml");
    let original = format!("name: app\nscala: none\nrepositories:\n  - id: local\n    url: {}\n", server.url("/maven"));
    fs::write(&manifest, original).unwrap();
    let child = scpk_process(ws.path(), cache.path())
        .args(["add", "org.fix:lib", "--no-install", "--json"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    reached.recv_timeout(TIMEOUT).unwrap();
    scpk_cmd(ws.path(), cache.path())
        .args(["add", "org.fix:winner:1.0.0", "--no-install"])
        .timeout(TIMEOUT)
        .assert()
        .success();
    let winner = fs::read_to_string(&manifest).unwrap();
    assert!(winner.contains("org.fix:winner"));
    resume.send(()).unwrap();
    let out = child.wait_with_output().unwrap();
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!out.status.success() && doc.to_string().contains("dependency edit conflict"), "{doc}");
    assert_eq!(fs::read_to_string(manifest).unwrap(), winner);
}

#[test]
fn edits_keep_the_guard_through_restore_failure_but_standalone_installs_release_it() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let ws = tempfile::tempdir().unwrap();
    let root = ws.path();
    let lockfile = root.join("scpk-lock.yaml");
    let guard_path = root.join(".scpk/install.lock");
    let mut repo = Repo::default();
    repo.module("org.fix:lib:1.0.0", &[], None).module("org.fix:extra:1.0.0", &[], None);
    let fail_restore = Arc::new(AtomicBool::new(false));
    let fail = fail_restore.clone();
    let (probe, results) = mpsc::channel();
    let server = Server::start(move |req, _| {
        if req.path.ends_with("lib-1.0.0.jar") && fail.load(Ordering::SeqCst) {
            let file = fs::OpenOptions::new().read(true).write(true).open(&guard_path).unwrap();
            let held = match file.try_lock() {
                Ok(()) => false,
                Err(fs::TryLockError::WouldBlock) => true,
                Err(e) => panic!("cannot probe install lock: {e}"),
            };
            probe.send(held).unwrap();
            return Reply::Status(404, vec![]);
        }
        repo.files.get(&req.path).map_or_else(|| Reply::Status(404, vec![]), |bytes| Reply::Ok(bytes.clone()))
    });
    fs::write(
        root.join("scpk-workspace.yaml"),
        format!("modules: [a, b]\nrepositories:\n  - id: local\n    url: {}\n", server.url("/maven")),
    )
    .unwrap();
    fs::create_dir(root.join("a")).unwrap();
    fs::create_dir(root.join("b")).unwrap();
    fs::write(root.join("a/scpk.yaml"), "scala: none\ndependencies:\n  org.fix:lib: 1.0.0\n").unwrap();
    let b = root.join("b/scpk.yaml");
    fs::write(&b, "scala: none\n").unwrap();
    let seed = tempfile::tempdir().unwrap();
    scpk_cmd(root, seed.path()).arg("install").timeout(TIMEOUT).assert().success();
    let previous = fs::read(&lockfile).unwrap();

    // In a cold cache, unchanged module a needs its jar only during restore.
    // Editing b has already published a new lockfile when that download fails.
    fail_restore.store(true, Ordering::SeqCst);
    for (args, expected_held) in [(&["add", "-F", "b", "org.fix:extra:1.0.0"][..], true), (&["install"][..], false)] {
        let cache = tempfile::tempdir().unwrap();
        scpk_cmd(root, cache.path()).args(args).timeout(TIMEOUT).assert().code(1);
        let attempts = results.try_iter().collect::<Vec<_>>();
        assert!(!attempts.is_empty() && attempts.iter().all(|held| *held == expected_held), "{args:?}: {attempts:?}");
        assert_eq!(fs::read(&lockfile).unwrap(), previous);
        assert_eq!(fs::read_to_string(&b).unwrap(), "scala: none\n");
    }
}

#[test]
fn queued_install_sees_rollback_after_mcp_cancellation_and_next_edit_can_commit() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let (server, reached, resume) = paused_repo("lib-1.0.0.pom");
    let (mut mcp, original) = super::rollback_mcp_add(ws.path(), cache.path(), &server);
    reached.recv_timeout(TIMEOUT).unwrap();
    let cli = queued_cli(ws.path(), cache.path(), &["install"]);
    mcp.send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}));
    mcp.send(json!({"jsonrpc":"2.0","id":2,"method":"ping"}));
    mcp.read_until(2);
    resume.send(()).unwrap();
    assert!(mcp.finish().success());
    json_out(&cli.wait_with_output().unwrap());
    let manifest = ws.path().join("scpk.yaml");
    let lockfile = ws.path().join("scpk-lock.yaml");
    assert_eq!(fs::read_to_string(&manifest).unwrap(), original);
    assert!(!fs::read_to_string(&lockfile).unwrap().contains("org.fix:lib"));
    scpk_cmd(ws.path(), cache.path()).args(["add", "org.fix:lib:1.0.0"]).timeout(TIMEOUT).assert().success();
    assert!(fs::read_to_string(manifest).unwrap().contains("org.fix:lib"));
    assert!(fs::read_to_string(lockfile).unwrap().contains("org.fix:lib:1.0.0"));
    scpk_cmd(ws.path(), cache.path()).args(["install", "--frozen"]).timeout(TIMEOUT).assert().success();
}

#[test]
fn eject_rechecks_the_catalog_after_waiting_and_honors_mcp_cancellation() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = ws.path();
    let settings = root.join("scpk-workspace.yaml");
    fs::write(&settings, "modules: [app]\ncatalog: {g:a: 1.0.0}\n").unwrap();
    fs::create_dir(root.join("app")).unwrap();
    let manifest = root.join("app/scpk.yaml");
    let original = "scala: none\ndependencies: {g:a: catalog}\n";
    fs::write(&manifest, original).unwrap();
    let lock = hold_lock(root);
    let cli = queued_cli(root, cache.path(), &["eject", "g:a", "--no-install"]);
    let changed = "modules: [app]\ncatalog: {g:a: 2.0.0}\n";
    fs::write(&settings, changed).unwrap();
    drop(lock);
    let out = cli.wait_with_output().unwrap();
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(out.status.code(), Some(1), "{doc}");
    assert!(crate::support::error_message(&doc, "command").contains("changed while planning"), "{doc}");
    assert_eq!(fs::read_to_string(&manifest).unwrap(), original);

    let lock = hold_lock(root);
    let mut cmd = scpk_process(root, cache.path());
    cmd.stderr(Stdio::piped());
    let mut mcp = Mcp::spawn(cmd);
    mcp.send(json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"eject","arguments":{"dependencies":["g:a"],"noInstall":true}}}));
    wait_for_contention(&mut mcp.child);
    mcp.send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}));
    let reply = super::call(&mut mcp, 2, "eject", json!({"dependencies":["g:a"], "dryRun":true}));
    assert_eq!(reply["structuredContent"]["changes"][0]["to"], "2.0.0", "{reply}");
    assert!(mcp.finish().success());
    drop(lock);
    assert_eq!(fs::read_to_string(manifest).unwrap(), original);
    assert_eq!(fs::read_to_string(settings).unwrap(), changed);
}

#[test]
fn include_conflicts_on_stale_input_even_when_only_another_file_would_change() {
    let ws = tempfile::tempdir().unwrap();
    let cache = tempfile::tempdir().unwrap();
    let root = ws.path();
    let module = root.join("scpk.yaml");
    let input = root.join("policy.yaml");
    let original = "name: core\nscala: none\ninclude: {policy.yaml: [policy]}\n";
    fs::write(&module, original).unwrap();
    fs::write(&input, "policy: {}\n").unwrap();
    let guard = hold_lock(root);
    let child = queued_cli(root, cache.path(), &["add", "org.fix:lib:1.0.0", "--no-install"]);
    fs::write(&input, "policy: {} # changed\n").unwrap();
    drop(guard);
    let out = child.wait_with_output().unwrap();
    let message = String::from_utf8(out.stdout).unwrap();
    assert!(!out.status.success() && message.contains("edit conflict") && message.contains("policy.yaml"), "{message}");
    assert_eq!(fs::read_to_string(module).unwrap(), original);
    assert_eq!(fs::read_to_string(input).unwrap(), "policy: {} # changed\n");
}
