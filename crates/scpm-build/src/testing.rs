//! `scpm test` and `scpm run`: forked JVMs on the locked runtime classpaths.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::compile;
use crate::report::{Event, Reporter, TaskStatus, TestCase, TestFailure, plain_text};
use crate::session::BuildSession;
use crate::toolchain::{CompileError, Toolchain, runtime_classpath, runtime_classpath_unchecked};
use scpm_jvm::rpc::test_runner::{DiscoverParams, DiscoverResult, RunParams, RunResult, RunStatus, TestEvent};
use scpm_jvm::worker::{self, Worker};
use scpm_model::graph::Graph;
use scpm_model::lockfile::{ClasspathEntry, ClasspathKind};
use scpm_model::out_layout::VariantOut;
use scpm_model::workspace::Variant;

/// Cancellation handle for a single test run: tracks the cancellation flag and the test JVMs
/// spawned for that run so cancelling kills only that run's workers and prevents starting more.
#[derive(Default)]
pub struct CancelToken {
    cancelled: std::sync::atomic::AtomicBool,
    running: Mutex<Vec<std::sync::Weak<Worker>>>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Marks this run cancelled and kills every live test JVM registered with it.
    pub fn cancel(&self, reason: &str) {
        self.cancelled.store(true, std::sync::atomic::Ordering::SeqCst);
        let mut running = scpm_fs::lock(&self.running);
        running.retain(|w| w.strong_count() > 0);
        for w in running.iter().filter_map(std::sync::Weak::upgrade) {
            w.kill(reason);
        }
    }

    /// Registers a live runner and immediately kills it if cancellation already fired.
    fn register(&self, runner: &Arc<Worker>) {
        {
            let mut running = scpm_fs::lock(&self.running);
            running.retain(|w| w.strong_count() > 0);
            running.push(Arc::downgrade(runner));
        }
        // A cancel between the queue's check and the registration above didn't see this runner;
        // re-checking after registering closes the race (`cancel` sets the flag, then kills).
        if self.is_cancelled() {
            runner.kill("was stopped (request cancelled)");
        }
    }
}

/// Default per-variant test timeout in seconds (30 minutes).
pub const DEFAULT_TEST_TIMEOUT_SECS: u64 = 1800;

/// How long a test JVM may take to exit after it reported its results.
const EXIT_GRACE: Duration = Duration::from_secs(30);

/// How long test discovery ([`discover_tests_cached`]) may take.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Default)]
pub struct TestOptions {
    /// Globs on fully qualified suite names.
    pub filters: Vec<String>,
    /// Only these test cases.
    pub test_names: Vec<String>,
    /// Extra arguments passed through to the test framework (`scpm test -- <args>`).
    pub framework_args: Vec<String>,
    /// Maximum number of suites to run concurrently inside each test JVM (overrides `testParallelism`).
    pub suite_parallelism: Option<u32>,
    /// Per-variant timeout for the forked test JVM (`None`: no limit).
    pub timeout: Option<Duration>,
    /// The JUnit report's file name in `test-reports/` (`None`: `junit.xml`). Several runs of
    /// one variant in one request (per-suite selections) each need their own.
    pub report_name: Option<String>,
    /// Extra JVM options passed to the forked test JVM (e.g. `--jvm-opt` / `--debug`).
    pub extra_jvm_options: Vec<String>,
    /// Debug mode: run variants sequentially and stream logs immediately so JDWP port banners
    /// appear before the suspended JVM waits for a debugger.
    pub debug: bool,
}

/// JVM agentlib flag that suspends the JVM and opens a JDWP debug listener on `127.0.0.1:<port>`.
pub fn jdwp_option(port: u16) -> String {
    format!("-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,address=127.0.0.1:{port}")
}

/// Effective suite-level parallelism for `v` (`None` when sequential, matching the runner default `1`).
pub fn effective_suite_parallelism(v: &Variant, opts: &TestOptions) -> Option<u32> {
    if opts.debug {
        return None;
    }
    let n = opts.suite_parallelism.or(v.test_parallelism).unwrap_or(1);
    (n > 1).then_some(n)
}

/// Outcome of [`compile_and_test`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompileAndTestOutcome {
    /// Compilation and all selected tests passed.
    Passed,
    /// Compilation failed or at least one test failed/crashed.
    Failed,
    /// No selected variant had test sources (and no suite/test filters were active).
    NoTests,
    /// Suite or test filters were active, but zero tests ran.
    NoFilteredMatch,
}

/// Prepared once for the whole selection, before compiling or running the
/// first suite. Repeated per-suite runs must keep each other's reports.
pub struct PreparedTests<'a> {
    pub variants: Vec<&'a Variant>,
    pub runner_cp: Vec<PathBuf>,
}

