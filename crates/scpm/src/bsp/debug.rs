//! BSP `debugSession/start` implementation with a lightweight Debug Adapter Protocol (DAP)
//! server over TCP and a built-in JDWP client (design §10.3).
//!
//! Supported BSP `DebugSessionParams` `dataKind` values:
//! - `scala-main-class` (or omitted on a non-test target with `mainClass` configured)
//! - `scala-test-suites`
//! - `scala-test-suites-selection` (or omitted on a test target)
//! - `scala-attach-remote`
//!
//! Each `debugSession/start` request pre-compiles the target(s), binds a local ephemeral TCP
//! listener (`tcp://127.0.0.1:<port>`), and returns `DebugSessionAddress { uri }`. When the
//! client connects over DAP, the server launches the target JVM with JDWP (or without JDWP when
//! `noDebug: true`) or attaches to an existing JDWP endpoint, and translates DAP breakpoints,
//! stepping, threads, stack frames, local variables, output, and lifecycle events to/from JDWP.

use std::collections::{BTreeSet, HashMap};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::compile;
use crate::lock;
use crate::rpc::test_runner::RunParams;
use crate::testing;
use crate::workspace::Variant;

use super::exec::{TestRun, add_suites, kill_group};
use super::model::{Model, TargetRef};
use super::protocol::internal;
use super::{INTERNAL_ERROR, INVALID_PARAMS, INVALID_REQUEST, Rpc, STATUS_OK, Server};

/// Maximum time a debug session waits for a DAP client to connect after `debugSession/start`.
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum time waiting for a launched JVM to print its JDWP listening port.
const JDWP_READY_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum time waiting for child stdout/stderr reader threads to drain after process exit.
const OUTPUT_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Upper bound on an incoming DAP frame body (prevents OOM from malformed Content-Length).
const MAX_DAP_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Upper bound on a single DAP header line and number of header lines per frame.
const MAX_DAP_HEADER_BYTES: usize = 8 * 1024;
const MAX_DAP_HEADER_LINES: usize = 64;

/// Upper bound on a single JDWP packet length (prevents OOM from malformed packet headers).
const MAX_JDWP_PACKET_BYTES: usize = 16 * 1024 * 1024;

/// Registry of active debug sessions on `Server`, closed atomically during `build/shutdown`.
#[derive(Default)]
pub(super) struct DebugSessionRegistry {
    pub(super) closed: bool,
    pub(super) sessions: Vec<std::sync::Weak<DebugSessionHandle>>,
}

/// Handle stored on `Server` so `build/shutdown` and `build/exit` tear down active sessions.
pub(super) struct DebugSessionHandle {
    stop: Arc<AtomicBool>,
    child_pid: Arc<Mutex<Option<u32>>>,
    dap_stream: Arc<Mutex<Option<TcpStream>>>,
    jdwp: Arc<Mutex<Option<Arc<JdwpClient>>>>,
    attached: Arc<AtomicBool>,
}

impl DebugSessionHandle {
    pub(super) fn stop(&self) {
        let jdwp_client = {
            let mut slot = lock(&self.jdwp);
            self.stop.store(true, Ordering::SeqCst);
            slot.take()
        };
        if let Some(stream) = lock(&self.dap_stream).take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
        let is_attached = self.attached.load(Ordering::SeqCst);
        if !is_attached {
            // Kill the owned child BEFORE closing JDWP (and without sending VM Dispose, which
            // would resume a paused JVM before SIGKILL reaches it).
            if let Some(pid) = lock(&self.child_pid).take() {
                kill_group(pid);
            }
            if let Some(client) = jdwp_client {
                client.close();
            }
        } else if let Some(client) = jdwp_client {
            // Detach from an attached JVM on a short bounded deadline off the BSP shutdown path.
            std::thread::spawn(move || {
                let _ = client.dispose_bounded(Duration::from_millis(500));
                client.close();
            });
        }
    }
}

#[derive(Clone)]
enum DebugKind {
    Main {
        variant: Variant,
        main: String,
        args: Vec<String>,
        jvm_options: Vec<String>,
        env: Vec<(String, String)>,
        cwd: PathBuf,
    },
    Test {
        variant: Variant,
        run: TestRun,
        jvm_options: Vec<String>,
        env: Vec<(String, String)>,
        cwd: PathBuf,
    },
    AttachRemote,
}

struct PreparedSession {
    kind: DebugKind,
    ws_root: PathBuf,
    source_roots: Vec<PathBuf>,
    /// Pre-built command inputs (for Main or Test).
    java_path: Option<PathBuf>,
    classpath: Vec<PathBuf>,
    test_classes_dir: Option<PathBuf>,
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
}

fn parse_env_pairs(v: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(arr) = v.as_array() {
        for item in arr.iter().filter_map(Value::as_str) {
            if let Some((k, val)) = item.split_once('=') {
                out.push((k.to_string(), val.to_string()));
            }
        }
    } else if let Some(obj) = v.as_object() {
        for (k, val) in obj {
            if let Some(s) = val.as_str() {
                out.push((k.clone(), s.to_string()));
            }
        }
    }
    out
}

fn strip_echoed_jvm_opts(mut opts: Vec<String>, variant_opts: &[String]) -> Vec<String> {
    if opts.starts_with(variant_opts) {
        opts.drain(..variant_opts.len());
    }
    opts
}

fn parse_debug_request(model: &Model, params: &Value) -> Rpc<(Vec<TargetRef>, DebugKind)> {
    let refs = Server::refs(model, &params["targets"], true)?;
    if refs.is_empty() {
        return Err((INVALID_PARAMS, "`targets` must contain at least one build target".into()));
    }
    let primary = &refs[0];
    let variant = model.variant(primary).clone();
    let data = &params["data"];
    let module_dir =
        model.ws.module(&variant.module).map(|m| model.ws.root.join(&m.dir)).unwrap_or_else(|| model.ws.root.clone());

    match params["dataKind"].as_str() {
        Some("scala-attach-remote") => Ok((refs, DebugKind::AttachRemote)),
        Some("scala-main-class") => {
            let main = data["class"]
                .as_str()
                .map(str::to_string)
                .or_else(|| variant.main_class.clone())
                .ok_or_else(|| (INVALID_PARAMS, format!("{} has no `mainClass`; pass `data.class`", variant.id)))?;
            let args = strings(&data["arguments"]);
            let jvm_options = strip_echoed_jvm_opts(strings(&data["jvmOptions"]), &variant.jvm_options);
            let env = parse_env_pairs(&data["environmentVariables"]);
            Ok((refs, DebugKind::Main { variant, main, args, jvm_options, env, cwd: model.ws.root.clone() }))
        }
        Some("scala-test-suites") => {
            let classes = strings(data);
            let mut runs = Vec::new();
            if classes.is_empty() {
                runs.push(TestRun::default());
            } else {
                add_suites(&mut runs, classes, &[]);
            }
            let run = runs.into_iter().next().unwrap_or_default();
            Ok((refs, DebugKind::Test { variant, run, jvm_options: Vec::new(), env: Vec::new(), cwd: module_dir }))
        }
        Some("scala-test-suites-selection") => {
            let mut runs = Vec::new();
            for suite in data.pointer("/suites").and_then(Value::as_array).into_iter().flatten() {
                let tests = strings(&suite["tests"]);
                add_suites(&mut runs, suite["className"].as_str().map(str::to_string), &tests);
            }
            if runs.len() > 1 {
                return Err((
                    INVALID_PARAMS,
                    "cannot debug multiple test suites with distinct per-suite test filters in one session; start one debug session per suite selection".into(),
                ));
            }
            let run = runs.into_iter().next().unwrap_or_default();
            let jvm_options = strip_echoed_jvm_opts(strings(&data["jvmOptions"]), &variant.jvm_options);
            let env = parse_env_pairs(&data["environmentVariables"]);
            Ok((refs, DebugKind::Test { variant, run, jvm_options, env, cwd: module_dir }))
        }
        None if primary.test => Ok((
            refs,
            DebugKind::Test {
                variant,
                run: TestRun::default(),
                jvm_options: Vec::new(),
                env: Vec::new(),
                cwd: module_dir,
            },
        )),
        None => {
            let main = variant.main_class.clone().ok_or_else(|| {
                (INVALID_PARAMS, format!("{} has no `mainClass`; pass `dataKind: \"scala-main-class\"`", variant.id))
            })?;
            Ok((
                refs,
                DebugKind::Main {
                    variant,
                    main,
                    args: Vec::new(),
                    jvm_options: Vec::new(),
                    env: Vec::new(),
                    cwd: model.ws.root.clone(),
                },
            ))
        }
        Some(other) => Err((INVALID_PARAMS, format!("unsupported debugSession/start dataKind `{other}`"))),
    }
}

fn collect_source_roots(model: &Model, refs: &[TargetRef]) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut seen = BTreeSet::new();
    let add_variant = |v: &Variant, roots: &mut Vec<PathBuf>, seen: &mut BTreeSet<PathBuf>| {
        for d in v.sources.iter().chain(&v.test_sources) {
            let abs = model.ws.root.join(d);
            if seen.insert(abs.clone()) {
                roots.push(abs);
            }
        }
    };
    for r in refs {
        add_variant(model.variant(r), &mut roots, &mut seen);
    }
    for v in model.ws.variants() {
        add_variant(v, &mut roots, &mut seen);
    }
    roots
}

