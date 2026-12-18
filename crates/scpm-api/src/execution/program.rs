//! A foreground JVM owned by one execution request.
use std::io::{BufRead, BufReader, Read};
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

impl Active {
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
        let mut child = cmd.spawn().map_err(|e| format!("cannot start java: {e}"))?;
        *lock(&self.program) = Some(child.id());
        // A cancel that came before the program was registered.
        if self.flag.load(Ordering::SeqCst) {
            scpm_jvm::worker::kill_process_group(child.id());
        }
        let pipes: Vec<(Box<dyn Read + Send>, &str)> = vec![
            (Box::new(child.stdout.take().expect("piped")), "info"),
            (Box::new(child.stderr.take().expect("piped")), "error"),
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
        let status = child.wait().map_err(|e| e.to_string());
        // Output still in the pipes is read; a background process holding them open is not
        // waited for.
        let drained = |limit: std::time::Duration| {
            let deadline = std::time::Instant::now() + limit;
            (0..2).all(|_| done_rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())).is_ok())
        };
        if !drained(OUTPUT_GRACE) {
            scpm_jvm::worker::kill_process_group(child.id());
            listener(&Event::Log {
                task: task.to_string(),
                level: "warning".into(),
                message: format!("{main} exited, but a process it started kept its output open; stopped it"),
            });
            drained(OUTPUT_GRACE);
        }
        *lock(&self.program) = None;
        Ok(status?.code().unwrap_or(-1))
    }
}