fn prepare_tests<'a>(
    tc: &'a Toolchain,
    selected: &BTreeSet<String>,
    reporter: &Reporter,
    on_helper: impl Fn(scpm_jvm::helpers::Helper),
) -> Result<PreparedTests<'a>, CompileError> {
    // Include targets whose last test disappeared, even if discovery fails.
    clear_reports_of(&tc.ws.root, selected.iter().map(String::as_str), reporter);
    let variants = with_tests(tc, selected)?;
    let runner_cp = if variants.is_empty() {
        Vec::new()
    } else {
        on_helper(scpm_jvm::helpers::Helper::TestRunner);
        runner_classpath(tc)?
    };
    Ok(PreparedTests { variants, runner_cp })
}

/// Clear stale reports, discover tests and compile all requested targets once.
/// None denotes a failed build. The worker detaches before any test JVM starts.
pub fn compile_tests<'a>(
    tc: &'a Toolchain,
    graph: &Graph,
    selected: &BTreeSet<String>,
    session: &mut BuildSession<'_>,
    cancel: &CancelToken,
    on_helper: impl Fn(scpm_jvm::helpers::Helper),
) -> Result<Option<PreparedTests<'a>>, CompileError> {
    let prepared = prepare_tests(tc, selected, session.reporter(), &on_helper)?;
    if cancel.is_cancelled() {
        return Ok(None);
    }
    on_helper(scpm_jvm::helpers::Helper::CompileWorker);
    let scope = compile::Scope { tests: true, runtime: true };
    let compiled = compile::compile(tc, graph, selected, scope, &session.worker(tc))?;
    Ok(compiled.then_some(prepared))
}

/// Compiles `selected` (with test sources and runtime dependencies) and runs their tests.
///
/// Clears stale JUnit reports for `selected` before compiling so any subsequent failure leaves
/// no passing report from an earlier run. The worker detaches before tests begin.
pub fn compile_and_test(
    tc: &Toolchain,
    graph: &Graph,
    selected: &BTreeSet<String>,
    opts: &TestOptions,
    session: &mut BuildSession<'_>,
    cancel: &CancelToken,
    on_helper: impl Fn(scpm_jvm::helpers::Helper),
) -> Result<CompileAndTestOutcome, CompileError> {
    let filtered = !opts.filters.is_empty() || !opts.test_names.is_empty();
    let Some(PreparedTests { variants, runner_cp }) = compile_tests(tc, graph, selected, session, cancel, on_helper)?
    else {
        return Ok(CompileAndTestOutcome::Failed);
    };
    // Release the workspace build lock before spawning suspended debug test JVMs so other
    // commands in this workspace are not blocked while waiting for a debugger.
    if opts.debug {
        session.release_for_debug();
    }
    if variants.is_empty() {
        return Ok(if filtered { CompileAndTestOutcome::NoFilteredMatch } else { CompileAndTestOutcome::NoTests });
    }
    let reporter = session.reporter();
    let ok = run_tests(tc, &variants, &runner_cp, opts, reporter, cancel);
    if filtered && reporter.tests_run() == 0 {
        return Ok(CompileAndTestOutcome::NoFilteredMatch);
    }
    Ok(if ok { CompileAndTestOutcome::Passed } else { CompileAndTestOutcome::Failed })
}

/// The test runner's classpath, checked before anything is compiled.
pub fn runner_classpath(tc: &Toolchain) -> Result<Vec<PathBuf>, CompileError> {
    let mut cp = vec![worker::helper_jar(scpm_jvm::helpers::Helper::TestRunner)?];
    cp.extend(tc.boot(&worker::test_runner_boot())?);
    Ok(cp)
}

/// Variants among `targets` that have test sources.
pub fn with_tests<'a>(tc: &'a Toolchain, targets: &BTreeSet<String>) -> Result<Vec<&'a Variant>, CompileError> {
    let mut found = Vec::new();
    for v in targets.iter().filter_map(|id| tc.ws.variant(id)) {
        if !crate::compile::source_files(&tc.ws.root, &v.test_sources)?.is_empty() {
            found.push(v);
        }
    }
    Ok(found)
}

/// Remove old reports under the output lock, including on failures before
/// a test run has a toolchain. Surface cleanup failures through the reporter.
pub fn clear_reports_of<'a>(root: &Path, ids: impl IntoIterator<Item = &'a str>, reporter: &Reporter) {
    for id in ids {
        let dir = VariantOut::new(root, id).test_reports();
        match fs::remove_dir_all(&dir) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => reporter.emit(Event::Log {
                task: "workspace".into(),
                level: "warn".into(),
                message: format!("could not remove the old test reports in {}: {e}", dir.display()),
            }),
            _ => {}
        }
    }
}

