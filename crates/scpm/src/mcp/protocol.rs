use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use scpm_build::testing::CancelToken;
use scpm_fs::lock;
use scpm_jvm::rpc::error_reply;
use scpm_model::workspace;

use super::schema::{tools, validate};
use super::{
    ActiveCall, INTERNAL_ERROR, INVALID_PARAMS, INVALID_REQUEST, METHOD_NOT_FOUND, PARSE_ERROR, RESOURCE_NOT_FOUND,
    SUPPORTED_PROTOCOLS, Server, ToolError,
};

/// Serialises one JSON-RPC message and writes it as a single line so unbuffered protocol
/// channels (a raw `File` from [`scpm_fs::protocol_stdout`]) don't issue a syscall per JSON token.
pub(super) fn send_message(out: &Mutex<Box<dyn Write + Send>>, msg: &Value) {
    let mut line = msg.to_string();
    line.push('\n');
    let mut out = lock(out);
    let _ = out.write_all(line.as_bytes());
    let _ = out.flush();
}

fn is_tool_call(msg: &Value) -> bool {
    msg.get("id").is_some() && msg["method"] == "tools/call"
}

fn tool_result(id: Value, result: Result<Value, ToolError>) -> Value {
    let result = match result {
        Ok(value) => json!({
            "content": [{"type": "text", "text": value.to_string()}],
            "structuredContent": value,
            "isError": false,
        }),
        Err(ToolError { error, partial, .. }) => {
            // A partial build summary already contains the typed run error.
            let structured = partial.unwrap_or_else(|| json!({"error": error}));
            json!({
                "content": [{"type": "text", "text": structured.to_string()}],
                "structuredContent": structured,
                "isError": true,
            })
        }
    };
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

impl Server {
    pub(super) fn send(&self, msg: &Value) {
        send_message(&self.out, msg);
    }

    /// Serves messages, one per line, until stdin closes.
    pub fn serve(self) -> io::Result<()> {
        let server = Arc::new(self);
        let stdin = io::stdin();
        let mut reader = stdin.lock();
        let mut buf = Vec::new();
        std::thread::scope(|scope| -> io::Result<()> {
            loop {
                buf.clear();
                if reader.read_until(b'\n', &mut buf)? == 0 {
                    break;
                }
                let line = match std::str::from_utf8(&buf) {
                    Ok(l) if l.trim().is_empty() => continue,
                    Ok(l) => l,
                    Err(_) => {
                        server.send(&error_reply(Value::Null, PARSE_ERROR, "invalid UTF-8"));
                        continue;
                    }
                };
                let msg = match serde_json::from_str::<Value>(line) {
                    Ok(m) => m,
                    Err(e) => {
                        server.send(&error_reply(Value::Null, PARSE_ERROR, &format!("parse error: {e}")));
                        continue;
                    }
                };
                let server = server.clone();
                if is_tool_call(&msg) {
                    scope.spawn(move || {
                        if let Some(reply) = server.handle(&msg) {
                            server.send(&reply);
                        }
                    });
                } else if let Some(reply) = server.handle(&msg) {
                    server.send(&reply);
                }
            }
            // stdin closed: the client is gone; stop in-flight work instead of finishing it, and
            // skip the build calls queued behind it.
            server.closing.store(true, Ordering::SeqCst);
            server.cancel_current();
            Ok(())
        })?;
        server.slot.shutdown();
        Ok(())
    }

    /// Handles one message; returns the reply, if any.
    pub fn handle(&self, msg: &Value) -> Option<Value> {
        let Some(obj) = msg.as_object() else {
            return Some(error_reply(Value::Null, INVALID_REQUEST, "expected a JSON-RPC object"));
        };
        // Responses to our (nonexistent) requests are never answered.
        if obj.contains_key("result") || obj.contains_key("error") {
            return None;
        }
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return Some(error_reply(
                obj.get("id").cloned().unwrap_or(Value::Null),
                INVALID_REQUEST,
                "missing `method`",
            ));
        };
        let params = obj.get("params").cloned().unwrap_or(Value::Null);
        let Some(id) = obj.get("id").cloned() else {
            if method == "notifications/cancelled" {
                self.cancel(&params["requestId"]);
            }
            return None;
        };
        let result = match method {
            "initialize" => Ok(self.initialize(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tools() })),
            "tools/call" => return self.call(id, &params),
            "resources/list" => Ok(json!({ "resources": [
                {"uri": "scpm://workspace", "name": "workspace", "description": "Modules and variants", "mimeType": "application/json"},
                {"uri": "scpm://run/latest", "name": "latest run", "description": "Event log of the last run (NDJSON)", "mimeType": "application/x-ndjson"},
            ]})),
            "resources/read" => self.read_resource(&params),
            _ => Err((METHOD_NOT_FOUND, format!("method not found: {method}"))),
        };
        Some(match result {
            Ok(r) => json!({"jsonrpc": "2.0", "id": id, "result": r}),
            Err((code, m)) => error_reply(id, code, &m),
        })
    }

    fn initialize(&self, params: &Value) -> Value {
        let requested = params["protocolVersion"].as_str().unwrap_or_default();
        let version = SUPPORTED_PROTOCOLS.iter().find(|v| **v == requested).copied().unwrap_or(SUPPORTED_PROTOCOLS[0]);
        json!({
            "protocolVersion": version,
            "capabilities": {"tools": {"listChanged": false}, "resources": {"listChanged": false}},
            "serverInfo": {"name": "scpm", "version": env!("CARGO_PKG_VERSION")},
            "instructions": "scpm builds Scala workspaces. Use `compile` and `test` after edits; results are compact and \
                             list only problems. Targets accept module names, variant ids (core@jvm-3) and pnpm-style \
                             selectors (core..., ...core, [origin/main]). `diagnostics` returns the current diagnostics \
                             of every module without rebuilding.",
        })
    }

    /// Cancels the build call and any active read-only calls in progress.
    pub(super) fn cancel_current(&self) {
        // Bind first: a guard held in an `if let` scrutinee would live through `cancel`, which
        // locks `current` again (a self-deadlock).
        let running = lock(&self.current).as_ref().map(|c| c.id.clone());
        if let Some(id) = running {
            self.cancel(&id);
        }
        for flag in lock(&self.active_reads).values() {
            flag.store(true, Ordering::SeqCst);
        }
    }

    fn cancel(&self, request_id: &Value) {
        let current = lock(&self.current);
        match current.as_ref() {
            Some(c) if c.id == *request_id => {
                c.flag.store(true, Ordering::SeqCst);
                self.slot.cancel("was stopped (request cancelled)");
                c.tests.cancel("was stopped (request cancelled)");
            }
            // Active read-only call or a build waiting for the lock.
            _ => {
                drop(current);
                let key = request_id.to_string();
                if let Some(flag) = lock(&self.active_reads).get(&key) {
                    flag.store(true, Ordering::SeqCst);
                } else {
                    lock(&self.cancelled_ids).insert(key);
                }
            }
        }
    }

    fn call(&self, id: Value, params: &Value) -> Option<Value> {
        let name = params["name"].as_str().unwrap_or_default();
        let Some(tool) = tools().as_array().and_then(|t| t.iter().find(|t| t["name"] == name).cloned()) else {
            return Some(error_reply(id, INVALID_PARAMS, &format!("unknown tool `{name}`")));
        };
        let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
        if let Err(message) = validate(&tool["inputSchema"], &args) {
            return Some(tool_result(id, Err(ToolError::usage(message))));
        }
        let progress = params.pointer("/_meta/progressToken").cloned();
        let builds = !tool["annotations"]["readOnlyHint"].as_bool().unwrap_or(false);
        let cancelled = Arc::new(AtomicBool::new(false));
        let test_cancel = Arc::new(CancelToken::new());
        let _guard = builds.then(|| {
            let guard = lock(&self.build_lock);
            // Reset before publishing `current`: a cancel landing in between must not be undone.
            self.slot.reset_cancel();
            *lock(&self.current) =
                Some(ActiveCall { id: id.clone(), flag: cancelled.clone(), tests: test_cancel.clone() });
            guard
        });
        let read_key = (!builds).then(|| {
            let key = id.to_string();
            lock(&self.active_reads).insert(key.clone(), cancelled.clone());
            key
        });
        // `closing` is checked after publishing `current` (or `active_reads`): either this sees it,
        // or the EOF handler's `cancel_current` sees this call.
        let closing = builds && self.closing.load(Ordering::SeqCst);
        if lock(&self.cancelled_ids).remove(&id.to_string()) || closing {
            if builds {
                *lock(&self.current) = None;
            } else if let Some(key) = read_key {
                lock(&self.active_reads).remove(&key);
            }
            return None;
        }
        // A panic in a tool must not leave the client waiting (or poison the build lock).
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.run_tool(name, &args, progress, &cancelled, &test_cancel)
        }))
        .unwrap_or_else(|_| Err(scpm_api::CommandError::new(format!("internal error in `{name}`")).into()));
        if builds {
            *lock(&self.current) = None;
        } else if let Some(key) = read_key {
            lock(&self.active_reads).remove(&key);
        }
        // A cancelled request gets no response. Only log incomplete rollbacks.
        if cancelled.load(Ordering::SeqCst) {
            if let Err(ToolError { incomplete_rollback: true, error, .. }) = result {
                eprintln!("cancelled `{name}`: {}", error.message);
            }
            return None;
        }
        Some(tool_result(id, result))
    }

    fn read_resource(&self, params: &Value) -> Result<Value, (i64, String)> {
        let uri = params["uri"].as_str().unwrap_or_default();
        let internal = |e: ToolError| (INTERNAL_ERROR, e.error.message);
        let (text, mime) = match uri {
            "scpm://workspace" => (self.ls(&json!({})).map_err(internal)?.to_string(), "application/json"),
            "scpm://run/latest" => {
                let ws = workspace::load(&self.start).map_err(|e| (INTERNAL_ERROR, e.to_string()))?;
                let log: &Path = &ws.root.join(".scpm/runs/latest.ndjson");
                (std::fs::read_to_string(log).unwrap_or_default(), "application/x-ndjson")
            }
            other => return Err((RESOURCE_NOT_FOUND, format!("unknown resource `{other}`"))),
        };
        Ok(json!({"contents": [{"uri": uri, "mimeType": mime, "text": text}]}))
    }
}
