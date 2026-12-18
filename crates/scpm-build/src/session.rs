//! One build under the workspace output lock. The caller chooses how to present
//! the completed result, independently of the lifetime of the log and worker.

use std::fs::File;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::compile;
use crate::report::{Mode, Reporter, RunError};
use crate::toolchain::{CompileError, Toolchain};
use crate::worker_slot::{WorkerHandle, WorkerSlot};

enum Workers<'a> {
    OneShot { use_daemon: bool },
    Shared { slot: &'a WorkerSlot, cancelled: &'a AtomicBool },
}

/// A session cannot finish until its worker handle has been dropped. Dropping
/// an unfinished session (including on unwind) records a failed build.
pub struct BuildSession<'a> {
    guard: Option<File>,
    workers: Workers<'a>,
    command: &'a str,
    started: Instant,
    reporter: Arc<Reporter>,
    finished: bool,
}

impl<'a> BuildSession<'a> {
    /// Standalone command. The worker connection lasts for the compile phase only.
    pub fn start(root: &Path, command: &'a str, mode: Mode, use_daemon: bool) -> Result<Self, CompileError> {
        Self::start_with_wait(root, command, mode, use_daemon, scpm_fs::fs_util::print_lock_wait)
    }

    pub fn start_with_wait(
        root: &Path,
        command: &'a str,
        mode: Mode,
        use_daemon: bool,
        waiting: fn(&str),
    ) -> Result<Self, CompileError> {
        let guard =
            compile::workspace_lock_with_wait(root, &AtomicBool::new(false), waiting)?.expect("never cancelled");
        Ok(Self::begin(root, command, mode, guard, Workers::OneShot { use_daemon }))
    }

    /// Server request. A cancellation while queued leaves no run or worker attachment.
    /// The server serializes access to its slot and resets cancellation before dispatch.
    pub fn shared(
        root: &Path,
        command: &'a str,
        slot: &'a WorkerSlot,
        cancelled: &'a AtomicBool,
    ) -> Result<Option<Self>, CompileError> {
        Self::shared_with_wait(root, command, slot, cancelled, scpm_fs::fs_util::print_lock_wait)
    }

    pub fn shared_with_wait(
        root: &Path,
        command: &'a str,
        slot: &'a WorkerSlot,
        cancelled: &'a AtomicBool,
        waiting: fn(&str),
    ) -> Result<Option<Self>, CompileError> {
        let Some(guard) = compile::workspace_lock_with_wait(root, cancelled, waiting)? else {
            return Ok(None);
        };
        if cancelled.load(Ordering::SeqCst) {
            return Ok(None);
        }
        Ok(Some(Self::begin(root, command, Mode::Quiet, guard, Workers::Shared { slot, cancelled })))
    }

    fn begin(root: &Path, command: &'a str, mode: Mode, guard: File, workers: Workers<'a>) -> Self {
        Self {
            guard: Some(guard),
            workers,
            command,
            started: Instant::now(),
            reporter: Arc::new(Reporter::start(mode, root, command)),
            finished: false,
        }
    }

    /// CI reports the frozen install time as part of its single build summary.
    pub fn include_setup_since(&mut self, started: Instant) {
        self.started = started;
    }

    pub fn reporter(&self) -> &Arc<Reporter> {
        &self.reporter
    }

    pub fn worker<'s>(&'s mut self, tc: &'s Toolchain) -> WorkerHandle<'s> {
        match self.workers {
            Workers::OneShot { use_daemon } => WorkerHandle::owned(tc, self.reporter.clone(), use_daemon),
            Workers::Shared { slot, .. } => WorkerHandle::borrowed(tc, self.reporter.clone(), slot),
        }
    }

    /// A suspended test JVM may wait indefinitely. Its completed log will still
    /// be published atomically, without blocking other builds on the debugger.
    pub(crate) fn release_for_debug(&mut self) {
        self.guard.take();
    }

    fn end(&mut self, ok: bool) -> u64 {
        self.finished = true;
        let duration_ms = self.started.elapsed().as_millis() as u64;
        self.reporter.finish_log(ok, duration_ms);
        duration_ms
    }

    /// Record completion before releasing the workspace guard, even on setup errors.
    pub fn finish(mut self, mut result: Result<bool, RunError>) -> BuildOutcome<'a> {
        if let Workers::Shared { cancelled, .. } = self.workers
            && cancelled.load(Ordering::SeqCst)
            && result.is_ok()
        {
            result = Ok(false);
        }
        let duration_ms = self.end(matches!(result, Ok(true)));
        BuildOutcome { command: self.command, reporter: self.reporter.clone(), result, duration_ms }
    }
}