impl Server {
    pub(super) fn debug_session_start(
        self: &Arc<Self>,
        params: &Value,
        key: &str,
        flag: &Arc<AtomicBool>,
    ) -> Rpc<Value> {
        let initial_model = self.model_fresh()?;
        let (refs, kind) = parse_debug_request(&initial_model, params)?;

        let prepared = match &kind {
            DebugKind::AttachRemote => PreparedSession {
                kind,
                ws_root: initial_model.ws.root.clone(),
                source_roots: collect_source_roots(&initial_model, &refs),
                java_path: None,
                classpath: Vec::new(),
                test_classes_dir: None,
            },
            DebugKind::Main { .. } | DebugKind::Test { .. } => {
                let is_test = matches!(kind, DebugKind::Test { .. });
                let prepared_slot: Mutex<Option<PreparedSession>> = Mutex::new(None);
                let origin = params.get("originId").cloned().unwrap_or(Value::Null);
                let status = self.build(key, flag, &origin, "debug", |b| {
                    let (build_refs, build_kind) = parse_debug_request(b.model, params).map_err(|(_, m)| m)?;
                    let variants: BTreeSet<String> = build_refs.iter().map(|r| r.variant.clone()).collect();
                    let scope = compile::Scope { tests: is_test, runtime: true };
                    if !compile::compile(b.tc, &b.model.graph, &variants, scope, b.handle).map_err(|e| e.to_string())? {
                        return Ok(false);
                    }
                    let java = crate::worker::java().map_err(|e| e.to_string())?;
                    let (classpath, test_classes_dir) = match &build_kind {
                        DebugKind::Main { variant, .. } => {
                            (testing::runtime_classpath(b.tc, variant, false).map_err(|e| e.to_string())?, None)
                        }
                        DebugKind::Test { variant, .. } => {
                            let mut cp = testing::runner_classpath(b.tc).map_err(|e| e.to_string())?;
                            cp.extend(testing::runtime_classpath(b.tc, variant, true).map_err(|e| e.to_string())?);
                            (cp, Some(testing::test_classes_dir(&b.model.ws.root, &variant.id)))
                        }
                        DebugKind::AttachRemote => (Vec::new(), None),
                    };
                    *lock(&prepared_slot) = Some(PreparedSession {
                        kind: build_kind,
                        ws_root: b.model.ws.root.clone(),
                        source_roots: collect_source_roots(b.model, &build_refs),
                        java_path: Some(java.path),
                        classpath,
                        test_classes_dir,
                    });
                    Ok(true)
                })?;
                if flag.load(Ordering::SeqCst) {
                    return Err((super::REQUEST_CANCELLED, "request cancelled".into()));
                }
                if status != STATUS_OK {
                    return Err((INTERNAL_ERROR, "compilation failed; cannot start debug session".into()));
                }
                lock(&prepared_slot).take().ok_or_else(|| {
                    (INTERNAL_ERROR, "debug session preparation did not produce a launch target".into())
                })?
            }
        };

        // Per BSP 2.1.0 (`DebugSessionAddress`), standard clients connect to loopback TCP
        // `tcp://127.0.0.1:<port>` with unauthenticated DAP; bind loopback-only and accept a
        // single connection before closing the listener.
        let listener = TcpListener::bind("127.0.0.1:0").map_err(internal)?;
        let addr = listener.local_addr().map_err(internal)?;
        listener.set_nonblocking(true).map_err(internal)?;

        let handle = Arc::new(DebugSessionHandle {
            stop: Arc::new(AtomicBool::new(false)),
            child_pid: Arc::new(Mutex::new(None)),
            dap_stream: Arc::new(Mutex::new(None)),
            jdwp: Arc::new(Mutex::new(None)),
            attached: Arc::new(AtomicBool::new(false)),
        });
        {
            let mut reg = lock(&self.debug_sessions);
            if reg.closed || self.shutdown.load(Ordering::SeqCst) {
                return Err((INVALID_REQUEST, "the server is shutting down".into()));
            }
            if flag.load(Ordering::SeqCst) {
                return Err((super::REQUEST_CANCELLED, "request cancelled".into()));
            }
            reg.sessions.retain(|w| w.strong_count() > 0);
            reg.sessions.push(Arc::downgrade(&handle));
        }

        let req_flag = flag.clone();
        std::thread::spawn(move || {
            let deadline = Instant::now() + ACCEPT_TIMEOUT;
            let stream = loop {
                if handle.stop.load(Ordering::SeqCst) || req_flag.load(Ordering::SeqCst) || Instant::now() >= deadline {
                    return;
                }
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => return,
                }
            };
            drop(listener);
            let _ = stream.set_nonblocking(false);
            if let Ok(cloned) = stream.try_clone() {
                *lock(&handle.dap_stream) = Some(cloned);
            }
            if handle.stop.load(Ordering::SeqCst) {
                if let Some(s) = lock(&handle.dap_stream).take() {
                    let _ = s.shutdown(Shutdown::Both);
                }
                return;
            }
            serve_dap_session(stream, prepared, &handle);
        });

        Ok(json!({ "uri": format!("tcp://127.0.0.1:{}", addr.port()) }))
    }
}

// ---------------------------------------------------------------------------
// DAP Server
// ---------------------------------------------------------------------------

struct DapWriter {
    stream: Mutex<TcpStream>,
    seq: AtomicU64,
}

impl DapWriter {
    fn new(stream: TcpStream) -> Self {
        Self { stream: Mutex::new(stream), seq: AtomicU64::new(1) }
    }

    fn send(&self, msg: &Value) {
        let body = msg.to_string();
        let mut s = lock(&self.stream);
        let _ = write!(s, "Content-Length: {}\r\n\r\n{body}", body.len());
        let _ = s.flush();
    }

    fn response(&self, request_seq: u64, command: &str, body: Option<Value>) {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let mut msg = json!({
            "seq": seq,
            "type": "response",
            "request_seq": request_seq,
            "success": true,
            "command": command,
        });
        if let Some(b) = body {
            msg["body"] = b;
        }
        self.send(&msg);
    }

    fn error_response(&self, request_seq: u64, command: &str, message: &str) {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        self.send(&json!({
            "seq": seq,
            "type": "response",
            "request_seq": request_seq,
            "success": false,
            "command": command,
            "message": message,
        }));
    }

    fn event(&self, event: &str, body: Option<Value>) {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let mut msg = json!({
            "seq": seq,
            "type": "event",
            "event": event,
        });
        if let Some(b) = body {
            msg["body"] = b;
        }
        self.send(&msg);
    }

    fn output(&self, category: &str, text: &str) {
        self.event("output", Some(json!({ "category": category, "output": text })));
    }
}

#[derive(Clone)]
struct PendingBreakpoint {
    dap_id: i64,
    source_path: String,
    file_name: String,
    line: i32,
    jdwp_request_ids: Vec<i32>,
    /// `(class_id, method_id, code_index)` locations already bound so overlapping `all_classes`
    /// scans and `ClassPrepare` events never install duplicate JDWP breakpoint requests.
    bound_locations: BTreeSet<(u64, u64, u64)>,
    verified: bool,
}

#[derive(Clone)]
struct FrameRecord {
    thread_jdwp_id: u64,
    frame_jdwp_id: u64,
    class_jdwp_id: u64,
    method_jdwp_id: u64,
    code_index: u64,
}

struct DapState {
    breakpoints: HashMap<String, Vec<PendingBreakpoint>>,
    next_bp_id: AtomicI64,
    /// DAP thread id <-> JDWP thread id
    dap_to_jdwp_thread: HashMap<i64, u64>,
    jdwp_to_dap_thread: HashMap<u64, i64>,
    next_thread_id: i64,
    /// DAP frame id -> FrameRecord (also used as variablesReference for Locals scope)
    frames: HashMap<i64, FrameRecord>,
    next_frame_id: i64,
    active_step_request: Option<i32>,
    class_prepare_request: Option<i32>,
    /// True when JDWP delivered `VM_START` with `suspend_policy != 0` and it has not been resumed yet.
    startup_suspended: bool,
    /// True once DAP `configurationDone` has been received.
    configuration_done: bool,
}

impl DapState {
    fn new() -> Self {
        Self {
            breakpoints: HashMap::new(),
            next_bp_id: AtomicI64::new(1),
            dap_to_jdwp_thread: HashMap::new(),
            jdwp_to_dap_thread: HashMap::new(),
            next_thread_id: 1,
            frames: HashMap::new(),
            next_frame_id: 1000,
            active_step_request: None,
            class_prepare_request: None,
            startup_suspended: false,
            configuration_done: false,
        }
    }

    fn dap_thread_id(&mut self, jdwp_id: u64) -> i64 {
        if let Some(&id) = self.jdwp_to_dap_thread.get(&jdwp_id) {
            return id;
        }
        let id = self.next_thread_id;
        self.next_thread_id += 1;
        self.jdwp_to_dap_thread.insert(jdwp_id, id);
        self.dap_to_jdwp_thread.insert(id, jdwp_id);
        id
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionState {
    Idle,
    Launched,
    Attached,
}

fn read_dap_message(reader: &mut impl BufRead) -> io::Result<Option<Vec<u8>>> {
    let mut content_length: Option<usize> = None;
    let mut header_lines = 0usize;
    let mut line = Vec::new();
    loop {
        line.clear();
        let mut limited = reader.by_ref().take((MAX_DAP_HEADER_BYTES + 1) as u64);
        let n = limited.read_until(b'\n', &mut line)?;
        if n == 0 {
            return if header_lines == 0 {
                Ok(None)
            } else {
                Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated DAP headers"))
            };
        }
        if line.len() > MAX_DAP_HEADER_BYTES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "DAP header line exceeds limit"));
        }
        let trimmed = String::from_utf8_lossy(&line);
        let trimmed = trimmed.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        header_lines += 1;
        if header_lines > MAX_DAP_HEADER_LINES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "too many DAP headers"));
        }
        if let Some((name, val)) = trimmed.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            let parsed = val
                .trim()
                .parse::<usize>()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid DAP Content-Length"))?;
            if parsed > MAX_DAP_FRAME_BYTES {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "DAP frame exceeds size limit"));
            }
            content_length = Some(parsed);
        }
    }
    let len = content_length.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length"))?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    Ok(Some(body))
}

