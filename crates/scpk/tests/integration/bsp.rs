//! `scpk bsp` end to end: a client speaking real `Content-Length`-framed JSON-RPC over the
//! server's stdio, against copies of the fixtures. Tests that resolve or compile need a
//! JDK and the worker jars (`sbt package` in worker/),
//! and are skipped with a message otherwise.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command as StdCommand, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::{compile::compiled_app, fixture_lock, shared_daemon, support, test_cache};

/// Which compile daemon a test's server uses.
#[derive(Clone, Copy)]
pub(super) enum Daemon {
    /// The warm daemon shared by the tests (see `shared_daemon`).
    Shared,
    /// None: the server starts its own cold worker.
    Off,
}

fn prerequisites() -> bool {
    let has_worker = scpk_jvm::worker::helper_jar(scpk_jvm::helpers::Helper::CompileWorker).is_ok()
        && scpk_jvm::worker::helper_jar(scpk_jvm::helpers::Helper::TestRunner).is_ok();
    let has_java = scpk_jvm::worker::java().is_ok();
    if !(has_worker && has_java) {
        support::skip("needs a JDK and the worker jars (run `sbt package` in worker/)");
        return false;
    }
    true
}

fn workspace(fixture: &str) -> tempfile::TempDir {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(fixture);
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&src, dir.path());
    dir
}

/// Copies `fixture` and seeds a cached `scpk-lock.yaml` so tests that don't exercise initial
/// locking skip starting a cold resolver JVM.
fn locked_workspace(fixture: &str) -> tempfile::TempDir {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(fixture);
    let dir = tempfile::tempdir().unwrap();
    copy_dir(&src, dir.path());
    let cache = test_cache::coursier_cache();
    fixture_lock::seed_lock(fixture, &src, dir.path(), &cache);
    dir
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

/// How long one response may take (a cold resolve or compile included).
const RESPONSE_LIMIT: Duration = Duration::from_secs(300);

fn read_frame(r: &mut impl BufRead) -> Option<Vec<u8>> {
    let mut length = None;
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).unwrap_or(0) == 0 {
            return None;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':').unwrap_or_else(|| panic!("not a header: {line:?}"));
        if name.eq_ignore_ascii_case("Content-Length") {
            length = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    let mut body = vec![0; length.expect("Content-Length")];
    r.read_exact(&mut body).ok()?;
    Some(body)
}

/// Launch a separate server process after a command restored a jar from a fallback repository.
pub(super) fn assert_cached_classpath(ws: &Path, cache: &Path, jar: &Path) {
    let mut c = Client::start_configured(&ws.canonicalize().unwrap(), Daemon::Off, "scpk-test", |cmd| {
        cmd.env("COURSIER_CACHE", cache)
            .env("SCPK_CONFIG", test_cache::empty_user_config())
            .env("SCPK_TEST_SKIP_BOOT", "1")
            .env_remove("COURSIER_CREDENTIALS");
    });
    let targets = json!({"targets": [c.target("lib@jvm")]});
    let expected = scpk_ide::ide::file_uri(jar);
    let javac = c.ok("buildTarget/javacOptions", targets.clone());
    assert_eq!(items(&javac)[0]["classpath"], json!([expected]));
    let modules = c.ok("buildTarget/dependencyModules", targets);
    assert_eq!(items(&modules)[0]["modules"][0]["data"]["artifacts"][0]["uri"], expected);
    c.shutdown();
}

/// A BSP client driving `scpk bsp` in a workspace.
pub(super) struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Value>,
    /// Notifications received so far (in order), drained by `take_notifications`.
    notifications: Vec<Value>,
    stderr: PathBuf,
    next_id: u64,
    root: PathBuf,
}

impl Client {
    /// Starts the server with the workspace as working directory (as BSP clients do) and
    /// initializes it.
    pub(super) fn start(ws: &Path, daemons: Daemon) -> Client {
        Client::start_as(ws, daemons, "scpk-test")
    }

    /// [`Client::start`] with the client's `displayName` (Metals gets a SemanticDB hint).
    fn start_as(ws: &Path, daemons: Daemon, name: &str) -> Client {
        Client::start_with_root(&ws.canonicalize().unwrap(), daemons, name)
    }

    /// Starts the server using `root` verbatim as `rootUri` (preserving symlinks).
    fn start_with_root(root: &Path, daemons: Daemon, name: &str) -> Client {
        Client::start_configured(root, daemons, name, |_| {})
    }

    fn start_configured(root: &Path, daemons: Daemon, name: &str, configure: impl FnOnce(&mut StdCommand)) -> Client {
        let root = root.to_path_buf();
        let stderr = root.canonicalize().unwrap_or_else(|_| root.clone()).join(".bsp-test-stderr.log");
        let mut cmd = StdCommand::new(assert_cmd::cargo::cargo_bin("scpk"));
        cmd.arg("bsp")
            .current_dir(&root)
            .env("COURSIER_CACHE", test_cache::coursier_cache())
            .env("SCPK_AOT_DIR", test_cache::aot_dir())
            .env_remove("CI")
            .env_remove("GITHUB_ACTIONS")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(fs::File::create(&stderr).unwrap());
        if let Ok(jar) = scpk_jvm::worker::helper_jar(scpk_jvm::helpers::Helper::CompileWorker) {
            cmd.env("SCPK_WORKER_JAR", jar);
        }
        match daemons {
            Daemon::Shared => cmd.envs(shared_daemon::env()),
            Daemon::Off => cmd.env("SCPK_NO_DAEMON", "1").env("SCPK_WORKER_HEAP", shared_daemon::HEAP),
        };
        configure(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let (tx, rx) = channel();
        // Every byte on stdout must be a framed JSON-RPC message.
        std::thread::spawn(move || {
            while let Some(body) = read_frame(&mut stdout) {
                let msg: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(msg["jsonrpc"], "2.0", "{msg}");
                if tx.send(msg).is_err() {
                    return;
                }
            }
        });
        let mut client = Client { child, stdin, rx, notifications: Vec::new(), stderr, next_id: 0, root };
        let root_uri = format!("file://{}/", client.root.display());
        let init = client.request(
            "build/initialize",
            json!({"displayName": name, "version": "1", "bspVersion": "2.1.0", "rootUri": root_uri,
                   "capabilities": {"languageIds": ["scala", "java"]}}),
        );
        assert_eq!(init["result"]["displayName"], "scpk", "{init}");
        client.notify("build/initialized", json!({}));
        client
    }

    fn send(&mut self, msg: &Value) {
        let body = msg.to_string();
        let stdin = self.stdin.as_mut().unwrap();
        write!(stdin, "Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        stdin.flush().unwrap();
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// Sends a request without waiting; returns its id.
    fn send_request(&mut self, method: &str, params: Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    /// Waits for the response to `id`, keeping notifications.
    fn response(&mut self, id: u64) -> Value {
        let started = Instant::now();
        loop {
            let left = RESPONSE_LIMIT.saturating_sub(started.elapsed());
            match self.rx.recv_timeout(left) {
                Ok(msg) if msg["id"] == id && msg.get("method").is_none() => return msg,
                Ok(msg) if msg.get("method").is_some() => self.notifications.push(msg),
                Ok(other) => panic!("unexpected message {other}"),
                Err(RecvTimeoutError::Timeout) => panic!("no response to {id}; stderr:\n{}", self.stderr_text()),
                Err(RecvTimeoutError::Disconnected) => panic!("server exited; stderr:\n{}", self.stderr_text()),
            }
        }
    }

    pub(super) fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params);
        self.response(id)
    }

    /// The result of a request that must succeed.
    pub(super) fn ok(&mut self, method: &str, params: Value) -> Value {
        let r = self.request(method, params);
        assert!(r.get("error").is_none(), "{method}: {r}\nstderr:\n{}", self.stderr_text());
        r["result"].clone()
    }

    /// Waits until a notification matching `pred` arrives (or was already received).
    fn wait_notification(&mut self, limit: Duration, pred: impl Fn(&Value) -> bool) -> Value {
        if let Some(n) = self.notifications.iter().find(|n| pred(n)) {
            return n.clone();
        }
        let started = Instant::now();
        loop {
            let left = limit.saturating_sub(started.elapsed());
            match self.rx.recv_timeout(left) {
                Ok(msg) => {
                    let hit = pred(&msg);
                    self.notifications.push(msg.clone());
                    if hit {
                        return msg;
                    }
                }
                Err(_) => panic!("notification never came; stderr:\n{}", self.stderr_text()),
            }
        }
    }

    fn take_notifications(&mut self) -> Vec<Value> {
        while let Ok(msg) = self.rx.try_recv() {
            self.notifications.push(msg);
        }
        std::mem::take(&mut self.notifications)
    }

    fn stderr_text(&self) -> String {
        fs::read_to_string(&self.stderr).unwrap_or_default()
    }

    fn target(&self, id: &str) -> Value {
        let dir = match id.split_once('@').map(|(m, _)| m) {
            Some("javadeps") => self.root.clone(),
            Some(m) => self.root.join("modules").join(m),
            None => unreachable!(),
        };
        json!({"uri": format!("{}?id={id}", scpk_ide::ide::file_uri(&dir) + "/")})
    }

    fn uri(&self, rel: &str) -> String {
        scpk_ide::ide::file_uri(&self.root.join(rel))
    }

    /// `build/shutdown` then `build/exit`; the server must exit 0.
    pub(super) fn shutdown(mut self) {
        assert_eq!(self.ok("build/shutdown", Value::Null), Value::Null);
        self.notify("build/exit", Value::Null);
        drop(self.stdin.take());
        let started = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "exit code {status:?}; stderr:\n{}", self.stderr_text());
                return;
            }
            assert!(started.elapsed() < Duration::from_secs(30), "the server did not exit");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn items(result: &Value) -> &Vec<Value> {
    result["items"].as_array().unwrap()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect()
}

#[test]
fn lifecycle_framing_and_setup_without_resolution() {
    // No `cs` needed: nothing here loads the workspace.
    let ws = workspace("app");
    let mut c = Client::start(ws.path(), Daemon::Shared);
    let init = c.ok(
        "build/initialize",
        json!({"displayName": "again", "version": "1", "bspVersion": "2.1.0", "rootUri": "file:///", "capabilities": {}}),
    );
    let caps = &init["capabilities"];
    for key in [
        "jvmRunEnvironmentProvider",
        "jvmTestEnvironmentProvider",
        "dependencySourcesProvider",
        "resourcesProvider",
        "outputPathsProvider",
        "canReload",
    ] {
        assert_eq!(caps[key], true, "{key}: {caps}");
    }
    assert_eq!(caps["debugProvider"]["languageIds"], json!(["scala", "java"]));
    let unknown = c.request("buildTarget/nope", json!({}));
    assert_eq!(unknown["error"]["code"], -32601);
    c.shutdown();

    // `scpk ide bsp` writes the connection file once, pointing at this binary.
    let bin = assert_cmd::cargo::cargo_bin("scpk");
    let setup = || StdCommand::new(&bin).args(["ide", "bsp"]).current_dir(ws.path()).output().unwrap();
    let out = setup();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("Wrote .bsp/scpk.json"));
    let conn: Value = serde_json::from_str(&fs::read_to_string(ws.path().join(".bsp/scpk.json")).unwrap()).unwrap();
    assert_eq!(conn["name"], "scpk");
    assert_eq!(conn["bspVersion"], "2.1.0");
    assert_eq!(conn["bspVersion"], init["bspVersion"]);
    assert_eq!(conn["version"], init["version"]);
    assert_eq!(conn["argv"][1], "bsp");
    let recorded = Path::new(conn["argv"][0].as_str().unwrap());
    assert_eq!(recorded, bin.as_path());
    assert_eq!(recorded.canonicalize().unwrap(), bin.canonicalize().unwrap());
    assert!(String::from_utf8_lossy(&setup().stdout).starts_with("Up to date"));
    fs::write(ws.path().join(".bsp/scpk.json"), "{}").unwrap();
    assert!(!setup().status.success(), "someone else's file is left alone");

    #[cfg(unix)]
    {
        // Invoking via a symlink (shim, Homebrew/mise, or `mbx` symlinked `target/`) preserves the
        // invoked symlink path rather than canonicalizing it.
        let shim_dir = tempfile::tempdir().unwrap();
        let shim = shim_dir.path().join("scpk-shim");
        std::os::unix::fs::symlink(&bin, &shim).unwrap();
        let out = StdCommand::new(&shim).args(["ide", "bsp", "--force"]).current_dir(ws.path()).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let conn: Value = serde_json::from_str(&fs::read_to_string(ws.path().join(".bsp/scpk.json")).unwrap()).unwrap();
        let recorded = Path::new(conn["argv"][0].as_str().unwrap());
        assert_eq!(recorded, shim.as_path());
        assert_eq!(recorded.canonicalize().unwrap(), bin.canonicalize().unwrap());
    }
}

#[test]
fn bsp_import_refreshes_metals_but_leaves_native_intellij_files_alone() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace("app");
    let settings = ws.path().join("scpk-workspace.yaml");
    fs::write(&settings, fs::read_to_string(&settings).unwrap() + "\nide: {idea: true, metals: true}\n").unwrap();
    let idea = ws.path().join(".idea");
    fs::create_dir(&idea).unwrap();
    let modules = idea.join("modules.xml");
    let original = "<project version=\"4\"><!-- native IntelliJ project --></project>\n";
    fs::write(&modules, original).unwrap();
    let assert_idea_unchanged = || {
        assert_eq!(fs::read_to_string(&modules).unwrap(), original);
        assert_eq!(fs::read_dir(&idea).unwrap().count(), 1);
    };

