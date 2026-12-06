//! `scpm bsp`: a narrow Build Server Protocol 2.1 server over stdio (design §10.3).
//!
//! The subset is what IntelliJ's BSP client (intellij-scala `bsp-builtin`) and Metals v1
//! (`BuildServerConnection`, `ImportedBuild`) actually use. Every answer comes from the same
//! code paths as the CLI: targets and options from the workspace, the lock and
//! [`crate::compile::compiler_options`]; builds through [`crate::compile::compile`] on a shared
//! worker slot (the daemon when available), tests through [`crate::testing::run_tests`], programs
//! through [`crate::testing::main_command`].
//!
//! - **Framing:** LSP-style `Content-Length` headers. Only protocol messages go to stdout: on
//!   Unix the real stdout is moved to a private descriptor and descriptor 1 points at stderr,
//!   so stray output (ours or a child's) can't corrupt the stream.
//! - **Targets:** one per variant (`core@jvm-3`) and one for its tests (`core@jvm-3:test`, tag
//!   `test`, depending on the main target), both with the module directory as base directory,
//!   which is how IntelliJ merges them into one module. Variants other than a module's
//!   `ide.primary` one carry the `no-ide` tag: IntelliJ would otherwise merge every variant of a
//!   cross-built module into one module with both Scala versions' jars.
//! - **Threads:** messages are read on the main thread; requests run on their own threads.
//!   Builds (`compile`, `test`, `run`, `cleanCache`, `workspace/reload`) run one at a time and
//!   stop on `$/cancelRequest`; a cancelled request is answered with error -32800.

