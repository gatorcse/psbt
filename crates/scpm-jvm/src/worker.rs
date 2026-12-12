//! Client for JVM helper workers (the compile worker and test runner) over JSON lines on stdio
//! or a shared daemon Unix socket (`internal-docs/worker-protocol.md`).

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

pub use crate::jdk::{
    CLASSPATH_SEP, JAVA_EXE, Java, MIN_JAVA, detected_java_home, find_in_path, find_on_path, host, java, java_home,
    java_identity, java_in_home, join_classpath,
};
use crate::rpc;

pub const PROTOCOL_VERSION: u64 = 1;

/// The worker's third-party dependencies, pinned in the lock's boot section.
pub const COMPILE_WORKER_DEPS: &str = include_str!("../../../worker/deps/compile-worker.txt");
pub const TEST_RUNNER_DEPS: &str = include_str!("../../../worker/deps/test-runner.txt");

/// The compile worker's boot entry name.
pub fn worker_boot() -> String {
    scpm_model::lockfile::helper_boot_name("worker", COMPILE_WORKER_DEPS)
}

/// The test runner's boot entry name.
pub fn test_runner_boot() -> String {
    scpm_model::lockfile::helper_boot_name("test-runner", TEST_RUNNER_DEPS)
}

/// Boot dependency closures required by the JVM compile worker and test runner.
pub fn boot_specs() -> Vec<scpm_model::lockfile::BootSpec> {
    let lines = |text: &str| -> Vec<String> {
        text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(str::to_string).collect()
    };
    vec![
        scpm_model::lockfile::BootSpec {
            name: worker_boot(),
            roots: lines(COMPILE_WORKER_DEPS),
            transitive: true,
            frozen_label: Some("the compile worker's dependencies (they change with scpm versions)".to_string()),
        },
        scpm_model::lockfile::BootSpec {
            name: test_runner_boot(),
            roots: lines(TEST_RUNNER_DEPS),
            transitive: true,
            frozen_label: Some("the test runner's dependencies (they change with scpm versions)".to_string()),
        },
    ]
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum WorkerError {
    #[error("{0}")]
    Setup(String),
    #[error("cannot start {java}: {message}")]
    Spawn { java: String, message: String },
    /// The process ended before answering; the message names it and includes context.
    #[error("{0}")]
    Exited(String),
    /// No answer in time.
    #[error("{0}")]
    Timeout(String),
    #[error("compile worker error ({code}): {message}")]
    Remote { code: String, message: String },
}

/// The compile worker's or the test runner's own jar ([`helper_jars`]).
pub fn helper_jar(helper: crate::helpers::Helper) -> Result<PathBuf, WorkerError> {
    helper_jars(helper)?
        .paths
        .into_iter()
        .next()
        .ok_or_else(|| WorkerError::Setup(format!("no jar for the {}", helper.name())))
}

/// [`crate::helpers::jars`], returning the jar paths and any override notice.
pub fn helper_jars(helper: crate::helpers::Helper) -> Result<crate::helpers::Jars, WorkerError> {
    crate::helpers::jars(helper).map_err(|e| WorkerError::Setup(e.to_string()))
}

/// The directories above the scpm binary where a source checkout's `worker/` build output is
/// looked for: those above its resolved path first, so a symlink to it (`~/.local/bin/scpm` →
/// `<checkout>/target/release/scpm`) finds the checkout (macOS and Windows report the path the
/// binary was started through), then those above the path as started, so a checkout whose
/// `target/` is a symlink to another disk still finds itself.
pub fn checkout_ancestors(exe: &Path) -> Vec<PathBuf> {
    let resolved = exe.canonicalize().map(without_verbatim_prefix).ok();
    let mut dirs: Vec<PathBuf> = Vec::new();
    for path in resolved.iter().map(PathBuf::as_path).chain([exe]) {
        for dir in path.ancestors().skip(1) {
            if !dirs.iter().any(|d| d == dir) {
                dirs.push(dir.to_path_buf());
            }
        }
    }
    dirs
}

/// `<dir>/worker/target/out/jvm`, joined one component at a time: Windows doesn't read `/` as
/// a separator in a `\\?\` path.
pub fn worker_out(dir: &Path) -> PathBuf {
    ["worker", "target", "out", "jvm"].iter().fold(dir.to_path_buf(), |p, c| p.join(c))
}

use scpm_fs::fs_util::without_verbatim_prefix;

/// Converts a path into an absolute plain string suitable for passing to a child JVM.
pub fn java_path(path: &Path) -> String {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    without_verbatim_prefix(abs).display().to_string()
}

/// Opens a log for appending, refusing a symlink planted at its path.
pub fn open_log(path: &Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path)
}