    let mut client = Client::start_as(ws.path(), Daemon::Off, "IntelliJ IDEA");
    client.ok("workspace/buildTargets", json!({}));
    assert!(ws.path().join(".metals/mbt.json").is_file());
    assert_idea_unchanged();

    let util = ws.path().join("modules/util/scpk.yaml");
    fs::write(&util, fs::read_to_string(&util).unwrap() + "\nscalacOptions: [-deprecation]\n").unwrap();
    client.ok("workspace/reload", json!({}));
    assert!(fs::read_to_string(ws.path().join(".metals/mbt.json")).unwrap().contains("-deprecation"));
    assert_idea_unchanged();
    client.shutdown();
}

#[test]
fn targets_options_and_environments() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace("app");
    let mut c = Client::start(ws.path(), Daemon::Shared);
    let targets = c.ok("workspace/buildTargets", json!({}))["targets"].as_array().unwrap().clone();
    let find = |name: &str| {
        targets.iter().find(|t| t["displayName"] == name).unwrap_or_else(|| panic!("{name}: {targets:#?}")).clone()
    };
    let names: Vec<&str> = targets.iter().map(|t| t["displayName"].as_str().unwrap()).collect();
    assert_eq!(names, ["app@jvm-3", "app@jvm-3:test", "javalib@jvm", "util@jvm-3", "util@jvm-2.13"], "{targets:#?}");

    let app = find("app@jvm-3");
    assert_eq!(app["id"], c.target("app@jvm-3"));
    assert_eq!(app["baseDirectory"], format!("{}/", c.uri("modules/app")));
    assert_eq!(app["tags"], json!(["application"]));
    assert_eq!(app["capabilities"], json!({"canCompile": true, "canTest": false, "canRun": true, "canDebug": true}));
    assert_eq!(app["dataKind"], "scala");
    assert_eq!(app["data"]["scalaVersion"], "3.9.0");
    assert_eq!(app["data"]["scalaBinaryVersion"], "3");
    assert!(strings(&app["data"]["jars"]).iter().any(|j| j.contains("scala3-compiler_3-3.9.0.jar")), "{app:#}");
    assert!(app["data"]["jvmBuildTarget"]["javaHome"].as_str().unwrap().starts_with("file:///"));
    let deps = app["dependencies"].as_array().unwrap();
    assert!(deps.contains(&c.target("util@jvm-3")) && deps.contains(&c.target("javalib@jvm")), "{deps:?}");

    let app_test = find("app@jvm-3:test");
    assert_eq!(app_test["tags"], json!(["test"]));
    assert_eq!(app_test["baseDirectory"], app["baseDirectory"], "IntelliJ merges them into one module");
    assert_eq!(app_test["dependencies"][0], c.target("app@jvm-3"));
    assert_eq!(app_test["capabilities"]["canTest"], true);

    let javalib = find("javalib@jvm");
    assert_eq!((javalib["dataKind"].as_str(), &javalib["languageIds"]), (Some("jvm"), &json!(["java"])));
    // Cross-built: the primary variant (the first Scala version) is the IDE's.
    assert_eq!(find("util@jvm-3")["tags"], json!(["library"]));
    assert_eq!(find("util@jvm-2.13")["tags"], json!(["library", "no-ide"]));
    assert_eq!(find("util@jvm-2.13")["data"]["scalaVersion"], "2.13.18");

    let (t_app, t_test, t_javalib, t_util) =
        (c.target("app@jvm-3"), c.target("app@jvm-3:test"), c.target("javalib@jvm"), c.target("util@jvm-3"));
    let sources = c.ok("buildTarget/sources", json!({"targets": [t_app, t_test]}));
    assert_eq!(
        items(&sources)[0]["sources"][0],
        json!({"uri": format!("{}/", c.uri("modules/app/src/main/scala")), "kind": 2, "generated": false})
    );
    assert_eq!(items(&sources)[1]["sources"][0]["uri"], format!("{}/", c.uri("modules/app/src/test/scala")));
    let util_sources = c.ok("buildTarget/sources", json!({"targets": [t_util]}));
    let util_dirs: Vec<&str> =
        items(&util_sources)[0]["sources"].as_array().unwrap().iter().map(|s| s["uri"].as_str().unwrap()).collect();
    assert!(util_dirs.iter().any(|u| u.ends_with("/src/main/scala-3/")), "{util_dirs:?}");
    assert!(!util_dirs.iter().any(|u| u.ends_with("/src/main/scala-2.13/")), "{util_dirs:?}");
    let resources = c.ok("buildTarget/resources", json!({"targets": [t_app]}));
    assert_eq!(items(&resources)[0]["resources"][0], format!("{}/", c.uri("modules/app/src/main/resources")));
    let inverse = c.ok(
        "buildTarget/inverseSources",
        json!({"textDocument": {"uri": c.uri("modules/app/src/main/scala/app/Main.scala")}}),
    );
    assert_eq!(inverse["targets"], json!([t_app]));
    let outputs = c.ok("buildTarget/outputPaths", json!({"targets": [t_app]}));
    assert_eq!(items(&outputs)[0]["outputPaths"][0]["uri"], format!("{}/", c.uri(".scpk/out/app@jvm-3")));

    // scalacOptions: what `scpk compile` uses; Java-only targets have none.
    let scalac = c.ok("buildTarget/scalacOptions", json!({"targets": [t_app, t_test, t_javalib]}));
    assert_eq!(items(&scalac).len(), 2, "{scalac:#}");
    let main = &items(&scalac)[0];
    assert_eq!(main["classDirectory"], format!("{}/", c.uri(".scpk/out/app@jvm-3/classes")));
    let cp = strings(&main["classpath"]);
    assert!(cp.contains(&format!("{}/", c.uri(".scpk/out/util@jvm-3/classes"))), "{cp:?}");
    assert!(cp.iter().any(|e| e.ends_with(".jar") && e.contains("cats-core_3")), "{cp:?}");
    assert!(!cp.iter().any(|e| e.contains("munit")), "test dependencies stay off the main classpath");
    let test = &items(&scalac)[1];
    assert_eq!(test["classDirectory"], format!("{}/", c.uri(".scpk/out/app@jvm-3/test-classes")));
    let test_cp = strings(&test["classpath"]);
    assert_eq!(test_cp[0], format!("{}/", c.uri(".scpk/out/app@jvm-3/classes")));
    assert!(test_cp.iter().any(|e| e.contains("munit_3")), "{test_cp:?}");
    let javac = c.ok("buildTarget/javacOptions", json!({"targets": [t_javalib]}));
    assert_eq!(items(&javac)[0]["classDirectory"], format!("{}/", c.uri(".scpk/out/javalib@jvm/classes")));

    let modules = c.ok("buildTarget/dependencyModules", json!({"targets": [t_util]}));
    let cats = items(&modules)[0]["modules"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["name"] == "org.typelevel:cats-core_3")
        .cloned();
    let cats = cats.unwrap_or_else(|| panic!("{modules:#}"));
    assert_eq!(cats["version"], "2.13.0");
    assert_eq!(cats["dataKind"], "maven");
    assert!(cats["data"]["artifacts"][0]["uri"].as_str().unwrap().ends_with("cats-core_3-2.13.0.jar"));
    // Sources jars may be unavailable (offline, rate-limited): only the shape is checked.
    let dep_sources = c.ok("buildTarget/dependencySources", json!({"targets": [t_util]}));
    assert!(items(&dep_sources)[0]["sources"].is_array(), "{dep_sources:#}");

    // Run and test environments: runtime classpaths, before anything is compiled.
    let run_env = c.ok("buildTarget/jvmRunEnvironment", json!({"targets": [t_app]}));
    let env = &items(&run_env)[0];
    let cp = strings(&env["classpath"]);
    assert_eq!(cp[0], format!("{}/", c.uri(".scpk/out/app@jvm-3/classes")));
    assert!(cp.contains(&format!("{}/", c.uri(".scpk/out/javalib@jvm/classes"))), "{cp:?}");
    assert_eq!(env["workingDirectory"], scpk_ide::ide::file_uri(&c.root));
    assert_eq!(env["mainClasses"][0]["className"], "app.Main");
    let test_env = c.ok("buildTarget/jvmTestEnvironment", json!({"targets": [t_test]}));
    let env = &items(&test_env)[0];
    let cp = strings(&env["classpath"]);
    assert_eq!(cp[0], format!("{}/", c.uri(".scpk/out/app@jvm-3/test-classes")));
    assert!(cp.iter().any(|e| e.contains("munit_3")), "{cp:?}");
    assert_eq!(env["workingDirectory"], c.uri("modules/app"), "tests run in the module directory");

    // Compile the tests: compile-task / compile-report notifications, then discovery.
    let compiled = c.ok("buildTarget/compile", json!({"targets": [t_test], "originId": "o1"}));
    assert_eq!(compiled, json!({"originId": "o1", "statusCode": 1}));
    let notes = c.take_notifications();
    let report = notes
        .iter()
        .find(|n| n["method"] == "build/taskFinish" && n["params"]["data"]["target"] == t_test)
        .unwrap_or_else(|| panic!("{notes:#?}"));
    assert_eq!(report["params"]["dataKind"], "compile-report");
    assert_eq!(report["params"]["data"]["errors"], 0);
    assert_eq!(report["params"]["originId"], "o1");
    assert!(notes.iter().any(|n| n["method"] == "build/taskStart" && n["params"]["dataKind"] == "compile-task"));
    assert!(notes.iter().all(|n| n["method"] != "build/taskStart" || n["params"]["eventTime"].is_u64()));
    let mains = c.ok("buildTarget/scalaMainClasses", json!({"targets": [t_app]}));
    assert_eq!(items(&mains)[0]["classes"][0]["class"], "app.Main", "{mains:#}");
    let tests = c.ok("buildTarget/scalaTestClasses", json!({"targets": [t_app, t_test]}));
    assert_eq!(tests["items"], json!([{"target": t_test, "framework": "munit", "classes": ["app.MainSuite"]}]));

    // A config change is noticed on the next request: buildTarget/didChange.
    let app_yaml = ws.path().join("modules/app/scpk.yaml");
    fs::write(&app_yaml, fs::read_to_string(&app_yaml).unwrap() + "scalacOptions: [-deprecation]\n").unwrap();
    let scalac = c.ok("buildTarget/scalacOptions", json!({"targets": [t_app]}));
    assert!(strings(&items(&scalac)[0]["options"]).contains(&"-deprecation".to_string()), "{scalac:#}");
    let changed = c.wait_notification(Duration::from_secs(5), |n| n["method"] == "buildTarget/didChange");
    let changes = changed["params"]["changes"].as_array().unwrap();
    assert!(changes.contains(&json!({"target": t_app, "kind": 2})), "{changes:?}");
    assert!(!changes.iter().any(|ch| ch["target"] == t_javalib), "{changes:?}");
    // An explicit reload with nothing changed sends no didChange (IntelliJ re-imports on it).
    c.take_notifications();
    assert_eq!(c.ok("workspace/reload", json!({})), Value::Null);
    assert!(!c.take_notifications().iter().any(|n| n["method"] == "buildTarget/didChange"));

    // A version-specific source directory created mid-session is picked up. First let the
    // config edits above age past the reload stamp's 1 s guard, and settle the model.
    std::thread::sleep(Duration::from_millis(1500));
    c.ok("workspace/buildTargets", json!({}));
    c.ok("workspace/buildTargets", json!({}));
    c.take_notifications();
    let scala3 = ws.path().join("modules/app/src/main/scala-3");
    fs::create_dir_all(&scala3).unwrap();
    let sources = c.ok("buildTarget/sources", json!({"targets": [t_app]}));
    let uris: Vec<String> = items(&sources)[0]["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["uri"].as_str().unwrap().to_string())
        .collect();
    assert!(uris.iter().any(|u| u.trim_end_matches('/').ends_with("src/main/scala-3")), "{uris:?}");
    fs::remove_dir_all(&scala3).unwrap();
    c.ok("workspace/reload", json!({}));
    c.take_notifications();

    // A workspace-level setting that only changes compiler options still notifies.
    let ws_yaml = ws.path().join("scpk-workspace.yaml");
    fs::write(&ws_yaml, fs::read_to_string(&ws_yaml).unwrap() + "ide:\n  semanticdb: true\n").unwrap();
    let scalac = c.ok("buildTarget/scalacOptions", json!({"targets": [t_app]}));
    assert!(strings(&items(&scalac)[0]["options"]).contains(&"-Xsemanticdb".to_string()), "{scalac:#}");
    let changed = c.wait_notification(Duration::from_secs(5), |n| n["method"] == "buildTarget/didChange");
    let changes = changed["params"]["changes"].as_array().unwrap();
    assert!(changes.contains(&json!({"target": t_app, "kind": 2})), "{changes:?}");
    fs::write(&ws_yaml, fs::read_to_string(&ws_yaml).unwrap().replace("ide:\n  semanticdb: true\n", "")).unwrap();
    c.ok("workspace/reload", json!({}));
    c.take_notifications();

    // Every target in one request: each task starts and finishes exactly once (two compile
    // passes run, mains after tests, and the second sees the first's targets up to date).
    c.take_notifications();
    let r = c.ok("buildTarget/compile", json!({"targets": [t_app, t_test, t_javalib, t_util]}));
    assert_eq!(r["statusCode"], 1);
    let notes = c.take_notifications();
    let ids = |method: &str| -> Vec<String> {
        let mut ids: Vec<String> = notes
            .iter()
            .filter(|n| n["method"] == method)
            .map(|n| n["params"]["taskId"]["id"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        ids
    };
    let (starts, finishes) = (ids("build/taskStart"), ids("build/taskFinish"));
    assert_eq!(starts, finishes, "{notes:#?}");
    let mut deduped = finishes.clone();
    deduped.dedup();
    assert_eq!(deduped, finishes, "a task finished twice: {notes:#?}");
    assert_eq!(finishes.len(), 4, "{notes:#?}");
    assert!(
        notes
            .iter()
            .filter(|n| matches!(n["method"].as_str(), Some("build/taskStart" | "build/taskFinish")))
            .all(|n| n["params"]["taskId"].get("parents").is_none()),
        "{notes:#?}"
    );
    assert!(!notes.iter().any(|n| n["method"] == "build/taskProgress"), "{notes:#?}");

    let cleaned = c.ok("buildTarget/cleanCache", json!({"targets": [t_test]}));
    assert_eq!(cleaned["cleaned"], true);
    assert!(!ws.path().join(".scpk/out/app@jvm-3/test-classes").exists());
    assert!(ws.path().join(".scpk/out/app@jvm-3/classes").exists());
    let unknown = c.request("buildTarget/compile", json!({"targets": [{"uri": "file:///nope?id=x"}]}));
    assert_eq!(unknown["error"]["code"], -32602);
    c.shutdown();
}

#[test]
fn clean_cache_reports_cancellation_and_continues_past_failed_targets() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace("app");
    let mut c = Client::start(ws.path(), Daemon::Off);
    c.ok("workspace/buildTargets", json!({}));
    let out = ws.path().join(".scpk/out");
    let good = out.join("javalib@jvm");
    fs::create_dir_all(&good).unwrap();
    let fp = good.join("fingerprint");
    fs::write(&fp, "keep until cleaned").unwrap();
    let java = c.target("javalib@jvm");
    let guard = scpk_build::compile::workspace_lock(ws.path()).unwrap();
    let id = c.send_request("buildTarget/cleanCache", json!({"targets": [java], "originId": "queued-clean"}));
    c.wait_notification(Duration::from_secs(30), |n| {
        n["method"] == "build/logMessage"
            && n["params"]["originId"] == "queued-clean"
            && n["params"]["message"].as_str().is_some_and(|s| s.contains("waiting for another scpk command"))
    });
    c.notify("$/cancelRequest", json!({"id": id}));
    assert_eq!(c.response(id)["error"]["code"], -32800);
    assert!(fp.exists());
    drop(guard);

    // A file instead of a variant directory makes removal fail even as root.
    fs::write(out.join("app@jvm-3"), "blocked").unwrap();
    let app = c.target("app@jvm-3");
    let partial = c.ok("buildTarget/cleanCache", json!({"targets": [app, java]}));
    assert_eq!(partial["cleaned"], false, "{partial}");
    assert!(partial["message"].as_str().unwrap().contains("app@jvm-3"), "{partial}");
    assert!(!fp.exists());
    c.shutdown();
}

#[test]
fn compile_publishes_and_clears_diagnostics_through_the_daemon() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace("app");
    let broken = ws.path().join("modules/util/src/main/scala-3/util/Broken.scala");
    fs::write(&broken, "package util\n\nval broken: Int = \"nope\"\n").unwrap();
    let mut c = Client::start(ws.path(), Daemon::Shared);
    let (t_app, t_util) = (c.target("app@jvm-3"), c.target("util@jvm-3"));
    let file = c.uri("modules/util/src/main/scala-3/util/Broken.scala");

    let r = c.ok("buildTarget/compile", json!({"targets": [t_app], "originId": "c1"}));
    assert_eq!(r["statusCode"], 2, "{r}");
    let notes = c.take_notifications();
    let published: Vec<&Value> = notes.iter().filter(|n| n["method"] == "build/publishDiagnostics").collect();
    assert_eq!(published.len(), 1, "{published:#?}");
    let p = &published[0]["params"];
    assert_eq!(p["textDocument"]["uri"], file);
    assert_eq!(p["buildTarget"], t_util);
    assert_eq!(p["reset"], true);
    assert_eq!(p["originId"], "c1");
    let d = &p["diagnostics"][0];
    assert_eq!(d["severity"], 1);
    assert_eq!(d["code"], "E007");
    assert_eq!(d["range"]["start"], json!({"line": 2, "character": 18}), "0-based");
    let util_report = notes
        .iter()
        .find(|n| n["params"]["dataKind"] == "compile-report" && n["params"]["data"]["target"] == t_util)
        .unwrap();
    assert_eq!(
        (util_report["params"]["status"].as_u64(), util_report["params"]["data"]["errors"].as_u64()),
        (Some(2), Some(1))
    );
    let app_report = notes
        .iter()
        .find(|n| n["params"]["dataKind"] == "compile-report" && n["params"]["data"]["target"] == t_app)
        .unwrap();
    assert_eq!(
        (app_report["params"]["status"].as_u64(), app_report["params"]["data"]["errors"].as_u64()),
        (Some(3), Some(0)),
        "app is skipped (cancelled, 0 errors) after util failed"
    );
    assert_eq!(
        notes.iter().filter(|n| n["method"] == "build/taskFinish" && n["params"]["status"] == 2).count(),
        1,
        "only util should finish with STATUS_ERROR: {notes:#?}"
    );
    assert!(!notes.iter().any(|n| n["method"] == "build/taskProgress"), "{notes:#?}");
    assert!(!c.stderr_text().contains("without the shared daemon"), "{}", c.stderr_text());

    // Fixed: the file's diagnostics are cleared with an empty reset.
    fs::write(&broken, "package util\n\nval broken: Int = 1\n").unwrap();
    let r = c.ok("buildTarget/compile", json!({"targets": [t_app], "originId": "c2"}));
    assert_eq!(r["statusCode"], 1, "{r}\n{}", c.stderr_text());
    let notes = c.take_notifications();
    let cleared: Vec<&Value> = notes.iter().filter(|n| n["method"] == "build/publishDiagnostics").collect();
    assert_eq!(cleared.len(), 1, "{cleared:#?}");
    assert_eq!(cleared[0]["params"]["textDocument"]["uri"], file);
    assert_eq!(cleared[0]["params"]["diagnostics"], json!([]));
    assert_eq!(cleared[0]["params"]["reset"], true);

    // Unchanged: up to date (noOp), nothing republished.
    let r = c.ok("buildTarget/compile", json!({"targets": [t_app]}));
    assert_eq!(r["statusCode"], 1);
    let notes = c.take_notifications();
    assert!(!notes.iter().any(|n| n["method"] == "build/publishDiagnostics"), "{notes:#?}");
    assert!(
        notes
            .iter()
            .filter(|n| n["params"]["dataKind"] == "compile-report")
            .all(|n| n["params"]["data"]["noOp"] == true)
    );

    // Compiling main + test while main has 1 error reports STATUS_ERROR on main only and
    // STATUS_CANCELLED on test (S2: no umbrella error or skipped-task error inflation).
    let t_test = c.target("app@jvm-3:test");
    let broken_app = ws.path().join("modules/app/src/main/scala/app/BrokenApp.scala");
    fs::write(&broken_app, "package app\n\nval bad: Int = \"nope\"\n").unwrap();
    let r = c.ok("buildTarget/compile", json!({"targets": [t_app, t_test], "originId": "c3"}));
    assert_eq!(r["statusCode"], 2, "{r}");
    let notes = c.take_notifications();
    let app_report = notes
        .iter()
        .find(|n| n["params"]["dataKind"] == "compile-report" && n["params"]["data"]["target"] == t_app)
        .unwrap();
    assert_eq!(
        (app_report["params"]["status"].as_u64(), app_report["params"]["data"]["errors"].as_u64()),
        (Some(2), Some(1)),
        "{app_report:#}"
    );
    let test_report = notes
        .iter()
        .find(|n| n["params"]["dataKind"] == "compile-report" && n["params"]["data"]["target"] == t_test)
        .unwrap();
    assert_eq!(
        (test_report["params"]["status"].as_u64(), test_report["params"]["data"]["errors"].as_u64()),
        (Some(3), Some(0)),
        "{test_report:#}"
    );
    assert_eq!(
        notes.iter().filter(|n| n["method"] == "build/taskFinish" && n["params"]["status"] == 2).count(),
        1,
        "only failing target finishes with STATUS_ERROR: {notes:#?}"
    );
    c.shutdown();
}

