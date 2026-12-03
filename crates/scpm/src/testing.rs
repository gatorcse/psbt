//! `scpm test` and `scpm run`: forked JVMs on the locked runtime classpaths.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::compile::{CompileError, Toolchain, classes_dir};
use crate::install::{self, ClasspathKind};
use crate::link;
use crate::lockfile::ClasspathEntry;
use crate::platform::Platform;
use crate::report::{Event, Reporter, TaskStatus, TestCase, TestFailure, plain_text};
use crate::rpc::test_runner::{DiscoverParams, DiscoverResult, RunParams, RunResult, RunStatus, TestEvent};
use crate::worker::{self, Worker};
use crate::workspace::Variant;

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
        let mut running = crate::lock(&self.running);
        running.retain(|w| w.strong_count() > 0);
        for w in running.iter().filter_map(std::sync::Weak::upgrade) {
            w.kill(reason);
        }
    }

    /// Registers a live runner and immediately kills it if cancellation already fired.
    fn register(&self, runner: &Arc<Worker>) {
        {
            let mut running = crate::lock(&self.running);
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

/// How long a test JVM may take to exit after it reported its results.
const EXIT_GRACE: Duration = Duration::from_secs(30);

/// How long test discovery ([`discover_tests`]) may take.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Default)]
pub struct TestOptions {
    /// Globs on fully qualified suite names.
    pub filters: Vec<String>,
    /// Only these test cases.
    pub test_names: Vec<String>,
    /// Per-variant timeout for the forked test JVM (`None`: no limit).
    pub timeout: Option<Duration>,
    /// The JUnit report's file name in `test-reports/` (`None`: `junit.xml`). Several runs of
    /// one variant in one request (per-suite selections) each need their own.
    pub report_name: Option<String>,
}

/// `.scpm/out/<id>/test-classes`.
pub fn test_classes_dir(root: &Path, id: &str) -> PathBuf {
    root.join(".scpm/out").join(id).join("test-classes")
}

/// The runtime classpath of a variant as files: its own outputs and resources, upstream
/// modules' outputs and resources, then locked jars. Missing outputs or jars are errors
/// (missing resource directories are just skipped).
pub fn runtime_classpath(tc: &Toolchain, v: &Variant, test: bool) -> Result<Vec<PathBuf>, CompileError> {
    let (cp, required) = runtime_entries(tc, v, test)?;
    if let Some(missing) = required.iter().map(|&i| &cp[i]).find(|p| !p.exists()) {
        return Err(CompileError::Setup(format!(
            "{} is missing; run `scpm install` / `scpm compile`",
            missing.display()
        )));
    }
    Ok(cp)
}

/// [`runtime_classpath`] without checking that outputs exist yet (for IDEs, which ask before
/// building).
pub fn runtime_classpath_unchecked(tc: &Toolchain, v: &Variant, test: bool) -> Result<Vec<PathBuf>, CompileError> {
    Ok(runtime_entries(tc, v, test)?.0)
}

/// The runtime classpath, and the indices of the entries that must exist.
fn runtime_entries(tc: &Toolchain, v: &Variant, test: bool) -> Result<(Vec<PathBuf>, Vec<usize>), CompileError> {
    let ws = tc.ws;
    let kind = if test { ClasspathKind::TestRuntime } else { ClasspathKind::Runtime };
    let resources =
        |dirs: &[PathBuf]| -> Vec<PathBuf> { dirs.iter().map(|r| ws.root.join(r)).filter(|p| p.is_dir()).collect() };
    let mut required = Vec::new();
    let mut cp = Vec::new();
    if test {
        required.push(cp.len());
        cp.push(test_classes_dir(&ws.root, &v.id));
        cp.extend(resources(&v.all_test_resources()));
    }
    required.push(cp.len());
    cp.push(classes_dir(&ws.root, &v.id));
    cp.extend(resources(&v.all_resources()));
    let vlock = tc.lock.variants.get(&v.id).ok_or_else(|| install::InstallError::Stale(vec![v.id.clone()]))?;
    for entry in kind.entries(vlock) {
        required.push(cp.len());
        match entry {
            ClasspathEntry::Module { module } => {
                cp.push(classes_dir(&ws.root, module));
                if let Some(up) = ws.variant(module) {
                    cp.extend(resources(&up.all_resources()));
                }
            }
            ClasspathEntry::Artifact(key) => cp.push(tc.file(key)),
        }
    }
    Ok((cp, required))
}

/// The test runner's classpath, checked before anything is compiled.
pub fn runner_classpath(tc: &Toolchain) -> Result<Vec<PathBuf>, CompileError> {
    let mut cp = vec![worker::helper_jar(crate::helpers::Helper::TestRunner)?];
    cp.extend(tc.boot(&install::test_runner_boot())?);
    Ok(cp)
}

/// Variants among `targets` that have test sources (including generated test sources).
pub fn with_tests<'a>(tc: &'a Toolchain, targets: &BTreeSet<String>) -> Result<Vec<&'a Variant>, CompileError> {
    let mut found = Vec::new();
    for v in targets.iter().filter_map(|id| tc.ws.variant(id)) {
        if !crate::compile::source_files(&tc.ws.root, &v.all_test_sources())?.is_empty() {
            found.push(v);
        }
    }
    Ok(found)
}