fn serve_dap_session(stream: TcpStream, prepared: PreparedSession, handle: &Arc<DebugSessionHandle>) {
    let Ok(write_stream) = stream.try_clone() else { return };
    let writer = Arc::new(DapWriter::new(write_stream));
    let state = Arc::new(Mutex::new(DapState::new()));
    let source_roots = Arc::new(prepared.source_roots.clone());
    let ws_root = Arc::new(prepared.ws_root.clone());

    let mut jdwp: Option<Arc<JdwpClient>> = None;
    let mut session_state = SessionState::Idle;
    let mut configuration_done_early = false;
    let mut leave_running = false;
    let mut reader = BufReader::new(stream);

    loop {
        if handle.stop.load(Ordering::SeqCst) {
            break;
        }
        let body = match read_dap_message(&mut reader) {
            Ok(Some(b)) => b,
            Ok(None) | Err(_) => break,
        };
        let Ok(msg) = serde_json::from_slice::<Value>(&body) else { continue };
        if msg["type"].as_str() != Some("request") {
            continue;
        }
        let req_seq = msg["seq"].as_u64().unwrap_or(0);
        let command = msg["command"].as_str().unwrap_or_default();
        let args = msg.get("arguments").cloned().unwrap_or(Value::Null);

        match command {
            "initialize" => {
                writer.response(
                    req_seq,
                    command,
                    Some(json!({
                        "supportsConfigurationDoneRequest": true,
                        "supportsFunctionBreakpoints": false,
                        "supportsConditionalBreakpoints": false,
                        "supportsTerminateRequest": true,
                        "supportsRestartRequest": false,
                        "supportsEvaluateForHovers": false,
                        "supportsSingleThreadExecutionRequests": false,
                    })),
                );
                writer.event("initialized", None);
            }
            "launch" => {
                if session_state != SessionState::Idle {
                    writer.error_response(req_seq, command, "debug session has already been launched or attached");
                    continue;
                }
                let no_debug = args["noDebug"].as_bool().unwrap_or(false);
                match launch_target(&prepared, no_debug, &writer, handle, &state, &source_roots, &ws_root) {
                    Ok(client) => {
                        if let Some(c) = &client {
                            let published = {
                                let mut slot = lock(&handle.jdwp);
                                if handle.stop.load(Ordering::SeqCst) {
                                    false
                                } else {
                                    *slot = Some(c.clone());
                                    true
                                }
                            };
                            if !published {
                                c.close();
                                if let Some(pid) = lock(&handle.child_pid).take() {
                                    kill_group(pid);
                                }
                                writer.error_response(req_seq, command, "debug session was stopped");
                                break;
                            }
                            bind_registered_breakpoints(c, &state, &writer, &source_roots, &ws_root);
                            if configuration_done_early {
                                let mut st = lock(&state);
                                st.configuration_done = true;
                                st.startup_suspended = false;
                                drop(st);
                                let _ = c.vm_resume();
                            }
                        }
                        session_state = SessionState::Launched;
                        jdwp = client;
                        writer.response(req_seq, command, None);
                    }
                    Err(e) => {
                        writer.error_response(req_seq, command, &e);
                    }
                }
            }
            "attach" => {
                if session_state != SessionState::Idle {
                    writer.error_response(req_seq, command, "debug session has already been launched or attached");
                    continue;
                }
                if !matches!(prepared.kind, DebugKind::AttachRemote) {
                    writer.error_response(
                        req_seq,
                        command,
                        "this debug session was created for launching a target; send DAP `launch`",
                    );
                    continue;
                }
                let host = args["hostName"].as_str().unwrap_or("127.0.0.1");
                let Some(port) = args["port"].as_u64().and_then(|p| u16::try_from(p).ok()) else {
                    writer.error_response(req_seq, command, "`attach` requires a valid `port`");
                    continue;
                };
                match connect_jdwp(host, port, &writer, &state, &source_roots, &ws_root) {
                    Ok(client) => {
                        let published = {
                            let mut slot = lock(&handle.jdwp);
                            if handle.stop.load(Ordering::SeqCst) {
                                false
                            } else {
                                handle.attached.store(true, Ordering::SeqCst);
                                *slot = Some(client.clone());
                                true
                            }
                        };
                        if !published {
                            let _ = client.dispose_bounded(Duration::from_millis(500));
                            client.close();
                            writer.error_response(req_seq, command, "debug session was stopped");
                            break;
                        }
                        session_state = SessionState::Attached;
                        bind_registered_breakpoints(&client, &state, &writer, &source_roots, &ws_root);
                        let resume_now = if configuration_done_early {
                            let mut st = lock(&state);
                            st.configuration_done = true;
                            std::mem::take(&mut st.startup_suspended)
                        } else {
                            false
                        };
                        if resume_now {
                            let _ = client.vm_resume();
                        }
                        jdwp = Some(client);
                        writer.response(req_seq, command, None);
                    }
                    Err(e) => {
                        writer.error_response(req_seq, command, &e);
                    }
                }
            }
            "setBreakpoints" => {
                let source_path = args
                    .pointer("/source/path")
                    .and_then(Value::as_str)
                    .or_else(|| args.pointer("/source/name").and_then(Value::as_str))
                    .unwrap_or_default()
                    .to_string();
                let file_name =
                    Path::new(&source_path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let requested_lines: Vec<i32> = args["breakpoints"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|b| b["line"].as_i64().and_then(|n| i32::try_from(n).ok()))
                    .collect();

                // Clear old JDWP breakpoint requests for this source file.
                let old_req_ids: Vec<i32> = {
                    let mut st = lock(&state);
                    st.breakpoints
                        .remove(&source_path)
                        .unwrap_or_default()
                        .into_iter()
                        .flat_map(|bp| bp.jdwp_request_ids)
                        .collect()
                };
                if let Some(client) = &jdwp {
                    for id in old_req_ids {
                        let _ = client.clear_event_request(JDWP_EVENT_BREAKPOINT, id);
                    }
                }

                let bps: Vec<PendingBreakpoint> = requested_lines
                    .into_iter()
                    .map(|line| {
                        let dap_id = lock(&state).next_bp_id.fetch_add(1, Ordering::Relaxed);
                        PendingBreakpoint {
                            dap_id,
                            source_path: source_path.clone(),
                            file_name: file_name.clone(),
                            line,
                            jdwp_request_ids: Vec::new(),
                            bound_locations: BTreeSet::new(),
                            verified: false,
                        }
                    })
                    .collect();

                // Publish pending breakpoints BEFORE scanning loaded classes so any overlapping
                // ClassPrepare event sees them immediately; `bound_locations` prevents duplicates.
                let has_bps = !bps.is_empty();
                lock(&state).breakpoints.insert(source_path.clone(), bps);

                if let Some(client) = &jdwp
                    && has_bps
                {
                    ensure_class_prepare_request(client, &state);
                    let classes = client.all_classes().unwrap_or_default();
                    let mut st = lock(&state);
                    if let Some(bps) = st.breakpoints.get_mut(&source_path) {
                        for (ref_tag, class_id, sig) in classes {
                            let _ = bind_breakpoints_for_class(
                                client,
                                ref_tag,
                                class_id,
                                Some(&sig),
                                bps,
                                &source_roots,
                                &ws_root,
                            );
                        }
                    }
                }

                let reply_bps: Vec<Value> = lock(&state)
                    .breakpoints
                    .get(&source_path)
                    .into_iter()
                    .flatten()
                    .map(|bp| {
                        json!({
                            "id": bp.dap_id,
                            "verified": bp.verified,
                            "line": bp.line,
                        })
                    })
                    .collect();
                writer.response(req_seq, command, Some(json!({ "breakpoints": reply_bps })));
            }
            "setExceptionBreakpoints" => {
                writer.response(req_seq, command, Some(json!({ "breakpoints": [] })));
            }
            "configurationDone" => {
                writer.response(req_seq, command, None);
                if session_state == SessionState::Idle {
                    configuration_done_early = true;
                } else {
                    let consume_startup = {
                        let mut st = lock(&state);
                        st.configuration_done = true;
                        std::mem::take(&mut st.startup_suspended)
                    };
                    if let Some(client) = &jdwp
                        && (session_state == SessionState::Launched
                            || (session_state == SessionState::Attached && consume_startup))
                    {
                        let _ = client.vm_resume();
                    }
                }
            }
            "threads" => {
                let threads = if let Some(client) = &jdwp {
                    match client.all_threads() {
                        Ok(ids) => {
                            let mut st = lock(&state);
                            ids.into_iter()
                                .map(|tid| {
                                    let dap_id = st.dap_thread_id(tid);
                                    let name = client.thread_name(tid).unwrap_or_else(|_| format!("Thread-{dap_id}"));
                                    json!({ "id": dap_id, "name": name })
                                })
                                .collect()
                        }
                        Err(_) => vec![json!({ "id": 1, "name": "main" })],
                    }
                } else {
                    vec![json!({ "id": 1, "name": "main" })]
                };
                writer.response(req_seq, command, Some(json!({ "threads": threads })));
            }
            "stackTrace" => {
                let thread_id = args["threadId"].as_i64().unwrap_or(1);
                let start_frame = args["startFrame"].as_i64().unwrap_or(0) as i32;
                let levels = args["levels"].as_i64().unwrap_or(20) as i32;
                let (frames, total) = if let Some(client) = &jdwp {
                    build_stack_frames(client, &state, thread_id, start_frame, levels, &source_roots, &ws_root)
                } else {
                    (Vec::new(), 0)
                };
                writer.response(req_seq, command, Some(json!({ "stackFrames": frames, "totalFrames": total })));
            }
            "scopes" => {
                let frame_id = args["frameId"].as_i64().unwrap_or(0);
                let scopes = if lock(&state).frames.contains_key(&frame_id) {
                    vec![json!({
                        "name": "Locals",
                        "variablesReference": frame_id,
                        "expensive": false,
                    })]
                } else {
                    Vec::new()
                };
                writer.response(req_seq, command, Some(json!({ "scopes": scopes })));
            }
            "variables" => {
                let var_ref = args["variablesReference"].as_i64().unwrap_or(0);
                let variables =
                    if let Some(client) = &jdwp { read_frame_variables(client, &state, var_ref) } else { Vec::new() };
                writer.response(req_seq, command, Some(json!({ "variables": variables })));
            }
            "continue" => {
                {
                    let mut st = lock(&state);
                    st.frames.clear();
                    st.configuration_done = true;
                    st.startup_suspended = false;
                }
                if let Some(client) = &jdwp {
                    clear_step_request(client, &state);
                    let _ = client.vm_resume();
                }
                writer.response(req_seq, command, Some(json!({ "allThreadsContinued": true })));
            }
            "next" | "stepIn" | "stepOut" => {
                let thread_id = args["threadId"].as_i64().unwrap_or(1);
                let depth = match command {
                    "stepIn" => 0i32,
                    "next" => 1i32,
                    _ => 2i32,
                };
                if let Some(client) = &jdwp {
                    clear_step_request(client, &state);
                    let Some(tid) = lock(&state).dap_to_jdwp_thread.get(&thread_id).copied() else {
                        writer.error_response(req_seq, command, &format!("unknown threadId `{thread_id}`"));
                        continue;
                    };
                    match client.set_single_step(tid, 1, depth) {
                        Ok(req_id) => {
                            {
                                let mut st = lock(&state);
                                st.active_step_request = Some(req_id);
                                st.frames.clear();
                            }
                            if let Err(e) = client.vm_resume() {
                                clear_step_request(client, &state);
                                writer.error_response(req_seq, command, &e);
                                continue;
                            }
                        }
                        Err(e) => {
                            writer.error_response(req_seq, command, &e);
                            continue;
                        }
                    }
                }
                writer.response(req_seq, command, None);
            }
            "pause" => {
                let thread_id = args["threadId"].as_i64().unwrap_or(1);
                if let Some(client) = &jdwp {
                    let _ = client.vm_suspend();
                    writer.response(req_seq, command, None);
                    writer.event(
                        "stopped",
                        Some(json!({ "reason": "pause", "threadId": thread_id, "allThreadsStopped": true })),
                    );
                } else {
                    writer.response(req_seq, command, None);
                }
            }
            "terminate" | "disconnect" => {
                let default_terminate = session_state == SessionState::Launched;
                let terminate_debuggee = args["terminateDebuggee"].as_bool().unwrap_or(default_terminate);
                if terminate_debuggee {
                    if let Some(pid) = lock(&handle.child_pid).take() {
                        kill_group(pid);
                    }
                } else {
                    leave_running = true;
                    // Relinquish ownership of the child PID so a concurrent BSP shutdown will not
                    // kill a process the client asked to leave running.
                    lock(&handle.child_pid).take();
                    if let Some(client) = jdwp.take() {
                        *lock(&handle.jdwp) = None;
                        let _ = client.dispose_bounded(Duration::from_secs(2));
                        client.close();
                    }
                }
                writer.response(req_seq, command, None);
                writer.event("terminated", None);
                break;
            }
            _ => {
                writer.error_response(req_seq, command, &format!("unsupported DAP request `{command}`"));
            }
        }
    }

    // Release any remaining JDWP connection cleanly without killing an attached or detached JVM.
    let remaining_jdwp = jdwp.take().or_else(|| lock(&handle.jdwp).take());
    if session_state == SessionState::Launched
        && !leave_running
        && let Some(pid) = lock(&handle.child_pid).take()
    {
        kill_group(pid);
    }
    if let Some(client) = remaining_jdwp {
        if session_state == SessionState::Attached || leave_running {
            let _ = client.dispose_bounded(Duration::from_millis(500));
        }
        client.close();
    }
    let _ = lock(&handle.dap_stream).take();
}

fn launch_target(
    prepared: &PreparedSession,
    no_debug: bool,
    writer: &Arc<DapWriter>,
    handle: &Arc<DebugSessionHandle>,
    state: &Arc<Mutex<DapState>>,
    source_roots: &Arc<Vec<PathBuf>>,
    ws_root: &Arc<PathBuf>,
) -> Result<Option<Arc<JdwpClient>>, String> {
    let java_path = prepared.java_path.as_ref().ok_or_else(|| "cannot launch without a JDK".to_string())?;
    let joined_cp = std::env::join_paths(&prepared.classpath).map_err(|e| e.to_string())?;
    let jdwp_opt = (!no_debug).then(|| testing::jdwp_agent_option(0, true));

    let (mut cmd, test_run_request, display_name) = match &prepared.kind {
        DebugKind::Main { variant, main, args, jvm_options, env, cwd } => {
            let mut cmd = Command::new(java_path);
            cmd.args(&variant.jvm_options);
            cmd.args(jvm_options);
            if let Some(opt) = &jdwp_opt {
                cmd.arg(opt);
            }
            cmd.arg("-cp").arg(&joined_cp).arg(main).args(args);
            cmd.envs(variant.env.iter()).envs(env.iter().cloned()).current_dir(cwd);
            cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
            (cmd, None, main.clone())
        }
        DebugKind::Test { variant, run, jvm_options, env, cwd } => {
            let mut cmd = Command::new(java_path);
            cmd.args(&variant.jvm_options);
            cmd.args(jvm_options);
            if let Some(opt) = &jdwp_opt {
                cmd.arg(opt);
            }
            cmd.arg("-cp").arg(&joined_cp).arg("scpm.testrunner.Main");
            cmd.envs(variant.env.iter()).envs(env.iter().cloned()).current_dir(cwd);
            cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
            let test_dir =
                prepared.test_classes_dir.clone().ok_or_else(|| "missing test classes directory".to_string())?;
            let params = RunParams {
                target: variant.id.clone(),
                test_classes_dirs: vec![test_dir],
                frameworks: Vec::new(),
                filters: run.suites.clone(),
                test_names: run.tests.clone(),
            };
            let req = json!({ "id": 1, "method": "run", "params": params }).to_string();
            (cmd, Some(req), format!("{} (test)", variant.id))
        }
        DebugKind::AttachRemote => {
            return Err("this debug session was created for `scala-attach-remote`; send DAP `attach`".into());
        }
    };

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    if handle.stop.load(Ordering::SeqCst) {
        return Err("debug session was stopped".into());
    }
    let mut child: Child = cmd.spawn().map_err(|e| format!("cannot start java: {e}"))?;
    let pid = child.id();
    *lock(&handle.child_pid) = Some(pid);
    if handle.stop.load(Ordering::SeqCst) {
        kill_group(pid);
        let _ = child.wait();
        let mut slot = lock(&handle.child_pid);
        if *slot == Some(pid) {
            *slot = None;
        }
        return Err("debug session was stopped".into());
    }

    // Write the test runner request asynchronously so a large request cannot block the DAP loop
    // while the JVM is suspended in JDWP, and hold stdin open until the child exits so
    // `scpm.testrunner.Main`'s `exitWhenParentGoes` watchdog stays alive.
    let (stdin_done_tx, stdin_done_rx) = mpsc::channel::<()>();
    if let Some(req) = test_run_request
        && let Some(mut stdin) = child.stdin.take()
    {
        let writer = writer.clone();
        std::thread::spawn(move || {
            if let Err(e) = writeln!(stdin, "{req}").and_then(|()| stdin.flush()) {
                writer.output("stderr", &format!("failed to send test request to test runner: {e}\n"));
            }
            let _ = stdin_done_rx.recv();
            drop(stdin);
        });
    }

    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");

    let (port_tx, port_rx) = mpsc::channel::<u16>();
    let (out_done_tx, out_done_rx) = mpsc::channel::<()>();
    let (err_done_tx, err_done_rx) = mpsc::channel::<()>();
    let is_test = matches!(prepared.kind, DebugKind::Test { .. });
    {
        let writer = writer.clone();
        std::thread::spawn(move || {
            let mut port_tx = Some(port_tx);
            for line in BufReader::new(stdout).split(b'\n') {
                let Ok(line) = line else { break };
                let text = String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(&line)).into_owned();
                if let Some(port) = parse_jdwp_listening_port(&text) {
                    if let Some(tx) = port_tx.take() {
                        let _ = tx.send(port);
                    }
                    continue;
                }
                if is_test {
                    forward_test_runner_line(&writer, &text);
                } else {
                    writer.output("stdout", &format!("{text}\n"));
                }
            }
            let _ = out_done_tx.send(());
        });
    }
    {
        let writer = writer.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).split(b'\n') {
                let Ok(line) = line else { break };
                let text = String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(&line)).into_owned();
                writer.output("stderr", &format!("{text}\n"));
            }
            let _ = err_done_tx.send(());
        });
    }

    // Monitor child exit, immediately clear process ownership once reaped, drain stdout/stderr
    // readers (bounded), and emit DAP `exited` + `terminated`.
    {
        let writer = writer.clone();
        let child_pid = handle.child_pid.clone();
        std::thread::spawn(move || {
            let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
            {
                let mut slot = lock(&child_pid);
                if *slot == Some(pid) {
                    *slot = None;
                }
            }
            drop(stdin_done_tx);
            let deadline = Instant::now() + OUTPUT_DRAIN_TIMEOUT;
            let _ = out_done_rx.recv_timeout(deadline.saturating_duration_since(Instant::now()));
            let _ = err_done_rx.recv_timeout(deadline.saturating_duration_since(Instant::now()));
            writer.event("exited", Some(json!({ "exitCode": code })));
            writer.event("terminated", None);
        });
    }

    writer.event(
        "process",
        Some(json!({
            "name": display_name,
            "systemProcessId": pid,
            "isLocalProcess": true,
            "startMethod": "launch",
        })),
    );

    if no_debug {
        return Ok(None);
    }

    let jdwp_port = match port_rx.recv_timeout(JDWP_READY_TIMEOUT) {
        Ok(p) => p,
        Err(_) => {
            kill_group(pid);
            let mut slot = lock(&handle.child_pid);
            if *slot == Some(pid) {
                *slot = None;
            }
            return Err("timed out waiting for the JVM JDWP debug agent to start listening".to_string());
        }
    };
    match connect_jdwp("127.0.0.1", jdwp_port, writer, state, source_roots, ws_root) {
        Ok(client) => Ok(Some(client)),
        Err(e) => {
            kill_group(pid);
            let mut slot = lock(&handle.child_pid);
            if *slot == Some(pid) {
                *slot = None;
            }
            Err(e)
        }
    }
}

