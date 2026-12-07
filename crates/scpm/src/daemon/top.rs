//! Live and snapshot monitoring for `scpm daemon top`.

use std::io::{self, IsTerminal, Write};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::rpc::daemon::DaemonStatus;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TopSnapshot {
    pub timestamp_epoch_secs: u64,
    pub daemons: Vec<DaemonSnapshot>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonSnapshot {
    #[serde(flatten)]
    pub status: DaemonStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_percent: Option<String>,
}

/// Captures the current status (plus worker CPU% when available) of all known daemons.
pub fn collect_snapshot() -> TopSnapshot {
    let timestamp_epoch_secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let daemons = super::list()
        .into_iter()
        .map(|status| {
            let cpu_percent =
                status.worker_pid.or_else(|| status.pid.map(u64::from)).and_then(|pid| super::ps(pid as u32, "%cpu"));
            DaemonSnapshot { status, cpu_percent }
        })
        .collect();
    TopSnapshot { timestamp_epoch_secs, daemons }
}

fn format_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn format_heap_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    if bytes >= GIB {
        if bytes.is_multiple_of(GIB) {
            format!("{}g", bytes / GIB)
        } else {
            format!("{:.1}g", bytes as f64 / GIB as f64)
        }
    } else if bytes >= MIB {
        format!("{}M", bytes / MIB)
    } else if bytes >= KIB {
        format!("{}K", bytes / KIB)
    } else {
        format!("{bytes}B")
    }
}

fn format_heap(status: &DaemonStatus) -> String {
    if let Some(used) = status.heap_used_bytes {
        let max = match status.heap_max_bytes {
            Some(max) if max > 0 && max < i64::MAX as u64 => format_heap_bytes(max),
            _ => status.heap.as_deref().filter(|h| !h.is_empty()).unwrap_or("?").to_string(),
        };
        format!("{}/{max}", format_heap_bytes(used))
    } else {
        status.heap.as_deref().filter(|h| !h.is_empty()).unwrap_or("-").to_string()
    }
}

/// Renders a human-readable table for a [`TopSnapshot`].
pub fn render_table(snapshot: &TopSnapshot) -> String {
    if snapshot.daemons.is_empty() {
        return "no running scpm daemons\n".to_string();
    }
    let mut out = String::new();
    out.push_str(&format!(
        "{:<16}  {:<12}  {:>7}  {:>7}  {:>7}  {:>9}  {:>5}  {:>6}  {:>6}  {:>7}  {:>7}  {:>7}  WORKSPACES\n",
        "KEY", "STATE", "PID", "WORKER", "RSS", "HEAP", "CPU%", "ACTIVE", "REQ", "CLIENTS", "UP", "IDLE"
    ));
    for d in &snapshot.daemons {
        let s = &d.status;
        let pid = s.pid.map_or_else(|| "-".into(), |p| p.to_string());
        let wpid = s.worker_pid.map_or_else(|| "-".into(), |p| p.to_string());
        let rss = s.worker_rss_kb.map_or_else(|| "-".into(), |kb| format!("{}M", kb / 1024));
        let heap = format_heap(s);
        let cpu = d.cpu_percent.as_deref().unwrap_or("-");
        let active = s.active_requests.map_or_else(|| "-".into(), |n| n.to_string());
        let reqs = s.requests.map_or_else(|| "-".into(), |n| n.to_string());
        let clients = s.clients.map_or_else(|| "-".into(), |n| n.to_string());
        let up = s.uptime_seconds.map_or_else(|| "-".into(), format_duration);
        let idle = s.idle_seconds.map_or_else(|| "-".into(), format_duration);
        let ws = s.workspaces.as_deref().filter(|w| !w.is_empty()).map_or_else(|| "-".into(), |w| w.join(", "));
        out.push_str(&format!(
            "{:<16}  {:<12}  {:>7}  {:>7}  {:>7}  {:>9}  {:>5}  {:>6}  {:>6}  {:>7}  {:>7}  {:>7}  {ws}\n",
            s.key, s.state, pid, wpid, rss, heap, cpu, active, reqs, clients, up, idle
        ));
    }
    out
}

/// Runs `scpm daemon top`: one snapshot when `--once` or non-TTY, else a live terminal view.
pub fn run(interval_secs: f64, once: bool) -> io::Result<()> {
    let interactive = !once && cfg!(unix) && io::stdin().is_terminal() && io::stdout().is_terminal();
    if !interactive {
        let snap = collect_snapshot();
        let mut out = io::stdout().lock();
        out.write_all(render_table(&snap).as_bytes())?;
        return out.flush();
    }
    #[cfg(unix)]
    {
        run_live(Duration::from_secs_f64(interval_secs))
    }
    #[cfg(not(unix))]
    {
        let _ = interval_secs;
        Ok(())
    }
}

