//! Persistent or per-command compile worker management (`WorkerSlot` and `WorkerHandle`).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::report::{Diagnostic, Event, Position, Range, Reporter, Severity};
use crate::toolchain::{CompileError, Toolchain};
use scpk_jvm::helpers::Helper;
use scpk_jvm::rpc::compile::{Action, CompileEvent, CompileParams, CompileResult, Pos, Range as RpcRange};
use scpk_jvm::worker::{self, Worker, WorkerError};

/// Makes the edit paths of a quick-fix action workspace-relative.
fn relative_edits(root: &Path, mut action: Action) -> Value {
    for edit in &mut action.edits {
        if let Some(rel) = edit.file.as_deref().map(Path::new).and_then(|f| f.strip_prefix(root).ok()) {
            edit.file = Some(rel.to_string_lossy().replace('\\', "/"));
        }
    }
    serde_json::to_value(action).unwrap_or(Value::Null)
}

/// Converts a worker diagnostic event to the run schema (workspace-relative paths).
#[allow(clippy::too_many_arguments)]
fn diagnostic(
    root: &Path,
    task: &str,
    severity: &str,
    file: Option<&str>,
    range: Option<RpcRange>,
    code: Option<String>,
    message: String,
    rendered: Option<String>,
    actions: Vec<Action>,
) -> Diagnostic {
    let severity = match severity {
        "error" => Severity::Error,
        "warning" => Severity::Warning,
        _ => Severity::Info,
    };
    let file = file.map(|f| {
        let p = Path::new(f);
        p.strip_prefix(root).unwrap_or(p).to_string_lossy().replace('\\', "/")
    });
    let pos = |p: Pos| Position { line: p.line, col: p.col };
    let range = range.map(|r| Range { start: pos(r.start), end: pos(r.end) });
    Diagnostic {
        task: task.to_string(),
        severity,
        file,
        range,
        code,
        message,
        rendered,
        actions: actions.into_iter().map(|a| relative_edits(root, a)).collect(),
    }
}

/// Where worker events go for the command currently using the worker.
#[derive(Default)]
struct Route {
    reporter: Option<Arc<Reporter>>,
    root: PathBuf,
    /// Events of workers (connections) with this generation or older are dropped: they
    /// belong to a cancelled command. A worker that was merely replaced (e.g. a retry on a
    /// new daemon connection) keeps routing, so requests still in flight on it lose nothing.
    cancelled_upto: u64,
}

/// How long to wait before trying the daemon again after it failed.
const DAEMON_RETRY: Duration = Duration::from_secs(60);

struct SlotWorker {
    classpath: Vec<PathBuf>,
    worker: Arc<Worker>,
    daemon: bool,
}

/// A compile worker that can outlive one command: a connection to the shared daemon, or a
/// worker JVM this process owns (in CI, with `--no-daemon`, or if the daemon can't start).
/// The MCP server keeps one slot for its lifetime. Commands using one slot must not overlap.
pub struct WorkerSlot {
    worker: Mutex<Option<SlotWorker>>,
    /// The installed worker, for [`WorkerSlot::cancel`] (which must not wait for `worker`,
    /// held while a worker starts).
    live: Mutex<Option<Arc<Worker>>>,
    route: Arc<Mutex<Route>>,
    generations: AtomicU64,
    use_daemon: bool,
    /// After the daemon failed: when to try it again.
    daemon_retry_at: Mutex<Option<Instant>>,
    /// Set at the start of a command when a fallback worker should give way to the daemon.
    retry_daemon: AtomicBool,
    cancelled: AtomicBool,
}

impl WorkerSlot {
    /// Creates a worker slot that connects to the shared daemon only when `use_daemon` is true.
    pub fn new(use_daemon: bool) -> Self {
        WorkerSlot {
            worker: Mutex::new(None),
            live: Mutex::new(None),
            route: Arc::new(Mutex::new(Route::default())),
            generations: AtomicU64::new(0),
            use_daemon,
            daemon_retry_at: Mutex::new(None),
            retry_daemon: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
        }
    }
}

impl Default for WorkerSlot {
    fn default() -> Self {
        Self::new(scpk_jvm::daemon::enabled())
    }
}

/// JVM options for a non-daemon compile worker (`SCPK_WORKER_HEAP` and `SCPK_WORKER_STACK`).
fn worker_jvm_options() -> Result<Vec<String>, WorkerError> {
    let heap = std::env::var("SCPK_WORKER_HEAP").ok();
    let stack = std::env::var("SCPK_WORKER_STACK").ok();
    worker_jvm_options_from(heap.as_deref(), stack.as_deref())
}

