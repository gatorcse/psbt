//! Compile, test and CI operations. Each call reloads the workspace and owns
//! selection, installation, worker attachment, output locking and completion.

use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use scpm_build::compile;
use scpm_build::session::BuildSession;
use scpm_build::testing::{self, CompileAndTestOutcome};
use scpm_build::toolchain::{CompileError, Toolchain};
use scpm_build::worker_slot::WorkerSlot;
use scpm_jvm::helpers::Helper;

use crate::prepare::{BuildPlan, BuildRequest, PreparationError};
use crate::{CommandError, ErrorKind, InstallReport, compile_error};

pub use scpm_build::report::github::emit_failure as emit_github_failure;
pub use scpm_build::report::{Event, Mode, TaskStatus};
pub use scpm_build::session::BuildOutcome;
pub use scpm_build::testing::{CancelToken, DEFAULT_TEST_TIMEOUT_SECS};

/// Startup notices for frontends that support both compilation and tests.
/// Missing helpers are reported by the operation that needs them.
pub fn server_helper_notices() -> impl Iterator<Item = String> {
    [Helper::CompileWorker, Helper::TestRunner].into_iter().filter_map(helper_notice)
}

fn helper_notice(helper: Helper) -> Option<String> {
    scpm_jvm::worker::helper_jars(helper).ok()?.notice
}

/// Repository-relative path for CI annotations when workspace loading failed
/// before a build session could provide its own prefix.
pub fn ci_repo_prefix(start: &Path) -> String {
    let root = scpm_model::workspace::find_root(start)
        .map(|(root, _)| root)
        .unwrap_or_else(|_| start.canonicalize().unwrap_or_else(|_| start.to_owned()));
    scpm_build::report::repo_prefix(&root)
}

#[derive(Debug, Default)]
pub struct TestRequest {
    pub frozen: bool,
    pub suites: Vec<String>,
    pub tests: Vec<String>,
    pub framework_args: Vec<String>,
    pub suite_parallelism: Option<u64>,
    /// Zero disables the timeout. A debugger disables the default timeout only.
    pub timeout_seconds: Option<u64>,
    pub jvm_options: Vec<String>,
    pub debug_port: Option<u16>,
}

impl TestRequest {
    pub(crate) fn options(self) -> Result<testing::TestOptions, CommandError> {
        let suite_parallelism = match self.suite_parallelism {
            Some(0) => return Err(CommandError::usage("`suiteParallelism` must be at least 1")),
            Some(n) if n > i32::MAX as u64 => {
                return Err(CommandError::usage(format!("`suiteParallelism` must be at most {}", i32::MAX)));
            }
            Some(n) => Some(n as u32),
            None => None,
        };
        let extra_jvm_options = crate::launch::jvm_options(self.jvm_options, self.debug_port);
        let timeout = match self.timeout_seconds {
            Some(0) => None,
            Some(secs) => Some(Duration::from_secs(secs)),
            None if self.debug_port.is_some() => None,
            None => Some(Duration::from_secs(DEFAULT_TEST_TIMEOUT_SECS)),
        };
        Ok(testing::TestOptions {
            filters: self.suites,
            test_names: self.tests,
            framework_args: self.framework_args,
            suite_parallelism,
            timeout,
            extra_jvm_options,
            debug: self.debug_port.is_some(),
            report_name: None,
        })
    }
}

pub enum Operation {
    Compile { tests: bool, frozen: bool },
    Test(TestRequest),
    Ci { timeout_seconds: u64 },
}

/// Reuse the compile worker across serialized server requests. A cancellation
/// must be reset before publishing the next request to the protocol reader.
pub struct BuildServer(WorkerSlot);

impl BuildServer {
    pub fn new(use_daemon: bool) -> Self {
        Self(WorkerSlot::new(use_daemon))
    }

    pub(crate) fn session<'a>(
        &'a self,
        root: &Path,
        command: &'a str,
        cancelled: &'a AtomicBool,
    ) -> Result<Option<BuildSession<'a>>, CommandError> {
        BuildSession::shared(root, command, &self.0, cancelled).map_err(compile_error)
    }

    pub fn reset_cancel(&self) {
        self.0.reset_cancel();
    }

    pub fn cancel(&self, reason: &str) {
        self.0.cancel(reason);
    }

    pub fn shutdown(&self) {
        self.0.shutdown();
    }
}

pub enum Message<'a> {
    Prepared { install: &'a InstallReport, test_dep_notice: Option<&'a str> },
    PreparationFailed { warnings: &'a [String], test_dep_notice: Option<&'a str> },
    HelperNotice(String),
    NoTests,
}

struct Shared<'a> {
    server: &'a BuildServer,
    cancelled: &'a AtomicBool,
    test_cancel: &'a CancelToken,
}

type Listener = Box<dyn Fn(&Event) + Send + Sync>;