/// Runs the tests of `variants` (already compiled). Returns whether all passed.
pub fn run_tests(
    tc: &Toolchain,
    variants: &[&Variant],
    runner_cp: &[PathBuf],
    opts: &TestOptions,
    reporter: &Arc<Reporter>,
    cancel: &CancelToken,
) -> bool {
    reporter.set_stream_logs(variants.len() == 1 || opts.debug);
    let all_ok = Mutex::new(true);
    let queue = Mutex::new(variants.to_vec());
    let parallelism =
        if opts.debug { 1 } else { std::thread::available_parallelism().map(|n| n.get() / 2).unwrap_or(2).clamp(1, 4) };
    std::thread::scope(|s| {
        for _ in 0..parallelism {
            s.spawn(|| {
                loop {
                    // Pop in its own statement: the guard must not live through the run.
                    let next = scpm_fs::lock(&queue).pop();
                    let Some(v) = next else { break };
                    if cancel.is_cancelled() {
                        *scpm_fs::lock(&all_ok) = false;
                        break;
                    }
                    if !run_variant_tests(tc, v, runner_cp, opts, reporter, cancel) {
                        *scpm_fs::lock(&all_ok) = false;
                    }
                }
            });
        }
    });
    all_ok.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Resolves a runner-reported failure file (relative to its source root, or an absolute source
/// path such as Weaver's macro-captured `SourceLocation`) to a workspace-relative path:
/// direct match first, then canonicalized workspace prefix, then source-root suffix, then file name.
fn resolve_failure_file(root: &Path, roots: &[PathBuf], rel: &str) -> Option<String> {
    let raw = Path::new(rel);
    if raw.is_absolute() {
        if let Ok(stripped) = raw.strip_prefix(root)
            && root.join(stripped).is_file()
        {
            return Some(stripped.to_string_lossy().replace('\\', "/"));
        }
        if let (Ok(canon_root), Ok(canon_file)) = (root.canonicalize(), raw.canonicalize())
            && let Ok(stripped) = canon_file.strip_prefix(&canon_root)
            && canon_file.is_file()
        {
            return Some(stripped.to_string_lossy().replace('\\', "/"));
        }
        let rel_slash = rel.replace('\\', "/");
        for d in roots {
            let d_slash = d.to_string_lossy().replace('\\', "/");
            let needle = format!("/{}/", d_slash.trim_matches('/'));
            if let Some(pos) = rel_slash.rfind(&needle) {
                let tail = &rel_slash[pos + needle.len()..];
                let candidate = d.join(tail);
                if root.join(&candidate).is_file() {
                    return Some(candidate.to_string_lossy().replace('\\', "/"));
                }
            }
        }
    }
    let found = (!raw.is_absolute())
        .then(|| roots.iter().map(|d| d.join(rel)).find(|p| root.join(p).is_file()))
        .flatten()
        .or_else(|| {
            let name = raw.file_name()?;
            roots.iter().find_map(|d| {
                ignore::WalkBuilder::new(root.join(d))
                    .standard_filters(false)
                    .build()
                    .flatten()
                    .find(|e| e.file_name() == name && e.path().is_file())
                    .and_then(|e| e.path().strip_prefix(root).ok().map(Path::to_path_buf))
            })
        })?;
    Some(found.to_string_lossy().replace('\\', "/"))
}

fn run_variant_tests(
    tc: &Toolchain,
    v: &Variant,
    runner_cp: &[PathBuf],
    opts: &TestOptions,
    reporter: &Arc<Reporter>,
    cancel: &CancelToken,
) -> bool {
    let task = format!("{}#test", v.id);
    reporter.emit(Event::TaskStart { task: task.clone() });
    let started = Instant::now();
    let cases: Arc<Mutex<Vec<TestCase>>> = Arc::new(Mutex::new(Vec::new()));
    let (status, message) = match fork_runner(tc, v, runner_cp, opts, reporter, &task, &cases, cancel) {
        Ok(outcome) => outcome,
        Err(e) => (TaskStatus::Crashed, Some(e.to_string())),
    };
    let cases = scpm_fs::lock(&cases).clone();
    let report = opts.report_name.as_deref().unwrap_or("junit.xml");
    if let Err(e) = write_junit(&tc.ws.root, v, report, &cases, status, message.as_deref()) {
        reporter.emit(Event::Log { task: task.clone(), level: "warn".into(), message: format!("JUnit report: {e}") });
    }
    reporter.emit(Event::TaskEnd {
        task,
        status,
        duration_ms: started.elapsed().as_millis() as u64,
        message,
        compiled_sources: None,
    });
    status == TaskStatus::Ok
}

/// Inputs for one forked test JVM and its first RPC. Timeouts, cancellation and process
/// lifetime belong to the executor and do not affect the command a client can replay.
pub struct TestLaunchPlan {
    java: worker::Java,
    classpath: Vec<PathBuf>,
    jvm_options: Vec<String>,
    env: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    cwd: PathBuf,
    params: RunParams,
}

impl TestLaunchPlan {
    const METHOD: &'static str = "run";

    /// Build a plan after compiling the variant, using the preflight [`runner_classpath`].
    pub fn new(tc: &Toolchain, v: &Variant, runner_cp: &[PathBuf], opts: &TestOptions) -> Result<Self, CompileError> {
        let mut classpath = runner_cp.to_vec();
        classpath.extend(runtime_classpath(tc, v, true)?);
        let test_cwd = tc.ws.test_working_dir(v);
        let mut jvm_options = v.jvm_options.clone();
        jvm_options.extend(opts.extra_jvm_options.iter().cloned());
        let params = RunParams {
            target: v.id.clone(),
            test_classes_dirs: vec![VariantOut::new(&tc.ws.root, &v.id).test_classes()],
            frameworks: Vec::new(),
            filters: opts.filters.clone(),
            test_names: opts.test_names.clone(),
            framework_args: opts.framework_args.clone(),
            parallelism: effective_suite_parallelism(v, opts),
        };
        Ok(Self {
            java: worker::java()?,
            classpath,
            jvm_options,
            env: v.env.iter().map(|(k, val)| (k.into(), val.into())).collect(),
            cwd: test_cwd,
            params,
        })
    }

    fn spec(&self) -> worker::Spawn<'_> {
        worker::Spawn {
            name: "the test JVM",
            classpath: &self.classpath,
            main: "scpm.testrunner.Main",
            jvm_options: &self.jvm_options,
            env: self.env.clone(),
            cwd: Some(&self.cwd),
            log_file: None,
            initialize: false,
            own_process_group: true,
            clear_env: false,
            java: Some(self.java.clone()),
            aot: None,
            cancel: None,
        }
    }

    pub fn command(&self) -> Result<Command, CompileError> {
        Ok(self.spec().command()?)
    }

    /// The test runner must receive this line followed by a newline, with stdin kept open.
    pub fn request_line(&self) -> Result<String, CompileError> {
        worker::initial_request_line(Self::METHOD, &self.params).map_err(|e| CompileError::Setup(e.to_string()))
    }
}

#[allow(clippy::too_many_arguments)]
fn fork_runner(
    tc: &Toolchain,
    v: &Variant,
    runner_cp: &[PathBuf],
    opts: &TestOptions,
    reporter: &Arc<Reporter>,
    task: &str,
    cases: &Arc<Mutex<Vec<TestCase>>>,
    cancel: &CancelToken,
) -> Result<(TaskStatus, Option<String>), CompileError> {
    let plan = TestLaunchPlan::new(tc, v, runner_cp, opts)?;
    let on_event = {
        let reporter = reporter.clone();
        let cases = cases.clone();
        let task = task.to_string();
        let roots: Vec<PathBuf> = v.test_sources.iter().chain(&v.sources).cloned().collect();
        let ws_root = tc.ws.root.clone();
        move |e: Value| {
            let Ok(event) = serde_json::from_value::<TestEvent>(e) else { return };
            match event {
                TestEvent::TestCase { suite, name, status, duration_ms, failure } => {
                    let failure = failure.map(|f| TestFailure {
                        message: plain_text(f.message.as_deref().unwrap_or_default()),
                        file: f.file.as_deref().and_then(|rel| resolve_failure_file(&ws_root, &roots, rel)),
                        line: f.line.and_then(|n| u64::try_from(n).ok()),
                        stack_trace: f.stack_trace.as_deref().map(plain_text),
                    });
                    let case = TestCase {
                        task: task.clone(),
                        suite,
                        name,
                        status,
                        duration_ms: duration_ms.unwrap_or(0),
                        failure,
                    };
                    scpm_fs::lock(&cases).push(case.clone());
                    reporter.emit(Event::TestCase(case));
                }
                TestEvent::Log { level, message } => reporter.emit(Event::Log { task: task.clone(), level, message }),
                TestEvent::SuiteStart { .. } | TestEvent::SuiteEnd { .. } => {}
            }
        }
    };
    let runner = Arc::new(Worker::spawn(plan.spec(), on_event)?);
    cancel.register(&runner);
    let started = Instant::now();

    // The watchdog stops waiting as soon as the run finishes (no thread sleeps out the full
    // timeout). On timeout it closes stdin first so `test-runner` can flush buffered suite logs
    // via its stdin-EOF shutdown hook, then kills the process group after a brief grace window.
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let timed_out = Arc::new(AtomicBool::new(false));
    let timeout_secs = opts.timeout.map(|t| t.as_secs());
    let watchdog = opts.timeout.map(|limit| {
        let runner = runner.clone();
        let timed_out = timed_out.clone();
        std::thread::spawn(move || {
            if let Err(mpsc::RecvTimeoutError::Timeout) = done_rx.recv_timeout(limit) {
                timed_out.store(true, Ordering::SeqCst);
                runner.close_stdin();
                let grace_end = Instant::now() + Duration::from_millis(500);
                while Instant::now() < grace_end {
                    if !runner.is_alive() || done_rx.recv_timeout(Duration::from_millis(25)).is_ok() {
                        break;
                    }
                }
                runner.kill(&format!("timed out after {}s", limit.as_secs()));
            }
        })
    });
    let result: Result<RunResult, _> = runner.request_typed(TestLaunchPlan::METHOD, &plan.params);
    let _ = done_tx.send(());
    if let Some(w) = watchdog {
        let _ = w.join();
    }
    let remaining = opts.timeout.map(|t| t.saturating_sub(started.elapsed()).min(EXIT_GRACE)).unwrap_or(EXIT_GRACE);
    let exit = Arc::try_unwrap(runner).ok().and_then(|r| r.wait_timeout(Some(remaining)));
    if timed_out.load(Ordering::SeqCst)
        && let Some(secs) = timeout_secs
    {
        return Ok((TaskStatus::Crashed, Some(format!("timed out after {secs}s"))));
    }
    Ok(match result {
        Ok(r) if r.status == RunStatus::Ok && exit.is_none() => (
            TaskStatus::Crashed,
            Some("the test JVM did not exit after reporting (non-daemon threads or shutdown hooks?)".into()),
        ),
        Ok(r) if r.status == RunStatus::Ok && exit.is_some_and(|s| !s.success()) => (
            TaskStatus::Crashed,
            Some(match exit.and_then(|s| s.code()) {
                Some(code) => format!("the test JVM exited with code {code} after reporting (a shutdown hook?)"),
                None => "the test JVM was killed by a signal after reporting".into(),
            }),
        ),
        Ok(r) if r.status == RunStatus::Ok => (TaskStatus::Ok, None),
        Ok(r) if r.status == RunStatus::Failed => (TaskStatus::Failed, None),
        Ok(r) => (TaskStatus::Crashed, Some(r.message.unwrap_or_else(|| "the test runner crashed".into()))),
        Err(e) => {
            let message = match exit.and_then(|s| s.code()) {
                Some(code) => {
                    format!("the test JVM exited with code {code} before reporting (does a test call System.exit?)")
                }
                None => e.to_string(),
            };
            (TaskStatus::Crashed, Some(message))
        }
    })
}

/// `.scpm/out/<id>/test-reports/junit.xml`, one `<testsuite>` per suite. A crashed or timed-out
/// run adds a synthetic error case so CI never shows it as green.
fn write_junit(
    root: &Path,
    v: &Variant,
    file: &str,
    cases: &[TestCase],
    status: TaskStatus,
    message: Option<&str>,
) -> std::io::Result<()> {
    let dir = VariantOut::new(root, &v.id).test_reports();
    fs::create_dir_all(&dir)?;
    let mut cases = cases.to_vec();
    if status == TaskStatus::Crashed {
        cases.push(TestCase {
            task: format!("{}#test", v.id),
            suite: "(test runner)".into(),
            name: "(run)".into(),
            status: "error".into(),
            duration_ms: 0,
            failure: Some(TestFailure {
                message: message.unwrap_or("the test JVM crashed").into(),
                file: None,
                line: None,
                stack_trace: None,
            }),
        });
    }
    let suites: BTreeSet<&str> = cases.iter().map(|c| c.suite.as_str()).collect();
    let mut xml = format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<testsuites name=\"{}\">\n", esc(&v.id));
    for suite in suites {
        let in_suite: Vec<&TestCase> = cases.iter().filter(|c| c.suite == suite).collect();
        let failures = in_suite.iter().filter(|c| c.status == "failed").count();
        let errors = in_suite.iter().filter(|c| c.status == "error").count();
        let skipped = in_suite.iter().filter(|c| c.is_skipped()).count();
        let time: u64 = in_suite.iter().map(|c| c.duration_ms).sum();
        xml.push_str(&format!(
            "  <testsuite name=\"{}\" tests=\"{}\" failures=\"{failures}\" errors=\"{errors}\" skipped=\"{skipped}\" time=\"{:.3}\">\n",
            esc(suite),
            in_suite.len(),
            time as f64 / 1000.0
        ));
        xml.push_str(&format!("    <properties><property name=\"variant\" value=\"{}\"/></properties>\n", esc(&v.id)));
        for c in in_suite {
            xml.push_str(&format!(
                "    <testcase classname=\"{}\" name=\"{}\" time=\"{:.3}\"",
                esc(suite),
                esc(&c.name),
                c.duration_ms as f64 / 1000.0
            ));
            if c.is_failure() {
                let f = c.failure.as_ref();
                let tag = if c.status == "error" { "error" } else { "failure" };
                xml.push_str(&format!(
                    ">\n      <{tag} message=\"{}\">{}</{tag}>\n    </testcase>\n",
                    esc(f.map(|f| f.message.as_str()).unwrap_or("")),
                    esc_text(f.and_then(|f| f.stack_trace.as_deref()).unwrap_or(""))
                ));
            } else if c.is_skipped() {
                xml.push_str(">\n      <skipped/>\n    </testcase>\n");
            } else {
                xml.push_str("/>\n");
            }
        }
        xml.push_str("  </testsuite>\n");
    }
    xml.push_str("</testsuites>\n");
    fs::write(dir.join(file), xml)
}