#[cfg(unix)]
struct RawModeGuard {
    fd: i32,
    original: libc::termios,
}

#[cfg(unix)]
impl RawModeGuard {
    fn enter() -> Option<Self> {
        use std::os::fd::AsRawFd;
        let fd = io::stdin().as_raw_fd();
        // SAFETY: zeroed termios is initialized immediately by tcgetattr for a TTY fd.
        unsafe {
            let mut orig: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut orig) != 0 {
                return None;
            }
            let mut raw = orig;
            // Clear IXON so Ctrl-S cannot freeze terminal writes, and clear ISIG alongside
            // ICANON | ECHO so Ctrl-C delivers 0x03 rather than SIGINT and Drop restores termios.
            raw.c_iflag &= !libc::IXON;
            raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG);
            raw.c_cc[libc::VMIN] = 0;
            raw.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(fd, libc::TCSANOW, &raw) != 0 {
                return None;
            }
            Some(RawModeGuard { fd, original: orig })
        }
    }
}

#[cfg(unix)]
impl Drop for RawModeGuard {
    fn drop(&mut self) {
        // SAFETY: `self.original` was populated by tcgetattr on `self.fd`.
        unsafe {
            let _ = libc::tcsetattr(self.fd, libc::TCSANOW, &self.original);
        }
    }
}

#[cfg(unix)]
fn run_live(interval: Duration) -> io::Result<()> {
    use std::io::Read;
    use std::os::fd::AsRawFd;

    let _raw = RawModeGuard::enter();
    let stdin = io::stdin();
    let fd = stdin.as_raw_fd();
    let timeout_ms = interval.as_millis().clamp(50, i32::MAX as u128) as i32;
    loop {
        let snap = collect_snapshot();
        {
            let mut out = io::stdout().lock();
            out.write_all(b"\x1b[2J\x1b[H")?;
            out.write_all(render_table(&snap).as_bytes())?;
            writeln!(out, "\nPress q or Ctrl-C to quit")?;
            out.flush()?;
        }
        let mut pfd = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: `pfd` points to one valid pollfd struct.
        let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if ready > 0 && (pfd.revents & libc::POLLIN) != 0 {
            let mut buf = [0u8; 16];
            match io::stdin().read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if buf[..n].iter().any(|&b| matches!(b, b'q' | b'Q' | 0x1b | 0x03)) {
                        break;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_empty_and_populated_snapshots() {
        let empty = TopSnapshot { timestamp_epoch_secs: 1, daemons: Vec::new() };
        assert_eq!(render_table(&empty), "no running scpm daemons\n");

        let snap = TopSnapshot {
            timestamp_epoch_secs: 10,
            daemons: vec![DaemonSnapshot {
                status: DaemonStatus {
                    key: "0123456789abcdef".into(),
                    state: "running".into(),
                    pid: Some(1234),
                    worker_pid: Some(5678),
                    worker_rss_kb: Some(256 * 1024),
                    heap: Some("4g".into()),
                    heap_used_bytes: Some(310 * 1024 * 1024),
                    heap_committed_bytes: Some(512 * 1024 * 1024),
                    heap_max_bytes: Some(4 * 1024 * 1024 * 1024),
                    active_requests: Some(1),
                    requests: Some(42),
                    clients: Some(2),
                    uptime_seconds: Some(125),
                    idle_seconds: Some(5),
                    workspaces: Some(vec!["/ws/one".into()]),
                    ..Default::default()
                },
                cpu_percent: Some("1.5".into()),
            }],
        };
        let rendered = render_table(&snap);
        assert!(rendered.contains("0123456789abcdef"), "{rendered}");
        assert!(rendered.contains("running"), "{rendered}");
        assert!(rendered.contains("256M"), "{rendered}");
        assert!(rendered.contains("310M/4g"), "{rendered}");
        assert!(rendered.contains("2m5s"), "{rendered}");
        assert!(rendered.contains("/ws/one"), "{rendered}");
    }

    #[test]
    fn heap_formatting_and_fallbacks() {
        let with_live = DaemonStatus {
            heap: Some("4g".into()),
            heap_used_bytes: Some(1536 * 1024 * 1024),
            heap_max_bytes: Some(4 * 1024 * 1024 * 1024),
            ..Default::default()
        };
        assert_eq!(format_heap(&with_live), "1.5g/4g");

        let fallback_heap = DaemonStatus { heap: Some("4g".into()), ..Default::default() };
        assert_eq!(format_heap(&fallback_heap), "4g");

        let unbounded_max = DaemonStatus {
            heap: Some("2g".into()),
            heap_used_bytes: Some(64 * 1024 * 1024),
            heap_max_bytes: Some(i64::MAX as u64),
            ..Default::default()
        };
        assert_eq!(format_heap(&unbounded_max), "64M/2g");

        let empty = DaemonStatus::default();
        assert_eq!(format_heap(&empty), "-");
    }
}
