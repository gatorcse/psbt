//! `scpm mcp`: a Model Context Protocol server over stdio (design §9.3).
//!
//! Every tool is the same code path as a CLI command, returning compact JSON. The server keeps
//! one compile worker warm across calls. Only protocol messages go to stdout: on Unix the real
//! stdout is moved to a private descriptor and descriptor 1 points at stderr, so stray output
//! (ours or a child's) cannot corrupt the JSON-RPC stream. Messages are read on the main thread:
//! `ping`, `initialize` and listings are answered at once, tool calls run on their own threads,
//! and build calls (anything that may compile, test or write the lock) run one at a time and can
//! be cancelled with `notifications/cancelled`.

use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use serde_json::Value;

use scpm_api::CommandError;
use scpm_build::testing::CancelToken;
use scpm_build::worker_slot::WorkerSlot;

mod protocol;
mod schema;
mod tools;

/// Newest first; an unknown requested version gets the newest.
pub(super) const SUPPORTED_PROTOCOLS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
pub(super) const DEFAULT_MAX_ITEMS: usize = 30;
/// Longest message text kept per diagnostic or test failure.
pub(super) const MAX_MESSAGE: usize = 1500;

/// JSON-RPC error codes.
pub(super) const PARSE_ERROR: i64 = -32700;
pub(super) const INVALID_REQUEST: i64 = -32600;
pub(super) const METHOD_NOT_FOUND: i64 = -32601;
pub(super) const INVALID_PARAMS: i64 = -32602;
pub(super) const INTERNAL_ERROR: i64 = -32603;
pub(super) const RESOURCE_NOT_FOUND: i64 = -32002;

pub(super) struct ActiveCall {
    pub(super) id: Value,
    pub(super) flag: Arc<AtomicBool>,
    pub(super) tests: Arc<CancelToken>,
}

pub struct Server {
    pub(super) start: PathBuf,
    pub(super) slot: Arc<WorkerSlot>,
    pub(super) out: Arc<Mutex<Box<dyn Write + Send>>>,
    /// Serializes calls that build or write the lock.
    pub(super) build_lock: Mutex<()>,
    /// The build call in progress: its request id, cancellation flag, and test cancellation token.
    pub(super) current: Mutex<Option<ActiveCall>>,
    /// Active read-only tool calls (e.g., `outdated`) tracked for cancellation.
    pub(super) active_reads: Mutex<HashMap<String, Arc<AtomicBool>>>,
    /// Requests cancelled while waiting for the build lock.
    pub(super) cancelled_ids: Mutex<HashSet<String>>,
    /// Set when stdin closes: build calls still waiting for the lock never start.
    pub(super) closing: AtomicBool,
}

/// A request's progress token and its cancellation flag.
pub(super) type Progress = Option<(Value, Arc<AtomicBool>)>;

/// A tool failure, reported as `isError` content (the model can correct it).
pub(super) struct ToolError {
    pub(super) error: CommandError,
    /// Partial results (e.g. the summary of a build that hit an error).
    pub(super) partial: Option<Value>,
    /// A cancelled request has no reply, so the server must surface rollback failures.
    pub(super) incomplete_rollback: bool,
}

impl ToolError {
    fn usage(message: impl Into<String>) -> Self {
        CommandError::usage(message).into()
    }
}

impl From<CommandError> for ToolError {
    fn from(error: CommandError) -> Self {
        Self { error, partial: None, incomplete_rollback: false }
    }
}

impl From<scpm_api::deps::DepsError> for ToolError {
    fn from(error: scpm_api::deps::DepsError) -> Self {
        let incomplete_rollback = matches!(error, scpm_api::deps::DepsError::Rollback { .. });
        Self { error: error.into(), partial: None, incomplete_rollback }
    }
}

impl From<scpm_model::diag::Diagnostics> for ToolError {
    fn from(e: scpm_model::diag::Diagnostics) -> Self {
        CommandError::from(e).into()
    }
}

impl From<scpm_model::filter::FilterError> for ToolError {
    fn from(e: scpm_model::filter::FilterError) -> Self {
        Self::usage(e.to_string())
    }
}

impl From<scpm_api::InstallError> for ToolError {
    fn from(e: scpm_api::InstallError) -> Self {
        CommandError::from(e).into()
    }
}