fn parse_jdwp_listening_port(line: &str) -> Option<u16> {
    let rest = line.strip_prefix("Listening for transport dt_socket at address:")?.trim();
    let port_str = rest.rsplit(':').next().unwrap_or(rest);
    port_str.parse::<u16>().ok()
}

fn forward_test_runner_line(writer: &DapWriter, line: &str) {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        writer.output("stdout", &format!("{line}\n"));
        return;
    };
    if v["method"].as_str() == Some("event") {
        let p = &v["params"];
        match p["t"].as_str() {
            Some("test.case") => {
                let suite = p["suite"].as_str().unwrap_or_default();
                let name = p["name"].as_str().unwrap_or_default();
                let status = p["status"].as_str().unwrap_or_default();
                writer.output("console", &format!("[test] {suite}.{name}: {status}\n"));
                if let Some(msg) = p.pointer("/failure/message").and_then(Value::as_str) {
                    writer.output("stderr", &format!("  {msg}\n"));
                }
            }
            Some("log") => {
                let cat = if p["level"].as_str() == Some("error") { "stderr" } else { "stdout" };
                if let Some(msg) = p["message"].as_str() {
                    writer.output(cat, &format!("{msg}\n"));
                }
            }
            _ => {}
        }
    } else if let Some(res) = v.get("result") {
        let status = res["status"].as_str().unwrap_or("ok");
        let passed = res["passed"].as_u64().unwrap_or(0);
        let failed = res["failed"].as_u64().unwrap_or(0);
        let skipped = res["skipped"].as_u64().unwrap_or(0);
        let cat = if status == "ok" { "console" } else { "stderr" };
        writer
            .output(cat, &format!("[test] finished ({status}): {passed} passed, {failed} failed, {skipped} skipped\n"));
        if let Some(msg) = res["message"].as_str()
            && !msg.is_empty()
        {
            writer.output("stderr", &format!("[test] {msg}\n"));
        }
    } else if let Some(err) = v.get("error") {
        let msg = err["message"].as_str().unwrap_or("test runner error");
        writer.output("stderr", &format!("[test] error: {msg}\n"));
    }
}

