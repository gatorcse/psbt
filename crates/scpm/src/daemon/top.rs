//! `scpm daemon top`: live monitoring view and snapshot renderer for shared compile daemons
//! (design §6.3).

use std::io::{self, Write};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::rpc::daemon::DaemonStatus;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TopSnapshot {
    pub timestamp_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daemon_dir: Option<PathBuf>,
    pub totals: TopTotals,
    pub daemons: Vec<TopDaemon>,
    pub recent_failures: Vec<RecentFailure>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TopTotals {
    pub total: usize,
    pub running: usize,
    pub active_requests: u64,
    pub requests: u64,
    pub clients: u64,
    pub worker_rss_kb: u64,
    pub recent_failures: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TopDaemon {
    #[serde(flatten)]
    pub status: DaemonStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worker_cpu_percent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daemon_rss_kb: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentFailure {
    pub key: String,
    pub reason: String,
}

/// Captures a read-only point-in-time snapshot of all known daemons, their worker resource
/// usage, and recent start failures.
pub fn snapshot() -> TopSnapshot {
    let timestamp_ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    let daemon_dir = super::existing_dir();
    let statuses = super::list_read_only();
    let recent_failures: Vec<RecentFailure> =
        super::recent_failures().into_iter().map(|(key, reason)| RecentFailure { key, reason }).collect();

    let mut totals = TopTotals { total: statuses.len(), recent_failures: recent_failures.len(), ..Default::default() };
    let mut daemons = Vec::with_capacity(statuses.len());
    for status in statuses {
        if status.state == "running" {
            totals.running += 1;
        }
        totals.active_requests += status.active_requests.unwrap_or(0);
        totals.requests += status.requests.unwrap_or(0);
        totals.clients += status.clients.unwrap_or(0);
        totals.worker_rss_kb += status.worker_rss_kb.unwrap_or(0);

        #[cfg(unix)]
        let worker_cpu_percent = status.worker_pid.and_then(|pid| super::ps(pid as u32, "%cpu"));
        #[cfg(not(unix))]
        let worker_cpu_percent = None;

        #[cfg(unix)]
        let daemon_rss_kb = status.pid.and_then(|pid| super::ps(pid, "rss")).and_then(|s| s.parse::<u64>().ok());
        #[cfg(not(unix))]
        let daemon_rss_kb = None;

        daemons.push(TopDaemon { status, worker_cpu_percent, daemon_rss_kb });
    }

    TopSnapshot { timestamp_ms, daemon_dir, totals, daemons, recent_failures }
}

/// Renders a human-readable table snapshot. When `interactive_interval_ms` is `Some`, appends
/// a live-refresh footer line.
pub fn render(snap: &TopSnapshot, interactive_interval_ms: Option<u64>) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "scpm daemon top  |  {} running ({} total)  |  {} active  |  {} requests  |  {} client(s)  |  {} worker RSS\n",
        snap.totals.running,
        snap.totals.total,
        snap.totals.active_requests,
        snap.totals.requests,
        snap.totals.clients,
        format_rss(snap.totals.worker_rss_kb),
    ));
    if let Some(dir) = &snap.daemon_dir {
        out.push_str(&format!("dir: {}\n", dir.display()));
    }
    out.push('\n');

    if snap.daemons.is_empty() {
        out.push_str("no daemons running\n");
    } else {
        let headers = ["KEY", "STATE", "PID", "WORKER", "CPU%", "RSS/HEAP", "UP", "IDLE", "ACT", "REQS", "CLI", "WS"];
        let rows: Vec<[String; 12]> = snap
            .daemons
            .iter()
            .map(|d| {
                let s = &d.status;
                let pid = s.pid.map_or_else(|| "-".into(), |p| p.to_string());
                let worker = s.worker_pid.map_or_else(|| "-".into(), |p| p.to_string());
                let cpu = d.worker_cpu_percent.clone().unwrap_or_else(|| "-".into());
                let mem = match (s.worker_rss_kb, s.heap.as_deref()) {
                    (Some(kb), Some(h)) if !h.is_empty() => format!("{}/{h}", format_rss(kb)),
                    (Some(kb), _) => format_rss(kb),
                    (None, Some(h)) if !h.is_empty() => format!("-/{h}"),
                    _ => "-".into(),
                };
                let up = s.uptime_seconds.map_or_else(|| "-".into(), format_duration);
                let idle = s.idle_seconds.map_or_else(|| "-".into(), format_duration);
                let active = s.active_requests.map_or_else(|| "-".into(), |n| n.to_string());
                let reqs = s.requests.map_or_else(|| "-".into(), |n| n.to_string());
                let clients = s.clients.map_or_else(|| "-".into(), |n| n.to_string());
                let ws = s.workspaces.as_ref().map_or_else(|| "-".into(), |w| w.len().to_string());
                [s.key.clone(), s.state.clone(), pid, worker, cpu, mem, up, idle, active, reqs, clients, ws]
            })
            .collect();

        let mut widths = [0usize; 12];
        for (i, h) in headers.iter().enumerate() {
            widths[i] = h.len();
        }
        for row in &rows {
            for (i, cell) in row.iter().enumerate() {
                widths[i] = widths[i].max(cell.len());
            }
        }
        push_row(&mut out, &headers.map(str::to_string), &widths);
        for row in &rows {
            push_row(&mut out, row, &widths);
        }

        let with_ws: Vec<(&str, &[String])> = snap
            .daemons
            .iter()
            .filter_map(|d| {
                let ws = d.status.workspaces.as_deref()?;
                (!ws.is_empty()).then_some((d.status.key.as_str(), ws))
            })
            .collect();
        if !with_ws.is_empty() {
            out.push_str("\nworkspaces:\n");
            for (key, ws) in with_ws {
                let shown: Vec<&str> = ws.iter().take(5).map(String::as_str).collect();
                let more = if ws.len() > 5 { format!(" (+{} more)", ws.len() - 5) } else { String::new() };
                out.push_str(&format!("  {key}: {}{more}\n", shown.join(", ")));
            }
        }
    }

    if !snap.recent_failures.is_empty() {
        out.push_str("\nrecent start failures:\n");
        for f in &snap.recent_failures {
            out.push_str(&format!("  {}: {}\n", f.key, f.reason));
        }
    }

    if let Some(ms) = interactive_interval_ms {
        out.push_str(&format!("\nRefreshing every {ms}ms — press q or Ctrl-C to quit\n"));
    }
    out
}

