//! Serialized execution against a loaded project. The client refreshes its model
//! after joining the queue, then submits one operation against that snapshot.

mod program;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use scpk_build::compile;
use scpk_build::session::BuildSession;
use scpk_build::testing;
use scpk_build::toolchain::Toolchain;
use scpk_fs::lock;

use crate::build::{BuildServer, CancelToken, Event, TestRequest};
use crate::project::Project;
use crate::query::{self, CleanOutcome, OutputTarget};
use crate::{CommandError, compile_error};
use program::Program;

pub use scpk_build::report::plain_text;

/// Each selected case applies to every suite in this invocation. An empty
/// selection runs all suites or cases, respectively.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct TestRun {
    pub suites: Vec<String>,
    pub tests: Vec<String>,
}

pub struct RunSpec {
    pub variant: String,
    pub main: String,
    pub args: Vec<String>,
    pub jvm_options: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
}

/// The original command when a client's target lookup fails after refreshing.
pub enum Command {
    Compile,
    Test,
    Run,
}

pub enum Operation {
    /// Record a rejected request against the refreshed project, including a
    /// failed run log even though there are no valid targets left to execute.
    Rejected {
        command: Command,
        error: CommandError,
    },
    /// Runtime dependencies are needed before a debug launch.
    Compile {
        mains: BTreeSet<String>,
        tests: BTreeSet<String>,
        runtime: bool,
    },
    /// Runner invocations per variant. An explicitly empty list skips that
    /// variant without clearing its reports. Use one default run for all suites.
    Test {
        runs: BTreeMap<String, Vec<TestRun>>,
        framework_args: Vec<String>,
    },
    Run(RunSpec),
}

pub enum Outcome {
    Succeeded,
    NoTests,
    Cancelled,
    /// An ordinary task failure is already described by its events.
    Failed,
    /// A build-level failure, also recorded in the completed run.
    Error(CommandError),
}

/// One server worker, reused across requests. A queued request can be cancelled
/// independently of the running one, including while the model is refreshing.
pub struct Executor {
    worker: BuildServer,
    queue: Mutex<()>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    closed: bool,
    current: Option<Arc<Active>>,
}

struct Active {
    flag: Arc<AtomicBool>,
    tests: CancelToken,
    program: Mutex<Option<u32>>,
}

pub struct Request<'a> {
    executor: &'a Executor,
    _guard: MutexGuard<'a, ()>,
    active: Arc<Active>,
}

impl Drop for Request<'_> {
    fn drop(&mut self) {
        // Unpublish before releasing the queue, even if the client unwinds.
        lock(&self.executor.state).current = None;
    }
}

impl Executor {
    pub fn new(use_daemon: bool) -> Self {
        Self { worker: BuildServer::new(use_daemon), queue: Mutex::new(()), state: Mutex::default() }
    }

    /// Wait for this server's worker. Returns None once the server is closed.
    /// Each request must have its own flag, including when reusing a client id.
    pub fn request(&self, flag: &Arc<AtomicBool>) -> Option<Request<'_>> {
        let guard = lock(&self.queue);
        let mut state = lock(&self.state);
        if state.closed {
            return None;
        }
        self.worker.reset_cancel();
        let active = Arc::new(Active { flag: flag.clone(), tests: CancelToken::new(), program: Mutex::default() });
        state.current = Some(active.clone());
        Some(Request { executor: self, _guard: guard, active })
    }

    /// Hold the registration lock through cancellation: the next request must
    /// not inherit a late cancellation intended for this one.
    pub fn cancel(&self, flag: &Arc<AtomicBool>) {
        flag.store(true, Ordering::SeqCst);
        if let Some(active) = &lock(&self.state).current
            && Arc::ptr_eq(&active.flag, flag)
        {
            self.stop(active);
        }
    }

    fn stop(&self, active: &Active) {
        const REASON: &str = "was stopped (request cancelled)";
        self.worker.cancel(REASON);
        active.tests.cancel(REASON);
        active.stop_program();
    }

    /// Stop the current request and reject queued builds. Queries may finish.
    pub fn close(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        if let Some(active) = &state.current {
            active.flag.store(true, Ordering::SeqCst);
            self.stop(active);
        }
    }

    pub fn shutdown(&self) {
        self.close();
        self.worker.shutdown();
    }
}

type Listener = Arc<dyn Fn(&Event) + Send + Sync>;

