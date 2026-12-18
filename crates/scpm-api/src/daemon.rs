//! Inspect and manage local compile daemons. Interactive monitoring is opt-in.

use crate::CommandError;
use scpm_jvm::daemon;
pub use scpm_jvm::daemon::top::{TopSnapshot, collect_snapshot, run as run_monitor};
pub use scpm_jvm::daemon::{ServeArgs, enabled, list, serve};
use serde::Serialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Serialize)]
pub struct StopReport {
    pub stopped: usize,
    pub failed: Vec<String>,
}

pub fn stop(force: bool, notice: impl Fn(&str)) -> StopReport {
    let (stopped, failed) = daemon::stop_all(force, notice);
    StopReport { stopped, failed }
}

#[derive(Debug, Serialize)]
pub struct LogReport {
    pub log: PathBuf,
    pub lines: Vec<String>,
}

pub fn logs(tail: Option<usize>) -> Result<LogReport, CommandError> {
    let log = daemon::logs().into_iter().next().ok_or_else(|| CommandError::new("no daemon logs"))?;
    read_log(&log, tail)
}

fn read_log(log: &Path, tail: Option<usize>) -> Result<LogReport, CommandError> {
    let text = std::fs::read_to_string(log).map_err(|e| CommandError::new(format!("{}: {e}", log.display())))?;
    let lines = match tail {
        None => text.lines().map(str::to_owned).collect(),
        Some(count) => {
            let mut lines: Vec<_> = text.lines().rev().take(count).map(str::to_owned).collect();
            lines.reverse();
            lines
        }
    };
    Ok(LogReport { log: log.to_owned(), lines })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tail_preserves_order_and_does_not_include_a_trailing_empty_line() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("daemon.log");
        std::fs::write(&log, "first\r\nsecond\r\nthird\r\n").unwrap();
        assert_eq!(read_log(&log, Some(2)).unwrap().lines, ["second", "third"]);
        assert!(read_log(&log, Some(0)).unwrap().lines.is_empty());
        assert_eq!(read_log(&log, Some(9)).unwrap().lines, read_log(&log, None).unwrap().lines);
    }
}