#[test]
fn runs_tests_and_cancels_them() {
    if !prerequisites() {
        return;
    }
    let ws = compiled_app();
    let tests_dir = ws.path().join("modules/app/src/test/scala/app");
    fs::write(
        tests_dir.join("FailSuite.scala"),
        "package app\n\nclass FailSuite extends munit.FunSuite:\n  test(\"fails\") {\n    println(\"from a test\")\n    assertEquals(1 + 1, 3)\n  }\n",
    )
    .unwrap();
    let mut c = Client::start(ws.path(), Daemon::Shared);
    let (t_app, t_test) = (c.target("app@jvm-3"), c.target("app@jvm-3:test"));

    // A stale selection (its target is gone) runs nothing rather than every suite.
    let stale = c.request(
        "buildTarget/test",
        json!({"targets": [t_test], "dataKind": "scala-test",
               "data": {"testClasses": [{"target": {"uri": "file:///gone/?id=gone@jvm-3:test"}, "classes": ["app.MainSuite"]}]}}),
    );
    assert_eq!(stale["error"]["code"], -32602, "{stale}");

    // Only MainSuite (IntelliJ's BSP test runner sends `scala-test` with explicit classes).
    let r = c.ok(
        "buildTarget/test",
        json!({"targets": [t_test], "originId": "t1", "dataKind": "scala-test",
               "data": {"testClasses": [{"target": t_test, "classes": ["app.MainSuite"]}]}}),
    );
    assert_eq!(r, json!({"originId": "t1", "statusCode": 1}));
    let notes = c.take_notifications();
    let report =
        notes.iter().find(|n| n["params"]["dataKind"] == "test-report").unwrap_or_else(|| panic!("{notes:#?}"));
    assert_eq!(report["params"]["data"]["passed"], 2);
    assert_eq!(report["params"]["data"]["failed"], 0);
    assert_eq!(report["params"]["data"]["target"], t_test);
    assert_eq!(notes.iter().filter(|n| n["params"]["dataKind"] == "test-finish").count(), 2);

    // Cases chosen per suite: one runner request each, and each run gets its own report.
    let r = c.ok(
        "buildTarget/test",
        json!({"targets": [t_test], "originId": "t3", "dataKind": "scala-test-suites-selection",
               "data": {"suites": [{"className": "app.MainSuite", "tests": ["greets"]},
                                   {"className": "app.FailSuite", "tests": ["fails"]}]}}),
    );
    assert_eq!(r["statusCode"], 2);
    let notes = c.take_notifications();
    let reports: Vec<&Value> = notes.iter().filter(|n| n["params"]["dataKind"] == "test-report").collect();
    assert_eq!(reports.len(), 2, "{notes:#?}");
    let sum = |k: &str| reports.iter().map(|r| r["params"]["data"][k].as_u64().unwrap_or(0)).sum::<u64>();
    assert_eq!((sum("passed"), sum("failed")), (1, 1), "{reports:#?}");
    // Each run keeps its own JUnit report, so FailSuite's failure isn't overwritten.
    let reports_dir = ws.path().join(".scpk/out/app@jvm-3/test-reports");
    let junit: Vec<String> = ["junit.xml", "junit-2.xml"]
        .iter()
        .map(|f| fs::read_to_string(reports_dir.join(f)).unwrap_or_else(|e| panic!("{f}: {e}")))
        .collect();
    assert!(junit.iter().any(|x| x.contains("<failure")), "{junit:#?}");

    // Everything: FailSuite fails, with its output as log messages and a location.
    let r = c.ok("buildTarget/test", json!({"targets": [t_test], "originId": "t2"}));
    assert_eq!(r["statusCode"], 2);
    let notes = c.take_notifications();
    let report = notes.iter().find(|n| n["params"]["dataKind"] == "test-report").unwrap();
    assert_eq!(
        (report["params"]["data"]["passed"].as_u64(), report["params"]["data"]["failed"].as_u64()),
        (Some(2), Some(1))
    );
    let failed = notes
        .iter()
        .find(|n| n["params"]["dataKind"] == "test-finish" && n["params"]["data"]["status"] == 2)
        .unwrap_or_else(|| panic!("{notes:#?}"));
    assert_eq!(failed["params"]["data"]["displayName"], "app.FailSuite.fails");
    assert_eq!(failed["params"]["data"]["location"]["uri"], c.uri("modules/app/src/test/scala/app/FailSuite.scala"));
    assert_eq!(failed["params"]["data"]["location"]["range"]["start"]["line"], 5);
    assert!(
        notes
            .iter()
            .any(|n| n["method"] == "build/logMessage"
                && n["params"]["message"].as_str().unwrap().contains("from a test")),
        "{notes:#?}"
    );

    // A cancelled test run: the next request still works.
    let id = c.send_request("buildTarget/test", json!({"targets": [t_test]}));
    c.notify("$/cancelRequest", json!({"id": id}));
    assert_eq!(c.response(id)["error"]["code"], -32800);
    let r = c.ok("buildTarget/compile", json!({"targets": [t_app]}));
    assert_eq!(r["statusCode"], 1);
    // A selected module whose final test disappeared must not leave either report behind.
    fs::remove_dir_all(ws.path().join("modules/app/src/test")).unwrap();
    fs::create_dir_all(&reports_dir).unwrap();
    fs::write(reports_dir.join("junit.xml"), "old report").unwrap();
    fs::write(reports_dir.join("junit-2.xml"), "old suite report").unwrap();
    let r = c.ok("buildTarget/test", json!({"targets": [t_app]}));
    assert_eq!(r["statusCode"], 1, "{r}");
    assert!(!reports_dir.exists(), "stale JUnit files survived removal of the last test");
    c.shutdown();
}