impl From<scpm_resolve::install::InstallError> for ToolError {
    fn from(e: scpm_resolve::install::InstallError) -> Self {
        scpm_api::InstallError::from(e).into()
    }
}

impl From<serde_json::Error> for ToolError {
    fn from(e: serde_json::Error) -> Self {
        CommandError::new(e.to_string()).into()
    }
}

impl From<io::Error> for ToolError {
    fn from(e: io::Error) -> Self {
        CommandError::new(e.to_string()).into()
    }
}

/// `scpm mcp`: serves stdin/stdout on a protected protocol channel.
///
/// On Unix, this redirects process file descriptor 1 to stderr for the lifetime of the process so
/// stray writes cannot corrupt the JSON-RPC stream; it is intended for one-shot CLI entry.
/// Embedders that reuse the process should construct [`Server::with_output`] directly.
pub fn serve(start: PathBuf, use_daemon: bool) -> io::Result<()> {
    Server::with_output(start, scpm_fs::protocol_stdout(), use_daemon).serve()
}

impl Server {
    #[cfg(test)]
    fn new(start: PathBuf) -> Server {
        Self::with_output(start, Box::new(io::stdout()), scpm_jvm::daemon::enabled())
    }

    pub fn with_output(start: PathBuf, out: Box<dyn Write + Send>, use_daemon: bool) -> Server {
        Server {
            start,
            slot: Arc::new(WorkerSlot::new(use_daemon)),
            out: Arc::new(Mutex::new(out)),
            build_lock: Mutex::new(()),
            current: Mutex::new(None),
            active_reads: Mutex::new(HashMap::new()),
            cancelled_ids: Mutex::new(HashSet::new()),
            closing: AtomicBool::new(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use serde_json::json;

    use scpm_fs::lock;

    use super::schema::{tools, validate};
    use super::tools::compact;
    use super::*;

    #[test]
    fn compact_counts_and_caps_ranked_diagnostics() {
        let doc = json!({
            "ok": false,
            "tasks": [{"task": "a", "status": "upToDate"}, {"task": "b", "status": "ok"}, {"task": "c", "status": "failed"}, {"task": "d", "status": "skipped"}],
            "diagnostics": [{"severity": "error", "message": "e", "actions": [{"title":"fix"}]}, {"severity": "warning", "message": "w"}, {"severity": "warning", "message": "w2"}],
        });
        let c = compact(doc, 2);
        assert_eq!(
            c["tasks"],
            json!({"total": 4, "ok": 1, "upToDate": 1, "skipped": 1, "problems": [{"task": "c", "status": "failed"}]})
        );
        assert_eq!(c["diagnostics"][0]["severity"], "error", "errors first");
        assert!(c["diagnostics"][0].get("actions").is_none());
        assert_eq!(c["diagnostics"].as_array().unwrap().len(), 2);
        assert_eq!(c["moreDiagnostics"], 1);
    }

    #[test]
    fn cancelling_on_stdin_eof_does_not_deadlock() {
        let server = Arc::new(Server::new(PathBuf::from(".")));
        let flag = Arc::new(AtomicBool::new(false));
        let test_cancel = Arc::new(CancelToken::new());
        *lock(&server.current) = Some(ActiveCall { id: json!(7), flag: flag.clone(), tests: test_cancel.clone() });
        let (tx, rx) = std::sync::mpsc::channel();
        let s = server.clone();
        std::thread::spawn(move || {
            s.cancel_current();
            let _ = tx.send(());
        });
        let finished = rx.recv_timeout(std::time::Duration::from_secs(5)).is_ok();
        assert!(finished, "cancel_current deadlocked");
        assert!(flag.load(Ordering::SeqCst));
        assert!(test_cancel.is_cancelled());
    }

    #[test]
    fn queued_build_calls_do_not_start_after_stdin_closes() {
        let server = Server::new(PathBuf::from("/nonexistent-scpm-workspace"));
        server.closing.store(true, Ordering::SeqCst);
        let call = json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "compile"}});
        assert!(server.handle(&call).is_none(), "a queued build ran after stdin closed");
        assert!(lock(&server.current).is_none());
    }