/// XML text content: escapes markup and drops characters XML 1.0 forbids.
fn esc_text(s: &str) -> String {
    plain_text(s).replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// XML attribute values: also escapes quotes and keeps newlines (parsers normalize raw ones).
fn esc(s: &str) -> String {
    esc_text(s).replace('"', "&quot;").replace('\n', "&#10;").replace('\t', "&#9;")
}

/// Runs a main class on `v`'s runtime classpath with extra JVM options prepended after
/// `v.jvm_options` and inherited stdio. On Unix the scpm process is replaced by the JVM, so
/// signals and exit codes behave exactly as for `java` itself; elsewhere the exit code is passed
/// back.
pub fn exec_main_with(
    tc: &Toolchain,
    v: &Variant,
    main_class: Option<&str>,
    extra_jvm_options: &[String],
    args: &[String],
) -> Result<i32, CompileError> {
    let main = main_class.or(v.main_class.as_deref()).ok_or_else(|| {
        CompileError::Setup(format!("{} has no `mainClass`; set it in scpm.yaml or pass --main", v.module))
    })?;
    let java = worker::java()?;
    let mut cmd = main_command(tc, v, main, extra_jvm_options, args)?;
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        Err(CompileError::Setup(format!("cannot start {}: {err}", java.path.display())))
    }
    #[cfg(not(unix))]
    {
        let status =
            cmd.status().map_err(|e| CompileError::Setup(format!("cannot start {}: {e}", java.path.display())))?;
        Ok(status.code().unwrap_or(1))
    }
}

