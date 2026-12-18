//! A foreground JVM owned by one execution request.
use std::io::{BufRead, BufReader, Read};
use std::process::Child;
use std::sync::Mutex;
use std::sync::atomic::Ordering;

use super::{Active, Listener};
use crate::build::{Event, TaskStatus};
use scpm_fs::lock;

const OUTPUT_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

pub(super) struct Program {
    pub(super) command: std::process::Command,
    pub(super) task: String,
    pub(super) main: String,
}

/// Publication and reaping share the same lock as cancellation. Only this
/// guard may reap the child, including when a pipe reader fails to start.
struct Running<'a> {
    child: Child,
    registration: &'a Mutex<Option<u32>>,
}

impl Running<'_> {
    #[cfg(unix)]
    fn wait_for_exit(&mut self) -> std::io::Result<()> {
        // Pin the process group ID through the drain timeout. A blocking
        // Child::wait here would free the ID while cancellation can still signal it.
        scpm_jvm::jdk::wait_unreaped(self.child.id()).inspect_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                // An external reaper took ownership. Never signal this ID again.
                lock(self.registration).take();
            }
        })
    }

    #[cfg(not(unix))]
    fn wait_for_exit(&mut self) -> std::io::Result<()> {
        // No Unix process groups. Retire the taskkill target as soon as the
        // parent exits, without blocking cancellation while the program runs.
        loop {
            {
                let mut pid = lock(self.registration);
                if self.child.try_wait()?.is_some() {
                    pid.take();
                    return Ok(());
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn reap(&mut self) -> std::io::Result<std::process::ExitStatus> {
        let mut pid = lock(self.registration);
        pid.take();
        self.child.wait()
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        let mut registration = lock(self.registration);
        if let Some(pid) = registration.take() {
            scpm_jvm::worker::kill_process_group(pid);
            let _ = self.child.wait();
        }
    }
}

impl Active {
    pub(super) fn stop_program(&self) {
        let registration = lock(&self.program);
        if let Some(pid) = *registration {
            scpm_jvm::worker::kill_process_group(pid);
        }
    }

    pub(super) fn launch(&self, program: Program, listener: &Listener) -> bool {
        let Program { command, task, main } = program;
        listener(&Event::TaskStart { task: task.clone() });
        let started = std::time::Instant::now();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.run_program(command, &main, listener, &task)
        }))
        .unwrap_or_else(|_| Err("internal error in run".into()));
        let (status, message) = match &result {
            Ok(0) => (TaskStatus::Ok, None),
            Ok(code) => (TaskStatus::Failed, Some(format!("exited with code {code}"))),
            Err(e) => (TaskStatus::Crashed, Some(e.clone())),
        };
        let status = if self.flag.load(Ordering::SeqCst) { TaskStatus::Cancelled } else { status };
        if let Some(m) = &message {
            listener(&Event::Log { task: task.clone(), level: "error".into(), message: format!("{main} {m}") });
        }
        listener(&Event::TaskEnd {
            task,
            status,
            duration_ms: started.elapsed().as_millis() as u64,
            message,
            compiled_sources: None,
        });
        status == TaskStatus::Ok
    }

    /// Forwards stdout and stderr as live log events. Returns its
    /// exit code (-1 if it was killed).
    ///
    /// The run ends when the JVM exits. Background processes it started may keep its output
    /// open: after a grace period they are stopped with its process group.
    fn run_program(
        &self,
        mut cmd: std::process::Command,
        main: &str,
        listener: &Listener,
        task: &str,
    ) -> Result<i32, String> {
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut running = {
            let mut registration = lock(&self.program);
            if self.flag.load(Ordering::SeqCst) {
                return Ok(-1);
            }
            let child = cmd.spawn().map_err(|e| format!("cannot start java: {e}"))?;
            *registration = Some(child.id());
            Running { child, registration: &self.program }
        };
        let pipes: Vec<(Box<dyn Read + Send>, &str)> = vec![
            (Box::new(running.child.stdout.take().expect("piped")), "info"),
            (Box::new(running.child.stderr.take().expect("piped")), "error"),
        ];
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        for (pipe, level) in pipes {
            let (listener, task, done) = (listener.clone(), task.to_string(), done_tx.clone());
            std::thread::spawn(move || {
                // Byte lines decoded lossily: one invalid UTF-8 line mustn't stop forwarding (and
                // close the pipe on the program).
                for line in BufReader::new(pipe).split(b'\n') {
                    let Ok(line) = line else { break };
                    let line = String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(&line)).into_owned();
                    listener(&Event::Log { task: task.clone(), level: level.into(), message: line });
                }
                let _ = done.send(());
            });
        }
        drop(done_tx);
        running.wait_for_exit().map_err(|e| e.to_string())?;
        // Output still in the pipes is read; a background process holding them open is not
        // waited for.
        let drained = |limit: std::time::Duration| {
            let deadline = std::time::Instant::now() + limit;
            (0..2).all(|_| done_rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).is_ok())
        };
        if !drained(OUTPUT_GRACE) {
            self.stop_program();
            listener(&Event::Log {
                task: task.to_string(),
                level: "warning".into(),
                message: format!("{main} exited, but a process it started kept its output open; stopped it"),
            });
            drained(OUTPUT_GRACE);
        }
        let status = running.reap().map_err(|e| e.to_string())?;
        Ok(status.code().unwrap_or(-1))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::execution::Executor;
    use std::sync::{Arc, atomic::AtomicBool, mpsc};

    #[test]
    fn cancellation_during_inherited_output_keeps_the_group_registered_until_reaping() {
        use std::os::unix::process::CommandExt;
        let executor = Executor::new(false);
        let flag = Arc::new(AtomicBool::new(false));
        let request = executor.request(&flag).unwrap();
        let child = std::process::Command::new("sh")
            .args(["-c", "sleep 30 & echo ready; exit 7"])
            .process_group(0)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id();
        let registration = &request.active.program;
        *lock(registration) = Some(pid);
        let mut running = Running { child, registration };
        let mut pipe = running.child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut output = String::new();
            pipe.read_to_string(&mut output).unwrap();
            let _ = tx.send(output);
        });

        running.wait_for_exit().unwrap();
        // The shell has exited. The sleep process still holds its output
        // pipe open and waitid can still observe the unreaped group leader.
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        scpm_jvm::jdk::wait_unreaped(pid).unwrap();
        executor.cancel(&flag);
        assert_eq!(rx.recv_timeout(OUTPUT_GRACE).unwrap(), "ready\n");
        assert_eq!(running.reap().unwrap().code(), Some(7));
        assert_eq!(*lock(registration), None);
        executor.cancel(&flag);
        assert_eq!(*lock(registration), None);
    }

    #[test]
    fn cancellation_before_registration_prevents_spawn() {
        let executor = Executor::new(false);
        let flag = Arc::new(AtomicBool::new(false));
        let request = executor.request(&flag).unwrap();
        executor.cancel(&flag);
        let cmd = std::process::Command::new("/scpm/no-such-command");
        let listener: Listener = Arc::new(|_| {});
        assert_eq!(request.active.run_program(cmd, "Main", &listener, "app#run").unwrap(), -1);
        assert_eq!(*lock(&request.active.program), None);
    }
}