#[test]
fn runs_programs_and_cancels_them() {
    if !prerequisites() {
        return;
    }
    let ws = compiled_app();
    let main_dir = ws.path().join("modules/app/src/main/scala/app");
    fs::write(main_dir.join("Exit.scala"), "package app\n\n@main def Exit(): Unit = sys.exit(7)\n").unwrap();
    fs::write(
        main_dir.join("Bytes.scala"),
        "package app\n\n@main def Bytes(): Unit =\n  System.out.write(Array[Byte](0xff.toByte, 0xfe.toByte, 10))\n  System.out.flush()\n  println(\"after bad bytes\")\n",
    )
    .unwrap();
    // Leaves a background process (another JVM, so it works everywhere) holding its stdout and
    // stderr open.
    fs::write(
        main_dir.join("Spawn.scala"),
        "package app\n\n@main def Spawn(): Unit =\n  val java = ProcessHandle.current().info().command().get()\n  new ProcessBuilder(java, \"-cp\", System.getProperty(\"java.class.path\"), \"app.Linger\").inheritIO().start()\n  println(\"spawned\")\n",
    )
    .unwrap();
    fs::write(main_dir.join("Linger.scala"), "package app\n\n@main def Linger(): Unit = Thread.sleep(600000)\n")
        .unwrap();
    fs::write(
        main_dir.join("Sleep.scala"),
        "package app\n\n@main def Sleep(): Unit =\n  println(\"sleeping\")\n  Thread.sleep(600000)\n",
    )
    .unwrap();
    let mut c = Client::start(ws.path(), Daemon::Shared);
    let t_app = c.target("app@jvm-3");

    // Programs: output as log messages, exit codes as status codes.
    let compile_log = || {
        let log = fs::read_to_string(ws.path().join(".scpk/runs/latest.ndjson")).unwrap();
        let events: Vec<Value> = log.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert_eq!(events[0]["command"], "run", "{log}");
        assert_eq!(events.last().unwrap()["t"], "run.end", "{log}");
        assert_eq!(events.last().unwrap()["ok"], true, "{log}");
        assert!(!log.contains("#run"), "{log}");
        log
    };
    let r = c.ok("buildTarget/run", json!({"target": t_app, "originId": "r1", "arguments": ["Ann"]}));
    assert_eq!(r, json!({"originId": "r1", "statusCode": 1}));
    let notes = c.take_notifications();
    assert!(
        notes.iter().any(|n| n["method"] == "build/logMessage" && n["params"]["message"] == "HELLO, ANN!"),
        "{notes:#?}"
    );
    let first = compile_log();
    assert!(!first.contains("HELLO, ANN!"));
    let r = c.ok("buildTarget/run", json!({"target": t_app, "dataKind": "scala-main-class", "data": {"class": "app.Exit", "arguments": [], "jvmOptions": []}}));
    assert_eq!(r["statusCode"], 2);
    assert_ne!(compile_log(), first, "a nonzero child exit still follows a successful compile");
    // The run ends with the JVM, not with a background process that keeps its pipes open.
    let spawn_at = Instant::now();
    let r = c.ok(
        "buildTarget/run",
        json!({"target": t_app, "dataKind": "scala-main-class", "data": {"class": "app.Spawn", "arguments": []}}),
    );
    assert_eq!(r["statusCode"], 1);
    assert!(spawn_at.elapsed() < Duration::from_secs(60), "took {:?}", spawn_at.elapsed());
    assert!(c.take_notifications().iter().any(|n| n["params"]["message"] == "spawned"));

    // Invalid UTF-8 output doesn't stop forwarding the lines after it.
    let r = c.ok(
        "buildTarget/run",
        json!({"target": t_app, "dataKind": "scala-main-class", "data": {"class": "app.Bytes", "arguments": []}}),
    );
    assert_eq!(r["statusCode"], 1);
    let notes = c.take_notifications();
    assert!(notes.iter().any(|n| n["params"]["message"] == "after bad bytes"), "{notes:#?}");

    // Cancelling a running program kills it and answers -32800.
    let before_sleep = compile_log();
    let id = c.send_request(
        "buildTarget/run",
        json!({"target": t_app, "dataKind": "scala-main-class", "data": {"class": "app.Sleep", "arguments": []}}),
    );
    c.wait_notification(Duration::from_secs(120), |n| n["params"]["message"] == "sleeping");
    let while_running = compile_log();
    assert_ne!(while_running, before_sleep);
    assert!(!while_running.contains("sleeping"));
    let path = scpk_model::out_layout::OutLayout::lock_file(ws.path());
    let lock = fs::OpenOptions::new().read(true).write(true).open(path).unwrap();
    assert!(scpk_fs::fs_util::try_lock(&lock).unwrap(), "child held the build lock");
    drop(lock);
    // Meanwhile, Metals' empty-compile ping and a reload don't wait for the running build.
    let ping_at = Instant::now();
    assert_eq!(c.ok("buildTarget/compile", json!({"targets": []}))["statusCode"], 1);
    assert_eq!(c.ok("workspace/reload", json!({})), Value::Null);
    assert!(ping_at.elapsed() < Duration::from_secs(10), "took {:?}", ping_at.elapsed());
    let cancelled_at = Instant::now();
    c.notify("$/cancelRequest", json!({"id": id}));
    let r = c.response(id);
    assert_eq!(r["error"]["code"], -32800, "{r}");
    assert!(cancelled_at.elapsed() < Duration::from_secs(15), "took {:?}", cancelled_at.elapsed());
    let notes = c.take_notifications();
    assert!(notes.iter().any(|n| n["method"] == "build/taskFinish" && n["params"]["status"] == 3), "{notes:#?}");
    assert!(
        !notes.iter().any(|n| n["method"] == "build/logMessage" && n["params"]["type"] == 1),
        "a cancelled program should not log a failure: {notes:#?}"
    );
    assert_eq!(compile_log(), while_running);
    c.shutdown();
}