/// `java <jvmOptions> <extra_jvm_options> -cp <runtime classpath> <main> <args>` with the
/// variant's environment, as `scpm run` starts it (the BSP server runs it the same way).
pub fn main_command(
    tc: &Toolchain,
    v: &Variant,
    main: &str,
    extra_jvm_options: &[String],
    args: &[String],
) -> Result<Command, CompileError> {
    let classpath = runtime_classpath(tc, v, false)?;
    let java = worker::java()?;
    let joined = std::env::join_paths(&classpath).map_err(|e| CompileError::Setup(e.to_string()))?;
    let mut cmd = Command::new(&java.path);
    cmd.args(&v.jvm_options).args(extra_jvm_options).arg("-cp").arg(joined).arg(main).args(args).envs(v.env.iter());
    Ok(cmd)
}

type DiscoveredSuites = Vec<(String, Vec<String>)>;

fn discover_tests_with_cancel(
    tc: &Toolchain,
    v: &Variant,
    cancel: Option<&AtomicBool>,
) -> Result<Option<DiscoveredSuites>, CompileError> {
    if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
        return Ok(None);
    }
    let mut classpath = runner_classpath(tc)?;
    // Unchecked: an output that doesn't exist yet only hides the classes it would hold.
    classpath.extend(runtime_classpath_unchecked(tc, v, true)?);
    let test_cwd = tc.ws.test_working_dir(v);
    let spec = worker::Spawn {
        name: "the test runner",
        classpath: &classpath,
        main: "scpm.testrunner.Main",
        jvm_options: &v.jvm_options,
        env: v.env.iter().map(|(k, val)| (k.into(), val.into())).collect(),
        cwd: Some(&test_cwd),
        log_file: None,
        initialize: false,
        own_process_group: true,
        clear_env: false,
        java: None,
        aot: None,
        cancel: None,
    };
    let runner = Arc::new(Worker::spawn(spec, |_| {})?);
    let params = DiscoverParams {
        target: v.id.clone(),
        test_classes_dirs: vec![VariantOut::new(&tc.ws.root, &v.id).test_classes()],
    };
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let result: Result<DiscoverResult, _> = std::thread::scope(|s| {
        let runner_ref = runner.clone();
        s.spawn(move || {
            loop {
                match done_rx.recv_timeout(Duration::from_millis(25)) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
                            runner_ref.kill("was stopped (request cancelled)");
                            break;
                        }
                    }
                }
            }
        });
        let res: Result<DiscoverResult, _> = runner.request_typed_timeout("discover", &params, Some(DISCOVERY_TIMEOUT));
        let _ = done_tx.send(());
        res
    });
    if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
        runner.kill("was stopped (request cancelled)");
        if let Ok(r) = Arc::try_unwrap(runner) {
            let _ = r.wait_timeout(Some(EXIT_GRACE));
        }
        return Ok(None);
    }
    if result.is_err() {
        runner.kill("did not finish test discovery in time");
    }
    if let Ok(r) = Arc::try_unwrap(runner) {
        let _ = r.wait_timeout(Some(EXIT_GRACE));
    }
    let result = result?;
    if result.status != "ok" {
        return Err(CompileError::Setup(format!(
            "test discovery failed in {}: {}",
            v.id,
            result.message.as_deref().unwrap_or("the test runner crashed")
        )));
    }
    Ok(Some(result.suites.into_iter().map(|s| (s.framework, s.classes)).collect()))
}

