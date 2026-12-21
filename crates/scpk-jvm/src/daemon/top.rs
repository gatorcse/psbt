//! Live and snapshot monitoring for `scpk daemon top`.

use std::time::{SystemTime, UNIX_EPOCH};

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
        return "no running scpk daemons\n".to_string();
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_empty_and_populated_snapshots() {
        let empty = TopSnapshot { timestamp_epoch_secs: 1, daemons: Vec::new() };
        assert_eq!(render_table(&empty), "no running scpk daemons\n");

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