#[test]
fn java_only_and_preset_workspaces() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace("java-deps");
    let mut c = Client::start(ws.path(), Daemon::Shared);
    let targets = c.ok("workspace/buildTargets", json!({}))["targets"].clone();
    assert_eq!(targets.as_array().unwrap().len(), 1, "no test sources, no test target: {targets:#}");
    let t = &targets[0];
    assert_eq!(t["displayName"], "javadeps@jvm");
    assert_eq!(t["dataKind"], "jvm");
    assert!(t["data"]["javaHome"].as_str().unwrap().starts_with("file:///"));
    let id = t["id"].clone();
    assert_eq!(c.ok("buildTarget/scalacOptions", json!({"targets": [id]}))["items"], json!([]));
    // A module at the workspace root: IntelliJ excludes all of `.scpk/` through it.
    let outputs = c.ok("buildTarget/outputPaths", json!({"targets": [id]}));
    assert_eq!(items(&outputs)[0]["outputPaths"][0]["uri"], format!("{}/", c.uri(".scpk")));
    let javac = c.ok("buildTarget/javacOptions", json!({"targets": [id]}));
    let cp = strings(&items(&javac)[0]["classpath"]);
    assert!(cp.iter().any(|e| e.contains("guava-33.4.0-jre.jar")), "{cp:?}");
    assert!(!cp.iter().any(|e| e.contains("jsr305")), "excluded");
    fs::create_dir_all(ws.path().join("src/main/java/demo")).unwrap();
    fs::write(
        ws.path().join("src/main/java/demo/Hi.java"),
        "package demo;\npublic class Hi { public static void main(String[] a) { System.out.println(com.google.common.base.Strings.repeat(\"hi\", 2)); } }\n",
    )
    .unwrap();
    assert_eq!(c.ok("buildTarget/compile", json!({"targets": [id]}))["statusCode"], 1);
    let mains = c.ok("buildTarget/scalaMainClasses", json!({"targets": [id]}));
    assert_eq!(items(&mains)[0]["classes"][0]["class"], "demo.Hi", "found in the class files");
    let r = c.ok(
        "buildTarget/run",
        json!({"target": id, "dataKind": "scala-main-class", "data": {"class": "demo.Hi", "arguments": []}}),
    );
    assert_eq!(r["statusCode"], 1);
    assert!(c.take_notifications().iter().any(|n| n["params"]["message"] == "hihi"));
    c.shutdown();

    let ws = locked_workspace("basic");
    let mut c = Client::start(ws.path(), Daemon::Shared);
    let targets = c.ok("workspace/buildTargets", json!({}))["targets"].clone();
    let core = targets
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["displayName"].as_str().unwrap().starts_with("core@"))
        .unwrap_or_else(|| panic!("{targets:#}"))
        .clone();
    let scalac = c.ok("buildTarget/scalacOptions", json!({"targets": [core["id"]]}));
    assert!(strings(&items(&scalac)[0]["options"]).contains(&"-deprecation".to_string()), "preset options: {scalac:#}");
    c.shutdown();
}

/// Sources that keep util@jvm-3 compiling for a while.
fn add_slow_sources(ws: &Path, files: usize) {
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

#[test]
fn a_cancelled_compile_reports_cancelled_tasks() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace("app");
    add_slow_sources(ws.path(), 60);
    // Its own worker, which the cancel kills (the daemon's cancel is tested in compile.rs).
    let mut c = Client::start(ws.path(), Daemon::Off);
    let (t_app, t_util) = (c.target("app@jvm-3"), c.target("util@jvm-3"));
    let id = c.send_request("buildTarget/compile", json!({"targets": [t_app], "originId": "slow"}));
    c.wait_notification(RESPONSE_LIMIT, |n| {
        n["method"] == "build/taskStart"
            && n["params"]["dataKind"] == "compile-task"
            && n["params"]["data"]["target"] == t_util
    });
    std::thread::sleep(Duration::from_millis(1500));
    c.notify("$/cancelRequest", json!({"id": id}));
    assert_eq!(c.response(id)["error"]["code"], -32800);
    let notes = c.take_notifications();
    let report = |t: &Value| {
        notes
            .iter()
            .find(|n| n["params"]["dataKind"] == "compile-report" && n["params"]["data"]["target"] == *t)
            .unwrap_or_else(|| panic!("no report for {t}: {notes:#?}"))
            .clone()
    };
    assert_eq!(report(&t_util)["params"]["status"], 3, "cancelled, not an error");
    assert_eq!(report(&t_app)["params"]["status"], 3, "skipped because of the cancel");
    assert!(
        !notes.iter().any(|n| n["method"] == "build/logMessage" && n["params"]["type"] == 1),
        "no error logs for a cancel: {notes:#?}"
    );
    c.shutdown();
}

#[test]
fn semanticdb_for_metals() {
    if !prerequisites() {
        return;
    }
    // Without `ide.semanticdb`, a Metals client is told how to turn it on.
    let ws = locked_workspace("app");
    let mut c = Client::start_as(ws.path(), Daemon::Shared, "Metals");
    c.ok("workspace/buildTargets", json!({}));
    let hint = c.wait_notification(Duration::from_secs(5), |n| n["method"] == "build/showMessage");
    assert!(hint["params"]["message"].as_str().unwrap().contains("semanticdb: true"), "{hint}");
    c.take_notifications();

    let ws_yaml = ws.path().join("scpk-workspace.yaml");
    fs::write(&ws_yaml, fs::read_to_string(&ws_yaml).unwrap() + "ide:\n  semanticdb: true\n").unwrap();
    c.ok("workspace/reload", json!({}));
    let notes = c.take_notifications();
    assert!(
        notes.iter().any(|n| {
            n["method"] == "build/logMessage"
                && n["params"]["type"] == 3
                && n["params"]["message"].as_str().is_some_and(|m| m.contains("SemanticDB is now enabled"))
        }),
        "expected info log when SemanticDB enabled via reload: {notes:#?}"
    );
    assert!(!notes.iter().any(|n| n["method"] == "build/showMessage"), "{notes:#?}");
    c.shutdown();

    let mut c = Client::start_as(ws.path(), Daemon::Shared, "Metals");
    let (t_app, t_util2) = (c.target("app@jvm-3"), c.target("util@jvm-2.13"));
    let scalac = c.ok("buildTarget/scalacOptions", json!({"targets": [t_app, t_util2]}));
    let root = c.root.display().to_string();
    let app = strings(&items(&scalac)[0]["options"]);
    let classes = format!("{root}/.scpk/out/app@jvm-3/classes");
    assert!(app.windows(2).any(|w| w == ["-sourceroot", root.as_str()]), "{app:?}");
    assert!(app.windows(2).any(|w| w == ["-semanticdb-target".to_string(), classes.clone()]), "{app:?}");
    assert!(app.contains(&"-Xsemanticdb".to_string()), "{app:?}");
    let util2 = strings(&items(&scalac)[1]["options"]);
    assert!(util2.iter().any(|o| o.starts_with("-Xplugin:") && o.contains("semanticdb-scalac_2.13.18")), "{util2:?}");
    assert!(util2.contains(&format!("-P:semanticdb:sourceroot:{root}")), "{util2:?}");
    assert!(!c.take_notifications().iter().any(|n| n["method"] == "build/showMessage"), "no hint when it is on");

    assert_eq!(
        c.ok("buildTarget/compile", json!({"targets": [t_app, t_util2]}))["statusCode"],
        1,
        "{}",
        c.stderr_text()
    );
    let db = |variant: &str, file: &str| {
        ws.path().join(format!(".scpk/out/{variant}/classes/META-INF/semanticdb/{file}.semanticdb"))
    };
    assert!(db("app@jvm-3", "modules/app/src/main/scala/app/Main.scala").is_file());
    assert!(db("util@jvm-2.13", "modules/util/src/main/scala/util/Greeting.scala").is_file());
    c.shutdown();

    // `scpk compile` uses the same options: everything is up to date.
    let out = StdCommand::new(assert_cmd::cargo::cargo_bin("scpk"))
        .args(["--json", "compile", "app", "util@jvm-2.13"])
        .current_dir(ws.path())
        .env("COURSIER_CACHE", test_cache::coursier_cache())
        .env("SCPK_AOT_DIR", test_cache::aot_dir())
        .env("SCPK_WORKER_JAR", scpk_jvm::worker::helper_jar(scpk_jvm::helpers::Helper::CompileWorker).unwrap())
        .env("SCPK_NO_DAEMON", "1")
        .env("SCPK_WORKER_HEAP", shared_daemon::HEAP)
        .env_remove("CI")
        .output()
        .unwrap();
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(doc["tasks"].as_array().unwrap().iter().all(|t| t["status"] == "upToDate"), "{doc:#}");
}