fn worker_jvm_options_from(heap: Option<&str>, stack: Option<&str>) -> Result<Vec<String>, WorkerError> {
    let mut opts = Vec::new();
    if let Some(heap) = heap.filter(|h| !h.is_empty()) {
        if scpk_jvm::worker::parse_size(heap).is_none() {
            return Err(WorkerError::Setup(format!("SCPK_WORKER_HEAP={heap} is not a heap size such as 4g or 2048m")));
        }
        opts.push(format!("-Xmx{heap}"));
    }
    opts.push(scpk_jvm::worker::worker_stack_option_from(stack)?);
    Ok(opts)
}

impl WorkerSlot {
    fn daemon_due(&self) -> bool {
        self.use_daemon && scpk_fs::lock(&self.daemon_retry_at).is_none_or(|t| Instant::now() >= t)
    }

    /// At the start of a command: if we fell back to our own worker a while ago, try the
    /// daemon again (nothing is in flight between commands, so switching is safe).
    fn begin_command(&self) {
        let fallback = scpk_fs::lock(&self.worker).as_ref().is_some_and(|w| !w.daemon);
        self.retry_daemon.store(fallback && self.daemon_due(), Ordering::SeqCst);
    }

    /// The running worker for `classpath`, starting (or restarting) it if needed.
    ///
    /// The slot's lock is held while a worker starts, but [`WorkerSlot::cancel`] (run on the MCP
    /// reader thread) never waits for it: it reaches the worker through `live`. A new worker is
    /// published there before its handshake, so a cancel can kill one that hangs starting up.
    fn get(&self, classpath: Vec<PathBuf>, log: &Path, reporter: &Reporter) -> Result<Arc<Worker>, CompileError> {
        let cancelled = || Err(CompileError::Setup("cancelled".into()));
        if self.cancelled.load(Ordering::SeqCst) {
            return cancelled();
        }
        let mut slot = scpk_fs::lock(&self.worker);
        let retry = self.retry_daemon.swap(false, Ordering::SeqCst);
        if let Some(s) = slot.as_ref()
            && s.classpath == classpath
            && s.worker.is_alive()
            && !retry
        {
            return Ok(s.worker.clone());
        }
        let generation = self.generations.fetch_add(1, Ordering::SeqCst) + 1;
        let route = self.route.clone();
        let on_event = move |event: Value| {
            let Ok(CompileEvent::Diagnostic {
                target, severity, file, range, code, message, rendered, actions, ..
            }) = serde_json::from_value::<CompileEvent>(event)
            else {
                return;
            };
            let route = scpk_fs::lock(&route);
            if generation <= route.cancelled_upto {
                return;
            }
            if let Some(reporter) = route.reporter.as_ref() {
                reporter.emit(Event::Diagnostic(diagnostic(
                    &route.root,
                    &target,
                    &severity,
                    file.as_deref(),
                    range,
                    code,
                    message,
                    rendered,
                    actions,
                )));
            }
        };
        let install = |slot: &mut Option<SlotWorker>, w: Worker, daemon: bool| {
            scpk_fs::lock(&self.live).take();
            if let Some(old) = slot.take()
                && let Ok(old) = Arc::try_unwrap(old.worker)
            {
                old.shutdown();
            }
            let w = Arc::new(w);
            *scpk_fs::lock(&self.live) = Some(w.clone());
            {
                // A cancel that came in while the worker started applies to it too.
                let route = scpk_fs::lock(&self.route);
                if self.cancelled.load(Ordering::SeqCst) {
                    drop(route);
                    w.kill("was stopped (request cancelled)");
                    return Err(CompileError::Setup("cancelled".into()));
                }
            }
            *slot = Some(SlotWorker { classpath: classpath.clone(), worker: w.clone(), daemon });
            Ok(w)
        };
        if self.daemon_due() {
            match scpk_jvm::daemon::connect_or_start(&classpath, on_event.clone()) {
                Ok(w) => {
                    *scpk_fs::lock(&self.daemon_retry_at) = None;
                    return install(&mut slot, w, true);
                }
                Err(e) => {
                    reporter.emit(Event::Log {
                        task: "workspace".into(),
                        level: "warn".into(),
                        message: format!("compiling without the shared daemon: {e}"),
                    });
                    *scpk_fs::lock(&self.daemon_retry_at) = Some(Instant::now() + DAEMON_RETRY);
                    // Keep using our own worker if it is fine.
                    if let Some(s) = slot.as_ref()
                        && s.classpath == classpath
                        && s.worker.is_alive()
                    {
                        return Ok(s.worker.clone());
                    }
                }
            }
        }
        // A cancel during a slow daemon start: don't start a worker of our own either.
        if self.cancelled.load(Ordering::SeqCst) {
            return cancelled();
        }
        let jvm_options = worker_jvm_options()?;
        let mut allow_aot = true;
        loop {
            if self.cancelled.load(Ordering::SeqCst) {
                return cancelled();
            }
            let spec = worker::Spawn {
                name: "the compile worker",
                classpath: &classpath,
                main: "scpk.worker.Main",
                jvm_options: &jvm_options,
                env: Vec::new(),
                cwd: None,
                log_file: Some(log),
                // The handshake runs below, once a cancel can reach the worker.
                initialize: false,
                own_process_group: false,
                clear_env: false,
                java: None,
                aot: allow_aot.then_some(Helper::CompileWorker),
                cancel: Some(&self.cancelled),
            };
            let worker = Worker::spawn(spec, on_event.clone())?;
            let aot_cache = worker.aot_cache().cloned();
            let w = install(&mut slot, worker, false)?;
            match w.initialize(None) {
                Ok(_) => return Ok(w),
                Err(WorkerError::Exited(_)) if aot_cache.is_some() && !self.cancelled.load(Ordering::SeqCst) => {
                    slot.take();
                    scpk_fs::lock(&self.live).take();
                    if let Some(archive) = &aot_cache {
                        scpk_jvm::aot::invalidate_cache(archive);
                    }
                    allow_aot = false;
                }
                Err(e) => {
                    // Don't keep a worker that failed its handshake (it may still be running).
                    slot.take();
                    scpk_fs::lock(&self.live).take();
                    w.kill("failed to start");
                    return Err(e.into());
                }
            }
        }
    }