    #[test]
    fn a_cancelled_read_only_call_keeps_the_running_build_current() {
        let server = Server::new(PathBuf::from("/nonexistent-scpm-workspace"));
        *lock(&server.current) = Some(ActiveCall {
            id: json!(7),
            flag: Arc::new(AtomicBool::new(false)),
            tests: Arc::new(CancelToken::new()),
        });
        lock(&server.cancelled_ids).insert(json!(9).to_string());
        let call = json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {"name": "diagnostics"}});
        assert!(server.handle(&call).is_none(), "a cancelled call was answered");
        assert_eq!(lock(&server.current).as_ref().map(|c| c.id.clone()), Some(json!(7)));
    }

    #[test]
    fn validates_arguments() {
        let tools = tools();
        let compile = &tools.as_array().unwrap()[0]["inputSchema"];
        assert!(validate(compile, &json!({"targets": ["app"]})).is_ok());
        assert_eq!(validate(compile, &json!({"targets": "app"})).unwrap_err(), "`targets` must be an array of strings");
        assert!(validate(compile, &json!({"module": "app"})).unwrap_err().starts_with("unknown argument `module`"));
        assert!(validate(compile, &json!("app")).is_err());
        let classpath = &tools.as_array().unwrap()[8]["inputSchema"];
        assert_eq!(validate(classpath, &json!({})).unwrap_err(), "`target` is required");
        assert!(validate(classpath, &json!({"target": "a", "kind": "bogus"})).is_err());
    }

    #[test]
    fn protocol_basics() {
        let server = Server::new(PathBuf::from("."));
        let init = server
            .handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2099-01-01"}}))
            .unwrap();
        assert_eq!(init["result"]["protocolVersion"], SUPPORTED_PROTOCOLS[0], "unknown versions get the newest");
        assert!(server.handle(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).is_none());
        assert!(
            server.handle(&json!({"jsonrpc": "2.0", "id": 9, "result": {}})).is_none(),
            "responses are not answered"
        );
        let list = server.handle(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).unwrap();
        assert!(list["result"]["tools"].as_array().unwrap().iter().any(|t| t["name"] == "compile"));
        assert_eq!(
            server.handle(&json!({"jsonrpc": "2.0", "id": 3, "method": "nope"})).unwrap()["error"]["code"],
            METHOD_NOT_FOUND
        );
        assert_eq!(server.handle(&json!({"jsonrpc": "2.0", "id": 4})).unwrap()["error"]["code"], INVALID_REQUEST);
        assert_eq!(server.handle(&json!([1])).unwrap()["error"]["code"], INVALID_REQUEST);
        let unknown = server
            .handle(&json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "nope"}}))
            .unwrap();
        assert_eq!(unknown["error"]["code"], INVALID_PARAMS);
        let bad = server
            .handle(&json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "ls", "arguments": {"targets": "x"}}}))
            .unwrap();
        assert_eq!(bad["result"]["isError"], true);
        assert!(bad["result"]["structuredContent"].is_object());
        let missing = server
            .handle(&json!({"jsonrpc": "2.0", "id": 7, "method": "resources/read", "params": {"uri": "scpm://nope"}}))
            .unwrap();
        assert_eq!(missing["error"]["code"], RESOURCE_NOT_FOUND);
    }

    #[test]
    fn send_writes_to_custom_protocol_channel() {
        #[derive(Clone, Default)]
        struct Sink {
            buf: Arc<Mutex<Vec<u8>>>,
            writes: Arc<AtomicU64>,
        }
        impl Write for Sink {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.writes.fetch_add(1, Ordering::Relaxed);
                lock(&self.buf).extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let sink = Sink::default();
        let server = Server::with_output(PathBuf::from("."), Box::new(sink.clone()), false);
        server.send(&json!({"jsonrpc": "2.0", "id": 1, "result": {"items": ["a", "b", "c"]}}));
        let line = String::from_utf8(lock(&sink.buf).clone()).unwrap();
        assert_eq!(line, "{\"id\":1,\"jsonrpc\":\"2.0\",\"result\":{\"items\":[\"a\",\"b\",\"c\"]}}\n");
        assert_eq!(sink.writes.load(Ordering::Relaxed), 1);
    }
}