fn push_row(out: &mut String, cols: &[String; 12], widths: &[usize; 12]) {
    for (i, col) in cols.iter().enumerate() {
        if i > 0 {
            out.push_str("  ");
        }
        if i == 11 {
            out.push_str(col);
        } else {
            out.push_str(&format!("{col:<width$}", width = widths[i]));
        }
    }
    out.push('\n');
}

pub fn format_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

pub fn format_rss(kb: u64) -> String {
    if kb >= 1024 * 1024 {
        format!("{:.1}G", kb as f64 / (1024.0 * 1024.0))
    } else if kb >= 1024 {
        format!("{}M", kb / 1024)
    } else {
        format!("{kb}K")
    }
}

/// Runs the live interactive terminal loop on Unix, refreshing every `interval` until `q`,
/// `Q`, Ctrl-C, or EOF.
#[cfg(unix)]
pub fn run_live(interval: Duration) -> io::Result<()> {
    use std::io::IsTerminal;
    let stdin_tty = io::stdin().is_terminal();
    let _raw_guard = if stdin_tty { RawModeGuard::enter(libc::STDIN_FILENO) } else { None };
    let interval_ms = interval.as_millis().min(u64::MAX as u128) as u64;
    let poll_ms = interval.as_millis().min(i32::MAX as u128) as i32;

    loop {
        let snap = snapshot();
        let text = render(&snap, Some(interval_ms));
        {
            let mut out = io::stdout().lock();
            out.write_all(b"\x1b[2J\x1b[H")?;
            out.write_all(text.as_bytes())?;
            out.flush()?;
        }
        if stdin_tty {
            let mut pfd = libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 };
            // SAFETY: valid pollfd pointer for 1 entry.
            let rc = unsafe { libc::poll(&mut pfd, 1, poll_ms) };
            if rc > 0 {
                let mut buf = [0u8; 16];
                // SAFETY: valid buffer for fd 0.
                let n = unsafe { libc::read(libc::STDIN_FILENO, buf.as_mut_ptr().cast(), buf.len()) };
                if n <= 0 {
                    break;
                }
                if buf[..n as usize].iter().any(|&b| matches!(b, b'q' | b'Q' | 0x03 | 0x04)) {
                    break;
                }
            }
        } else {
            std::thread::sleep(interval);
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn run_live(_interval: Duration) -> io::Result<()> {
    let snap = snapshot();
    let mut out = io::stdout().lock();
    out.write_all(render(&snap, None).as_bytes())?;
    out.flush()
}

#[cfg(unix)]
struct RawModeGuard {
    fd: libc::c_int,
    original: libc::termios,
}

#[cfg(unix)]
impl RawModeGuard {
    fn enter(fd: libc::c_int) -> Option<Self> {
        // SAFETY: termios is POD and fd is stdin.
        unsafe {
            let mut orig: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut orig) != 0 {
                return None;
            }
            let mut raw = orig;
            raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG);
            raw.c_cc[libc::VMIN] = 1;
            raw.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(fd, libc::TCSANOW, &raw) != 0 {
                return None;
            }
            Some(Self { fd, original: orig })
        }
    }
}