#[derive(Debug, Serialize, Deserialize)]
struct CachedTestClasses {
    fingerprint: String,
    #[serde(default)]
    runtime_hash: String,
    suites: Vec<(String, Vec<String>)>,
}

fn test_runtime_hash(root: &Path, lock: &scpm_model::lockfile::ProjectedLock, v: &Variant) -> String {
    let mut h = Sha256::new();
    h.update(v.jvm_options.join("\0").as_bytes());
    h.update(match v.test_working_dir {
        scpm_model::config::TestWorkingDir::Module => b"\0cwd:module\n".as_slice(),
        scpm_model::config::TestWorkingDir::Workspace => b"\0cwd:workspace\n".as_slice(),
    });
    if let Some(vlock) = lock.variant(&v.id) {
        for entry in ClasspathKind::TestRuntime.entries(vlock) {
            match entry {
                ClasspathEntry::Module { module, test: true } => {
                    h.update(format!("MT:{module}\n").as_bytes());
                    match fs::read_to_string(VariantOut::new(root, module).test_fingerprint()) {
                        Ok(fp) => h.update(format!("MTF:{fp}\n").as_bytes()),
                        Err(_) => h.update(b"MTF:missing\n"),
                    }
                }
                ClasspathEntry::Module { module, test: false } => {
                    h.update(format!("M:{module}\n").as_bytes());
                    match fs::read_to_string(VariantOut::new(root, module).fingerprint()) {
                        Ok(fp) => h.update(format!("MF:{fp}\n").as_bytes()),
                        Err(_) => h.update(b"MF:missing\n"),
                    }
                }
                ClasspathEntry::Artifact(key) => h.update(format!("A:{key}\n").as_bytes()),
            }
        }
    }
    scpm_fs::fs_util::hex(&h.finalize())
}