/// The default execution records a summary without printing it or retaining a worker.
pub struct Execution<'a> {
    mode: Mode,
    use_daemon: bool,
    shared: Option<Shared<'a>>,
    pub messages: Option<&'a dyn Fn(Message<'_>)>,
    pub progress: Option<Listener>,
    /// Adapters may name their own filter controls in the error.
    pub no_match_message: &'static str,
}

impl Default for Execution<'_> {
    fn default() -> Self {
        Self::standalone(Mode::Quiet, false)
    }
}

impl<'a> Execution<'a> {
    pub fn standalone(mode: Mode, use_daemon: bool) -> Self {
        Self { mode, use_daemon, shared: None, messages: None, progress: None, no_match_message: "no tests matched" }
    }

    pub fn shared(server: &'a BuildServer, cancelled: &'a AtomicBool, test_cancel: &'a CancelToken) -> Self {
        Self { shared: Some(Shared { server, cancelled, test_cancel }), ..Self::default() }
    }

    pub(crate) fn emit(&self, message: Message<'_>) {
        if let Some(send) = self.messages {
            send(message);
        }
    }

    fn helper(&self, helper: Helper) {
        if let Some(send) = self.messages
            && let Some(notice) = helper_notice(helper)
        {
            send(Message::HelperNotice(notice));
        }
    }

    pub(crate) fn cancelled(&self) -> Option<&'a AtomicBool> {
        self.shared.as_ref().map(|s| s.cancelled)
    }

    /// Record exactly one build and release its worker and output guard before
    /// returning a JVM command, including a command suspended for debugging.
    pub(crate) fn compile_for_launch(
        &mut self,
        tc: &Toolchain,
        graph: &scpm_model::graph::Graph,
        id: &str,
        tests: bool,
        command: &'static str,
    ) -> Result<Option<BuildOutcome<'a>>, Failure> {
        let mut session = self.begin(&tc.ws.root, command, false)?;
        self.helper(Helper::CompileWorker);
        let scope = compile::Scope { tests, runtime: true };
        let result = compile::compile(tc, graph, &[id.to_owned()].into(), scope, &session.worker(tc));
        let outcome = session.finish(result.map_err(compile_error));
        match &outcome.result {
            Ok(true) => Ok(None),
            Ok(false) => Ok(Some(outcome)),
            Err(error) => Err(error.clone().into()),
        }
    }

    fn begin(&mut self, root: &Path, command: &'static str, ci: bool) -> Result<BuildSession<'a>, Failure> {
        let session = match &self.shared {
            Some(shared) if !ci => {
                shared.server.session(root, command, shared.cancelled)?.ok_or_else(|| CommandError::new("cancelled"))?
            }
            // CI must use a foreground worker even on hosts without CI=true.
            _ => BuildSession::start(root, command, self.mode, self.use_daemon && !ci)?,
        };
        if let Some(listener) = self.progress.take() {
            session.reporter().set_listener(listener);
        }
        Ok(session)
    }
}

/// Failures before a build session has started. Once started, even a failed
/// build returns its finalized outcome and collected diagnostics.
#[derive(Debug, thiserror::Error)]
#[error("{}", error.message)]
pub struct Failure {
    pub error: Box<CommandError>,
    pub warnings: Vec<String>,
    pub test_dep_notice: Option<String>,
}

impl From<CommandError> for Failure {
    fn from(error: CommandError) -> Self {
        Self { error: Box::new(error), warnings: Vec::new(), test_dep_notice: None }
    }
}

impl From<CompileError> for Failure {
    fn from(error: CompileError) -> Self {
        compile_error(error).into()
    }
}

impl From<PreparationError> for Failure {
    fn from(failure: PreparationError) -> Self {
        Self {
            error: Box::new(failure.error.into()),
            warnings: failure.warnings,
            test_dep_notice: failure.test_dep_notice,
        }
    }
}

pub struct Report<'a> {
    pub outcome: BuildOutcome<'a>,
    /// Absent only when CI includes a failed frozen install in its run summary.
    pub install: Option<InstallReport>,
    pub test_dep_notice: Option<String>,
    failed_install_warnings: Vec<String>,
}

impl Report<'_> {
    /// Preparation warnings are available even when CI failed before installation completed.
    pub fn warnings(&self) -> &[String] {
        match &self.install {
            Some(report) => &report.summary.warnings,
            None => &self.failed_install_warnings,
        }
    }
}