    /// Cancels the current command (e.g. a cancelled MCP call): in-flight compiles fail with
    /// `reason` (and are cancelled in the daemon), their late events are dropped, and no
    /// worker is (re)started until [`WorkerSlot::reset_cancel`].
    pub fn cancel(&self, reason: &str) {
        self.cancelled.store(true, Ordering::SeqCst);
        scpk_fs::lock(&self.route).cancelled_upto = self.generations.load(Ordering::SeqCst);
        if let Some(w) = scpk_fs::lock(&self.live).as_ref() {
            w.kill(reason);
        }
    }

    /// Forgets `w` (if it is still the slot's worker), so the next request gets a new one.
    fn discard(&self, w: &Arc<Worker>) {
        let mut slot = scpk_fs::lock(&self.worker);
        if slot.as_ref().is_some_and(|s| Arc::ptr_eq(&s.worker, w)) {
            slot.take();
            scpk_fs::lock(&self.live).take();
        }
    }

    /// Allows the next command to use (and start) the worker again.
    pub fn reset_cancel(&self) {
        self.cancelled.store(false, Ordering::SeqCst);
    }

    /// Stops the worker, if one is running.
    pub fn shutdown(&self) {
        scpk_fs::lock(&self.live).take();
        if let Some(s) = scpk_fs::lock(&self.worker).take()
            && let Ok(w) = Arc::try_unwrap(s.worker)
        {
            w.shutdown();
        }
    }
}

/// One command's view of a worker slot: routes the worker's events to this command's reporter.
///
/// Use [`BuildSession::start`](crate::session::BuildSession::start) for a standalone command
/// or [`BuildSession::shared`](crate::session::BuildSession::shared) for a server request.
/// Obtain the handle from [`BuildSession::worker`](crate::session::BuildSession::worker)
/// and drop it before finishing the session. Dropping detaches the reporter and stops
/// only owned workers.
pub struct WorkerHandle<'a> {
    tc: &'a Toolchain<'a>,
    pub(crate) reporter: Arc<Reporter>,
    slot: Slot<'a>,
    /// Why the worker couldn't start (not retried within one command).
    failed: Mutex<Option<String>>,
}

enum Slot<'a> {
    Owned(Box<WorkerSlot>),
    Borrowed(&'a WorkerSlot),
}

impl std::ops::Deref for Slot<'_> {
    type Target = WorkerSlot;

    fn deref(&self) -> &WorkerSlot {
        match self {
            Self::Owned(slot) => slot,
            Self::Borrowed(slot) => slot,
        }
    }
}

impl<'a> WorkerHandle<'a> {
    pub(crate) fn cancellation(&self) -> &AtomicBool {
        &self.slot.cancelled
    }
    pub(crate) fn owned(tc: &'a Toolchain<'a>, reporter: Arc<Reporter>, use_daemon: bool) -> Self {
        Self::attach(tc, reporter, Slot::Owned(Box::new(WorkerSlot::new(use_daemon))))
    }

    pub(crate) fn borrowed(tc: &'a Toolchain<'a>, reporter: Arc<Reporter>, slot: &'a WorkerSlot) -> Self {
        Self::attach(tc, reporter, Slot::Borrowed(slot))
    }

    fn attach(tc: &'a Toolchain<'a>, reporter: Arc<Reporter>, slot: Slot<'a>) -> Self {
        {
            let mut route = scpk_fs::lock(&slot.route);
            route.reporter = Some(reporter.clone());
            route.root = tc.ws.root.clone();
        }
        slot.begin_command();
        WorkerHandle { tc, reporter, slot, failed: Mutex::new(None) }
    }