/// Result of [`discover_tests_cached`].
#[derive(Debug)]
pub enum DiscoveryOutcome {
    Suites(String, Vec<(String, Vec<String>)>),
    Uncompiled,
    Cancelled,
}

/// Discovers test classes for `v` under the workspace build lock, reusing `.scpm/out/<id>/test-classes.json`
/// whenever `.scpm/out/<id>/test-fingerprint` and the test runtime classpath match. Holding the
/// workspace lock prevents caching partial suites from an overlapping compile.
pub fn discover_tests_cached(
    tc: &Toolchain,
    v: &Variant,
    cancel: Option<&AtomicBool>,
) -> Result<DiscoveryOutcome, CompileError> {
    let _ws_lock = match cancel {
        Some(flag) => match crate::compile::workspace_lock_unless(&tc.ws.root, flag)? {
            Some(guard) => guard,
            None => return Ok(DiscoveryOutcome::Cancelled),
        },
        None => crate::compile::workspace_lock(&tc.ws.root)?,
    };
    let out = VariantOut::new(&tc.ws.root, &v.id);
    let Ok(fingerprint) = fs::read_to_string(out.test_fingerprint()) else {
        return Ok(DiscoveryOutcome::Uncompiled);
    };
    let runtime_hash = test_runtime_hash(&tc.ws.root, tc.lock, v);
    let cache_path = out.test_classes_cache();
    if let Ok(bytes) = fs::read(&cache_path)
        && let Ok(cached) = serde_json::from_slice::<CachedTestClasses>(&bytes)
        && cached.fingerprint == fingerprint
        && cached.runtime_hash == runtime_hash
    {
        return Ok(DiscoveryOutcome::Suites(fingerprint, cached.suites));
    }
    let Some(suites) = discover_tests_with_cancel(tc, v, cancel)? else {
        return Ok(DiscoveryOutcome::Cancelled);
    };
    let cached = CachedTestClasses { fingerprint: fingerprint.clone(), runtime_hash, suites: suites.clone() };
    if let Ok(bytes) = serde_json::to_vec(&cached) {
        let _ = scpm_fs::fs_util::atomic_write(&cache_path, &bytes);
    }
    Ok(DiscoveryOutcome::Suites(fingerprint, suites))
}