use std::collections::{BTreeSet, HashMap};
use std::io::{self, BufReader, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use serde_json::{Value, json};

use crate::compile::WorkerSlot;
use crate::ide::bsp::BSP_VERSION;
use crate::lock;
use crate::resolver::ResolverSlot;
use crate::testing::CancelToken;
use crate::workspace;

mod debug;
mod exec;
mod model;
mod protocol;
mod targets;

use exec::kill_group;
use model::{LoadFailure, Model};
use protocol::{error_reply, read_message, uri_to_path};
use targets::main_classes;

pub(super) const PARSE_ERROR: i64 = -32700;
pub(super) const INVALID_REQUEST: i64 = -32600;
pub(super) const METHOD_NOT_FOUND: i64 = -32601;
pub(super) const INVALID_PARAMS: i64 = -32602;
pub(super) const INTERNAL_ERROR: i64 = -32603;
pub(super) const SERVER_NOT_INITIALIZED: i64 = -32002;
pub(super) const REQUEST_CANCELLED: i64 = -32800;

/// `StatusCode`.
pub(super) const STATUS_OK: u8 = 1;
pub(super) const STATUS_ERROR: u8 = 2;
pub(super) const STATUS_CANCELLED: u8 = 3;

/// `MessageType`.
pub(super) const MSG_ERROR: u8 = 1;
pub(super) const MSG_WARNING: u8 = 2;
pub(super) const MSG_INFO: u8 = 3;
pub(super) const MSG_LOG: u8 = 4;

/// How long `build/exit` (or the end of input) waits for cancelled requests to finish.
pub(super) const EXIT_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// How long a program's output pipes are read after it exits (see `run_program`).
pub(super) const OUTPUT_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// Per-variant test timeout for `buildTarget/test` (as `scpm test`'s default).
pub(super) const TEST_TIMEOUT_SECS: u64 = 1800;

/// The requests served on their own threads (lifecycle requests are answered inline).
const METHODS: [&str; 19] = [
    "workspace/buildTargets",
    "workspace/reload",
    "buildTarget/sources",
    "buildTarget/resources",
    "buildTarget/outputPaths",
    "buildTarget/inverseSources",
    "buildTarget/scalacOptions",
    "buildTarget/javacOptions",
    "buildTarget/dependencySources",
    "buildTarget/dependencyModules",
    "buildTarget/jvmRunEnvironment",
    "buildTarget/jvmTestEnvironment",
    "buildTarget/scalaMainClasses",
    "buildTarget/scalaTestClasses",
    "buildTarget/compile",
    "buildTarget/test",
    "buildTarget/run",
    "debugSession/start",
    "buildTarget/cleanCache",
];

pub(super) type Rpc<T> = Result<T, (i64, String)>;
/// Config and lock files with their modification time and size.
type Stamp = Vec<(PathBuf, Option<(SystemTime, u64)>)>;
pub(super) type Out = Arc<Mutex<Box<dyn Write + Send>>>;

/// What the read loop does with a message.
enum Dispatch {
    Done,
    Spawn(Value, String, Value),
    Exit,
}

pub struct Server {
    start: Mutex<PathBuf>,
    out: Out,
    slot: Arc<WorkerSlot>,
    resolver: Arc<ResolverSlot>,
    model: Mutex<Option<Arc<Model>>>,
    stamp_cache: Mutex<Option<model::StampCache>>,
    #[cfg(test)]
    stamp_stats: Mutex<model::StampStats>,
    load_lock: Mutex<()>,
    /// Serializes builds.
    build_lock: Mutex<()>,
    /// Requests in flight: id → cancellation flag.
    requests: Mutex<HashMap<String, Arc<AtomicBool>>>,
    /// The build request running now and its test cancellation token.
    current: Mutex<Option<(String, Arc<CancelToken>)>>,
    /// The process group of a program started by `buildTarget/run`.
    program: Mutex<Option<u32>>,
    /// The last load failure: the config/lock stamp it happened at (empty without a model) and
    /// the error, so it is reported once and not retried until something changes.
    failed: Mutex<Option<LoadFailure>>,
    /// The client is Metals (it wants SemanticDB), and whether it was told about
    /// `ide.semanticdb` yet.
    metals: AtomicBool,
    semanticdb_hinted: AtomicBool,
    initialized: AtomicBool,
    shutdown: AtomicBool,
    /// Files with diagnostics published, per target URI (to clear them when they go away).
    published: Mutex<HashMap<String, BTreeSet<String>>>,
    next_task: AtomicU64,
    /// Running DAP debug adapters spawned by `debugSession/start`.
    debug_sessions: Mutex<HashMap<u64, Arc<debug::DebugSessionHandle>>>,
    next_debug_session: AtomicU64,
    /// Cached jar paths for debug adapter + expression compiler + decoder coordinates.
    debug_tool_cache: Mutex<HashMap<Vec<String>, Vec<PathBuf>>>,
}

impl Server {
    pub fn new(start: PathBuf, out: Box<dyn Write + Send>) -> Server {
        Server {
            start: Mutex::new(start),
            out: Arc::new(Mutex::new(out)),
            slot: Arc::new(WorkerSlot::default()),
            resolver: Arc::new(ResolverSlot::default()),
            model: Mutex::new(None),
            stamp_cache: Mutex::new(None),
            #[cfg(test)]
            stamp_stats: Mutex::new(model::StampStats::default()),
            load_lock: Mutex::new(()),
            build_lock: Mutex::new(()),
            requests: Mutex::new(HashMap::new()),
            current: Mutex::new(None),
            program: Mutex::new(None),
            failed: Mutex::new(None),
            metals: AtomicBool::new(false),
            semanticdb_hinted: AtomicBool::new(false),
            initialized: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
            published: Mutex::new(HashMap::new()),
            next_task: AtomicU64::new(0),
            debug_sessions: Mutex::new(HashMap::new()),
            next_debug_session: AtomicU64::new(0),
            debug_tool_cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn serve(self, input: impl Read + Send) -> io::Result<i32> {
        let server = Arc::new(self);
        let mut reader = BufReader::new(input);
        {
            loop {
                let body = match read_message(&mut reader) {
                    Ok(Some(body)) => body,
                    Ok(None) => break,
                    Err(e) => {
                        eprintln!("scpm bsp: cannot read a message: {e}");
                        break;
                    }
                };
                let msg = match serde_json::from_slice::<Value>(&body) {
                    Ok(m) => m,
                    Err(e) => {
                        server.send(&error_reply(Value::Null, PARSE_ERROR, &format!("parse error: {e}")));
                        continue;
                    }
                };
                match server.dispatch(msg) {
                    Dispatch::Done => {}
                    Dispatch::Exit => break,
                    Dispatch::Spawn(id, method, params) => {
                        let server = server.clone();
                        std::thread::spawn(move || server.run_request(id, &method, &params));
                    }
                }
            }
            // Exit or end of input: stop in-flight work instead of finishing it. Builds stop at
            // once; a request that can't be cancelled (a resolve in progress) is not waited for
            // beyond a short grace period: the process exits under it.
            server.cancel_all();
            server.stop_debug_sessions();
            let deadline = std::time::Instant::now() + EXIT_GRACE;
            while !lock(&server.requests).is_empty() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        server.slot.shutdown();
        server.resolver.shutdown_for_exit(std::time::Duration::from_secs(1));
        Ok(if server.shutdown.load(Ordering::SeqCst) { 0 } else { 1 })
    }

    /// Configures the idle timeout of this server's persistent resolver sidecar (for tests).
    pub fn with_resolver_idle_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.resolver = Arc::new(ResolverSlot::with_idle_timeout(timeout));
        self
    }

    /// The OS PID of this server's persistent resolver sidecar, if currently running.
    pub fn resolver_pid(&self) -> Option<u32> {
        self.resolver.pid()
    }

    fn dispatch(&self, msg: Value) -> Dispatch {
        let Some(obj) = msg.as_object() else {
            self.send(&error_reply(Value::Null, INVALID_REQUEST, "expected a JSON-RPC object"));
            return Dispatch::Done;
        };
        // Responses to requests we never send.
        if obj.contains_key("result") || obj.contains_key("error") {
            return Dispatch::Done;
        }
        let id = obj.get("id").cloned();
        if let Some(id) = &id
            && !(id.is_string() || id.is_number())
        {
            self.send(&error_reply(Value::Null, INVALID_REQUEST, "`id` must be a string or a number"));
            return Dispatch::Done;
        }
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            self.send(&error_reply(id.unwrap_or(Value::Null), INVALID_REQUEST, "missing `method`"));
            return Dispatch::Done;
        };
        let params = obj.get("params").cloned().unwrap_or(Value::Null);
        let Some(id) = id else {
            match method {
                "build/exit" => return Dispatch::Exit,
                "$/cancelRequest" => self.cancel(&params["id"]),
                _ => {}
            }
            return Dispatch::Done;
        };
        match method {
            "build/initialize" => {
                let result = self.initialize(&params);
                self.initialized.store(true, Ordering::SeqCst);
                self.send(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
            }
            _ if !self.initialized.load(Ordering::SeqCst) => {
                self.send(&error_reply(id, SERVER_NOT_INITIALIZED, "the server is not initialized yet"));
            }
            "build/shutdown" => {
                // Set under `current`, which builds register under: a build either sees the
                // flag and doesn't start, or is registered and gets cancelled here.
                let running = {
                    let current = lock(&self.current);
                    self.shutdown.store(true, Ordering::SeqCst);
                    current.clone()
                };
                // Stop a running build; queries in flight still get their answers.
                if let Some((key, _)) = running {
                    self.cancel_key(&key);
                }
                self.stop_debug_sessions();
                self.send(&json!({"jsonrpc": "2.0", "id": id, "result": null}));
            }
            _ if self.shutdown.load(Ordering::SeqCst) => {
                self.send(&error_reply(id, INVALID_REQUEST, "the server is shutting down"));
            }
            _ if !METHODS.contains(&method) => {
                self.send(&error_reply(id, METHOD_NOT_FOUND, &format!("method not found: {method}")));
            }
            _ => {
                lock(&self.requests).insert(id.to_string(), Arc::new(AtomicBool::new(false)));
                return Dispatch::Spawn(id, method.to_string(), params);
            }
        }
        Dispatch::Done
    }

    /// Tells a Metals client once that SemanticDB is off (`ide.semanticdb`), which Metals v1
    fn initialize(&self, params: &Value) -> Value {
        let metals = params["displayName"].as_str().is_some_and(|n| n.to_lowercase().contains("metals"))
            || params.pointer("/data/semanticdbVersion").is_some();
        self.metals.store(metals, Ordering::SeqCst);
        // Clients start the server in the workspace root; `rootUri` helps when they don't.
        let start = lock(&self.start).clone();
        if workspace::find_root(&start).is_err()
            && let Some(root) = params["rootUri"].as_str().and_then(uri_to_path).filter(|p| p.is_dir())
        {
            *lock(&self.start) = root;
        }
        let languages = json!({"languageIds": ["scala", "java"]});
        json!({
            "displayName": "scpm",
            "version": env!("CARGO_PKG_VERSION"),
            "bspVersion": BSP_VERSION,
            "capabilities": {
                "compileProvider": languages,
                "testProvider": languages,
                "runProvider": languages,
                "debugProvider": languages,
                "inverseSourcesProvider": true,
                "dependencySourcesProvider": true,
                "dependencyModulesProvider": true,
                "resourcesProvider": true,
                "outputPathsProvider": true,
                "buildTargetChangedProvider": true,
                "jvmRunEnvironmentProvider": true,
                "jvmTestEnvironmentProvider": true,
                "jvmCompileClasspathProvider": false,
                "cargoFeaturesProvider": false,
                "canReload": true,
            },
        })
    }

    /// Publishes `key` and its test cancellation token as the running build, unless
    /// `build/shutdown` came first (a build that was queued behind another then doesn't start).
    fn register(&self, key: &str, tests: Arc<CancelToken>) -> Rpc<()> {
        let mut current = lock(&self.current);
        if self.shutdown.load(Ordering::SeqCst) {
            return Err((INVALID_REQUEST, "the server is shutting down".into()));
        }
        *current = Some((key.to_string(), tests));
        Ok(())
    }

    fn cancel_all(&self) {
        let ids: Vec<String> = lock(&self.requests).keys().cloned().collect();
        for id in ids {
            self.cancel_key(&id);
        }
    }

    fn cancel(&self, id: &Value) {
        self.cancel_key(&id.to_string());
    }

    /// Flags the request, and stops its work if it is the running build.
    fn cancel_key(&self, key: &str) {
        let Some(flag) = lock(&self.requests).get(key).cloned() else { return };
        flag.store(true, Ordering::SeqCst);
        // Hold `current` while stopping the work: the build clears it (under this lock) before
        // releasing the build lock, so the next build can't start, and be hit, in between.
        let current = lock(&self.current);
        if let Some((active_key, tests)) = current.as_ref()
            && active_key == key
        {
            self.slot.cancel("was stopped (request cancelled)");
            tests.cancel("was stopped (request cancelled)");
            if let Some(pid) = *lock(&self.program) {
                kill_group(pid);
            }
        }
        drop(current);
    }

    fn run_request(self: &Arc<Self>, id: Value, method: &str, params: &Value) {
        let key = id.to_string();
        let flag = lock(&self.requests).get(&key).cloned().unwrap_or_default();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.route(method, params, &key, &flag)))
            .unwrap_or_else(|_| Err((INTERNAL_ERROR, format!("internal error in `{method}`"))));
        lock(&self.requests).remove(&key);
        let reply = if flag.load(Ordering::SeqCst) {
            self.stop_debug_sessions_for_request(&flag);
            error_reply(id, REQUEST_CANCELLED, "request cancelled")
        } else {
            match result {
                Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
                Err((code, m)) => error_reply(id, code, &m),
            }
        };
        self.send(&reply);
    }

    fn route(self: &Arc<Self>, method: &str, params: &Value, key: &str, flag: &Arc<AtomicBool>) -> Rpc<Value> {
        match method {
            "workspace/buildTargets" => Ok(json!({"targets": self.model_fresh()?.targets})),
            "workspace/reload" => self.reload(flag),
            "buildTarget/sources" => self.per_target(params, |m, r| {
                use crate::config::GeneratorOutputKind;
                let v = m.variant(r);
                let (dirs, gen_kind) = if r.test {
                    (&v.test_sources, GeneratorOutputKind::TestSources)
                } else {
                    (&v.sources, GeneratorOutputKind::Sources)
                };
                let mut sources: Vec<Value> = dirs
                    .iter()
                    .map(|d| json!({"uri": protocol::dir_uri(&m.ws.root.join(d)), "kind": 2, "generated": false}))
                    .collect();
                for d in v.generated_dirs(gen_kind) {
                    sources.push(json!({"uri": protocol::dir_uri(&m.ws.root.join(d)), "kind": 2, "generated": true}));
                }
                Ok(json!({"target": {"uri": r.uri}, "sources": sources}))
            }),
            "buildTarget/resources" => self.per_target(params, |m, r| {
                let v = m.variant(r);
                let dirs = if r.test { v.all_test_resources() } else { v.all_resources() };
                let uris: Vec<String> = dirs.iter().map(|d| protocol::dir_uri(&m.ws.root.join(d))).collect();
                Ok(json!({"target": {"uri": r.uri}, "resources": uris}))
            }),
            "buildTarget/outputPaths" => self.per_target(params, |m, r| {
                // IntelliJ applies excludes only under a module's base directory: a module at the
                // workspace root excludes all of `.scpm/` (or its subdirectories when generators
                // emit under `.scpm/gen/`).
                let mod_opt = m.ws.module(&m.variant(r).module);
                let at_root = mod_opt.is_some_and(|md| md.dir == ".");
                if at_root {
                    let has_gens = mod_opt.is_some_and(|md| md.variants.iter().any(|v| !v.generators.is_empty()));
                    let list: &[&str] = if has_gens {
                        &[
                            ".scpm/out",
                            ".scpm/runs",
                            ".scpm/logs",
                            ".scpm/ide",
                            ".scpm/idea-out",
                            ".scpm/gen/.staging",
                            ".scpm/gen/.stamps",
                            ".metals",
                            ".bsp",
                        ]
                    } else {
                        &[".scpm", ".metals", ".bsp"]
                    };
                    let dirs: Vec<Value> = list
                        .iter()
                        .map(|d| json!({"uri": protocol::dir_uri(&m.ws.root.join(d)), "kind": 2}))
                        .collect();
                    return Ok(json!({"target": {"uri": r.uri}, "outputPaths": dirs}));
                }
                let out = m.ws.root.join(".scpm/out").join(&r.variant);
                Ok(json!({"target": {"uri": r.uri}, "outputPaths": [{"uri": protocol::dir_uri(&out), "kind": 2}]}))
            }),
            "buildTarget/inverseSources" => self.inverse_sources(params),
            "buildTarget/scalacOptions" => self.options(params, true),
            "buildTarget/javacOptions" => self.options(params, false),
            "buildTarget/dependencySources" => self.dependency_sources(params),
            "buildTarget/dependencyModules" => self.dependency_modules(params),
            "buildTarget/jvmRunEnvironment" => self.jvm_environment(params, false),
            "buildTarget/jvmTestEnvironment" => self.jvm_environment(params, true),
            "buildTarget/scalaMainClasses" => self.per_target(params, |m, r| {
                let v = m.variant(r);
                let env: Vec<String> = v.env.iter().map(|(k, val)| format!("{k}={val}")).collect();
                let classes: Vec<Value> = main_classes(m, r)
                    .into_iter()
                    .map(|c| json!({"class": c, "arguments": [], "jvmOptions": v.jvm_options, "environmentVariables": env}))
                    .collect();
                Ok(json!({"target": {"uri": r.uri}, "classes": classes}))
            }),
            "buildTarget/scalaTestClasses" => self.scala_test_classes(params, flag),
            "buildTarget/compile" => self.compile(params, key, flag),
            "buildTarget/test" => self.test(params, key, flag),
            "buildTarget/run" => self.run(params, key, flag),
            "debugSession/start" => self.debug_session_start(params, key, flag),
            "buildTarget/cleanCache" => self.clean_cache(params, key, flag),
            _ => Err((METHOD_NOT_FOUND, format!("method not found: {method}"))),
        }
    }
}

/// `scpm bsp`: serves stdin/stdout on a protected protocol channel. Returns the process exit code.
///
/// On Unix, this redirects process file descriptor 1 to stderr for the lifetime of the process so
/// stray writes cannot corrupt the BSP stream; it is intended for one-shot CLI entry.
pub fn serve(start: PathBuf) -> io::Result<i32> {
    let out = crate::protocol_stdout();
    Server::new(start, out).serve(io::stdin())
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::UNIX_EPOCH;

    use super::exec::{TestRun, add_suites};
    use super::model::mark_unseen;
    use super::protocol::{bsp_diagnostic, classpath_uri, query_escape, strip_drive_slash, uri_or_path, uri_to_path};
    use super::*;
    use crate::ide::{file_uri, modified_utf8};
    use crate::report::{Diagnostic, Severity};

    #[test]
    fn test_selections_keep_cases_per_suite() {
        let strings = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let mut runs = Vec::new();
        add_suites(&mut runs, strings(&["A"]), &strings(&["foo"]));
        add_suites(&mut runs, strings(&["B"]), &strings(&["bar"]));
        add_suites(&mut runs, strings(&["C", "D"]), &[]);
        add_suites(&mut runs, strings(&["A"]), &strings(&["baz", "foo"]));
        add_suites(&mut runs, strings(&["C"]), &[]);
        assert_eq!(
            runs,
            vec![
                TestRun { suites: strings(&["A"]), tests: strings(&["foo", "baz"]) },
                TestRun { suites: strings(&["B"]), tests: strings(&["bar"]) },
                TestRun { suites: strings(&["C", "D"]), tests: Vec::new() },
            ]
        );
    }

    /// A sink tests can read back.
    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn frame(msg: &Value) -> Vec<u8> {
        let body = msg.to_string();
        format!("Content-Length: {}\r\n\r\n{body}", body.len()).into_bytes()
    }

    fn messages(sink: &Sink) -> Vec<Value> {
        let bytes = sink.0.lock().unwrap().clone();
        let mut r = BufReader::new(&bytes[..]);
        let mut out = Vec::new();
        while let Some(body) = read_message(&mut r).unwrap() {
            out.push(serde_json::from_slice(&body).unwrap());
        }
        out
    }

    #[test]
    fn framing_round_trips_and_tolerates_extra_headers() {
        let mut input =
            b"Content-Type: application/vscode-jsonrpc; charset=utf-8\r\ncontent-length: 2\r\n\r\n{}".to_vec();
        input.extend(frame(&json!({"a": "é"})));
        let mut r = BufReader::new(&input[..]);
        assert_eq!(read_message(&mut r).unwrap().unwrap(), b"{}");
        let second: Value = serde_json::from_slice(&read_message(&mut r).unwrap().unwrap()).unwrap();
        assert_eq!(second["a"], "é");
        assert!(read_message(&mut r).unwrap().is_none());
        let bad = b"Content-Length: x\r\n\r\n".to_vec();
        assert!(read_message(&mut BufReader::new(&bad[..])).is_err());
    }

    #[test]
    fn uris() {
        let p = if cfg!(windows) { Path::new("C:/a b/c%d") } else { Path::new("/a b/c%d") };
        assert_eq!(uri_to_path(&file_uri(p)).unwrap(), p);
        #[cfg(windows)]
        assert_eq!(uri_to_path("file:/C:/x/y").unwrap(), Path::new("C:/x/y"));
        #[cfg(not(windows))]
        assert_eq!(uri_to_path("file:/x/y").unwrap(), Path::new("/x/y"));
        assert_eq!(strip_drive_slash("/C:/x/y"), "C:/x/y", "Windows drive");
        assert_eq!(strip_drive_slash("/x/C:"), "/x/C:");
        #[cfg(windows)]
        assert_eq!(uri_to_path("file:///c%3A/x").unwrap(), Path::new("c:/x"));
        let (a, prefix) = if cfg!(windows) { ("C:/a", "file:///C:/a") } else { ("/a", "file:///a") };
        assert_eq!(protocol::dir_uri(Path::new(a)), format!("{prefix}/"));
        assert_eq!(classpath_uri(&Path::new(a).join("b.jar")), format!("{prefix}/b.jar"));
        assert_eq!(classpath_uri(&Path::new(a).join("classes")), format!("{prefix}/classes/"));
        assert_eq!(query_escape("core@jvm-3:test"), "core@jvm-3:test");
        assert_eq!(query_escape("a b&c"), "a%20b%26c");
        assert_eq!(uri_or_path("/plain"), Path::new("/plain"));
    }

    #[test]
    fn diagnostics_are_zero_based() {
        let d = Diagnostic {
            task: "a#compile".into(),
            severity: Severity::Error,
            file: Some("A.scala".into()),
            range: Some(crate::report::Range {
                start: crate::report::Position { line: 3, col: 19 },
                end: crate::report::Position { line: 3, col: 25 },
            }),
            code: Some("E007".into()),
            message: "Found: String".into(),
            rendered: None,
            actions: vec![
                json!({"title": "fix", "edits": [{"file": "A.scala", "range": {"start": {"line": 3, "col": 19}, "end": {"line": 3, "col": 25}}, "newText": "1"}]}),
            ],
        };
        let b = bsp_diagnostic(&d);
        assert_eq!(b["range"]["start"], json!({"line": 2, "character": 18}));
        assert_eq!(b["severity"], 1);
        assert_eq!(b["code"], "E007");
        assert_eq!(b["data"]["actions"][0]["edit"]["changes"][0]["newText"], "1");
    }

    #[test]
    fn lifecycle_and_errors() {
        let sink = Sink::default();
        let server = Server::new(PathBuf::from("/nonexistent"), Box::new(sink.clone()));
        let mut input = Vec::new();
        for msg in [
            json!({"jsonrpc": "2.0", "id": 1, "method": "workspace/buildTargets"}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "build/initialize", "params": {"displayName": "t", "version": "0", "bspVersion": "2.1.0", "rootUri": "file:///nonexistent", "capabilities": {"languageIds": ["scala"]}}}),
            json!({"jsonrpc": "2.0", "method": "build/initialized"}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "nope"}),
            json!({"jsonrpc": "2.0", "id": 4, "method": "build/shutdown"}),
            json!({"jsonrpc": "2.0", "id": 5, "method": "workspace/buildTargets"}),
            json!({"jsonrpc": "2.0", "method": "build/exit"}),
        ] {
            input.extend(frame(&msg));
        }
        input.extend(b"Content-Length: 3\r\n\r\n{x}");
        let code = server.serve(&input[..]).unwrap();
        assert_eq!(code, 0, "exit after shutdown");
        let replies = messages(&sink);
        let by_id =
            |id: u64| replies.iter().find(|m| m["id"] == id).unwrap_or_else(|| panic!("no reply {id}: {replies:?}"));
        assert_eq!(by_id(1)["error"]["code"], SERVER_NOT_INITIALIZED);
        let caps = &by_id(2)["result"]["capabilities"];
        assert_eq!(by_id(2)["result"]["bspVersion"], BSP_VERSION);
        assert_eq!(caps["testProvider"]["languageIds"], json!(["scala", "java"]));
        assert_eq!(caps["canReload"], true);
        assert_eq!(by_id(3)["error"]["code"], METHOD_NOT_FOUND);
        assert_eq!(by_id(4)["result"], Value::Null);
        assert_eq!(by_id(5)["error"]["code"], INVALID_REQUEST);
        assert!(!replies.iter().any(|m| m["error"]["code"] == PARSE_ERROR), "nothing after exit");
    }

    #[test]
    fn entries_the_load_may_not_have_seen_are_marked_unknown() {
        const UNKNOWN: Option<(SystemTime, u64)> = Some((UNIX_EPOCH, u64::MAX));
        let dir = tempfile::tempdir().unwrap();
        let t0 = SystemTime::now();
        let old = t0 - std::time::Duration::from_secs(60);
        let new = t0 + std::time::Duration::from_secs(1);
        let lock_file = dir.path().join("scpm-lock.yaml");
        let manifest = dir.path().join("scpm.yaml");
        let (none, no_missed) = (HashMap::new(), std::collections::HashSet::new());
        let mark = |stamp: Stamp, seen, observed: &HashMap<PathBuf, bool>, missed| {
            mark_unseen(stamp, &lock_file, seen, t0, observed, missed)
        };
        // Edited during the load: reload next time. The lock gets the revision the load used.
        let stamp = vec![(manifest.clone(), Some((new, 10))), (lock_file.clone(), Some((new, 20)))];
        let marked = mark(stamp, Some((old, 20)), &none, &no_missed);
        assert_eq!(marked[0].1, UNKNOWN);
        assert_eq!(marked[1].1, Some((old, 20)), "a lock replaced after the load differs next time");
        let older = vec![(manifest.clone(), Some((old, 10)))];
        assert_eq!(mark(older.clone(), None, &none, &no_missed), older);
        // A module the load didn't see.
        let missed: std::collections::HashSet<PathBuf> = [manifest.clone()].into();
        assert_eq!(mark(older.clone(), None, &none, &missed)[0].1, UNKNOWN);
        // Test directories: compared as directories. One that appeared differs; a file at that
        // path is as absent as the load saw it, every time (no endless reloads).
        let tests = dir.path().join("tests");
        let seen_missing: HashMap<PathBuf, bool> = [(tests.clone(), false)].into();
        std::fs::write(&tests, "").unwrap();
        let entry = vec![(tests.clone(), Some((old, 0)))];
        assert_eq!(mark(entry.clone(), None, &seen_missing, &no_missed), entry);
        std::fs::remove_file(&tests).unwrap();
        std::fs::create_dir(&tests).unwrap();
        assert_eq!(mark(entry.clone(), None, &seen_missing, &no_missed)[0].1, UNKNOWN);
    }

    #[test]
    fn class_names_are_modified_utf8() {
        assert_eq!(modified_utf8(b"a/b/Main").as_deref(), Some("a/b/Main"));
        assert_eq!(modified_utf8("é/Ünï".as_bytes()).as_deref(), Some("é/Ünï"));
        // U+1F600 as a surrogate pair, three bytes each (not 4-byte UTF-8).
        assert_eq!(modified_utf8(&[0xED, 0xA0, 0xBD, 0xED, 0xB8, 0x80]).as_deref(), Some("😀"));
        assert_eq!(modified_utf8(&[0xC0, 0x80]).as_deref(), Some("\0"));
        assert_eq!(modified_utf8(&[0xF0, 0x9F, 0x98, 0x80]), None, "4-byte UTF-8 isn't modified UTF-8");
    }

    #[test]
    fn exit_without_shutdown_is_an_error() {
        let sink = Sink::default();
        let server = Server::new(PathBuf::from("."), Box::new(sink));
        assert_eq!(server.serve(&frame(&json!({"jsonrpc": "2.0", "method": "build/exit"}))[..]).unwrap(), 1);
    }

    #[test]
    fn stamp_cache_reuses_discovery_for_read_only_queries_and_invalidates_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let past = SystemTime::now() - std::time::Duration::from_secs(10);
        let write_settled = |path: &Path, content: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
            std::fs::File::open(path).unwrap().set_modified(past).unwrap();
        };
        write_settled(&root.join("scpm-workspace.yaml"), "modules:\n  - modules/*\n");
        write_settled(&root.join("modules/app/scpm.yaml"), "scala: none\n");
        write_settled(&root.join("modules/app/src/main/java/App.java"), "public class App {}\n");
        write_settled(&root.join("modules/app/src/test/java/AppTest.java"), "public class AppTest {}\n");
        write_settled(&root.join("scpm-lock.yaml"), "version: 1\n");

        let sink = Sink::default();
        let server = Arc::new(Server::new(root.to_path_buf(), Box::new(sink)));
        let (initial_model, initial_cache) = model::test_model(root);
        let ws = initial_model.ws.clone();
        *lock(&server.model) = Some(Arc::new(initial_model));
        *lock(&server.stamp_cache) = Some(initial_cache);

        let flag = Arc::new(AtomicBool::new(false));
        let stats = || *lock(&server.stamp_stats);

        // Set `captured_sys` ahead of the freshly-created test dirs so `source_parents` are
        // considered settled without sleeping 1s.
        let future = SystemTime::now() + std::time::Duration::from_secs(10);
        lock(&server.stamp_cache).as_mut().unwrap().backdate_for_test(
            std::time::Duration::ZERO,
            std::time::Duration::ZERO,
            future,
        );

        let targets = server.route("workspace/buildTargets", &Value::Null, "1", &flag).unwrap();
        let target_list = targets["targets"].as_array().unwrap();
        assert_eq!(target_list.len(), 2);
        let app_uri = target_list[0]["id"]["uri"].as_str().unwrap().to_string();
        assert_eq!(stats(), model::StampStats { module_files_scans: 1, source_dir_scans: 1, load_calls: 0 });

        // Capture `captured_sys` in the future again after `workspace/buildTargets` refreshed it.
        lock(&server.stamp_cache).as_mut().unwrap().backdate_for_test(
            std::time::Duration::ZERO,
            std::time::Duration::ZERO,
            future,
        );

        // Rapid burst of read-only queries: zero extra `module_files` glob walks, zero extra
        // `source_dirs` walks, and zero reloads.
        let target_params = json!({"targets": [{"uri": app_uri}]});
        for (method, params) in [
            ("buildTarget/sources", target_params.clone()),
            ("buildTarget/resources", target_params.clone()),
            ("buildTarget/outputPaths", target_params.clone()),
            ("buildTarget/scalacOptions", target_params.clone()),
            ("buildTarget/javacOptions", target_params.clone()),
            ("buildTarget/dependencySources", target_params.clone()),
            ("buildTarget/dependencyModules", target_params.clone()),
            ("buildTarget/jvmRunEnvironment", target_params.clone()),
            ("buildTarget/jvmTestEnvironment", target_params.clone()),
            ("buildTarget/scalaMainClasses", target_params.clone()),
            ("buildTarget/scalaTestClasses", target_params.clone()),
            (
                "buildTarget/inverseSources",
                json!({"textDocument": {"uri": file_uri(&root.join("modules/app/src/main/java/App.java"))}}),
            ),
        ] {
            server.route(method, &params, "q", &flag).unwrap();
        }
        assert_eq!(stats(), model::StampStats { module_files_scans: 1, source_dir_scans: 1, load_calls: 0 });

        // Creating a new source dir under a watched parent (`src/test/scala`) invalidates `source_dirs`
        // immediately on read-only queries without re-running `module_files`.
        std::fs::create_dir_all(root.join("modules/app/src/test/scala")).unwrap();
        let stamp_after_dir = server.current_stamp(&ws, model::Freshness::Cached);
        assert_eq!(stats(), model::StampStats { module_files_scans: 1, source_dir_scans: 2, load_calls: 0 });
        assert_ne!(stamp_after_dir, lock(&server.model).as_ref().unwrap().stamp);
        std::fs::remove_dir(root.join("modules/app/src/test/scala")).unwrap();
        lock(&server.stamp_cache).as_mut().unwrap().backdate_for_test(
            std::time::Duration::ZERO,
            std::time::Duration::ZERO,
            future,
        );
        // Reset source_dirs back to settled state without `src/test/scala`.
        assert_eq!(server.current_stamp(&ws, model::Freshness::Fresh), lock(&server.model).as_ref().unwrap().stamp);
        lock(&server.stamp_cache).as_mut().unwrap().backdate_for_test(
            std::time::Duration::ZERO,
            std::time::Duration::ZERO,
            future,
        );

        // A dangling symlink at `src/test/scala` whose target is created later invalidates
        // `source_dirs` immediately even though `src/test`'s lexical mtime does not change.
        #[cfg(unix)]
        {
            let target_dir = root.join("elsewhere/test-scala");
            let link_path = root.join("modules/app/src/test/scala");
            std::os::unix::fs::symlink(&target_dir, &link_path).unwrap();
            let before_link = stats();
            let symlink_stamp = server.current_stamp(&ws, model::Freshness::Fresh);
            assert_eq!(symlink_stamp, lock(&server.model).as_ref().unwrap().stamp);
            lock(&server.stamp_cache).as_mut().unwrap().backdate_for_test(
                std::time::Duration::ZERO,
                std::time::Duration::ZERO,
                future,
            );
            std::fs::create_dir_all(&target_dir).unwrap();
            let after_target = server.current_stamp(&ws, model::Freshness::Cached);
            assert_eq!(stats().module_files_scans, before_link.module_files_scans + 1);
            assert_eq!(stats().source_dir_scans, before_link.source_dir_scans + 2);
            assert_ne!(after_target, lock(&server.model).as_ref().unwrap().stamp);
            std::fs::remove_file(&link_path).unwrap();
            std::fs::remove_dir_all(root.join("elsewhere")).unwrap();
            assert_eq!(server.current_stamp(&ws, model::Freshness::Fresh), lock(&server.model).as_ref().unwrap().stamp);
            lock(&server.stamp_cache).as_mut().unwrap().backdate_for_test(
                std::time::Duration::ZERO,
                std::time::Duration::ZERO,
                future,
            );
        }

        // Adding a brand new module is skipped within TTL for `Cached`, but immediately seen by `Fresh`
        // (`workspace/buildTargets` and build commands).
        let before_mod = stats();
        write_settled(&root.join("modules/extra/scpm.yaml"), "scala: none\n");
        let cached_stamp = server.current_stamp(&ws, model::Freshness::Cached);
        assert_eq!(stats(), before_mod);
        assert_eq!(cached_stamp, lock(&server.model).as_ref().unwrap().stamp);

        let fresh_stamp = server.current_stamp(&ws, model::Freshness::Fresh);
        assert_eq!(stats().module_files_scans, before_mod.module_files_scans + 1);
        assert_eq!(stats().source_dir_scans, before_mod.source_dir_scans + 1);
        assert_ne!(fresh_stamp, lock(&server.model).as_ref().unwrap().stamp);
        std::fs::remove_dir_all(root.join("modules/extra")).unwrap();
        assert_eq!(server.current_stamp(&ws, model::Freshness::Fresh), lock(&server.model).as_ref().unwrap().stamp);
        lock(&server.stamp_cache).as_mut().unwrap().backdate_for_test(
            std::time::Duration::ZERO,
            std::time::Duration::ZERO,
            future,
        );

        // Empty `buildTarget/compile` and `buildTarget/cleanCache` always perform a fresh check.
        let before_cmds = stats();
        server.route("buildTarget/compile", &json!({"targets": []}), "c", &flag).unwrap();
        server.route("buildTarget/cleanCache", &json!({"targets": []}), "cc", &flag).unwrap();
        assert_eq!(stats().module_files_scans, before_cmds.module_files_scans + 2);
        assert_eq!(stats().source_dir_scans, before_cmds.source_dir_scans + 2);

        // Expiring TTL forces a single refresh on the next read-only query.
        let before_ttl = stats();
        lock(&server.stamp_cache).as_mut().unwrap().backdate_for_test(
            model::STAMP_TTL + std::time::Duration::from_millis(10),
            model::STAMP_TTL + std::time::Duration::from_millis(10),
            future,
        );
        server.route("buildTarget/sources", &target_params, "q", &flag).unwrap();
        assert_eq!(stats().module_files_scans, before_ttl.module_files_scans + 1);
        assert_eq!(stats().source_dir_scans, before_ttl.source_dir_scans + 1);

        // Editing a known `scpm.yaml` triggers reload immediately on a read-only query without
        // waiting for `STAMP_TTL`.
        let before_edit = stats();
        std::fs::write(root.join("modules/app/scpm.yaml"), "scala: none\njavacOptions: [-Xlint]\n").unwrap();
        let _ = server.route("buildTarget/javacOptions", &target_params, "q", &flag);
        assert_eq!(stats().load_calls, before_edit.load_calls + 1);
        // `load()` runs `before` and `after` fresh checks on failure (+2).
        assert_eq!(stats().module_files_scans, before_edit.module_files_scans + 2);
    }
}