    fn get(&self) -> Result<Arc<Worker>, String> {
        let mut failed = scpk_fs::lock(&self.failed);
        if let Some(e) = failed.as_ref() {
            return Err(e.clone());
        }
        let started = self
            .tc
            .worker_classpath()
            .and_then(|cp| self.slot.get(cp, &self.tc.ws.root.join(".scpk/logs/worker.log"), &self.reporter))
            .map_err(|e| e.to_string());
        if let Err(e) = &started {
            *failed = Some(e.clone());
        }
        started
    }

    /// Sends a compile request. One that reaches a daemon while it stops (after its idle
    /// timeout, or `scpk daemon stop`) is retried once on a new connection.
    pub(crate) fn compile(&self, params: &CompileParams) -> Result<CompileResult, WorkerError> {
        let w = self.get().map_err(WorkerError::Setup)?;
        match w.request_typed("compile", params) {
            Err(WorkerError::Remote { code, .. }) if code == "unavailable" => {
                self.slot.discard(&w);
                self.get().map_err(WorkerError::Setup)?.request_typed("compile", params)
            }
            reply => reply,
        }
    }
}

impl Drop for WorkerHandle<'_> {
    fn drop(&mut self) {
        scpk_fs::lock(&self.slot.route).reporter = None;
        if matches!(self.slot, Slot::Owned(_)) {
            self.slot.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn early_exit_detaches_the_reporter_and_reuses_the_slot() {
        use crate::session::BuildSession;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("scpk.yaml"), "name: app\nscala: none\n").unwrap();
        let ws = scpk_model::workspace::load(root).unwrap();
        let lock = scpk_model::lockfile::Lockfile::default().project("linux-x86_64").unwrap();
        let tc = Toolchain::with_cache(&ws, &lock, root).unwrap();
        let slot = WorkerSlot::new(false);
        let cancel = AtomicBool::new(false);
        {
            let mut session = BuildSession::shared(root, "compile", &slot, &cancel).unwrap().unwrap();
            let _worker = session.worker(&tc);
            assert!(scpk_fs::lock(&slot.route).reporter.is_some());
        }
        assert!(scpk_fs::lock(&slot.route).reporter.is_none());
        let mut session = BuildSession::shared(root, "test", &slot, &cancel).unwrap().unwrap();
        let reporter = session.reporter().clone();
        let worker = session.worker(&tc);
        assert!(Arc::ptr_eq(scpk_fs::lock(&slot.route).reporter.as_ref().unwrap(), &reporter));
        drop(worker);
        cancel.store(true, Ordering::SeqCst);
        assert!(!session.finish(Ok(true)).ok(), "late success after cancellation");
        assert!(scpk_fs::lock(&slot.route).reporter.is_none());
    }

    #[test]
    fn a_cancelled_slot_starts_no_worker() {
        let slot = WorkerSlot::default();
        slot.cancel("was stopped");
        let dir = tempfile::tempdir().unwrap();
        let session =
            crate::session::BuildSession::start(dir.path(), "compile", crate::report::Mode::Quiet, false).unwrap();
        let started =
            slot.get(vec![PathBuf::from("/nonexistent.jar")], Path::new("/nonexistent/worker.log"), session.reporter());
        assert!(matches!(started, Err(CompileError::Setup(m)) if m == "cancelled"));
        assert!(slot.worker.lock().unwrap().is_none());
    }

    #[test]
    fn worker_heap_and_stack_env_parse_or_reject_sizes() {
        assert_eq!(worker_jvm_options_from(None, None).unwrap(), vec!["-Xss8m"]);
        assert_eq!(worker_jvm_options_from(Some(""), Some("")).unwrap(), vec!["-Xss8m"]);
        assert_eq!(worker_jvm_options_from(Some("768m"), None).unwrap(), vec!["-Xmx768m", "-Xss8m"]);
        assert_eq!(worker_jvm_options_from(Some("1g"), Some("4m")).unwrap(), vec!["-Xmx1g", "-Xss4m"]);
        for bad in ["1k", "lots", "4gb"] {
            let err = worker_jvm_options_from(Some(bad), None).unwrap_err();
            assert!(
                matches!(err, WorkerError::Setup(ref msg) if msg.contains("SCPK_WORKER_HEAP") && msg.contains(bad)),
                "unexpected error for {bad}: {err:?}"
            );
        }
        for bad in ["16k", "lots", "8mb"] {
            let err = worker_jvm_options_from(None, Some(bad)).unwrap_err();
            assert!(
                matches!(err, WorkerError::Setup(ref msg) if msg.contains("SCPK_WORKER_STACK") && msg.contains(bad)),
                "unexpected error for {bad}: {err:?}"
            );
        }
    }
}