#[test]
fn a_broken_config_keeps_the_last_good_model() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace("app");
    let mut c = Client::start(ws.path(), Daemon::Shared);
    let t_app = c.target("app@jvm-3");
    c.ok("workspace/buildTargets", json!({}));
    let app_yaml = ws.path().join("modules/app/scpk.yaml");
    let good = fs::read_to_string(&app_yaml).unwrap();
    fs::write(&app_yaml, good.clone() + "scalacOptions: {not: a list}\n").unwrap();
    // Still served, and the user is told once.
    let sources = c.ok("buildTarget/sources", json!({"targets": [t_app]}));
    assert_eq!(items(&sources).len(), 1);
    c.ok("buildTarget/sources", json!({"targets": [t_app]}));
    let notes = c.take_notifications();
    let shown: Vec<&Value> = notes.iter().filter(|n| n["method"] == "build/showMessage").collect();
    assert_eq!(shown.len(), 1, "{notes:#?}");
    assert_eq!(shown[0]["params"]["type"], 1);
    assert!(shown[0]["params"]["message"].as_str().unwrap().contains("scalacOptions"), "{shown:?}");
    // An explicit reload reports the error.
    assert_eq!(c.request("workspace/reload", json!({}))["error"]["code"], -32603);
    // Fixed: picked up on the next request, with the new options.
    fs::write(&app_yaml, good + "scalacOptions: [-deprecation]\n").unwrap();
    let scalac = c.ok("buildTarget/scalacOptions", json!({"targets": [t_app]}));
    assert!(strings(&items(&scalac)[0]["options"]).contains(&"-deprecation".to_string()));
    c.shutdown();
}

#[test]
fn new_modules_and_symlinked_sources_are_seen() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace("app");
    // app's main sources live elsewhere, behind a symlink.
    let real = ws.path().join("elsewhere/app-sources");
    fs::create_dir_all(real.parent().unwrap()).unwrap();
    fs::rename(ws.path().join("modules/app/src/main/scala"), &real).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real, ws.path().join("modules/app/src/main/scala")).unwrap();
    let mut c = Client::start(ws.path(), Daemon::Shared);
    let names = |c: &mut Client| -> Vec<String> {
        c.ok("workspace/buildTargets", json!({}))["targets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["displayName"].as_str().unwrap().to_string())
            .collect()
    };
    assert!(!names(&mut c).contains(&"extra@jvm".to_string()));
    #[cfg(unix)]
    {
        // Editors report the file by its real path.
        let file = scpk_ide::ide::file_uri(&real.canonicalize().unwrap().join("app/Main.scala"));
        let inverse = c.ok("buildTarget/inverseSources", json!({"textDocument": {"uri": file}}));
        assert_eq!(inverse["targets"], json!([c.target("app@jvm-3")]), "{inverse}");
    }
    // A new module matching the `modules` glob shows up without an explicit reload.
    let extra = ws.path().join("modules/extra");
    fs::create_dir_all(extra.join("src/main/java")).unwrap();
    fs::write(extra.join("scpk.yaml"), "scala: none\n").unwrap();
    assert!(names(&mut c).contains(&"extra@jvm".to_string()));
    let changed = c.wait_notification(Duration::from_secs(5), |n| {
        n["method"] == "buildTarget/didChange"
            && n["params"]["changes"].as_array().unwrap().iter().any(|ch| ch["kind"] == 1)
    });
    assert!(
        changed["params"]["changes"].as_array().unwrap().contains(&json!({"target": c.target("extra@jvm"), "kind": 1}))
    );
    c.shutdown();
}

#[test]
fn read_only_queries_reuse_discovery_cache_while_edits_and_builds_invalidate() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace("app");
    // Let copied manifest mtimes age past the 1s `stamp_after_load` guard so the initial load settles.
    std::thread::sleep(Duration::from_millis(1200));
    let mut c = Client::start(ws.path(), Daemon::Shared);
    let t_app = c.target("app@jvm-3");
    let t_util = c.target("util@jvm-3");
    c.ok("workspace/buildTargets", json!({}));
    c.take_notifications();

    // A new module added on disk is not re-globbed during a burst of read-only queries within TTL.
    let extra = ws.path().join("modules/extra");
    fs::create_dir_all(extra.join("src/main/java")).unwrap();
    fs::write(extra.join("src/main/java/Extra.java"), "public class Extra {}\n").unwrap();
    fs::write(extra.join("scpk.yaml"), "scala: none\n").unwrap();
    let burst_started = Instant::now();
    for (method, params) in [
        ("buildTarget/sources", json!({"targets": [t_app]})),
        ("buildTarget/resources", json!({"targets": [t_app]})),
        ("buildTarget/outputPaths", json!({"targets": [t_app]})),
        ("buildTarget/scalacOptions", json!({"targets": [t_app]})),
        ("buildTarget/javacOptions", json!({"targets": [t_app]})),
        ("buildTarget/dependencyModules", json!({"targets": [t_util]})),
        ("buildTarget/jvmRunEnvironment", json!({"targets": [t_app]})),
        ("buildTarget/jvmTestEnvironment", json!({"targets": [t_app]})),
        ("buildTarget/scalaMainClasses", json!({"targets": [t_app]})),
        ("buildTarget/scalaTestClasses", json!({"targets": [t_app]})),
        (
            "buildTarget/inverseSources",
            json!({"textDocument": {"uri": c.uri("modules/app/src/main/scala/app/Main.scala")}}),
        ),
    ] {
        c.ok(method, params);
    }
    let burst_elapsed = burst_started.elapsed();
    let burst_notes = c.take_notifications();
    let saw_extra_during_burst = burst_notes.iter().any(|n| n["method"] == "buildTarget/didChange");
    if burst_elapsed < Duration::from_secs(2) {
        assert!(!saw_extra_during_burst, "read-only burst ({burst_elapsed:?}) should reuse cached module discovery");
    }

    // `workspace/buildTargets` runs a fresh check and sees the new module immediately.
    let targets = c.ok("workspace/buildTargets", json!({}))["targets"].as_array().unwrap().clone();
    assert!(targets.iter().any(|t| t["displayName"] == "extra@jvm"), "{targets:#?}");
    if !saw_extra_during_burst {
        let changed = c.wait_notification(Duration::from_secs(5), |n| n["method"] == "buildTarget/didChange");
        assert!(
            changed["params"]["changes"]
                .as_array()
                .unwrap()
                .contains(&json!({"target": c.target("extra@jvm"), "kind": 1}))
        );
    }
    c.take_notifications();

    // Build commands (`buildTarget/compile`) also bypass the cache and see new modules immediately.
    let extra2 = ws.path().join("modules/extra2");
    fs::create_dir_all(extra2.join("src/main/java")).unwrap();
    fs::write(extra2.join("src/main/java/Extra2.java"), "public class Extra2 {}\n").unwrap();
    fs::write(extra2.join("scpk.yaml"), "scala: none\n").unwrap();
    assert_eq!(c.ok("buildTarget/compile", json!({"targets": [t_app]}))["statusCode"], 1);
    let changed = c.wait_notification(Duration::from_secs(5), |n| n["method"] == "buildTarget/didChange");
    assert!(
        changed["params"]["changes"]
            .as_array()
            .unwrap()
            .contains(&json!({"target": c.target("extra2@jvm"), "kind": 1}))
    );
    c.take_notifications();

    // Known manifest edits are still detected immediately by read-only queries.
    let app_yaml = ws.path().join("modules/app/scpk.yaml");
    fs::write(&app_yaml, fs::read_to_string(&app_yaml).unwrap() + "scalacOptions: [-deprecation]\n").unwrap();
    let scalac = c.ok("buildTarget/scalacOptions", json!({"targets": [t_app]}));
    assert!(strings(&items(&scalac)[0]["options"]).contains(&"-deprecation".to_string()), "{scalac:#}");
    c.wait_notification(Duration::from_secs(5), |n| n["method"] == "buildTarget/didChange");
    c.take_notifications();

    // `workspace/reload` unconditionally reloads and sees new modules.
    let extra3 = ws.path().join("modules/extra3");
    fs::create_dir_all(extra3.join("src/main/java")).unwrap();
    fs::write(extra3.join("src/main/java/Extra3.java"), "public class Extra3 {}\n").unwrap();
    fs::write(extra3.join("scpk.yaml"), "scala: none\n").unwrap();
    assert_eq!(c.ok("workspace/reload", json!({})), Value::Null);
    let changed = c.wait_notification(Duration::from_secs(5), |n| n["method"] == "buildTarget/didChange");
    assert!(
        changed["params"]["changes"]
            .as_array()
            .unwrap()
            .contains(&json!({"target": c.target("extra3@jvm"), "kind": 1}))
    );
    c.shutdown();
}

struct DapClient {
    writer: std::net::TcpStream,
    rx: Receiver<Value>,
    events: Vec<Value>,
    next_seq: u64,
}

impl DapClient {
    fn connect(uri: &str) -> Self {
        let addr = uri.strip_prefix("tcp://").unwrap_or_else(|| panic!("expected tcp:// URI, got {uri}"));
        let stream = std::net::TcpStream::connect(addr).unwrap_or_else(|e| panic!("connect {addr}: {e}"));
        let reader_stream = stream.try_clone().unwrap();
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(reader_stream);
            while let Some(body) = read_frame(&mut reader) {
                if let Ok(msg) = serde_json::from_slice::<Value>(&body)
                    && tx.send(msg).is_err()
                {
                    break;
                }
            }
        });
        DapClient { writer: stream, rx, events: Vec::new(), next_seq: 1 }
    }

    fn request(&mut self, command: &str, arguments: Value) -> Value {
        let seq = self.next_seq;
        self.next_seq += 1;
        let msg = json!({"seq": seq, "type": "request", "command": command, "arguments": arguments});
        let body = msg.to_string();
        let frame = format!("Content-Length: {}\r\n\r\n{body}", body.len());
        self.writer.write_all(frame.as_bytes()).unwrap();
        self.writer.flush().unwrap();
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let msg = self.rx.recv_timeout(left).unwrap_or_else(|_| {
                panic!("timed out waiting for DAP `{command}` response; buffered events: {:#?}", self.events)
            });
            if msg["type"] == "response" && msg["request_seq"] == seq {
                assert_eq!(msg["success"], true, "DAP `{command}` failed: {msg:#}");
                return msg;
            }
            if msg["type"] == "event" {
                self.events.push(msg);
            }
        }
    }

    fn wait_event(&mut self, event_name: &str, pred: impl Fn(&Value) -> bool) -> Value {
        if let Some(idx) = self.events.iter().position(|e| e["event"] == event_name && pred(e)) {
            return self.events.remove(idx);
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let msg = self.rx.recv_timeout(left).unwrap_or_else(|_| {
                panic!("timed out waiting for DAP event `{event_name}`; buffered events: {:#?}", self.events)
            });
            if msg["type"] == "event" && msg["event"] == event_name && pred(&msg) {
                return msg;
            }
            if msg["type"] == "event" {
                if event_name != "terminated" && msg["event"] == "terminated" {
                    panic!(
                        "received `terminated` before expected DAP event `{event_name}`; buffered events: {:#?}",
                        self.events
                    );
                }
                self.events.push(msg);
            }
        }
    }
}