/// Kills the process group (on Unix) or process tree (on Windows) rooted at `pid`.
pub fn kill_process_group(pid: u32) {
    #[cfg(unix)]
    if let Ok(pgid) = i32::try_from(pid)
        && pgid > 0
    {
        // SAFETY: plain syscall on a process group we started; a negative pid targets its group.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    // No process groups: kill the process tree.
    #[cfg(not(unix))]
    let _ = Command::new("taskkill")
        .args(["/T", "/F", "/PID", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Default compile-worker thread stack size (`-Xss`). Override with `SCPM_WORKER_STACK`.
pub(crate) const DEFAULT_WORKER_STACK: &str = "8m";

/// `4g` → bytes. At least 16 MB.
pub fn parse_size(s: &str) -> Option<u64> {
    parse_size_min(s, 16 << 20)
}

/// `8m` → bytes. At least 256 KB.
pub(crate) fn parse_stack_size(s: &str) -> Option<u64> {
    parse_size_min(s, 256 << 10)
}

pub fn worker_stack_option_from(stack: Option<&str>) -> Result<String, WorkerError> {
    let stack = stack.filter(|s| !s.is_empty()).unwrap_or(DEFAULT_WORKER_STACK);
    if parse_stack_size(stack).is_none() {
        return Err(WorkerError::Setup(format!(
            "SCPM_WORKER_STACK={stack} is not a stack size such as 4m or 8m (minimum 256k)"
        )));
    }
    Ok(format!("-Xss{stack}"))
}

fn parse_size_min(s: &str, min_bytes: u64) -> Option<u64> {
    let digits = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let n: u64 = s[..digits].parse().ok()?;
    let unit = match s[digits..].to_ascii_lowercase().as_str() {
        "" => 1,
        "k" => 1 << 10,
        "m" => 1 << 20,
        "g" => 1 << 30,
        "t" => 1 << 40,
        _ => return None,
    };
    n.checked_mul(unit).filter(|b| *b >= min_bytes)
}

/// JVM flags for helper processes: keep HotSpot's own output off stdout (the protocol
/// channel), exit on OOM, and silence JDK 24+ warnings that would otherwise fill stderr.
fn helper_jvm_flags(java: &Java) -> Vec<&'static str> {
    let mut flags = vec![
        "-XX:+ExitOnOutOfMemoryError",
        "-XX:+DisplayVMOutputToStderr",
        "-Xlog:disable",
        "-Xlog:all=warning:stderr",
        "--enable-native-access=ALL-UNNAMED",
    ];
    if java.major >= 23 {
        flags.push("--sun-misc-unsafe-memory-access=allow");
    }
    flags
}

type Reply = Result<Value, WorkerError>;

/// How to start a helper JVM.
pub struct Spawn<'a> {
    /// For messages: "the compile worker", "the test JVM".
    pub name: &'a str,
    pub classpath: &'a [PathBuf],
    pub main: &'a str,
    pub jvm_options: &'a [String],
    pub env: Vec<(OsString, OsString)>,
    pub cwd: Option<&'a Path>,
    pub log_file: Option<&'a Path>,
    /// Send `initialize` and check the protocol version (the compile worker does; the
    /// one-shot test runner doesn't).
    pub initialize: bool,
    /// Start in a new process group so `kill` also stops processes the JVM started.
    pub own_process_group: bool,
    /// Start from an empty environment: the child gets only `env`.
    pub clear_env: bool,
    /// The JDK to run instead of the one [`java`] detects (see [`java_in_home`]).
    pub java: Option<Java>,
    /// Helper kind eligible for Project Leyden AOT caching (`CompileWorker`), or `None`.
    pub aot: Option<crate::helpers::Helper>,
    /// Optional cancellation flag observed while preparing an AOT cache.
    pub cancel: Option<&'a AtomicBool>,
}

/// Requests waiting for a reply; `None` once the worker's stdout has closed.
type Pending = Arc<Mutex<Option<HashMap<u64, Sender<Reply>>>>>;

/// Receives the events of one routed request. It runs on the thread reading the worker's
/// output, so it must not block.
pub type EventSink = Arc<dyn Fn(Value) + Send + Sync>;

/// Worker stderr logs are truncated when they grow past this size.
const LOG_CAP: u64 = 10 * 1024 * 1024;

/// Per-request event sinks, keyed by request id (see [`Worker::request_routed`]).
type Sinks = Arc<Mutex<HashMap<u64, EventSink>>>;

/// A running worker: a child JVM on stdio, or a connection to the shared daemon. Requests may
/// be sent from several threads at once.
pub struct Worker {
    name: String,
    own_group: bool,
    /// `None` when connected to a daemon.
    child: Mutex<Option<Child>>,
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    pending: Pending,
    sinks: Sinks,
    next_id: AtomicU64,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    /// The `initialize` result, once initialized.
    init: OnceLock<Value>,
    /// The connection, when connected to a daemon (to close it both ways).
    #[cfg(unix)]
    socket: Option<std::os::unix::net::UnixStream>,
    /// The AOT archive identity passed to this worker on launch, if any (used to invalidate corrupt caches).
    aot_cache: Option<crate::aot::AotArchive>,
}

fn push_tail(tail: &Mutex<VecDeque<String>>, line: String) {
    let mut t = scpm_fs::lock(tail);
    if t.len() == 40 {
        t.pop_front();
    }
    t.push_back(line);
}

impl Worker {
    /// Starts `java <flags> <options> -cp <classpath> <main>`. Events go to `on_event`.
    pub fn spawn(spec: Spawn, on_event: impl Fn(Value) + Send + 'static) -> Result<Worker, WorkerError> {
        if spec.initialize && spec.aot.is_some() {
            let on_event = Arc::new(Mutex::new(on_event));
            let forward = {
                let on_event = on_event.clone();
                move |v| scpm_fs::lock(&on_event)(v)
            };
            let worker = Self::spawn_inner(&spec, forward, true)?;
            return match worker.initialize(None) {
                Ok(_) => Ok(worker),
                Err(WorkerError::Exited(_)) if worker.aot_cache().is_some() => {
                    if let Some(archive) = worker.aot_cache() {
                        crate::aot::invalidate_cache(archive);
                    }
                    drop(worker);
                    let retry = Self::spawn_inner(&spec, move |v| scpm_fs::lock(&on_event)(v), false)?;
                    retry.initialize(None)?;
                    Ok(retry)
                }
                Err(e) => Err(e),
            };
        }
        let worker = Self::spawn_inner(&spec, on_event, true)?;
        if spec.initialize {
            worker.initialize(None)?;
        }
        Ok(worker)
    }

    fn spawn_inner(
        spec: &Spawn<'_>,
        on_event: impl Fn(Value) + Send + 'static,
        allow_aot: bool,
    ) -> Result<Worker, WorkerError> {
        let java = match spec.java.clone() {
            Some(java) => java,
            None => java()?,
        };
        // Relative entries (e.g. a relative `SCPM_TEST_RUNNER_JAR`) must name files relative to
        // where scpm runs, not to the child's `cwd`.
        let abs_cp: Vec<PathBuf> = spec.classpath.iter().map(|p| absolute(p)).collect();
        let cp = join_classpath(&abs_cp);
        let flags = helper_jvm_flags(&java);
        let aot_cache = if allow_aot { crate::aot::prepare_cache(spec, &java, &flags, &abs_cp) } else { None };
        let mut cmd = Command::new(&java.path);
        if spec.clear_env {
            cmd.env_clear();
        }
        cmd.args(&flags).args(spec.jvm_options);
        if let Some(archive) = &aot_cache {
            cmd.args(crate::aot::aot_jvm_args(&archive.path));
        }
        cmd.arg("-cp").arg(cp).arg(spec.main).envs(spec.env.iter().map(|(k, v)| (k.as_os_str(), v.as_os_str())));
        if let Some(dir) = spec.cwd {
            cmd.current_dir(dir);
        }
        #[cfg(unix)]
        if spec.own_process_group {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child =
            cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| {
                WorkerError::Spawn {
                    java: format!("{} for {} (from {})", java.path.display(), spec.name, java.source),
                    message: e.to_string(),
                }
            })?;
        let stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");
        let stdin = child.stdin.take().expect("piped");
        let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));
        {
            let tail = stderr_tail.clone();
            let mut log = spec.log_file.and_then(|p| {
                std::fs::create_dir_all(p.parent()?).ok()?;
                open_log(p).ok()
            });
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut buf = Vec::new();
                let mut lines = 0u64;
                while reader.read_until(b'\n', &mut buf).is_ok_and(|n| n > 0) {
                    let line = String::from_utf8_lossy(&buf).trim_end().to_string();
                    if let Some(log) = log.as_mut() {
                        lines += 1;
                        // Keep a chatty worker from filling the disk (the file is in append mode).
                        if lines.is_multiple_of(256) && log.metadata().is_ok_and(|m| m.len() > LOG_CAP) {
                            let _ = log.set_len(0);
                            let _ = writeln!(log, "[log truncated at {} MB]", LOG_CAP >> 20);
                        }
                        let _ = writeln!(log, "{line}");
                    }
                    push_tail(&tail, line);
                    buf.clear();
                }
            });
        }
        let mut worker = Worker::attach(spec.name, stdout, Box::new(stdin), Some(child), stderr_tail, on_event);
        worker.own_group = spec.own_process_group;
        worker.aot_cache = aot_cache;
        Ok(worker)
    }

    /// Wraps a connection to a worker served on a Unix socket (the shared daemon) and, if
    /// `initialize`, initializes it, giving up after `timeout` without an answer.
    #[cfg(unix)]
    pub fn over_socket(
        name: &str,
        stream: std::os::unix::net::UnixStream,
        timeout: Duration,
        initialize: bool,
        on_event: impl Fn(Value) + Send + 'static,
    ) -> Result<Worker, WorkerError> {
        let setup = |e: std::io::Error| WorkerError::Setup(format!("{name}: {e}"));
        // A stalled peer must not block a writer forever.
        stream.set_write_timeout(Some(Duration::from_secs(10))).map_err(setup)?;
        let reader = stream.try_clone().map_err(setup)?;
        let writer = stream.try_clone().map_err(setup)?;
        let mut worker =
            Worker::attach(name, reader, Box::new(writer), None, Arc::new(Mutex::new(VecDeque::new())), on_event);
        worker.socket = Some(stream);
        if initialize {
            worker.initialize(Some(timeout))?;
        }
        Ok(worker)
    }

    /// The worker's `initialize` result (absent if it wasn't initialized).
    pub fn init_result(&self) -> Option<&Value> {
        self.init.get()
    }

    /// The Leyden AOT archive used when launching this worker, if any.
    pub fn aot_cache(&self) -> Option<&crate::aot::AotArchive> {
        self.aot_cache.as_ref()
    }

    /// Wires a worker around a transport: a thread reads responses and events from `reader`.
    fn attach(
        name: &str,
        reader: impl std::io::Read + Send + 'static,
        writer: Box<dyn Write + Send>,
        child: Option<Child>,
        stderr_tail: Arc<Mutex<VecDeque<String>>>,
        on_event: impl Fn(Value) + Send + 'static,
    ) -> Worker {
        let pending: Pending = Arc::new(Mutex::new(Some(HashMap::new())));
        let sinks: Sinks = Arc::new(Mutex::new(HashMap::new()));
        {
            let pending = pending.clone();
            let sinks = sinks.clone();
            let tail = stderr_tail.clone();
            let name = name.to_string();
            // One thread only reads, so the peer is never held up by slow event handling (a
            // terminal paused by `| less`); another handles messages in order, so a response
            // still comes after its request's events.
            let (tx, rx) = channel::<Value>();
            {
                let tail = tail.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(reader);
                    let mut buf = Vec::new();
                    while reader.read_until(b'\n', &mut buf).is_ok_and(|n| n > 0) {
                        match serde_json::from_slice::<Value>(&buf) {
                            Ok(msg) => {
                                if tx.send(msg).is_err() {
                                    break;
                                }
                            }
                            // Not JSON (shouldn't happen with the launch flags): keep it as context,
                            // and forward JDWP listening banners immediately as log events.
                            Err(_) => {
                                let line = String::from_utf8_lossy(&buf).trim_end().to_string();
                                if line.starts_with("Listening for transport dt_socket") {
                                    let _ = tx.send(serde_json::json!({
                                        "method": "event",
                                        "params": {"t": "log", "level": "info", "message": line}
                                    }));
                                }
                                push_tail(&tail, format!("(stdout) {line}"));
                            }
                        }
                        buf.clear();
                    }
                });
            }
            std::thread::spawn(move || {
                for msg in rx {
                    match msg {
                        msg if msg.get("method").and_then(Value::as_str) == Some("event") => {
                            let params = msg["params"].clone();
                            // Called outside the lock: one sink must never hold up the others.
                            let sink =
                                params["requestId"].as_u64().and_then(|id| scpm_fs::lock(&sinks).get(&id).cloned());
                            match sink {
                                Some(sink) => sink(params),
                                None => on_event(params),
                            }
                        }
                        msg => {
                            if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                                let reply = match msg.get("error") {
                                    Some(err) => Err(WorkerError::Remote {
                                        code: err["code"].as_str().unwrap_or("unknown").to_string(),
                                        message: err["message"].as_str().unwrap_or_default().to_string(),
                                    }),
                                    None => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
                                };
                                let sender = scpm_fs::lock(&pending).as_mut().and_then(|p| p.remove(&id));
                                if let Some(tx) = sender {
                                    let _ = tx.send(reply);
                                }
                            }
                        }
                    }
                }
                // EOF: fail everything still waiting, and refuse new requests.
                let context = format!("{name} exited unexpectedly{}", tail_context(&tail));
                let waiting = scpm_fs::lock(&pending).take().unwrap_or_default();
                for (_, tx) in waiting {
                    let _ = tx.send(Err(WorkerError::Exited(context.clone())));
                }
            });
        }
        Worker {
            name: name.to_string(),
            own_group: false,
            child: Mutex::new(child),
            writer: Mutex::new(Some(writer)),
            pending,
            sinks,
            next_id: AtomicU64::new(1),
            stderr_tail,
            init: OnceLock::new(),
            #[cfg(unix)]
            socket: None,
            aot_cache: None,
        }
    }

    /// The child process id (not for a daemon connection).
    pub fn pid(&self) -> Option<u32> {
        scpm_fs::lock(&self.child).as_ref().map(Child::id)
    }

    /// Sends `initialize` and checks the protocol version (for a worker spawned without it).
    pub fn initialize(&self, timeout: Option<Duration>) -> Result<Value, WorkerError> {
        let params = rpc::compile::InitializeParams { protocol_version: PROTOCOL_VERSION };
        let init = self.send_request("initialize", &params, None, |_| {}, timeout)?;
        if init["protocolVersion"].as_u64() != Some(PROTOCOL_VERSION) {
            return Err(WorkerError::Setup(format!(
                "worker speaks protocol {}, expected {PROTOCOL_VERSION}",
                init["protocolVersion"]
            )));
        }
        let _ = self.init.set(init.clone());
        Ok(init)
    }

    /// Sends a request and blocks until its response.
    pub fn request(&self, method: &str, params: Value) -> Result<Value, WorkerError> {
        self.send_request(method, &params, None, |_| {}, None)
    }

    /// Like [`Worker::request`], but fails if there is no answer within `timeout`.
    pub fn request_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, WorkerError> {
        self.send_request(method, &params, None, |_| {}, timeout)
    }

    /// Sends a typed request and deserializes the response into `R`.
    pub fn request_typed<P: Serialize, R: DeserializeOwned>(&self, method: &str, params: &P) -> Result<R, WorkerError> {
        self.request_typed_timeout(method, params, None)
    }

    /// Like [`Worker::request_typed`], with an explicit response timeout.
    pub fn request_typed_timeout<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
        timeout: Option<Duration>,
    ) -> Result<R, WorkerError> {
        let raw = self.send_request(method, params, None, |_| {}, timeout)?;
        serde_json::from_value(raw)
            .map_err(|e| WorkerError::Setup(format!("{} answered `{method}` with unexpected JSON: {e}", self.name)))
    }

    /// Sends a request whose events go to `sink` (instead of the worker-wide handler), and
    /// tells `on_id` the id it was sent with once it has been written (so a `cancel` sent
    /// from `on_id` on reaches the worker after the request). Blocks until the response.
    pub fn request_routed(
        &self,
        method: &str,
        params: Value,
        sink: Option<EventSink>,
        on_id: impl FnOnce(u64),
    ) -> Result<Value, WorkerError> {
        self.send_request(method, &params, sink, on_id, None)
    }

    fn send_request<P: Serialize>(
        &self,
        method: &str,
        params: &P,
        sink: Option<EventSink>,
        on_id: impl FnOnce(u64),
        timeout: Option<Duration>,
    ) -> Result<Value, WorkerError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req = rpc::envelope::Request { id, method, params };
        let line = serde_json::to_string(&req)
            .map_err(|e| WorkerError::Setup(format!("{} failed to encode `{method}` request: {e}", self.name)))?;
        let (tx, rx) = channel();
        // Release `pending` before `exited()`, which locks `child` (`is_alive` takes `child`
        // first): holding both in opposite orders deadlocks.
        let registered = match scpm_fs::lock(&self.pending).as_mut() {
            Some(p) => {
                p.insert(id, tx);
                true
            }
            None => false,
        };
        if !registered {
            return Err(self.exited());
        }
        if let Some(sink) = sink {
            scpm_fs::lock(&self.sinks).insert(id, sink);
        }
        let reply = if self.write_raw_line(&line) {
            on_id(id);
            let received = match timeout {
                Some(t) => rx.recv_timeout(t),
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match received {
                // Closed stdout: add the exit status and stderr context. Other failures (a
                // kill with its own reason) pass through.
                Ok(Err(WorkerError::Exited(m))) if m.contains("exited unexpectedly") => Err(self.exited()),
                Ok(reply) => reply,
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(p) = scpm_fs::lock(&self.pending).as_mut() {
                        p.remove(&id);
                    }
                    Err(WorkerError::Timeout(format!(
                        "{} did not answer `{method}` within {}s",
                        self.name,
                        timeout.unwrap_or_default().as_secs()
                    )))
                }
                Err(RecvTimeoutError::Disconnected) => Err(self.exited()),
            }
        } else {
            if let Some(p) = scpm_fs::lock(&self.pending).as_mut() {
                p.remove(&id);
            }
            Err(self.exited())
        };
        scpm_fs::lock(&self.sinks).remove(&id);
        reply
    }

    /// Writes one pre-encoded message. A failed (possibly partial) write leaves the stream
    /// unusable: it is closed and everything waiting on it fails.
    fn write_raw_line(&self, line: &str) -> bool {
        let failed = {
            let mut writer = scpm_fs::lock(&self.writer);
            let Some(w) = writer.as_mut() else { return false };
            match writeln!(w, "{line}").and_then(|()| w.flush()) {
                Ok(()) => return true,
                Err(e) => {
                    writer.take();
                    e
                }
            }
        };
        self.close_socket();
        let waiting = scpm_fs::lock(&self.pending).take().unwrap_or_default();
        for (_, tx) in waiting {
            let _ = tx.send(Err(WorkerError::Exited(format!("{} cannot be sent requests: {failed}", self.name))));
        }
        false
    }

    /// Asks the worker to cancel request `id`, without waiting for the answer.
    pub fn send_cancel(&self, id: u64) {
        let own = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req = rpc::envelope::Request {
            id: own,
            method: "cancel",
            params: &rpc::compile::CancelParams { request_id: id },
        };
        if let Ok(line) = serde_json::to_string(&req) {
            self.write_raw_line(&line);
        }
    }

    /// Closes the child process's stdin pipe without sending SIGKILL so a helper watching
    /// stdin EOF (such as `test-runner`) can flush buffered logs and exit cleanly.
    pub fn close_stdin(&self) {
        scpm_fs::lock(&self.writer).take();
    }

    /// Closes a daemon connection in both directions, so the reading thread ends and the
    /// daemon sees the client go away (and cancels what it still runs for it). For a child
    /// process, closes its stdin.
    fn close_socket(&self) {
        #[cfg(unix)]
        if let Some(s) = &self.socket {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        scpm_fs::lock(&self.writer).take();
    }

    /// An `Exited` error with the exit status (if known) and the end of stderr.
    fn exited(&self) -> WorkerError {
        #[cfg(unix)]
        if self.socket.is_some() {
            return WorkerError::Exited(format!("{} closed the connection (see `scpm daemon logs`)", self.name));
        }
        let status = {
            let mut c = scpm_fs::lock(&self.child);
            c.as_mut().and_then(|c| {
                // Give the process a moment to finish exiting so its status is available.
                for _ in 0..20 {
                    if let Ok(Some(s)) = c.try_wait() {
                        return Some(s);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                None
            })
        };
        let status = status.map(|s| format!(" ({s})")).unwrap_or_default();
        WorkerError::Exited(format!("{} exited unexpectedly{status}{}", self.name, tail_context(&self.stderr_tail)))
    }

    /// Whether the process is still running (or the daemon connection still open).
    pub fn is_alive(&self) -> bool {
        // One lock at a time: `child` and `pending` are never held together.
        let running = scpm_fs::lock(&self.child).as_mut().is_none_or(|c| matches!(c.try_wait(), Ok(None)));
        running && scpm_fs::lock(&self.pending).is_some()
    }

    /// Kills the process (and its process group, if it has its own) and fails pending
    /// requests with `reason` right away, without waiting for stdout to close (a grandchild
    /// may keep it open). For a daemon connection, the requests in flight are cancelled and
    /// the connection is closed (the daemon stays up).
    pub fn kill(&self, reason: &str) {
        if let Some(child) = scpm_fs::lock(&self.child).as_mut() {
            if self.own_group {
                kill_process_group(child.id());
            }
            let _ = child.kill();
        } else {
            let in_flight: Vec<u64> =
                scpm_fs::lock(&self.pending).as_ref().map(|p| p.keys().copied().collect()).unwrap_or_default();
            for id in in_flight {
                self.send_cancel(id);
            }
            self.close_socket();
        }
        let waiting = scpm_fs::lock(&self.pending).take().unwrap_or_default();
        for (_, tx) in waiting {
            let _ = tx.send(Err(WorkerError::Exited(format!("{} {reason}", self.name))));
        }
    }

    /// Closes stdin and waits up to `limit` for the process to exit, killing it (and its group)
    /// after that. Returns the exit status if it exited by itself.
    pub fn wait_timeout(self, limit: Option<std::time::Duration>) -> Option<std::process::ExitStatus> {
        self.close(limit)
    }

    /// [`Worker::wait_timeout`] for a worker that may be shared.
    pub fn close(&self, limit: Option<std::time::Duration>) -> Option<std::process::ExitStatus> {
        scpm_fs::lock(&self.writer).take();
        let started = std::time::Instant::now();
        loop {
            if let Ok(Some(status)) = scpm_fs::lock(&self.child).as_mut()?.try_wait() {
                return Some(status);
            }
            if limit.is_some_and(|l| started.elapsed() >= l) {
                self.kill("did not exit in time");
                return None;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Asks a child worker to exit and waits for it; a daemon connection is just closed (the
    /// daemon is shared and stays up).
    pub fn shutdown(self) {
        if scpm_fs::lock(&self.child).is_some() {
            let _: Result<Value, _> = self.send_request("shutdown", &rpc::envelope::Empty {}, None, |_| {}, None);
        }
        self.close_socket();
        if let Some(c) = scpm_fs::lock(&self.child).as_mut() {
            let _ = c.wait();
        }
    }
}

/// `p` resolved against the current directory (unchanged if absolute or if that fails).
fn absolute(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

fn tail_context(tail: &Mutex<VecDeque<String>>) -> String {
    let t = scpm_fs::lock(tail);
    if t.is_empty() { String::new() } else { format!(":\n{}", t.iter().cloned().collect::<Vec<_>>().join("\n")) }
}

impl Drop for Worker {
    fn drop(&mut self) {
        // Closing stdin is a clean shutdown for the worker; make sure it doesn't outlive us.
        // A daemon connection is closed both ways, so the daemon drops what it runs for us.
        self.close_socket();
        let mut child = scpm_fs::lock(&self.child);
        if let Some(child) = child.as_mut()
            && matches!(child.try_wait(), Ok(None))
        {
            std::thread::sleep(std::time::Duration::from_millis(200));
            if matches!(child.try_wait(), Ok(None)) {
                let _ = child.kill();
            }
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod worker_unit_tests {
    use super::{absolute, parse_size, parse_stack_size};

    #[test]
    fn relative_classpath_entries_resolve_against_the_current_directory() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(absolute(std::path::Path::new("tools/runner.jar")), cwd.join("tools/runner.jar"));
        let abs = cwd.join("x.jar");
        assert_eq!(absolute(&abs), abs);
    }

    #[test]
    fn heap_and_stack_sizes() {
        assert_eq!(parse_size("4g"), Some(4 << 30));
        assert_eq!(parse_size("2048M"), Some(2048 << 20));
        assert_eq!(parse_size("1k"), None, "too small");
        assert_eq!(parse_size("lots"), None);
        assert_eq!(parse_size("4gb"), None);

        assert_eq!(parse_stack_size("8m"), Some(8 << 20));
        assert_eq!(parse_stack_size("512k"), Some(512 << 10));
        assert_eq!(parse_stack_size("64k"), None, "too small");
        assert_eq!(parse_stack_size("lots"), None);
    }
}

#[cfg(all(test, unix))]
mod checkout_symlink_tests {
    use super::{checkout_ancestors, worker_out};
    use crate::helpers::find_jar;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};

    /// A checkout with a built compile worker jar.
    fn checkout(dir: &Path) {
        let jars = worker_out(dir).join("scala-3.9.0/scpm-compile-worker");
        fs::create_dir_all(&jars).unwrap();
        fs::write(jars.join("scpm-compile-worker_3-0.1.0.jar"), b"").unwrap();
    }

    fn binary(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"").unwrap();
    }

    fn find(exe: &Path) -> Option<PathBuf> {
        checkout_ancestors(exe).into_iter().find_map(|d| find_jar(&worker_out(&d), "scpm-compile-worker"))
    }

    #[test]
    fn a_symlinked_binary_finds_its_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let co = tmp.path().join("checkout");
        checkout(&co);
        let exe = co.join("target/release/scpm");
        binary(&exe);
        let link = tmp.path().join("home/.local/bin/scpm");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        symlink(&exe, &link).unwrap();

        let found = find(&link).expect("found through the symlink");
        assert_eq!(found.file_name().unwrap(), "scpm-compile-worker_3-0.1.0.jar");
        assert!(found.starts_with(co.canonicalize().unwrap()), "{}", found.display());
        assert_eq!(find(&exe), Some(found), "and from the binary itself");
        assert_eq!(find(&tmp.path().join("home/.local/bin/missing")), None);
    }

    #[test]
    fn a_checkout_whose_target_dir_is_a_symlink_still_finds_itself() {
        // `<checkout>/target` → another disk: only the path as started leads back to the checkout.
        let tmp = tempfile::tempdir().unwrap();
        let co = tmp.path().join("checkout");
        checkout(&co);
        let fast = tmp.path().join("fast/target");
        binary(&fast.join("release/scpm"));
        symlink(&fast, co.join("target")).unwrap();

        let found = find(&co.join("target/release/scpm")).expect("found above the path as started");
        assert!(found.starts_with(&co), "{}", found.display());
    }
}

#[cfg(all(test, unix))]
mod request_encoding_tests {
    use super::{Worker, WorkerError};
    use serde::Serialize;
    use std::ffi::OsStr;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    #[test]
    fn encoding_error_stays_local_and_keeps_worker_usable() {
        let (client, server) = UnixStream::pair().unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
        let server_thread = std::thread::spawn(move || {
            let mut writer = server.try_clone().unwrap();
            let mut reader = BufReader::new(server);
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 0) {
                let req: serde_json::Value = serde_json::from_str(&line).unwrap();
                let id = req["id"].as_u64().unwrap();
                if req["method"] == "slow" {
                    started_tx.send(()).unwrap();
                    let _ = gate_rx.recv();
                }
                writeln!(writer, "{{\"id\":{id},\"result\":{{\"ok\":true}}}}").unwrap();
                writer.flush().unwrap();
                line.clear();
            }
        });

        let worker =
            Arc::new(Worker::over_socket("test worker", client, Duration::from_secs(5), false, |_| {}).unwrap());

        // Start an in-flight request and wait until the server has received it.
        let w1 = worker.clone();
        let in_flight = std::thread::spawn(move || w1.request("slow", serde_json::json!({})));
        started_rx.recv().unwrap();

        // Send a request with a non-UTF-8 PathBuf that fails JSON serialization.
        #[derive(Serialize)]
        struct BadPath {
            path: PathBuf,
        }
        let bad = BadPath { path: PathBuf::from(OsStr::from_bytes(b"\xff")) };
        let err = worker.request_typed::<_, serde_json::Value>("bad", &bad).unwrap_err();
        assert!(matches!(err, WorkerError::Setup(ref m) if m.contains("failed to encode")), "{err}");

        // Release the concurrent in-flight request and verify it completes normally.
        gate_tx.send(()).unwrap();
        let slow_reply = in_flight.join().unwrap().unwrap();
        assert_eq!(slow_reply["ok"], true);

        // Verify the worker still accepts subsequent requests.
        let ok_reply: serde_json::Value = worker.request_typed("ping", &serde_json::json!({})).unwrap();
        assert_eq!(ok_reply["ok"], true);

        Arc::try_unwrap(worker).ok().expect("only reference left").shutdown();
        let _ = server_thread.join();
    }
}