pub fn execute<'a>(
    start: &Path,
    selectors: &[String],
    operation: Operation,
    mut execution: Execution<'a>,
) -> Result<Report<'a>, Failure> {
    let (request, test_options) = match operation {
        Operation::Compile { tests, frozen } => (BuildRequest::Compile { tests, frozen }, None),
        Operation::Test(test) => (BuildRequest::Test { preview: false, frozen: test.frozen }, Some(test.options()?)),
        Operation::Ci { timeout_seconds } => (
            BuildRequest::Ci,
            Some(TestRequest { timeout_seconds: Some(timeout_seconds), ..Default::default() }.options()?),
        ),
    };
    let ci = matches!(request, BuildRequest::Ci);
    if ci && execution.shared.is_some() {
        return Err(CommandError::usage("CI requires a standalone execution").into());
    }
    let plan = BuildPlan::select(start, selectors, request)?;
    let started = Instant::now();
    let cancelled = execution.cancelled();
    let build = match plan.prepare(cancelled).map_err(Failure::from) {
        Ok(build) => build,
        Err(failure) if ci && failure.error.kind != ErrorKind::Config => {
            execution.emit(Message::PreparationFailed {
                warnings: &failure.warnings,
                test_dep_notice: failure.test_dep_notice.as_deref(),
            });
            let mut session = execution.begin(plan.root(), request.command(), ci)?;
            session.include_setup_since(started);
            testing::clear_reports_of(plan.root(), plan.selected().iter().map(String::as_str), session.reporter());
            return Ok(Report {
                outcome: session.finish(Err(*failure.error)),
                install: None,
                failed_install_warnings: failure.warnings,
                test_dep_notice: failure.test_dep_notice,
            });
        }
        Err(failure) => return Err(failure),
    };
    execution.emit(Message::Prepared { install: &build.install, test_dep_notice: build.test_dep_notice.as_deref() });
    let mut session = execution.begin(plan.root(), request.command(), ci)?;
    if ci {
        session.include_setup_since(started);
    }
    if execution.mode == Mode::Quiet {
        for warning in &build.install.summary.warnings {
            session.reporter().emit(Event::Log {
                task: "workspace".into(),
                level: "warn".into(),
                message: warning.clone(),
            });
        }
    }
    let result = Toolchain::new(build.workspace, &build.lock)
        .map_err(|error| {
            if test_options.is_some() {
                testing::clear_reports_of(plan.root(), plan.selected().iter().map(String::as_str), session.reporter());
            }
            compile_error(error)
        })
        .and_then(|tc| {
            let Some(opts) = test_options else {
                let tests = matches!(request, BuildRequest::Compile { tests: true, .. });
                execution.helper(Helper::CompileWorker);
                let scope = compile::Scope { tests, runtime: false };
                return compile::compile(&tc, build.graph, build.selected, scope, &session.worker(&tc))
                    .map_err(compile_error);
            };
            let cancel = CancelToken::new();
            let cancel = execution.shared.as_ref().map_or(&cancel, |s| s.test_cancel);
            match testing::compile_and_test(&tc, build.graph, build.selected, &opts, &mut session, cancel, |helper| {
                execution.helper(helper)
            })
            .map_err(compile_error)?
            {
                CompileAndTestOutcome::Passed => Ok(true),
                CompileAndTestOutcome::Failed => Ok(false),
                CompileAndTestOutcome::NoTests => {
                    execution.emit(Message::NoTests);
                    Ok(true)
                }
                CompileAndTestOutcome::NoFilteredMatch => Err(CommandError::new(execution.no_match_message)),
            }
        });
    Ok(Report {
        outcome: session.finish(result),
        install: Some(build.install),
        failed_install_warnings: Vec::new(),
        test_dep_notice: build.test_dep_notice,
    })
}

pub enum TestPreview<'a> {
    Ready { namespace: String, command: Command, stdin: String },
    CompilationFailed(BuildOutcome<'a>),
}

/// Compile the one selected test variant, then return exactly what the runner
/// would receive. A preview neither starts tests nor removes JUnit reports.
pub fn preview_test<'a>(
    start: &Path,
    selectors: &[String],
    test: TestRequest,
    mut execution: Execution<'a>,
) -> Result<TestPreview<'a>, Failure> {
    let request = BuildRequest::Test { preview: true, frozen: test.frozen };
    let opts = test.options()?;
    let plan = BuildPlan::select(start, selectors, request)?;
    let build = plan.prepare(execution.cancelled())?;
    execution.emit(Message::Prepared { install: &build.install, test_dep_notice: build.test_dep_notice.as_deref() });
    let tc = Toolchain::new(build.workspace, &build.lock)?;
    let variants = testing::with_tests(&tc, build.selected)?;
    let [v] = variants.as_slice() else {
        if variants.is_empty() {
            return Err(CommandError::new("no test sources in the selected modules").into());
        }
        let ids: Vec<&str> = variants.iter().map(|v| v.id.as_str()).collect();
        return Err(CommandError::usage(format!(
            "`--print-command` matches {} test variants; name one: {}",
            ids.len(),
            ids.join(", ")
        ))
        .into());
    };
    let runner_cp = testing::runner_classpath(&tc)?;
    execution.helper(Helper::TestRunner);
    if let Some(outcome) = execution.compile_for_launch(&tc, build.graph, &v.id, true, request.command())? {
        return Ok(TestPreview::CompilationFailed(outcome));
    }
    let launch = testing::TestLaunchPlan::new(&tc, v, &runner_cp, &opts)?;
    Ok(TestPreview::Ready {
        namespace: format!("{}:test", v.id),
        command: launch.command()?,
        stdin: launch.request_line()?,
    })
}