/// Reads previously discovered test suites for `v` if `.scpm/out/<id>/test-classes.json` matches
/// the current `.scpm/out/<id>/test-fingerprint` and test runtime classpath. Never spawns a JVM.
pub fn read_cached_discovered_tests(
    root: &Path,
    lock: &scpm_model::lockfile::ProjectedLock,
    v: &Variant,
) -> Vec<(String, Vec<String>)> {
    let out = VariantOut::new(root, &v.id);
    let Ok(fingerprint) = fs::read_to_string(out.test_fingerprint()) else {
        return Vec::new();
    };
    let Ok(bytes) = fs::read(out.test_classes_cache()) else {
        return Vec::new();
    };
    let runtime_hash = test_runtime_hash(root, lock, v);
    match serde_json::from_slice::<CachedTestClasses>(&bytes) {
        Ok(cached) if cached.fingerprint == fingerprint && cached.runtime_hash == runtime_hash => cached.suites,
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_escaping() {
        assert_eq!(esc("a<b & \"c\"\nd\u{7}"), "a&lt;b &amp; &quot;c&quot;&#10;d");
        assert_eq!(esc_text("x\u{1b}[31my"), "xy");
    }

    #[test]
    fn failure_files_resolve_by_path_then_name() {
        let ws = tempfile::tempdir().unwrap();
        fs::create_dir_all(ws.path().join("m/src/test/scala/other")).unwrap();
        fs::write(ws.path().join("m/src/test/scala/other/Weird.scala"), "").unwrap();
        let roots = vec![PathBuf::from("m/src/test/scala")];
        assert_eq!(
            resolve_failure_file(ws.path(), &roots, "other/Weird.scala").as_deref(),
            Some("m/src/test/scala/other/Weird.scala")
        );
        assert_eq!(
            resolve_failure_file(ws.path(), &roots, "app/weird/Weird.scala").as_deref(),
            Some("m/src/test/scala/other/Weird.scala")
        );
        assert_eq!(resolve_failure_file(ws.path(), &roots, "Nope.scala"), None);

        // Absolute paths (e.g. Weaver SourceLocation.filePath) normalize to workspace-relative,
        // including canonicalized paths (macOS /var -> /private/var) and foreign-worktree paths.
        let abs = ws.path().join("m/src/test/scala/other/Weird.scala");
        assert_eq!(
            resolve_failure_file(ws.path(), &roots, &abs.to_string_lossy()).as_deref(),
            Some("m/src/test/scala/other/Weird.scala")
        );
        let canon_abs = abs.canonicalize().unwrap();
        assert_eq!(
            resolve_failure_file(ws.path(), &roots, &canon_abs.to_string_lossy()).as_deref(),
            Some("m/src/test/scala/other/Weird.scala")
        );
        assert_eq!(
            resolve_failure_file(ws.path(), &roots, "/other-worktree/m/src/test/scala/other/Weird.scala").as_deref(),
            Some("m/src/test/scala/other/Weird.scala")
        );
        let other_wt = tempfile::tempdir().unwrap();
        let other_file = other_wt.path().join("elsewhere/Weird.scala");
        fs::create_dir_all(other_file.parent().unwrap()).unwrap();
        fs::write(&other_file, "").unwrap();
        assert_eq!(
            resolve_failure_file(ws.path(), &roots, &other_file.to_string_lossy()).as_deref(),
            Some("m/src/test/scala/other/Weird.scala")
        );
    }

    #[test]
    fn cancel_token_starts_uncancelled_and_cancels_independently() {
        let a = CancelToken::new();
        let b = CancelToken::new();
        assert!(!a.is_cancelled());
        assert!(!b.is_cancelled());

        a.cancel("stopped");
        assert!(a.is_cancelled());
        assert!(!b.is_cancelled());
    }

    #[test]
    fn cancel_token_is_idempotent() {
        let token = CancelToken::new();
        token.cancel("first");
        token.cancel("second");
        assert!(token.is_cancelled());
    }

    #[test]
    fn test_runtime_hash_tracks_runtime_module_fingerprints() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("scpm-workspace.yaml"), "modules:\n  - modules/*\n").unwrap();
        for (m, body) in
            [("app", "scala: none\nruntimeDependencies:\n  rtlib: workspace:*\n"), ("rtlib", "scala: none\n")]
        {
            let p = root.join("modules").join(m);
            fs::create_dir_all(p.join("src/main/java")).unwrap();
            fs::write(p.join("scpm.yaml"), body).unwrap();
        }
        let ws = scpm_model::workspace::load(root).unwrap();
        let v = ws.variant("app@jvm").unwrap();
        let mut lock = scpm_model::lockfile::Lockfile::default();
        lock.variants.insert(
            v.id.clone(),
            scpm_model::lockfile::VariantLock {
                test_runtime_classpath: scpm_model::lockfile::Classpath::plain([ClasspathEntry::Module {
                    module: "rtlib@jvm".into(),
                    test: false,
                }]),
                ..Default::default()
            },
        );
        let lock = lock.project("linux-x86_64").unwrap();
        let before = test_runtime_hash(root, &lock, v);
        fs::create_dir_all(root.join(".scpm/out/rtlib@jvm")).unwrap();
        fs::write(root.join(".scpm/out/rtlib@jvm/fingerprint"), "fp-v1").unwrap();
        let after_write = test_runtime_hash(root, &lock, v);
        assert_ne!(before, after_write);
        fs::write(root.join(".scpm/out/rtlib@jvm/fingerprint"), "fp-v2").unwrap();
        let after_update = test_runtime_hash(root, &lock, v);
        assert_ne!(after_write, after_update);
    }
}