impl Request<'_> {
    pub fn clean(self, project: &Project, targets: &[OutputTarget<'_>]) -> Result<CleanOutcome, CommandError> {
        query::clean(&project.ws, targets, &self.active.flag)
    }

    /// Lock failures prevent a build from starting. Once started, even a failed
    /// operation produces a complete log and a typed outcome.
    pub fn execute(self, project: &Project, operation: Operation, listener: Listener) -> Result<Outcome, CommandError> {
        let title = match &operation {
            Operation::Compile { .. } | Operation::Rejected { command: Command::Compile, .. } => "compile",
            Operation::Test { .. } | Operation::Rejected { command: Command::Test, .. } => "test",
            Operation::Run(_) | Operation::Rejected { command: Command::Run, .. } => "run",
        };
        let flag = &self.active.flag;
        let Some(mut session) = self.executor.worker.session(&project.ws.root, title, flag)? else {
            return Ok(Outcome::Cancelled);
        };
        let observe = listener.clone();
        session.reporter().set_listener(move |event| observe(event));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.active.build(project, operation, &mut session)
        }))
        .unwrap_or_else(|_| Err(CommandError::new(format!("internal error in {title}"))));
        session.finish(result.as_ref().map(|next| !matches!(next, Next::Failed)).map_err(Clone::clone));
        // Program output is live only. Release the workspace lock and seal
        // the compile log first, but stay registered through the JVM's exit.
        if flag.load(Ordering::SeqCst) {
            return Ok(Outcome::Cancelled);
        }
        Ok(match result {
            Err(error) => Outcome::Error(error),
            Ok(Next::Complete) => Outcome::Succeeded,
            Ok(Next::NoTests) => Outcome::NoTests,
            Ok(Next::Failed) => Outcome::Failed,
            Ok(Next::Launch(program)) => {
                let ok = self.active.launch(*program, &listener);
                if flag.load(Ordering::SeqCst) {
                    Outcome::Cancelled
                } else if ok {
                    Outcome::Succeeded
                } else {
                    Outcome::Failed
                }
            }
        })
    }
}

enum Next {
    Complete,
    NoTests,
    Failed,
    Launch(Box<Program>),
}