#[test]
fn debug_session_main_class_breakpoints_variables_and_output() {
    if !prerequisites() {
        return;
    }
    // Keep the dependencies, but require debugSession/start to compile Main.scala itself.
    let ws = compiled_app();
    fs::remove_dir_all(ws.path().join(".scpk/out/app@jvm-3")).unwrap();
    let main_canon = ws.path().join("modules/app/src/main/scala/app/Main.scala").canonicalize().unwrap();
    let mut c = Client::start(ws.path(), Daemon::Shared);
    let t_app = c.target("app@jvm-3");
    let res = c.ok(
        "debugSession/start",
        json!({
            "targets": [t_app.clone()],
            "dataKind": "scala-main-class",
            "data": {"class": "app.Main", "arguments": ["world"]}
        }),
    );
    let uri = res["uri"].as_str().expect("debugSession/start returns uri").to_string();
    assert!(uri.starts_with("tcp://127.0.0.1:"), "{res:#}");

    let mut dap = DapClient::connect(&uri);
    dap.request("initialize", json!({"adapterID": "scpk-test", "linesStartAt1": true, "columnsStartAt1": true}));
    dap.request("launch", json!({"noDebug": false}));
    dap.wait_event("initialized", |_| true);
    dap.request(
        "setBreakpoints",
        json!({
            "source": {"path": main_canon.display().to_string()},
            "breakpoints": [{"line": 5}]
        }),
    );
    dap.request("configurationDone", json!({}));

    let stopped = dap.wait_event("stopped", |e| e["body"]["reason"] == "breakpoint");
    let thread_id = stopped["body"]["threadId"].as_u64().expect("threadId");
    let stack = dap.request("stackTrace", json!({"threadId": thread_id}));
    let frames = stack["body"]["stackFrames"].as_array().unwrap();
    assert!(!frames.is_empty(), "{stack:#}");
    assert_eq!(frames[0]["line"], 5, "{stack:#}");

    let frame_id = frames[0]["id"].as_u64().expect("frameId");
    let scopes = dap.request("scopes", json!({"frameId": frame_id}));
    let vars_ref = scopes["body"]["scopes"][0]["variablesReference"].as_u64().expect("variablesReference");
    let vars = dap.request("variables", json!({"variablesReference": vars_ref}));
    let greeting = vars["body"]["variables"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == "greeting")
        .unwrap_or_else(|| panic!("missing local variable `greeting`: {vars:#}"));
    assert!(greeting["value"].as_str().unwrap_or_default().contains("HELLO, WORLD!"), "{greeting:#}");

    dap.request("continue", json!({"threadId": thread_id}));
    dap.wait_event("output", |e| e["body"]["output"].as_str().unwrap_or_default().contains("HELLO, WORLD!"));
    dap.wait_event("terminated", |_| true);
    drop(dap);

    let cleanup_res = c.ok(
        "debugSession/start",
        json!({
            "targets": [t_app],
            "dataKind": "scala-main-class",
            "data": {"class": "app.Main", "arguments": ["cleanup"]}
        }),
    );
    let cleanup_addr =
        cleanup_res["uri"].as_str().expect("uri").strip_prefix("tcp://").expect("tcp:// URI").to_string();
    c.shutdown();

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if std::net::TcpStream::connect(&cleanup_addr).is_err() {
            break;
        }
        assert!(Instant::now() < deadline, "debug adapter still listening on {cleanup_addr} after BSP shutdown");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn debug_session_test_suites_selection_and_multi_suite_results() {
    if !prerequisites() {
        return;
    }
    let ws = compiled_app();
    let suite_file = ws.path().join("modules/app/src/test/scala/app/MainSuite.scala").canonicalize().unwrap();
    let extra_suite = ws.path().join("modules/app/src/test/scala/app/ExtraSuite.scala");
    fs::write(
        &extra_suite,
        "package app\n\nclass ExtraSuite extends munit.FunSuite:\n  test(\"extra\") { assertEquals(2 + 2, 4) }\n",
    )
    .unwrap();

    let mut c = Client::start(ws.path(), Daemon::Shared);
    let t_main = c.target("app@jvm-3");
    let t_test = c.target("app@jvm-3:test");
    // Discovery reads existing classes, so compile the newly added suite first.
    assert_eq!(c.ok("buildTarget/compile", json!({"targets": [t_test.clone()]}))["statusCode"], 1);

    let discovered = c.ok("buildTarget/scalaTestClasses", json!({"targets": [t_main, t_test.clone()]}));
    let disc_items = items(&discovered);
    assert_eq!(disc_items.len(), 1, "only test targets should return classes: {discovered:#}");
    let classes = strings(&disc_items[0]["classes"]);
    assert!(classes.contains(&"app.MainSuite".to_string()), "{classes:?}");
    assert!(classes.contains(&"app.ExtraSuite".to_string()), "{classes:?}");

    let res = c.ok(
        "debugSession/start",
        json!({
            "targets": [t_test.clone()],
            "dataKind": "scala-test-suites-selection",
            "data": {"suites": [{"className": "app.MainSuite", "tests": ["greets"]}]}
        }),
    );
    let uri = res["uri"].as_str().expect("uri");
    let mut dap = DapClient::connect(uri);
    dap.request("initialize", json!({"adapterID": "scpk-test", "linesStartAt1": true, "columnsStartAt1": true}));
    dap.request("launch", json!({"noDebug": false}));
    dap.wait_event("initialized", |_| true);
    dap.request(
        "setBreakpoints",
        json!({"source": {"path": suite_file.display().to_string()}, "breakpoints": [{"line": 5}]}),
    );
    dap.request("configurationDone", json!({}));

    let stopped = dap.wait_event("stopped", |e| e["body"]["reason"] == "breakpoint");
    let thread_id = stopped["body"]["threadId"].as_u64().expect("threadId");
    dap.request("continue", json!({"threadId": thread_id}));

    let test_result = dap.wait_event("testResult", |_| true);
    assert_eq!(test_result["body"]["data"]["suiteName"], "app.MainSuite", "{test_result:#}");
    let tests = test_result["body"]["data"]["tests"].as_array().unwrap();
    let greets = tests.iter().find(|t| t["testName"] == "greets").expect("greets testResult");
    assert_eq!(greets["kind"], "passed", "{test_result:#}");
    let other = tests.iter().find(|t| t["testName"] == "knows its platform").expect("knows its platform entry");
    assert_eq!(other["kind"], "skipped", "unselected test should be skipped: {test_result:#}");

    dap.wait_event("terminated", |_| true);
    drop(dap);

    // Metals sends `scala-test-suites` with a list of suite class names when `supportsTestSelection` is false.
    let res = c.ok(
        "debugSession/start",
        json!({
            "targets": [t_test],
            "dataKind": "scala-test-suites",
            "data": ["app.MainSuite", "app.ExtraSuite"]
        }),
    );
    let uri = res["uri"].as_str().expect("uri");
    let mut dap = DapClient::connect(uri);
    dap.request("initialize", json!({"adapterID": "scpk-test", "linesStartAt1": true, "columnsStartAt1": true}));
    dap.request("launch", json!({"noDebug": true}));
    dap.wait_event("initialized", |_| true);
    dap.request("configurationDone", json!({}));

    let mut seen_suites = Vec::new();
    while seen_suites.len() < 2 {
        let ev = dap.wait_event("testResult", |_| true);
        let suite = ev["body"]["data"]["suiteName"].as_str().unwrap().to_string();
        let tests = ev["body"]["data"]["tests"].as_array().unwrap();
        assert!(tests.iter().all(|t| t["kind"] == "passed"), "expected all passed in {suite}: {ev:#}");
        seen_suites.push(suite);
    }
    seen_suites.sort();
    assert_eq!(seen_suites, vec!["app.ExtraSuite", "app.MainSuite"]);
    dap.wait_event("terminated", |_| true);
    drop(dap);
    c.shutdown();
}

fn decode_file_uri(uri: &str) -> String {
    let raw = uri.strip_prefix("file://").unwrap_or_else(|| panic!("not a file:// URI: {uri}"));
    let mut out = Vec::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    let decoded = String::from_utf8(out).unwrap_or_else(|e| panic!("non-UTF8 file URI {uri}: {e}"));
    if cfg!(windows) {
        let b = decoded.as_bytes();
        if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
            return decoded[1..].to_string();
        }
    }
    decoded
}

struct ChildGuard(Option<std::process::Child>);

impl ChildGuard {
    fn take_stdout(&mut self) -> std::process::ChildStdout {
        self.0.as_mut().expect("child still present").stdout.take().expect("piped stdout")
    }