fn connect_jdwp(
    host: &str,
    port: u16,
    writer: &Arc<DapWriter>,
    state: &Arc<Mutex<DapState>>,
    source_roots: &Arc<Vec<PathBuf>>,
    ws_root: &Arc<PathBuf>,
) -> Result<Arc<JdwpClient>, String> {
    let (client, event_rx, startup_suspended) = JdwpClient::connect(host, port)?;
    if startup_suspended {
        lock(state).startup_suspended = true;
    }
    let client = Arc::new(client);
    // Dedicated JDWP event-dispatch thread (separate from JDWP reader thread to prevent deadlocks).
    let ev_client = client.clone();
    let ev_writer = writer.clone();
    let ev_state = state.clone();
    let ev_roots = source_roots.clone();
    let ev_ws = ws_root.clone();
    std::thread::spawn(move || {
        while let Ok(composite) = event_rx.recv() {
            handle_jdwp_composite(&ev_client, &ev_writer, &ev_state, &ev_roots, &ev_ws, composite);
        }
    });
    Ok(client)
}

fn ensure_class_prepare_request(client: &JdwpClient, state: &Mutex<DapState>) {
    let already = lock(state).class_prepare_request.is_some();
    if !already && let Ok(req_id) = client.set_class_prepare() {
        lock(state).class_prepare_request = Some(req_id);
    }
}

fn clear_step_request(client: &JdwpClient, state: &Mutex<DapState>) {
    let id = lock(state).active_step_request.take();
    if let Some(id) = id {
        let _ = client.clear_event_request(JDWP_EVENT_SINGLE_STEP, id);
    }
}

fn bind_registered_breakpoints(
    client: &JdwpClient,
    state: &Mutex<DapState>,
    writer: &DapWriter,
    source_roots: &[PathBuf],
    ws_root: &Path,
) {
    let has_any = lock(state).breakpoints.values().any(|bps| !bps.is_empty());
    if !has_any {
        return;
    }
    ensure_class_prepare_request(client, state);
    let classes = client.all_classes().unwrap_or_default();
    let mut changed = Vec::new();
    {
        let mut st = lock(state);
        for bps in st.breakpoints.values_mut() {
            if !bps.is_empty() {
                for &(ref_tag, class_id, ref sig) in &classes {
                    changed.extend(bind_breakpoints_for_class(
                        client,
                        ref_tag,
                        class_id,
                        Some(sig),
                        bps,
                        source_roots,
                        ws_root,
                    ));
                }
            }
        }
    }
    for (dap_id, line) in changed {
        writer.event(
            "breakpoint",
            Some(json!({
                "reason": "changed",
                "breakpoint": { "id": dap_id, "verified": true, "line": line },
            })),
        );
    }
}