impl Active {
    fn build(&self, project: &Project, operation: Operation, session: &mut BuildSession) -> Result<Next, CommandError> {
        // Validate before preparing tests, which clears previous reports.
        let validate =
            |id: &String| project.ws.variant(id).ok_or_else(|| CommandError::usage(format!("unknown target `{id}`")));
        let toolchain = || Toolchain::new(&project.ws, &project.lock).map_err(compile_error);
        let compile = |tc: &Toolchain, targets: &BTreeSet<String>, tests, runtime, handle: &_| {
            if self.flag.load(Ordering::SeqCst) {
                return Ok(false);
            }
            compile::compile(tc, &project.graph, targets, compile::Scope { tests, runtime }, handle)
                .map_err(compile_error)
        };
        match operation {
            Operation::Rejected { error, .. } => Err(error),
            Operation::Compile { mut mains, tests, runtime } => {
                mains.iter().chain(&tests).try_for_each(|id| validate(id).map(drop))?;
                let tc = toolchain()?;
                let handle = session.worker(&tc);
                mains.retain(|id| !tests.contains(id));
                let mut ok = true;
                for (targets, with_tests) in [(tests, true), (mains, false)] {
                    if !targets.is_empty() {
                        ok &= compile(&tc, &targets, with_tests, runtime, &handle)?;
                    }
                }
                Ok(if ok { Next::Complete } else { Next::Failed })
            }
            Operation::Test { mut runs, framework_args } => {
                runs.keys().try_for_each(|id| validate(id).map(drop))?;
                runs.retain(|_, invocations| !invocations.is_empty());
                if runs.is_empty() {
                    return Ok(Next::Complete);
                }
                let tc = toolchain().inspect_err(|_| {
                    testing::clear_reports_of(project.root(), runs.keys().map(String::as_str), session.reporter());
                })?;
                let selected = runs.keys().cloned().collect();
                let Some(testing::PreparedTests { variants, runner_cp }) =
                    testing::compile_tests(&tc, &project.graph, &selected, session, &self.tests, |_| {})
                        .map_err(compile_error)?
                else {
                    return Ok(Next::Failed);
                };
                if variants.is_empty() {
                    return Ok(Next::NoTests);
                }
                let mut ok = true;
                for v in variants {
                    for (i, run) in runs.remove(&v.id).unwrap_or_default().into_iter().enumerate() {
                        if self.flag.load(Ordering::SeqCst) {
                            return Ok(Next::Failed);
                        }
                        let mut opts = TestRequest {
                            suites: run.suites,
                            tests: run.tests,
                            framework_args: framework_args.clone(),
                            ..Default::default()
                        }
                        .options()?;
                        // Preserve earlier failures across multiple runner invocations.
                        opts.report_name = (i > 0).then(|| format!("junit-{}.xml", i + 1));
                        ok &= testing::run_tests(&tc, &[v], &runner_cp, &opts, session.reporter(), &self.tests);
                    }
                }
                Ok(if ok { Next::Complete } else { Next::Failed })
            }
            Operation::Run(spec) => {
                let v = validate(&spec.variant)?;
                let tc = toolchain()?;
                if !compile(&tc, &[v.id.clone()].into(), false, true, &session.worker(&tc))? {
                    return Ok(Next::Failed);
                }
                let mut command =
                    testing::main_command(&tc, v, &spec.main, &spec.jvm_options, &spec.args).map_err(compile_error)?;
                command.envs(spec.env).current_dir(spec.cwd);
                Ok(Next::Launch(Box::new(Program { command, task: format!("{}#run", v.id), main: spec.main })))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disappearing_target_still_leaves_one_complete_failed_log() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("scpk.yaml"), "name: demo\nscala: none\n").unwrap();
        let mut project = Project::fixture(dir.path());
        // A broken toolchain must not replace the original rejection.
        project.ws.config.repositories.push(scpk_model::config::Repository::Named("unknown".into()));
        let executor = Executor::new(false);
        let request = executor.request(&Arc::new(AtomicBool::new(false))).unwrap();
        let error = CommandError::usage("target disappeared");
        let rejected = Operation::Rejected { command: Command::Test, error: error.clone() };
        let outcome = request.execute(&project, rejected, Arc::new(|_| {})).unwrap();
        assert!(matches!(outcome, Outcome::Error(e) if e == error));
        let log = std::fs::read_to_string(project.root().join(".scpk/runs/latest.ndjson")).unwrap();
        let events: Vec<Event> = log.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
        assert!(
            matches!(events.as_slice(), [Event::RunStart {command,..}, Event::RunEnd {ok:false,..}] if command == "test")
        );
    }

    #[test]
    fn an_empty_test_selection_leaves_previous_reports_intact() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("scpk.yaml"), "name: demo\nscala: none\n").unwrap();
        let project = Project::fixture(dir.path());
        let reports = scpk_model::out_layout::VariantOut::new(project.root(), "demo@jvm").test_reports();
        std::fs::create_dir_all(&reports).unwrap();
        let report = reports.join("junit.xml");
        std::fs::write(&report, "keep").unwrap();
        let executor = Executor::new(false);
        let request = executor.request(&Arc::new(AtomicBool::new(false))).unwrap();
        let runs = [("demo@jvm".to_string(), vec![])].into();
        let test = Operation::Test { runs, framework_args: vec![] };
        let outcome = request.execute(&project, test, Arc::new(|_| {})).unwrap();
        assert!(matches!(outcome, Outcome::Succeeded));
        assert_eq!(std::fs::read_to_string(report).unwrap(), "keep");
    }

    #[test]
    fn a_toolchain_failure_removes_only_the_requested_test_reports() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("scpk.yaml"), "name: demo\nscala: none\n").unwrap();
        let mut project = Project::fixture(dir.path());
        project.ws.config.repositories.push(scpk_model::config::Repository::Named("unknown".into()));
        let report = |variant| {
            let dir = scpk_model::out_layout::VariantOut::new(project.root(), variant).test_reports();
            std::fs::create_dir_all(&dir).unwrap();
            let file = dir.join("junit.xml");
            std::fs::write(&file, "old").unwrap();
            file
        };
        let selected = report("demo@jvm");
        let other = report("other@jvm");
        let executor = Executor::new(false);
        let request = executor.request(&Arc::new(AtomicBool::new(false))).unwrap();
        let runs = [("demo@jvm".to_string(), vec![TestRun::default()])].into();
        let test = Operation::Test { runs, framework_args: vec![] };
        let outcome = request.execute(&project, test, Arc::new(|_| {})).unwrap();
        assert!(matches!(outcome, Outcome::Error(e) if e.message.contains("unknown repository")));
        assert!(!selected.exists());
        assert!(other.exists());
    }

    #[test]
    fn cancellation_is_bound_to_one_registration() {
        let executor = Executor::new(false);
        let first = Arc::new(AtomicBool::new(false));
        let queued = Arc::new(AtomicBool::new(false));
        let request = executor.request(&first).unwrap();
        executor.cancel(&queued);
        assert!(queued.load(Ordering::SeqCst));
        assert!(!request.active.tests.is_cancelled());
        executor.cancel(&first);
        assert!(first.load(Ordering::SeqCst));
        assert!(request.active.tests.is_cancelled());
        drop(request);

        let next = Arc::new(AtomicBool::new(false));
        let request = executor.request(&next).unwrap();
        executor.cancel(&first);
        assert!(!request.active.tests.is_cancelled());
        assert!(!next.load(Ordering::SeqCst));
        executor.close();
        assert!(request.active.tests.is_cancelled());
        assert!(next.load(Ordering::SeqCst));
        drop(request);
        assert!(executor.request(&queued).is_none());
    }

    #[test]
    fn aborted_model_refresh_releases_the_worker() {
        let executor = Executor::new(false);
        let first = Arc::new(AtomicBool::new(false));
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _request = executor.request(&first).unwrap();
            panic!("model unavailable")
        }));
        assert!(panic.is_err());
        assert!(lock(&executor.state).current.is_none());
        let next = Arc::new(AtomicBool::new(false));
        let request = executor.request(&next).unwrap();
        executor.cancel(&first);
        assert!(!request.active.tests.is_cancelled());
    }
}