    fn wait(&mut self) -> std::process::ExitStatus {
        self.0.take().expect("child still present").wait().unwrap()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn debug_session_attach_remote() {
    if !prerequisites() {
        return;
    }
    // Attach starts no build. Launch the external JVM from this copy's compiled classes.
    let ws = compiled_app();
    let main_file = ws.path().join("modules/app/src/main/scala/app/Main.scala").canonicalize().unwrap();
    let mut c = Client::start(ws.path(), Daemon::Shared);
    let t_app = c.target("app@jvm-3");
    let env_res = c.ok("buildTarget/jvmRunEnvironment", json!({"targets": [t_app.clone()]}));
    let item = &items(&env_res)[0];
    let sep = if cfg!(windows) { ";" } else { ":" };
    let cp = item["classpath"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| decode_file_uri(u.as_str().unwrap()))
        .collect::<Vec<_>>()
        .join(sep);

    let java = scpk_jvm::worker::java().unwrap();
    let mut jvm = ChildGuard(Some(
        StdCommand::new(&java.path)
            .args([
                "-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,address=127.0.0.1:0",
                "-cp",
                &cp,
                "app.Main",
                "attachTest",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    let mut jdwp_port: Option<u16> = None;
    let mut jvm_out = BufReader::new(jvm.take_stdout());
    let mut first_line = String::new();
    while jvm_out.read_line(&mut first_line).is_ok_and(|n| n > 0) {
        if let Some(rest) = first_line.split("Listening for transport dt_socket at address:").nth(1) {
            let port_str = rest.trim().rsplit(':').next().unwrap_or("");
            jdwp_port = port_str.parse::<u16>().ok();
            break;
        }
        first_line.clear();
    }
    let port = jdwp_port.expect("JDWP listening port from attached JVM");

    let res = c.ok("debugSession/start", json!({"targets": [t_app], "dataKind": "scala-attach-remote", "data": {}}));
    let uri = res["uri"].as_str().expect("uri");
    let mut dap = DapClient::connect(uri);
    dap.request("initialize", json!({"adapterID": "scpk-test", "linesStartAt1": true, "columnsStartAt1": true}));
    dap.request("attach", json!({"hostName": "127.0.0.1", "port": port}));
    dap.wait_event("initialized", |_| true);
    let bp = dap.request(
        "setBreakpoints",
        json!({"source": {"path": main_file.display().to_string()}, "breakpoints": [{"line": 5}]}),
    );
    assert_eq!(bp["body"]["breakpoints"][0]["verified"], true, "breakpoint unverified: {bp:#}");
    dap.request("configurationDone", json!({}));

    let stopped = dap.wait_event("stopped", |e| e["body"]["reason"] == "breakpoint");
    let thread_id = stopped["body"]["threadId"].as_u64().expect("threadId");
    dap.request("continue", json!({"threadId": thread_id}));
    dap.wait_event("terminated", |_| true);

    let mut remaining = String::new();
    let _ = jvm_out.read_to_string(&mut remaining);
    assert!(jvm.wait().success());
    assert!(remaining.contains("HELLO, ATTACHTEST!"), "{remaining}");

    drop(dap);
    c.shutdown();
}

#[cfg(unix)]
#[test]
fn symlinked_root_uri_preserves_client_paths() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace("app");
    let ws_yaml = ws.path().join("scpk-workspace.yaml");
    fs::write(&ws_yaml, fs::read_to_string(&ws_yaml).unwrap() + "ide:\n  semanticdb: true\n").unwrap();
    let canon = ws.path().canonicalize().unwrap();
    let link_parent = tempfile::tempdir().unwrap();
    let link = link_parent.path().canonicalize().unwrap().join("ws-link");
    std::os::unix::fs::symlink(&canon, &link).unwrap();

    let link_str = link.display().to_string();
    let link_prefix = scpk_ide::ide::file_uri(&link);
    let canon_str = canon.display().to_string();

    let mut c = Client::start_with_root(&link, Daemon::Shared, "IntelliJ");
    let (t_app, t_util2, t_test) = (c.target("app@jvm-3"), c.target("util@jvm-2.13"), c.target("app@jvm-3:test"));

    let targets = c.ok("workspace/buildTargets", json!({}));
    let app_target = targets["targets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == t_app)
        .unwrap_or_else(|| panic!("missing {t_app}: {targets:#}"));
    let base_dir = app_target["baseDirectory"].as_str().unwrap();
    assert!(base_dir.starts_with(&link_prefix), "{base_dir} vs {link_prefix}");
    assert!(!base_dir.contains(&canon_str), "{base_dir}");

    let sources = c.ok("buildTarget/sources", json!({"targets": [t_app]}));
    let src_uri = items(&sources)[0]["sources"][0]["uri"].as_str().unwrap();
    assert!(src_uri.starts_with(&link_prefix), "{src_uri}");

    let resources = c.ok("buildTarget/resources", json!({"targets": [t_app]}));
    let res_uris = strings(&items(&resources)[0]["resources"]);
    assert!(res_uris.iter().all(|u| u.starts_with(&link_prefix)), "{res_uris:?}");

    let outputs = c.ok("buildTarget/outputPaths", json!({"targets": [t_app]}));
    let out_uri = items(&outputs)[0]["outputPaths"][0]["uri"].as_str().unwrap();
    assert!(out_uri.starts_with(&link_prefix), "{out_uri}");

    let scalac = c.ok("buildTarget/scalacOptions", json!({"targets": [t_app, t_util2]}));
    let scalac_item = &items(&scalac)[0];
    let class_dir = scalac_item["classDirectory"].as_str().unwrap();
    assert!(class_dir.starts_with(&link_prefix), "{class_dir}");
    let scalac_cp = strings(&scalac_item["classpath"]);
    assert!(scalac_cp.iter().any(|u| u.starts_with(&link_prefix)), "{scalac_cp:?}");
    assert!(!scalac_cp.iter().any(|u| u.contains(&canon_str)), "{scalac_cp:?}");
    let app_opts = strings(&scalac_item["options"]);
    assert!(app_opts.windows(2).any(|w| w == ["-sourceroot", link_str.as_str()]), "{app_opts:?}");
    assert!(
        app_opts
            .windows(2)
            .any(|w| w == ["-semanticdb-target".to_string(), format!("{link_str}/.scpk/out/app@jvm-3/classes")]),
        "{app_opts:?}"
    );
    assert!(!app_opts.iter().any(|o| o.contains(&canon_str)), "{app_opts:?}");
    let util2_opts = strings(&items(&scalac)[1]["options"]);
    assert!(util2_opts.contains(&format!("-P:semanticdb:sourceroot:{link_str}")), "{util2_opts:?}");
    assert!(
        util2_opts.contains(&format!("-P:semanticdb:targetroot:{link_str}/.scpk/out/util@jvm-2.13/classes")),
        "{util2_opts:?}"
    );
    assert!(!util2_opts.iter().any(|o| o.contains(&canon_str)), "{util2_opts:?}");

    let run_env = c.ok("buildTarget/jvmRunEnvironment", json!({"targets": [t_app]}));
    let run_item = &items(&run_env)[0];
    assert!(run_item["workingDirectory"].as_str().unwrap().starts_with(&link_prefix), "{run_item:#}");
    let run_cp = strings(&run_item["classpath"]);
    assert!(run_cp.iter().any(|u| u.starts_with(&link_prefix)), "{run_cp:?}");
    assert!(!run_cp.iter().any(|u| u.contains(&canon_str)), "{run_cp:?}");

    let test_env = c.ok("buildTarget/jvmTestEnvironment", json!({"targets": [t_test]}));
    let test_item = &items(&test_env)[0];
    assert!(test_item["workingDirectory"].as_str().unwrap().starts_with(&link_prefix), "{test_item:#}");
    let test_cp = strings(&test_item["classpath"]);
    assert!(test_cp.iter().any(|u| u.starts_with(&link_prefix)), "{test_cp:?}");
    assert!(!test_cp.iter().any(|u| u.contains(&canon_str)), "{test_cp:?}");

    let inv = c.ok(
        "buildTarget/inverseSources",
        json!({"textDocument": {"uri": c.uri("modules/app/src/main/scala/app/Main.scala")}}),
    );
    assert_eq!(inv["targets"], json!([t_app]), "{inv:#}");

    let broken = ws.path().join("modules/util/src/main/scala-3/util/Broken.scala");
    fs::write(&broken, "package util\n\nval broken: Int = \"nope\"\n").unwrap();
    let r = c.ok("buildTarget/compile", json!({"targets": [t_app], "originId": "sym1"}));
    assert_eq!(r["statusCode"], 2, "{r}");
    let notes = c.take_notifications();
    let diag = notes
        .iter()
        .find(|n| n["method"] == "build/publishDiagnostics")
        .unwrap_or_else(|| panic!("expected publishDiagnostics: {notes:#?}"));
    let diag_uri = diag["params"]["textDocument"]["uri"].as_str().unwrap();
    assert!(diag_uri.starts_with(&link_prefix), "{diag_uri} vs {link_prefix}");
    assert!(!diag_uri.contains(&canon_str), "{diag_uri}");

    c.shutdown();
}

#[test]
fn debug_session_cleaned_up_on_abnormal_eof() {
    if !prerequisites() {
        return;
    }
    let ws = compiled_app();
    let ws_canon = ws.path().canonicalize().unwrap();
    let mut c = Client::start(ws.path(), Daemon::Shared);
    let t_app = c.target("app@jvm-3");
    let res = c.ok(
        "debugSession/start",
        json!({
            "targets": [t_app],
            "dataKind": "scala-main-class",
            "data": {"class": "app.Main", "arguments": ["eof-cleanup"]}
        }),
    );
    let uri = res["uri"].as_str().expect("uri").to_string();
    let addr = uri.strip_prefix("tcp://").expect("tcp:// URI").to_string();

    // Launch the debuggee JVM (suspended at JDWP) before simulating client crash via stdin EOF.
    let mut dap = DapClient::connect(&uri);
    dap.request("initialize", json!({"adapterID": "scpk-test", "linesStartAt1": true, "columnsStartAt1": true}));
    dap.request("launch", json!({"noDebug": false}));
    dap.wait_event("initialized", |_| true);

    // Close BSP stdin without `build/shutdown` or `build/exit`.
    drop(c.stdin.take());
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = c.child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "BSP server did not exit on stdin EOF");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(!status.success(), "expected non-zero exit on abnormal EOF, got {status:?}");

    let dap_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if std::net::TcpStream::connect(&addr).is_err() {
            break;
        }
        assert!(Instant::now() < dap_deadline, "debug adapter still listening on {addr} after EOF");
        std::thread::sleep(Duration::from_millis(50));
    }

    #[cfg(unix)]
    {
        let marker = ws_canon.display().to_string();
        let ps_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let out = StdCommand::new("ps").args(["-Ao", "pid=,command="]).output().unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            let leaked: Vec<&str> =
                text.lines().filter(|l| l.contains("-agentlib:jdwp") && l.contains(&marker)).collect();
            if leaked.is_empty() {
                break;
            }
            assert!(Instant::now() < ps_deadline, "orphaned JDWP debuggee JVM(s) after BSP EOF: {leaked:#?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    drop(dap);
}

#[test]
fn include_edit_invalidates_bsp_options_without_touching_root_or_module() {
    if !prerequisites() {
        return;
    }
    let ws = locked_workspace("app");
    let root = ws.path();
    let manifest = root.join("scpk-workspace.yaml");
    fs::write(&manifest, fs::read_to_string(&manifest).unwrap() + "include: {flags.yaml: [presets.shared]}\n").unwrap();
    let app = root.join("modules/app/scpk.yaml");
    fs::write(&app, fs::read_to_string(&app).unwrap() + "extends: [shared]\n").unwrap();
    let flags = root.join("flags.yaml");
    fs::write(&flags, "presets: {shared: {scalacOptions: [-deprecation]}}\n").unwrap();
    std::thread::sleep(Duration::from_millis(1200));
    let mut c = Client::start(root, Daemon::Shared);
    let target = c.target("app@jvm-3");
    for flag in ["-deprecation", "-feature"] {
        if flag == "-feature" {
            fs::write(&flags, "presets: {shared: {scalacOptions: [-feature]}}\n").unwrap();
        }
        let options = c.ok("buildTarget/scalacOptions", json!({"targets":[target]}));
        assert!(strings(&items(&options)[0]["options"]).contains(&flag.to_owned()), "{options}");
    }
    c.shutdown();
}