fn paths_match(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn breakpoint_matches_class(
    bp: &PendingBreakpoint,
    source_file: &str,
    class_name: Option<&str>,
    resolved_source: Option<&Path>,
) -> bool {
    if bp.file_name != source_file {
        return false;
    }
    let bp_path = Path::new(&bp.source_path);
    if let Some(resolved) = resolved_source {
        return paths_match(bp_path, resolved);
    }
    // If we couldn't resolve the class to a file in workspace source roots, compare package path
    // suffix when the class has a package so `a/Main.scala` never matches `b/Main.scala`.
    if let Some(pkg) = class_name.and_then(|c| c.rsplit_once('.').map(|(p, _)| p)) {
        let mut suffix = PathBuf::new();
        for seg in pkg.split('.') {
            suffix.push(seg);
        }
        suffix.push(source_file);
        if bp_path.components().count() > 1 {
            return bp_path.ends_with(&suffix);
        }
    }
    bp_path.components().count() <= 1
}

fn bind_breakpoints_for_class(
    client: &JdwpClient,
    ref_tag: u8,
    class_id: u64,
    known_sig: Option<&str>,
    bps: &mut [PendingBreakpoint],
    source_roots: &[PathBuf],
    ws_root: &Path,
) -> Vec<(i64, i32)> {
    let Ok(source_file) = client.source_file(class_id) else {
        return Vec::new();
    };
    if !bps.iter().any(|bp| bp.file_name == source_file) {
        return Vec::new();
    }
    let owned_sig = if known_sig.is_none() { client.class_signature(class_id).ok() } else { None };
    let class_name = known_sig.or(owned_sig.as_deref()).map(jvm_signature_to_class);
    let resolved_source =
        class_name.as_deref().and_then(|cn| resolve_source_path(source_roots, ws_root, cn, &source_file));
    let matching_indices: Vec<usize> = bps
        .iter()
        .enumerate()
        .filter(|(_, bp)| breakpoint_matches_class(bp, &source_file, class_name.as_deref(), resolved_source.as_deref()))
        .map(|(i, _)| i)
        .collect();
    if matching_indices.is_empty() {
        return Vec::new();
    }
    let Ok(methods) = client.methods(class_id) else {
        return Vec::new();
    };
    let mut newly_verified = Vec::new();
    for (method_id, _name, _sig) in methods {
        let Ok(lines) = client.line_table(class_id, method_id) else { continue };
        for &idx in &matching_indices {
            let requested = bps[idx].line;
            if let Some(&(code_index, actual_line)) = lines.iter().find(|(_, ln)| *ln == requested)
                && !bps[idx].bound_locations.contains(&(class_id, method_id, code_index))
                && let Ok(req_id) = client.set_breakpoint(ref_tag, class_id, method_id, code_index)
            {
                bps[idx].bound_locations.insert((class_id, method_id, code_index));
                bps[idx].jdwp_request_ids.push(req_id);
                if !bps[idx].verified {
                    bps[idx].verified = true;
                    bps[idx].line = actual_line;
                    newly_verified.push((bps[idx].dap_id, actual_line));
                }
            }
        }
    }
    newly_verified
}

fn handle_jdwp_composite(
    client: &JdwpClient,
    writer: &DapWriter,
    state: &Mutex<DapState>,
    source_roots: &[PathBuf],
    ws_root: &Path,
    composite: JdwpCompositeEvent,
) {
    let mut should_resume = false;
    let mut stopped_reason: Option<(&'static str, u64)> = None;

    for ev in composite.events {
        match ev {
            JdwpEvent::ClassPrepare { ref_tag, class_id } => {
                let mut changed = Vec::new();
                {
                    let mut st = lock(state);
                    for bps in st.breakpoints.values_mut() {
                        changed.extend(bind_breakpoints_for_class(
                            client,
                            ref_tag,
                            class_id,
                            None,
                            bps,
                            source_roots,
                            ws_root,
                        ));
                    }
                }
                for (dap_id, line) in changed {
                    writer.event(
                        "breakpoint",
                        Some(json!({
                            "reason": "changed",
                            "breakpoint": { "id": dap_id, "verified": true, "line": line },
                        })),
                    );
                }
                should_resume = true;
            }
            JdwpEvent::Breakpoint { thread_id } => {
                stopped_reason = Some(("breakpoint", thread_id));
            }
            JdwpEvent::SingleStep { thread_id, request_id } => {
                let mut st = lock(state);
                if st.active_step_request == Some(request_id) {
                    st.active_step_request = None;
                }
                drop(st);
                let _ = client.clear_event_request(JDWP_EVENT_SINGLE_STEP, request_id);
                stopped_reason = Some(("step", thread_id));
            }
            JdwpEvent::VmStart => {
                // Keep the VM suspended until DAP `configurationDone` arrives; if `configurationDone`
                // already completed before `VM_START` was delivered, release the startup suspension now.
                if composite.suspend_policy != 0 {
                    let mut st = lock(state);
                    if st.configuration_done {
                        should_resume = true;
                    } else {
                        st.startup_suspended = true;
                    }
                }
            }
            JdwpEvent::VmDeath => {
                writer.event("terminated", None);
            }
            JdwpEvent::Other => {
                should_resume = true;
            }
        }
    }

    if let Some((reason, tid)) = stopped_reason {
        let dap_tid = lock(state).dap_thread_id(tid);
        writer.event(
            "stopped",
            Some(json!({
                "reason": reason,
                "threadId": dap_tid,
                "allThreadsStopped": true,
            })),
        );
    } else if should_resume && composite.suspend_policy != 0 {
        let _ = client.vm_resume();
    }
}

fn build_stack_frames(
    client: &JdwpClient,
    state: &Mutex<DapState>,
    dap_thread_id: i64,
    start_frame: i32,
    levels: i32,
    source_roots: &[PathBuf],
    ws_root: &Path,
) -> (Vec<Value>, usize) {
    let Some(jdwp_tid) = lock(state).dap_to_jdwp_thread.get(&dap_thread_id).copied() else {
        return (Vec::new(), 0);
    };
    let Ok(mut raw_frames) = client.thread_frames(jdwp_tid, start_frame, -1) else {
        return (Vec::new(), 0);
    };
    let total = raw_frames.len().saturating_add(usize::try_from(start_frame).unwrap_or(0));
    if levels > 0 {
        raw_frames.truncate(levels as usize);
    }
    let mut out = Vec::new();
    for rf in raw_frames {
        let sig = client.class_signature(rf.class_id).unwrap_or_default();
        let class_name = jvm_signature_to_class(&sig);
        let method_name = client
            .methods(rf.class_id)
            .ok()
            .and_then(|ms| ms.into_iter().find(|(id, _, _)| *id == rf.method_id).map(|(_, name, _)| name))
            .unwrap_or_else(|| "<method>".into());
        let line = client
            .line_table(rf.class_id, rf.method_id)
            .ok()
            .and_then(|table| line_for_code_index(&table, rf.code_index))
            .unwrap_or(0);
        let source_file = client.source_file(rf.class_id).ok();
        let source = source_file.as_deref().map(|sf| {
            let resolved = resolve_source_path(source_roots, ws_root, &class_name, sf);
            match resolved {
                Some(p) => json!({ "name": sf, "path": p.to_string_lossy() }),
                None => json!({ "name": sf }),
            }
        });
        let frame_dap_id = {
            let mut st = lock(state);
            let id = st.next_frame_id;
            st.next_frame_id += 1;
            st.frames.insert(
                id,
                FrameRecord {
                    thread_jdwp_id: jdwp_tid,
                    frame_jdwp_id: rf.frame_id,
                    class_jdwp_id: rf.class_id,
                    method_jdwp_id: rf.method_id,
                    code_index: rf.code_index,
                },
            );
            id
        };
        let mut frame = json!({
            "id": frame_dap_id,
            "name": format!("{class_name}.{method_name}"),
            "line": line,
            "column": 1,
        });
        if let Some(src) = source {
            frame["source"] = src;
        }
        out.push(frame);
    }
    (out, total)
}

fn read_frame_variables(client: &JdwpClient, state: &Mutex<DapState>, frame_dap_id: i64) -> Vec<Value> {
    let Some(frame) = lock(state).frames.get(&frame_dap_id).cloned() else {
        return Vec::new();
    };
    let Ok(slots) = client.variable_table(frame.class_jdwp_id, frame.method_jdwp_id) else {
        return Vec::new();
    };
    let active: Vec<_> = slots
        .into_iter()
        .filter(|s| {
            let start = s.code_index;
            let end = start.saturating_add(u64::from(s.length));
            frame.code_index >= start && frame.code_index < end
        })
        .collect();
    if active.is_empty() {
        return Vec::new();
    }
    let query: Vec<(i32, u8)> =
        active.iter().map(|s| (s.slot, s.signature.as_bytes().first().copied().unwrap_or(b'L'))).collect();
    let Ok(values) = client.frame_get_values(frame.thread_jdwp_id, frame.frame_jdwp_id, &query) else {
        return Vec::new();
    };
    active
        .into_iter()
        .zip(values)
        .map(|(slot, val)| {
            let rendered = format_jdwp_value(client, &val);
            json!({
                "name": slot.name,
                "value": rendered,
                "type": jvm_signature_to_class(&slot.signature),
                "variablesReference": 0,
            })
        })
        .collect()
}

fn line_for_code_index(table: &[(u64, i32)], code_index: u64) -> Option<i32> {
    table.iter().filter(|(ci, _)| *ci <= code_index).max_by_key(|(ci, _)| *ci).map(|(_, ln)| *ln)
}

fn jvm_signature_to_class(sig: &str) -> String {
    match sig {
        "B" => "byte".into(),
        "C" => "char".into(),
        "D" => "double".into(),
        "F" => "float".into(),
        "I" => "int".into(),
        "J" => "long".into(),
        "S" => "short".into(),
        "Z" => "boolean".into(),
        "V" => "void".into(),
        s if s.starts_with('L') && s.ends_with(';') => s[1..s.len() - 1].replace('/', "."),
        s if let Some(inner) = s.strip_prefix('[') => format!("{}[]", jvm_signature_to_class(inner)),
        other => other.to_string(),
    }
}

fn resolve_source_path(
    source_roots: &[PathBuf],
    ws_root: &Path,
    class_name: &str,
    source_file: &str,
) -> Option<PathBuf> {
    let pkg_parts: Option<Vec<&str>> = class_name.rsplit_once('.').map(|(pkg, _)| pkg.split('.').collect());
    // First search ALL roots for the exact package-qualified path before any basename fallback.
    if let Some(parts) = &pkg_parts {
        for root in source_roots {
            let mut candidate = root.clone();
            for seg in parts {
                candidate.push(seg);
            }
            candidate.push(source_file);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    for root in source_roots {
        let direct = root.join(source_file);
        if direct.is_file() {
            return Some(direct);
        }
    }
    for root in source_roots {
        if !root.is_dir() {
            continue;
        }
        for entry in ignore::WalkBuilder::new(root).standard_filters(false).build().flatten() {
            if entry.path().is_file() && entry.file_name().to_str() == Some(source_file) {
                return Some(entry.path().to_path_buf());
            }
        }
    }
    let fallback = ws_root.join(source_file);
    fallback.is_file().then_some(fallback)
}

// ---------------------------------------------------------------------------
// Minimal JDWP Wire Client (JVM Tool Interface / JDWP 1.0)
// ---------------------------------------------------------------------------

const JDWP_HANDSHAKE: &[u8; 14] = b"JDWP-Handshake";
const JDWP_FLAG_REPLY: u8 = 0x80;
const JDWP_EVENT_SINGLE_STEP: u8 = 1;
const JDWP_EVENT_BREAKPOINT: u8 = 2;
const JDWP_EVENT_CLASS_PREPARE: u8 = 8;
const JDWP_EVENT_VM_START: u8 = 90;
const JDWP_EVENT_VM_DEATH: u8 = 99;
const JDWP_SUSPEND_ALL: u8 = 2;

#[derive(Clone, Copy)]
struct IdSizes {
    method: usize,
    object: usize,
    ref_type: usize,
    frame: usize,
}

struct JdwpReply {
    error_code: u16,
    data: Vec<u8>,
}

enum JdwpEvent {
    ClassPrepare { ref_tag: u8, class_id: u64 },
    Breakpoint { thread_id: u64 },
    SingleStep { thread_id: u64, request_id: i32 },
    VmStart,
    VmDeath,
    Other,
}

struct JdwpCompositeEvent {
    suspend_policy: u8,
    events: Vec<JdwpEvent>,
}

struct RawFrame {
    frame_id: u64,
    class_id: u64,
    method_id: u64,
    code_index: u64,
}

struct VariableSlot {
    code_index: u64,
    name: String,
    signature: String,
    length: u32,
    slot: i32,
}

enum JdwpValue {
    Byte(i8),
    Char(u16),
    Float(f32),
    Double(f64),
    Int(i32),
    Long(i64),
    Short(i16),
    Boolean(bool),
    StringObj(u64),
    Object(u64),
    Null,
    Unknown(u8),
}

fn format_jdwp_value(client: &JdwpClient, v: &JdwpValue) -> String {
    match v {
        JdwpValue::Byte(b) => b.to_string(),
        JdwpValue::Char(c) => {
            char::from_u32(u32::from(*c)).map(|ch| format!("'{ch}'")).unwrap_or_else(|| c.to_string())
        }
        JdwpValue::Float(f) => f.to_string(),
        JdwpValue::Double(d) => d.to_string(),
        JdwpValue::Int(i) => i.to_string(),
        JdwpValue::Long(l) => l.to_string(),
        JdwpValue::Short(s) => s.to_string(),
        JdwpValue::Boolean(b) => b.to_string(),
        JdwpValue::Null => "null".into(),
        JdwpValue::StringObj(0) | JdwpValue::Object(0) => "null".into(),
        JdwpValue::StringObj(id) => {
            client.string_value(*id).map(|s| format!("{s:?}")).unwrap_or_else(|_| format!("String@{id:x}"))
        }
        JdwpValue::Object(id) => client
            .object_type_signature(*id)
            .map(|sig| format!("{}@{id:x}", jvm_signature_to_class(&sig)))
            .unwrap_or_else(|_| format!("Object@{id:x}")),
        JdwpValue::Unknown(tag) => format!("<tag {tag}>"),
    }
}

struct JdwpClient {
    writer: Mutex<TcpStream>,
    /// Separate cloned socket handle so `close()` can shut down I/O without waiting for `writer`.
    control: TcpStream,
    next_id: AtomicU32,
    pending: Arc<Mutex<HashMap<u32, mpsc::Sender<JdwpReply>>>>,
    sizes: IdSizes,
}

impl JdwpClient {
    fn connect(host: &str, port: u16) -> Result<(Self, mpsc::Receiver<JdwpCompositeEvent>, bool), String> {
        let addrs: Vec<_> = (host, port)
            .to_socket_addrs()
            .map_err(|e| format!("cannot resolve JDWP address {host}:{port}: {e}"))?
            .collect();
        if addrs.is_empty() {
            return Err(format!("could not resolve JDWP address {host}:{port}"));
        }
        let mut stream = None;
        let deadline = Instant::now() + Duration::from_secs(10);
        'retry: while Instant::now() < deadline {
            for addr in &addrs {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break 'retry;
                }
                let attempt = remaining.min(Duration::from_secs(2));
                if let Ok(s) = TcpStream::connect_timeout(addr, attempt) {
                    stream = Some(s);
                    break 'retry;
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let mut stream = stream.ok_or_else(|| format!("could not connect to JDWP at {host}:{port}"))?;
        let _ = stream.set_nodelay(true);
        let handshake_timeout = deadline.saturating_duration_since(Instant::now()).max(Duration::from_secs(2));
        let _ = stream.set_read_timeout(Some(handshake_timeout));
        let _ = stream.set_write_timeout(Some(handshake_timeout));
        stream.write_all(JDWP_HANDSHAKE).map_err(|e| format!("JDWP handshake write failed: {e}"))?;
        stream.flush().map_err(|e| format!("JDWP handshake flush failed: {e}"))?;
        let mut reply = [0u8; 14];
        stream.read_exact(&mut reply).map_err(|e| format!("JDWP handshake read failed: {e}"))?;
        if &reply != JDWP_HANDSHAKE {
            return Err("invalid JDWP handshake response".into());
        }

        // Query IDSizes synchronously before spawning the reader thread so the reader knows exact ID sizes.
        let (sizes, saw_vm_start) = query_id_sizes_sync(&mut stream)?;
        let _ = stream.set_read_timeout(None);
        let _ = stream.set_write_timeout(None);

        let read_stream = stream.try_clone().map_err(|e| e.to_string())?;
        let control = stream.try_clone().map_err(|e| e.to_string())?;
        let pending: Arc<Mutex<HashMap<u32, mpsc::Sender<JdwpReply>>>> = Arc::new(Mutex::new(HashMap::new()));
        let (event_tx, event_rx) = mpsc::channel();
        {
            let pending = pending.clone();
            std::thread::spawn(move || jdwp_reader_loop(read_stream, sizes, pending, event_tx));
        }

        Ok((
            Self { writer: Mutex::new(stream), control, next_id: AtomicU32::new(2), pending, sizes },
            event_rx,
            saw_vm_start,
        ))
    }

    fn close(&self) {
        let _ = self.control.shutdown(Shutdown::Both);
    }

    fn command(&self, cmd_set: u8, cmd: u8, payload: &[u8]) -> Result<Vec<u8>, String> {
        self.command_timeout(cmd_set, cmd, payload, Duration::from_secs(15))
    }

    fn command_timeout(&self, cmd_set: u8, cmd: u8, payload: &[u8], timeout: Duration) -> Result<Vec<u8>, String> {
        let deadline = Instant::now() + timeout;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        lock(&self.pending).insert(id, tx);

        let len = (11 + payload.len()) as u32;
        let mut header = [0u8; 11];
        header[0..4].copy_from_slice(&len.to_be_bytes());
        header[4..8].copy_from_slice(&id.to_be_bytes());
        header[8] = 0;
        header[9] = cmd_set;
        header[10] = cmd;

        {
            let mut w = loop {
                match self.writer.try_lock() {
                    Ok(guard) => break guard,
                    Err(std::sync::TryLockError::Poisoned(p)) => break p.into_inner(),
                    Err(std::sync::TryLockError::WouldBlock) => {
                        if Instant::now() >= deadline {
                            lock(&self.pending).remove(&id);
                            return Err(format!("JDWP writer busy for {cmd_set}/{cmd}"));
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            };
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                lock(&self.pending).remove(&id);
                return Err(format!("JDWP command {cmd_set}/{cmd} timed out"));
            }
            let _ = w.set_write_timeout(Some(rem));
            let res = w.write_all(&header).and_then(|_| w.write_all(payload)).and_then(|_| w.flush());
            let _ = w.set_write_timeout(None);
            if let Err(e) = res {
                lock(&self.pending).remove(&id);
                return Err(format!("JDWP write failed: {e}"));
            }
        }

        let rem = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(rem) {
            Ok(JdwpReply { error_code: 0, data }) => Ok(data),
            Ok(JdwpReply { error_code, .. }) => Err(format!("JDWP error {error_code} for {cmd_set}/{cmd}")),
            Err(_) => {
                lock(&self.pending).remove(&id);
                Err(format!("JDWP command {cmd_set}/{cmd} timed out"))
            }
        }
    }

    fn vm_resume(&self) -> Result<(), String> {
        self.command(1, 9, &[]).map(|_| ())
    }

    fn vm_suspend(&self) -> Result<(), String> {
        self.command(1, 8, &[]).map(|_| ())
    }

    fn dispose_bounded(&self, timeout: Duration) -> Result<(), String> {
        self.command_timeout(1, 6, &[], timeout).map(|_| ())
    }

    fn all_threads(&self) -> Result<Vec<u64>, String> {
        let data = self.command(1, 4, &[])?;
        let mut c = JdwpCursor::new(&data, self.sizes);
        let count = c.u32()? as usize;
        let mut out = Vec::with_capacity(c.cap(count, self.sizes.object.max(1)));
        for _ in 0..count {
            out.push(c.id(self.sizes.object)?);
        }
        Ok(out)
    }

    fn thread_name(&self, thread_id: u64) -> Result<String, String> {
        let mut req = Vec::new();
        write_id(&mut req, thread_id, self.sizes.object);
        let data = self.command(11, 1, &req)?;
        let mut c = JdwpCursor::new(&data, self.sizes);
        c.string()
    }

    fn thread_frames(&self, thread_id: u64, start: i32, length: i32) -> Result<Vec<RawFrame>, String> {
        let mut req = Vec::new();
        write_id(&mut req, thread_id, self.sizes.object);
        req.extend_from_slice(&start.to_be_bytes());
        req.extend_from_slice(&length.to_be_bytes());
        let data = self.command(11, 6, &req)?;
        let mut c = JdwpCursor::new(&data, self.sizes);
        let count = c.u32()? as usize;
        let mut out = Vec::with_capacity(c.cap(count, 9));
        for _ in 0..count {
            let frame_id = c.id(self.sizes.frame)?;
            let _type_tag = c.u8()?;
            let class_id = c.id(self.sizes.ref_type)?;
            let method_id = c.id(self.sizes.method)?;
            let code_index = c.u64()?;
            out.push(RawFrame { frame_id, class_id, method_id, code_index });
        }
        Ok(out)
    }

    fn all_classes(&self) -> Result<Vec<(u8, u64, String)>, String> {
        let data = self.command(1, 3, &[])?;
        let mut c = JdwpCursor::new(&data, self.sizes);
        let count = c.u32()? as usize;
        let mut out = Vec::with_capacity(c.cap(count, 9));
        for _ in 0..count {
            let ref_tag = c.u8()?;
            let type_id = c.id(self.sizes.ref_type)?;
            let sig = c.string()?;
            let _status = c.u32()?;
            out.push((ref_tag, type_id, sig));
        }
        Ok(out)
    }

    fn class_signature(&self, class_id: u64) -> Result<String, String> {
        let mut req = Vec::new();
        write_id(&mut req, class_id, self.sizes.ref_type);
        let data = self.command(2, 1, &req)?;
        let mut c = JdwpCursor::new(&data, self.sizes);
        c.string()
    }

    fn source_file(&self, class_id: u64) -> Result<String, String> {
        let mut req = Vec::new();
        write_id(&mut req, class_id, self.sizes.ref_type);
        let data = self.command(2, 7, &req)?;
        let mut c = JdwpCursor::new(&data, self.sizes);
        c.string()
    }

    fn methods(&self, class_id: u64) -> Result<Vec<(u64, String, String)>, String> {
        let mut req = Vec::new();
        write_id(&mut req, class_id, self.sizes.ref_type);
        let data = self.command(2, 5, &req)?;
        let mut c = JdwpCursor::new(&data, self.sizes);
        let count = c.u32()? as usize;
        let mut out = Vec::with_capacity(c.cap(count, 12));
        for _ in 0..count {
            let id = c.id(self.sizes.method)?;
            let name = c.string()?;
            let sig = c.string()?;
            let _mod_bits = c.u32()?;
            out.push((id, name, sig));
        }
        Ok(out)
    }

    fn line_table(&self, class_id: u64, method_id: u64) -> Result<Vec<(u64, i32)>, String> {
        let mut req = Vec::new();
        write_id(&mut req, class_id, self.sizes.ref_type);
        write_id(&mut req, method_id, self.sizes.method);
        let data = self.command(6, 1, &req)?;
        let mut c = JdwpCursor::new(&data, self.sizes);
        let _start = c.u64()?;
        let _end = c.u64()?;
        let count = c.u32()? as usize;
        let mut out = Vec::with_capacity(c.cap(count, 12));
        for _ in 0..count {
            let code_index = c.u64()?;
            let line = c.i32()?;
            out.push((code_index, line));
        }
        Ok(out)
    }

    fn variable_table(&self, class_id: u64, method_id: u64) -> Result<Vec<VariableSlot>, String> {
        let mut req = Vec::new();
        write_id(&mut req, class_id, self.sizes.ref_type);
        write_id(&mut req, method_id, self.sizes.method);
        let data = self.command(6, 2, &req)?;
        let mut c = JdwpCursor::new(&data, self.sizes);
        let _arg_cnt = c.i32()?;
        let count = c.u32()? as usize;
        let mut out = Vec::with_capacity(c.cap(count, 24));
        for _ in 0..count {
            let code_index = c.u64()?;
            let name = c.string()?;
            let signature = c.string()?;
            let length = c.u32()?;
            let slot = c.i32()?;
            out.push(VariableSlot { code_index, name, signature, length, slot });
        }
        Ok(out)
    }

    fn frame_get_values(&self, thread_id: u64, frame_id: u64, slots: &[(i32, u8)]) -> Result<Vec<JdwpValue>, String> {
        let mut req = Vec::new();
        write_id(&mut req, thread_id, self.sizes.object);
        write_id(&mut req, frame_id, self.sizes.frame);
        req.extend_from_slice(&(slots.len() as u32).to_be_bytes());
        for &(slot, sigbyte) in slots {
            req.extend_from_slice(&slot.to_be_bytes());
            req.push(sigbyte);
        }
        let data = self.command(16, 1, &req)?;
        let mut c = JdwpCursor::new(&data, self.sizes);
        let count = c.u32()? as usize;
        let mut out = Vec::with_capacity(c.cap(count, 1));
        for _ in 0..count {
            out.push(c.tagged_value()?);
        }
        Ok(out)
    }

    fn string_value(&self, obj_id: u64) -> Result<String, String> {
        let mut req = Vec::new();
        write_id(&mut req, obj_id, self.sizes.object);
        let data = self.command(10, 1, &req)?;
        let mut c = JdwpCursor::new(&data, self.sizes);
        c.string()
    }

    fn object_type_signature(&self, obj_id: u64) -> Result<String, String> {
        let mut req = Vec::new();
        write_id(&mut req, obj_id, self.sizes.object);
        let data = self.command(9, 1, &req)?;
        let mut c = JdwpCursor::new(&data, self.sizes);
        let _ref_tag = c.u8()?;
        let type_id = c.id(self.sizes.ref_type)?;
        self.class_signature(type_id)
    }

    fn set_breakpoint(&self, ref_tag: u8, class_id: u64, method_id: u64, code_index: u64) -> Result<i32, String> {
        let mut req = Vec::new();
        req.push(JDWP_EVENT_BREAKPOINT);
        req.push(JDWP_SUSPEND_ALL);
        req.extend_from_slice(&1u32.to_be_bytes()); // 1 modifier: LocationOnly (7)
        req.push(7);
        req.push(ref_tag);
        write_id(&mut req, class_id, self.sizes.ref_type);
        write_id(&mut req, method_id, self.sizes.method);
        req.extend_from_slice(&code_index.to_be_bytes());
        let data = self.command(15, 1, &req)?;
        let mut c = JdwpCursor::new(&data, self.sizes);
        c.i32()
    }

    fn set_class_prepare(&self) -> Result<i32, String> {
        let mut req = Vec::new();
        req.push(JDWP_EVENT_CLASS_PREPARE);
        req.push(JDWP_SUSPEND_ALL);
        req.extend_from_slice(&0u32.to_be_bytes()); // no modifiers
        let data = self.command(15, 1, &req)?;
        let mut c = JdwpCursor::new(&data, self.sizes);
        c.i32()
    }

    fn set_single_step(&self, thread_id: u64, size: i32, depth: i32) -> Result<i32, String> {
        let mut req = Vec::new();
        req.push(JDWP_EVENT_SINGLE_STEP);
        req.push(JDWP_SUSPEND_ALL);
        req.extend_from_slice(&1u32.to_be_bytes()); // 1 modifier: Step (10)
        req.push(10);
        write_id(&mut req, thread_id, self.sizes.object);
        req.extend_from_slice(&size.to_be_bytes());
        req.extend_from_slice(&depth.to_be_bytes());
        let data = self.command(15, 1, &req)?;
        let mut c = JdwpCursor::new(&data, self.sizes);
        c.i32()
    }

    fn clear_event_request(&self, event_kind: u8, request_id: i32) -> Result<(), String> {
        let mut req = Vec::new();
        req.push(event_kind);
        req.extend_from_slice(&request_id.to_be_bytes());
        self.command(15, 2, &req).map(|_| ())
    }
}

fn query_id_sizes_sync(stream: &mut TcpStream) -> Result<(IdSizes, bool), String> {
    let mut header = [0u8; 11];
    header[0..4].copy_from_slice(&11u32.to_be_bytes());
    header[4..8].copy_from_slice(&1u32.to_be_bytes());
    header[8] = 0;
    header[9] = 1; // VirtualMachine
    header[10] = 7; // IDSizes
    stream.write_all(&header).map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())?;
    let mut saw_vm_start = false;
    loop {
        let mut h = [0u8; 11];
        stream.read_exact(&mut h).map_err(|e| e.to_string())?;
        let len = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as usize;
        if !(11..=MAX_JDWP_PACKET_BYTES).contains(&len) {
            return Err("invalid JDWP packet length".into());
        }
        let id = u32::from_be_bytes([h[4], h[5], h[6], h[7]]);
        let flags = h[8];
        let mut body = vec![0u8; len - 11];
        stream.read_exact(&mut body).map_err(|e| e.to_string())?;
        if (flags & JDWP_FLAG_REPLY) == 0
            && h[9] == 64
            && h[10] == 100
            && body.len() >= 6
            && body[0] != 0
            && body[5] == JDWP_EVENT_VM_START
        {
            saw_vm_start = true;
        }
        if (flags & JDWP_FLAG_REPLY) != 0 && id == 1 {
            if body.len() < 20 {
                return Err("short IDSizes reply".into());
            }
            let r = |off: usize| u32::from_be_bytes([body[off], body[off + 1], body[off + 2], body[off + 3]]) as usize;
            let sizes = IdSizes { method: r(4), object: r(8), ref_type: r(12), frame: r(16) };
            for width in [sizes.method, sizes.object, sizes.ref_type, sizes.frame] {
                if !(1..=8).contains(&width) {
                    return Err(format!("invalid JDWP identifier width: {width}"));
                }
            }
            return Ok((sizes, saw_vm_start));
        }
    }
}

fn jdwp_reader_loop(
    mut stream: TcpStream,
    sizes: IdSizes,
    pending: Arc<Mutex<HashMap<u32, mpsc::Sender<JdwpReply>>>>,
    event_tx: mpsc::Sender<JdwpCompositeEvent>,
) {
    let mut h = [0u8; 11];
    while stream.read_exact(&mut h).is_ok() {
        let len = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as usize;
        if !(11..=MAX_JDWP_PACKET_BYTES).contains(&len) {
            break;
        }
        let id = u32::from_be_bytes([h[4], h[5], h[6], h[7]]);
        let flags = h[8];
        let mut body = vec![0u8; len - 11];
        if stream.read_exact(&mut body).is_err() {
            break;
        }
        if (flags & JDWP_FLAG_REPLY) != 0 {
            let error_code = u16::from_be_bytes([h[9], h[10]]);
            if let Some(tx) = lock(&pending).remove(&id) {
                let _ = tx.send(JdwpReply { error_code, data: body });
            }
        } else if h[9] == 64
            && h[10] == 100
            && let Ok(composite) = parse_composite_event(&body, sizes)
        {
            let _ = event_tx.send(composite);
        }
    }
}

fn parse_composite_event(body: &[u8], sizes: IdSizes) -> Result<JdwpCompositeEvent, String> {
    let mut c = JdwpCursor::new(body, sizes);
    let suspend_policy = c.u8()?;
    let count = c.u32()? as usize;
    let mut events = Vec::with_capacity(c.cap(count, 5));
    for _ in 0..count {
        let kind = c.u8()?;
        let request_id = c.i32()?;
        match kind {
            JDWP_EVENT_SINGLE_STEP => {
                let thread_id = c.id(sizes.object)?;
                c.skip_location()?;
                events.push(JdwpEvent::SingleStep { thread_id, request_id });
            }
            JDWP_EVENT_BREAKPOINT => {
                let thread_id = c.id(sizes.object)?;
                c.skip_location()?;
                events.push(JdwpEvent::Breakpoint { thread_id });
            }
            JDWP_EVENT_CLASS_PREPARE => {
                let _thread_id = c.id(sizes.object)?;
                let ref_tag = c.u8()?;
                let class_id = c.id(sizes.ref_type)?;
                let _sig = c.string()?;
                let _status = c.u32()?;
                events.push(JdwpEvent::ClassPrepare { ref_tag, class_id });
            }
            JDWP_EVENT_VM_DEATH => {
                events.push(JdwpEvent::VmDeath);
            }
            JDWP_EVENT_VM_START => {
                // VM_START: threadID
                let _thread_id = c.id(sizes.object)?;
                events.push(JdwpEvent::VmStart);
            }
            _ => {
                // Unknown event layout: stop parsing remaining events in this composite safely.
                events.push(JdwpEvent::Other);
                break;
            }
        }
    }
    Ok(JdwpCompositeEvent { suspend_policy, events })
}

fn write_id(buf: &mut Vec<u8>, id: u64, size: usize) {
    let bytes = id.to_be_bytes();
    buf.extend_from_slice(&bytes[8 - size..]);
}

struct JdwpCursor<'a> {
    data: &'a [u8],
    pos: usize,
    sizes: IdSizes,
}

impl<'a> JdwpCursor<'a> {
    fn new(data: &'a [u8], sizes: IdSizes) -> Self {
        Self { data, pos: 0, sizes }
    }

    /// Safe `Vec::with_capacity` hint bounded by the remaining bytes in this JDWP packet.
    fn cap(&self, count: usize, min_elem_bytes: usize) -> usize {
        let max_by_bytes = self.data.len().saturating_sub(self.pos) / min_elem_bytes.max(1);
        count.min(max_by_bytes)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self.pos.checked_add(n).ok_or_else(|| "JDWP offset overflow".to_string())?;
        let slice = self.data.get(self.pos..end).ok_or_else(|| "unexpected end of JDWP packet".to_string())?;
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, String> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Result<u32, String> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn i32(&mut self) -> Result<i32, String> {
        Ok(self.u32()? as i32)
    }

    fn u64(&mut self) -> Result<u64, String> {
        let b = self.take(8)?;
        Ok(u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }

    fn id(&mut self, size: usize) -> Result<u64, String> {
        let b = self.take(size)?;
        let mut out = 0u64;
        for &byte in b {
            out = (out << 8) | u64::from(byte);
        }
        Ok(out)
    }

    fn string(&mut self) -> Result<String, String> {
        let len = self.u32()? as usize;
        let b = self.take(len)?;
        Ok(String::from_utf8_lossy(b).into_owned())
    }

    fn skip_location(&mut self) -> Result<(), String> {
        let _tag = self.u8()?;
        let _class = self.id(self.sizes.ref_type)?;
        let _method = self.id(self.sizes.method)?;
        let _idx = self.u64()?;
        Ok(())
    }

    fn tagged_value(&mut self) -> Result<JdwpValue, String> {
        let tag = self.u8()?;
        Ok(match tag {
            b'B' => JdwpValue::Byte(self.u8()? as i8),
            b'C' => JdwpValue::Char(self.u16()?),
            b'F' => JdwpValue::Float(f32::from_bits(self.u32()?)),
            b'D' => JdwpValue::Double(f64::from_bits(self.u64()?)),
            b'I' => JdwpValue::Int(self.i32()?),
            b'J' => JdwpValue::Long(self.u64()? as i64),
            b'S' => JdwpValue::Short(self.u16()? as i16),
            b'Z' => JdwpValue::Boolean(self.u8()? != 0),
            b'V' => JdwpValue::Null,
            b's' => JdwpValue::StringObj(self.id(self.sizes.object)?),
            b'[' | b'L' | b't' | b'g' | b'l' | b'c' => JdwpValue::Object(self.id(self.sizes.object)?),
            other => JdwpValue::Unknown(other),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_jdwp_listening_port() {
        assert_eq!(parse_jdwp_listening_port("Listening for transport dt_socket at address: 54321"), Some(54321));
        assert_eq!(
            parse_jdwp_listening_port("Listening for transport dt_socket at address: 127.0.0.1:5005"),
            Some(5005)
        );
        assert_eq!(parse_jdwp_listening_port("hello world"), None);
    }

    #[test]
    fn decodes_jvm_signatures() {
        assert_eq!(jvm_signature_to_class("Lapp/Main$;"), "app.Main$");
        assert_eq!(jvm_signature_to_class("[Ljava/lang/String;"), "java.lang.String[]");
        assert_eq!(jvm_signature_to_class("I"), "int");
        assert_eq!(jvm_signature_to_class("Z"), "boolean");
    }

    #[test]
    fn line_lookup_picks_nearest_preceding_entry() {
        let table = [(0, 10), (4, 11), (12, 14)];
        assert_eq!(line_for_code_index(&table, 0), Some(10));
        assert_eq!(line_for_code_index(&table, 8), Some(11));
        assert_eq!(line_for_code_index(&table, 20), Some(14));
    }

    #[test]
    fn vm_start_event_is_parsed_distinct_from_other() {
        let sizes = IdSizes { method: 8, object: 8, ref_type: 8, frame: 8 };
        let mut body = Vec::new();
        body.push(JDWP_SUSPEND_ALL);
        body.extend_from_slice(&1u32.to_be_bytes());
        body.push(JDWP_EVENT_VM_START);
        body.extend_from_slice(&0i32.to_be_bytes());
        body.extend_from_slice(&42u64.to_be_bytes());
        let composite = parse_composite_event(&body, sizes).unwrap();
        assert_eq!(composite.suspend_policy, JDWP_SUSPEND_ALL);
        assert!(matches!(composite.events.as_slice(), [JdwpEvent::VmStart]));
    }
}