impl Drop for BuildSession<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.end(false);
        }
    }
}

/// A task failure is Ok(false). A non-task failure retains its structured error.
pub struct BuildOutcome<'a> {
    command: &'a str,
    reporter: Arc<Reporter>,
    pub result: Result<bool, RunError>,
    duration_ms: u64,
}

impl BuildOutcome<'_> {
    pub fn ok(&self) -> bool {
        matches!(self.result, Ok(true))
    }

    /// The JSON document, without writing to stdout or stderr.
    pub fn summary(&self) -> serde_json::Value {
        self.reporter.summary(self.command, self.ok(), self.duration_ms, self.result.as_ref().err())
    }

    /// Print the CLI summary for a standalone build, never for a child process.
    pub fn render(&self) {
        self.reporter.render_summary(self.command, self.ok(), self.duration_ms, self.result.as_ref().err());
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Read;

    use super::*;
    use crate::report::Event;

    #[test]
    fn early_return_publishes_a_complete_failure_without_truncating_an_open_reader() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let latest = root.join(".scpm/runs/latest.ndjson");
        let first = BuildSession::start(root, "compile", Mode::Quiet, false).unwrap();
        let outcome = first.finish(Ok(true));
        let previous = fs::read_to_string(&latest).unwrap();
        let mut reader = File::open(&latest).unwrap();
        // Rendering or requesting the summary twice must never write another end event.
        assert_eq!(outcome.summary()["ok"], true);
        outcome.render();
        {
            let _session = BuildSession::start(root, "test", Mode::Quiet, false).unwrap();
            assert_eq!(fs::read_to_string(&latest).unwrap(), previous);
            // No explicit finish, as on an early ? or a server unwind.
        }
        let mut read = String::new();
        reader.read_to_string(&mut read).unwrap();
        assert_eq!(read, previous, "an open reader must still see the complete old log");
        let log = fs::read_to_string(&latest).unwrap();
        let events: Vec<Event> = log.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let [Event::RunStart { run, command }, Event::RunEnd { ok: false, .. }] = events.as_slice() else {
            panic!("expected one failed build, got {events:?}");
        };
        assert_eq!(command, "test");
        let source = latest.with_file_name(format!("{run}.ndjson"));
        assert_eq!(fs::metadata(latest).unwrap().permissions(), fs::metadata(source).unwrap().permissions());
    }

    #[test]
    fn failed_latest_replacement_preserves_the_run_and_removes_the_temporary_copy() {
        let dir = tempfile::tempdir().unwrap();
        let runs = dir.path().join(".scpm/runs");
        let session = BuildSession::start(dir.path(), "compile", Mode::Quiet, false).unwrap();
        let latest = runs.join("latest.ndjson");
        fs::create_dir(&latest).unwrap();
        assert!(session.finish(Ok(true)).ok());
        assert!(latest.is_dir());
        let files: Vec<_> = fs::read_dir(runs).unwrap().map(|e| e.unwrap().path()).filter(|p| p.is_file()).collect();
        assert_eq!(files.len(), 1, "{files:?}");
        let log = fs::read_to_string(&files[0]).unwrap();
        let end: Event = serde_json::from_str(log.lines().last().unwrap()).unwrap();
        assert!(matches!(end, Event::RunEnd { ok: true, .. }));
    }

    #[test]
    fn a_panicking_progress_observer_cannot_prevent_log_completion() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let failure = std::panic::catch_unwind(|| {
            let session = BuildSession::start(root, "test", Mode::Quiet, false).unwrap();
            session.reporter().set_listener(|_| panic!("broken progress observer"));
            session.reporter().emit(Event::TaskStart { task: "app#test".into() });
        });
        assert!(failure.is_err());
        let log = fs::read_to_string(root.join(".scpm/runs/latest.ndjson")).unwrap();
        let end: Event = serde_json::from_str(log.lines().last().unwrap()).unwrap();
        assert!(matches!(end, Event::RunEnd { ok: false, .. }));
    }

    #[test]
    fn a_suspended_debug_run_allows_another_build_before_it_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut debug = BuildSession::start(root, "test", Mode::Quiet, false).unwrap();
        debug.release_for_debug();
        assert!(debug.guard.is_none());
        let other = BuildSession::start(root, "compile", Mode::Quiet, false).unwrap();
        other.finish(Ok(true));
        let latest = root.join(".scpm/runs/latest.ndjson");
        assert!(fs::read_to_string(&latest).unwrap().contains("compile"));
        debug.finish(Ok(false));
        assert!(fs::read_to_string(latest).unwrap().contains("test"));
    }
}