/// Whether any variant in `targets` already has test sources or declares a test-scoped source
/// generator that may produce them during `compile`.
pub fn may_have_tests(tc: &Toolchain, targets: &BTreeSet<String>) -> Result<bool, CompileError> {
    for v in targets.iter().filter_map(|id| tc.ws.variant(id)) {
        if v.has_test_generators() || !crate::compile::source_files(&tc.ws.root, &v.all_test_sources())?.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Removes old JUnit reports of `variants`, so a run that fails before tests start (e.g. a
/// compile error) can't leave a stale passing report for CI to pick up.
pub fn clear_reports(tc: &Toolchain, variants: &[&Variant]) {
    clear_reports_of(&tc.ws.root, variants.iter().map(|v| v.id.as_str()));
}

/// [`clear_reports`] by variant id, for a run that may fail before it has a toolchain (a stale
/// lock, no JDK), so a report collector never mistakes the last run's reports for this one's.
/// A report that can't be removed is a warning: the run goes on, but CI may collect it.
pub fn clear_reports_of<'a>(root: &Path, ids: impl IntoIterator<Item = &'a str>) {
    for id in ids {
        let dir = root.join(".scpm/out").join(id).join("test-reports");
        match fs::remove_dir_all(&dir) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                eprintln!("warning: could not remove the old test reports in {}: {e}", dir.display())
            }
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
    reporter.set_stream_logs(variants.len() == 1);
    let all_ok = Mutex::new(true);
    let queue = Mutex::new(variants.to_vec());
    let parallelism = std::thread::available_parallelism().map(|n| n.get() / 2).unwrap_or(2).clamp(1, 4);
    std::thread::scope(|s| {
        for _ in 0..parallelism {
            s.spawn(|| {
                loop {
                    // Pop in its own statement: the guard must not live through the run.
                    let next = crate::lock(&queue).pop();
                    let Some(v) = next else { break };
                    if cancel.is_cancelled() {
                        *crate::lock(&all_ok) = false;
                        break;
                    }
                    if !run_variant_tests(tc, v, runner_cp, opts, reporter, cancel) {
                        *crate::lock(&all_ok) = false;
                    }
                }
            });
        }
    });
    all_ok.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Resolves a runner-reported failure file (relative to its source root) to a
/// workspace-relative path: by relative path first, then by file name (a file's package need
/// not match its directory in Scala).
fn resolve_failure_file(root: &Path, roots: &[PathBuf], rel: &str) -> Option<String> {
    let found = roots.iter().map(|d| d.join(rel)).find(|p| root.join(p).is_file()).or_else(|| {
        let name = Path::new(rel).file_name()?;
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
    let cases = crate::lock(&cases).clone();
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
    let mut classpath = runner_cp.to_vec();
    classpath.extend(runtime_classpath(tc, v, true)?);
    let module_dir = tc.ws.module(&v.module).map(|m| tc.ws.root.join(&m.dir)).unwrap_or_else(|| tc.ws.root.clone());
    let spec = worker::Spawn {
        name: "the test JVM",
        classpath: &classpath,
        main: "scpm.testrunner.Main",
        jvm_options: &v.jvm_options,
        env: v.env.iter().map(|(k, val)| (k.into(), val.into())).collect(),
        cwd: Some(&module_dir),
        log_file: None,
        initialize: false,
        own_process_group: true,
        clear_env: false,
        java: None,
        aot: None,
        cancel: None,
    };
    let on_event = {
        let reporter = reporter.clone();
        let cases = cases.clone();
        let task = task.to_string();
        let roots: Vec<PathBuf> = v.all_test_sources().into_iter().chain(v.all_sources()).collect();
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
                    crate::lock(&cases).push(case.clone());
                    reporter.emit(Event::TestCase(case));
                }
                TestEvent::Log { level, message } => reporter.emit(Event::Log { task: task.clone(), level, message }),
                TestEvent::SuiteStart { .. } | TestEvent::SuiteEnd { .. } => {}
            }
        }
    };
    let runner = Arc::new(Worker::spawn(spec, on_event)?);
    cancel.register(&runner);
    let started = Instant::now();

    // The watchdog stops waiting as soon as the run finishes (no thread sleeps out the full
    // timeout), and on timeout kills the runner's whole process group.
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let watchdog = opts.timeout.map(|limit| {
        let runner = runner.clone();
        std::thread::spawn(move || {
            if let Err(mpsc::RecvTimeoutError::Timeout) = done_rx.recv_timeout(limit) {
                runner.kill(&format!("timed out after {}s", limit.as_secs()));
            }
        })
    });
    let (platform, adapter_classpath, js_file, js_module_kind, node_executable, native_binary) = match v.platform {
        Platform::Jvm => (None, Vec::new(), None, None, None, None),
        Platform::Js => {
            let node = link::find_node()?;
            let js_path = link::ensure_linked_test(tc, v, reporter)?;
            let adapter_cp = tc.boot(&install::scalajs_linker_boot(install::scala_js_version(tc.ws)))?;
            (
                Some("js".to_string()),
                adapter_cp,
                Some(js_path),
                Some(link::js_module_kind(v).as_str().to_string()),
                Some(node),
                None,
            )
        }
        Platform::Native => {
            let bin_path = link::ensure_linked_test(tc, v, reporter)?;
            let adapter_cp = tc.boot(&install::scalanative_tools_boot(install::scala_native_version(tc.ws)))?;
            (Some("native".to_string()), adapter_cp, None, None, None, Some(bin_path))
        }
    };
    let params = RunParams {
        target: v.id.clone(),
        test_classes_dirs: vec![test_classes_dir(&tc.ws.root, &v.id)],
        frameworks: Vec::new(),
        filters: opts.filters.clone(),
        test_names: opts.test_names.clone(),
        platform,
        adapter_classpath,
        js_file,
        js_module_kind,
        node_executable,
        native_binary,
    };
    let result: Result<RunResult, _> = runner.request_typed("run", &params);
    let _ = done_tx.send(());
    if let Some(w) = watchdog {
        let _ = w.join();
    }
    let remaining = opts.timeout.map(|t| t.saturating_sub(started.elapsed()).min(EXIT_GRACE)).unwrap_or(EXIT_GRACE);
    let exit = Arc::try_unwrap(runner).ok().and_then(|r| r.wait_timeout(Some(remaining)));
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
        Err(worker::WorkerError::Remote { message, .. }) => (TaskStatus::Crashed, Some(message)),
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
    let dir = root.join(".scpm/out").join(&v.id).join("test-reports");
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

/// Runs a main class on `v` (JVM via `java`, Scala.js via `node`, Scala Native via the linked
/// executable) with inherited stdio. On Unix the scpm process is replaced by the target program,
/// so signals and exit codes behave identically; elsewhere the exit code is passed back.
pub fn exec_main(tc: &Toolchain, v: &Variant, main_class: Option<&str>, args: &[String]) -> Result<i32, CompileError> {
    exec_main_with_linked(tc, v, main_class, args, None)
}

/// [`exec_main`] reusing a pre-linked Scala.js or Scala Native output path when already built.
pub fn exec_main_with_linked(
    tc: &Toolchain,
    v: &Variant,
    main_class: Option<&str>,
    args: &[String],
    linked: Option<&Path>,
) -> Result<i32, CompileError> {
    let main = main_class.or(v.main_class.as_deref()).ok_or_else(|| {
        CompileError::Setup(format!("{} has no `mainClass`; set it in scpm.yaml or pass --main", v.module))
    })?;
    let (mut cmd, exe_label) = match v.platform {
        Platform::Jvm => {
            let java = worker::java()?;
            let cmd = main_command(tc, v, main, &[], args)?;
            (cmd, java.path.display().to_string())
        }
        Platform::Js => {
            let node = link::find_node()?;
            let js_path = match linked {
                Some(p) => p.to_path_buf(),
                None => link::ensure_linked_main(tc, v, Some(main), args)?,
            };
            let mut cmd = Command::new(&node);
            cmd.arg(&js_path).envs(v.env.iter());
            (cmd, node.display().to_string())
        }
        Platform::Native => {
            let bin_path = match linked {
                Some(p) => p.to_path_buf(),
                None => link::ensure_linked_main(tc, v, Some(main), &[])?,
            };
            let mut cmd = Command::new(&bin_path);
            cmd.args(args).envs(v.env.iter());
            (cmd, bin_path.display().to_string())
        }
    };
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        Err(CompileError::Setup(format!("cannot start {exe_label}: {err}")))
    }
    #[cfg(not(unix))]
    {
        let status = cmd.status().map_err(|e| CompileError::Setup(format!("cannot start {exe_label}: {e}")))?;
        Ok(status.code().unwrap_or(1))
    }
}

/// Command to run `main` for `v` (JVM `java`, Scala.js `node`, or Scala Native binary) with the
/// variant's environment, as `scpm run` and the BSP server start it.
pub fn main_command(
    tc: &Toolchain,
    v: &Variant,
    main: &str,
    extra_jvm_options: &[String],
    args: &[String],
) -> Result<Command, CompileError> {
    match v.platform {
        Platform::Jvm => {
            let classpath = runtime_classpath(tc, v, false)?;
            let java = worker::java()?;
            let joined = std::env::join_paths(&classpath).map_err(|e| CompileError::Setup(e.to_string()))?;
            let mut cmd = Command::new(&java.path);
            cmd.args(&v.jvm_options)
                .args(extra_jvm_options)
                .arg("-cp")
                .arg(joined)
                .arg(main)
                .args(args)
                .envs(v.env.iter());
            Ok(cmd)
        }
        Platform::Js => {
            let node = link::find_node()?;
            let js_path = link::ensure_linked_main(tc, v, Some(main), args)?;
            let mut cmd = Command::new(&node);
            cmd.arg(&js_path).envs(v.env.iter());
            Ok(cmd)
        }
        Platform::Native => {
            let bin_path = link::ensure_linked_main(tc, v, Some(main), &[])?;
            let mut cmd = Command::new(&bin_path);
            cmd.args(args).envs(v.env.iter());
            Ok(cmd)
        }
    }
}

/// Test classes per framework, as `scpm test` would run them, found by the test runner's
/// `discover` method (it loads the compiled test classes without running anything). Needs
/// the variant's tests compiled.
pub fn discover_tests(tc: &Toolchain, v: &Variant) -> Result<Vec<(String, Vec<String>)>, CompileError> {
    let mut classpath = runner_classpath(tc)?;
    // Unchecked: an output that doesn't exist yet only hides the classes it would hold.
    classpath.extend(runtime_classpath_unchecked(tc, v, true)?);
    let module_dir = tc.ws.module(&v.module).map(|m| tc.ws.root.join(&m.dir)).unwrap_or_else(|| tc.ws.root.clone());
    let spec = worker::Spawn {
        name: "the test runner",
        classpath: &classpath,
        main: "scpm.testrunner.Main",
        jvm_options: &v.jvm_options,
        env: v.env.iter().map(|(k, val)| (k.into(), val.into())).collect(),
        cwd: Some(&module_dir),
        log_file: None,
        initialize: false,
        own_process_group: true,
        clear_env: false,
        java: None,
        aot: None,
        cancel: None,
    };
    let runner = Worker::spawn(spec, |_| {})?;
    let params = DiscoverParams { target: v.id.clone(), test_classes_dirs: vec![test_classes_dir(&tc.ws.root, &v.id)] };
    let result: Result<DiscoverResult, _> = runner.request_typed_timeout("discover", &params, Some(DISCOVERY_TIMEOUT));
    if result.is_err() {
        runner.kill("did not finish test discovery in time");
    }
    let _ = runner.wait_timeout(Some(EXIT_GRACE));
    let result = result?;
    if result.status != "ok" {
        return Err(CompileError::Setup(format!(
            "test discovery failed in {}: {}",
            v.id,
            result.message.as_deref().unwrap_or("the test runner crashed")
        )));
    }
    Ok(result.suites.into_iter().map(|s| (s.framework, s.classes)).collect())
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
}
