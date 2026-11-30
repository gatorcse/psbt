use std::io::{self, BufRead};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::ide::file_uri;
use crate::lock;
use crate::report::{Diagnostic, Severity};

use super::{INTERNAL_ERROR, Server};

pub(super) fn internal(e: impl std::fmt::Display) -> (i64, String) {
    (INTERNAL_ERROR, e.to_string())
}

pub(super) fn dir_uri(path: &Path) -> String {
    let mut uri = file_uri(path);
    if !uri.ends_with('/') {
        uri.push('/');
    }
    uri
}

/// A classpath entry: jars as files, anything else (classes directories) as a directory.
pub(super) fn classpath_uri(path: &Path) -> String {
    if path.extension().is_some_and(|e| e == "jar") { file_uri(path) } else { dir_uri(path) }
}

/// The path of a `file:` URI (`file:///a%20b`, `file:/a`); `None` for other schemes.
pub(super) fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://").or_else(|| uri.strip_prefix("file:"))?;
    let rest = rest.strip_prefix("localhost").unwrap_or(rest);
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(b) =
                bytes.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok())
        {
            out.push(b);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let text = String::from_utf8_lossy(&out).into_owned();
    Some(PathBuf::from(if cfg!(windows) { strip_drive_slash(&text) } else { &text }))
}

/// `/C:/x` → `C:/x`: on Windows, `file:///C:/x` names a drive path (on Unix `/C:/x` is a
/// path of its own).
pub(super) fn strip_drive_slash(path: &str) -> &str {
    let b = path.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' { &path[1..] } else { path }
}

/// A path given as a `file:` URI or as a plain path.
pub(super) fn uri_or_path(s: &str) -> PathBuf {
    uri_to_path(s).unwrap_or_else(|| PathBuf::from(s))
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

pub(super) fn error_reply(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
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
