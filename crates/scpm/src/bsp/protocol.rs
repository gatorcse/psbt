use std::io::{self, BufRead};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::lock;
use crate::report::{Diagnostic, Severity};

use super::{INTERNAL_ERROR, Server};

pub(super) fn internal(e: impl std::fmt::Display) -> (i64, String) {
    (INTERNAL_ERROR, e.to_string())
}

/// Percent-encodes a target id for a URI query (`core@jvm-3:test` stays readable).
pub(super) fn query_escape(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~:@".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `JAVA_VERSION` from a JDK's `release` file.
pub(super) fn java_version(home: &Path) -> Option<String> {
    let release = std::fs::read_to_string(home.join("release")).ok()?;
    let line = release.lines().find(|l| l.starts_with("JAVA_VERSION="))?;
    Some(line["JAVA_VERSION=".len()..].trim_matches('"').to_string())
}

pub(super) fn now_millis() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

pub(super) fn bsp_diagnostic(d: &Diagnostic) -> Value {
    let pos =
        |p: &crate::report::Position| json!({"line": p.line.saturating_sub(1), "character": p.col.saturating_sub(1)});
    let range = |r: Option<&crate::report::Range>| match r {
        Some(r) => json!({"start": pos(&r.start), "end": pos(&r.end)}),
        None => json!({"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}),
    };
    let severity = match d.severity {
        Severity::Error => 1,
        Severity::Warning => 2,
        Severity::Info => 3,
    };
    let mut out =
        json!({"range": range(d.range.as_ref()), "severity": severity, "source": "scpm", "message": d.message});
    if let Some(code) = &d.code {
        out["code"] = code.clone().into();
    }
    let actions: Vec<Value> = d
        .actions
        .iter()
        .filter_map(|a| {
            let edits = a["edits"].as_array()?;
            let same_file = edits.iter().all(|e| e["file"].is_null() || e["file"].as_str() == d.file.as_deref());
            if !same_file || edits.is_empty() {
                return None;
            }
            let changes: Vec<Value> = edits
                .iter()
                .map(|e| {
                    let r = serde_json::from_value::<crate::report::Range>(e["range"].clone()).ok();
                    json!({"range": range(r.as_ref()), "newText": e["newText"]})
                })
                .collect();
            Some(json!({"title": a["title"], "edit": {"changes": changes}}))
        })
        .collect();
    if !actions.is_empty() {
        out["dataKind"] = "scala".into();
        out["data"] = json!({"actions": actions});
    }
    out
}

/// Reads one `Content-Length`-framed message; `None` at the end of input.
pub(super) fn read_message(r: &mut impl BufRead) -> io::Result<Option<Vec<u8>>> {
    let mut length: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        if r.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let l = line.trim_end_matches(['\r', '\n']);
        if l.is_empty() {
            if length.is_some() {
                break;
            }
            continue;
        }
        if let Some((name, value)) = l.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            let n = value
                .trim()
                .parse()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, format!("bad header `{l}`")))?;
            length = Some(n);
        }
    }
    let mut body = vec![0; length.unwrap_or(0)];
    r.read_exact(&mut body)?;
    Ok(Some(body))
}

impl Server {
    pub(super) fn send(&self, msg: &Value) {
        let body = msg.to_string();
        let mut out = lock(&self.out);
        let _ = write!(out, "Content-Length: {}\r\n\r\n{body}", body.len());
        let _ = out.flush();
    }

    pub(super) fn notify(&self, method: &str, params: Value) {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    pub(super) fn log_message(&self, kind: u8, message: String, origin: Option<&Value>) {
        eprintln!("scpm bsp: {message}");
        let mut params = json!({"type": kind, "message": message});
        if let Some(o) = origin.filter(|o| !o.is_null()) {
            params["originId"] = o.clone();
        }
        self.notify("build/logMessage", params);
    }

    pub(super) fn task_id(&self) -> String {
        format!("scpm-{}", self.next_task.fetch_add(1, Ordering::Relaxed) + 1)
    }
}