#[cfg(unix)]
impl Drop for RawModeGuard {
    fn drop(&mut self) {
        // SAFETY: restores the saved termios attributes on fd.
        unsafe {
            let _ = libc::tcsetattr(self.fd, libc::TCSANOW, &self.original);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_durations_and_memory() {
        assert_eq!(format_duration(0), "0s");
        assert_eq!(format_duration(59), "59s");
        assert_eq!(format_duration(65), "1m05s");
        assert_eq!(format_duration(3665), "1h01m");
        assert_eq!(format_rss(512), "512K");
        assert_eq!(format_rss(256 * 1024), "256M");
        assert_eq!(format_rss(1536 * 1024), "1.5G");
    }

    #[test]
    fn renders_empty_and_populated_snapshots() {
        let empty = TopSnapshot {
            timestamp_ms: 1000,
            daemon_dir: Some(PathBuf::from("/tmp/daemons")),
            totals: TopTotals::default(),
            daemons: Vec::new(),
            recent_failures: vec![RecentFailure { key: "deadbeef".into(), reason: "oom".into() }],
        };
        let text = render(&empty, None);
        assert!(text.contains("no daemons running"));
        assert!(text.contains("deadbeef: oom"));
        assert!(!text.contains("Refreshing every"));

        let running = TopSnapshot {
            timestamp_ms: 2000,
            daemon_dir: Some(PathBuf::from("/tmp/daemons")),
            totals: TopTotals {
                total: 1,
                running: 1,
                active_requests: 2,
                requests: 15,
                clients: 1,
                worker_rss_kb: 512 * 1024,
                recent_failures: 0,
            },
            daemons: vec![TopDaemon {
                status: DaemonStatus {
                    key: "0123456789abcdef".into(),
                    state: "running".into(),
                    pid: Some(100),
                    scpm_version: Some("0.1.0".into()),
                    uptime_seconds: Some(125),
                    idle_seconds: Some(0),
                    active_requests: Some(2),
                    requests: Some(15),
                    clients: Some(1),
                    clients_total: Some(3),
                    workspaces: Some(vec!["/ws/app".into()]),
                    heap: Some("4g".into()),
                    jvm_options: None,
                    worker_pid: Some(101),
                    worker_rss_kb: Some(512 * 1024),
                    socket: None,
                    log: None,
                    worker: None,
                    error: None,
                },
                worker_cpu_percent: Some("12.3".into()),
                daemon_rss_kb: Some(12 * 1024),
            }],
            recent_failures: Vec::new(),
        };
        let text = render(&running, Some(1000));
        assert!(text.contains("0123456789abcdef"));
        assert!(text.contains("512M/4g"));
        assert!(text.contains("12.3"));
        assert!(text.contains("2m05s"));
        assert!(text.contains("/ws/app"));
        assert!(text.contains("Refreshing every 1000ms"));
    }
}
