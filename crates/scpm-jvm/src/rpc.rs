//! Typed JSON-line RPC contracts between scpm and its JVM helpers and compile daemon.
//!
//! Each submodule mirrors one protocol boundary (`compile-worker`, `daemon`,
//! `test-runner`) so wire field names, optionality, and tagged event enums are checked at compile
//! time and exercised by golden JSON round-trip contract tests.

pub use scpm_fs::json_rpc_error as error_reply;

pub mod envelope {
    use serde::{Deserialize, Serialize};
    use serde_json::Value;

    /// An outbound JSON-line RPC request.
    #[derive(Debug, Clone, PartialEq, Serialize)]
    pub struct Request<'a, P> {
        pub id: u64,
        pub method: &'a str,
        pub params: &'a P,
    }

    /// An RPC error object (`code`, human-readable `message`, and optional structured `data`).
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ErrorBody {
        pub code: String,
        pub message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub data: Option<Value>,
    }

    /// A successful JSON-line RPC response.
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ResultResponse<R> {
        pub id: u64,
        pub result: R,
    }

    /// An error JSON-line RPC response (`id` is null only when the request could not be parsed).
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct ErrorResponse {
        #[serde(default)]
        pub id: Option<u64>,
        pub error: ErrorBody,
    }

    /// An asynchronous JSON-line notification (`{"method": "event", "params": ...}`).
    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct Notification<E> {
        pub method: String,
        pub params: E,
    }

    /// Empty object params/result (`{}`).
    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Empty {}
}

/// Wire contract matching `worker/compile-worker/.../Protocol.scala`.
pub mod compile {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct InitializeParams {
        pub protocol_version: u64,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct InitializeResult {
        pub protocol_version: u64,
        pub worker_version: String,
        pub java_version: String,
        pub pid: u64,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct UpstreamAnalysis {
        pub classes_dir: PathBuf,
        pub analysis_file: PathBuf,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct CompileParams {
        pub target: String,
        pub scala_version: String,
        pub scala_compiler_classpath: Vec<PathBuf>,
        pub scala_library_classpath: Vec<PathBuf>,
        pub compiler_bridge: PathBuf,
        pub sources: Vec<PathBuf>,
        #[serde(default)]
        pub classpath: Vec<PathBuf>,
        pub classes_dir: PathBuf,
        pub analysis_file: PathBuf,
        #[serde(default)]
        pub scalac_options: Vec<String>,
        #[serde(default)]
        pub javac_options: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub java_home: Option<PathBuf>,
        #[serde(default)]
        pub root_paths: BTreeMap<String, PathBuf>,
        #[serde(default)]
        pub upstream_analyses: Vec<UpstreamAnalysis>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub enum CompileStatus {
        Ok,
        Failed,
        Cancelled,
        Crashed,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct CompileResult {
        pub status: CompileStatus,
        pub duration_ms: u64,
        pub compiled_sources: u64,
        pub noop: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub message: Option<String>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct CancelParams {
        pub request_id: u64,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct StatsResult {
        pub heap_used_bytes: u64,
        pub heap_committed_bytes: u64,
        pub heap_max_bytes: u64,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct Pos {
        pub line: u64,
        pub col: u64,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct Range {
        pub start: Pos,
        pub end: Pos,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct TextEdit {
        #[serde(default)]
        pub file: Option<String>,
        #[serde(default)]
        pub range: Option<Range>,
        pub new_text: String,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct Action {
        pub title: String,
        #[serde(default)]
        pub edits: Vec<TextEdit>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "t")]
    pub enum CompileEvent {
        #[serde(rename = "compile.progress", rename_all = "camelCase")]
        Progress { request_id: u64, target: String, phase: String, units_done: u64, units_total: u64 },
        #[serde(rename = "diagnostic", rename_all = "camelCase")]
        Diagnostic {
            request_id: u64,
            target: String,
            severity: String,
            #[serde(default)]
            file: Option<String>,
            #[serde(default)]
            range: Option<Range>,
            #[serde(default)]
            code: Option<String>,
            message: String,
            #[serde(default)]
            rendered: Option<String>,
            #[serde(default)]
            actions: Vec<Action>,
        },
        #[serde(rename = "log", rename_all = "camelCase")]
        Log { request_id: u64, target: String, level: String, message: String },
    }
}

/// Wire contract matching the compile daemon ([`crate::daemon`]).
pub mod daemon {
    use std::path::PathBuf;

    use serde::{Deserialize, Serialize};
    use serde_json::Value;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct StopParams {
        pub force: bool,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct StopResult {
        pub active_requests: u64,
    }

    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct PruneWorkspacesResult {
        #[serde(default)]
        pub removed: Vec<String>,
    }

    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct DaemonStatus {
        pub key: String,
        pub state: String,
        #[serde(default)]
        pub pid: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub scpm_version: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub uptime_seconds: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub idle_seconds: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub active_requests: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub requests: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub clients: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub clients_total: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub workspaces: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub heap: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub heap_used_bytes: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub heap_committed_bytes: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub heap_max_bytes: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub jvm_options: Option<Vec<String>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub worker_pid: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub worker_rss_kb: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub socket: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub log: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub worker: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub error: Option<String>,
    }
}

/// Wire contract matching `worker/test-runner/src/main/java/scpm/testrunner/*.java`.
pub mod test_runner {
    use std::path::PathBuf;

    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct RunParams {
        pub target: String,
        pub test_classes_dirs: Vec<PathBuf>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub frameworks: Vec<String>,
        #[serde(default)]
        pub filters: Vec<String>,
        #[serde(default)]
        pub test_names: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub framework_args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub parallelism: Option<u32>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct DiscoverParams {
        pub target: String,
        pub test_classes_dirs: Vec<PathBuf>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub enum RunStatus {
        Ok,
        Failed,
        Crashed,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct RunResult {
        pub status: RunStatus,
        #[serde(default)]
        pub passed: u64,
        #[serde(default)]
        pub failed: u64,
        #[serde(default)]
        pub skipped: u64,
        #[serde(default)]
        pub duration_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub message: Option<String>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct DiscoveredSuite {
        pub framework: String,
        #[serde(default)]
        pub classes: Vec<String>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct DiscoverResult {
        pub status: String,
        #[serde(default)]
        pub suites: Vec<DiscoveredSuite>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub message: Option<String>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase")]
    pub struct TestFailureEvent {
        #[serde(default)]
        pub message: Option<String>,
        #[serde(default)]
        pub file: Option<String>,
        /// Java `StackTraceElement.getLineNumber()` emits `-1` (or `-2`) when line info is unavailable.
        #[serde(default)]
        pub line: Option<i64>,
        #[serde(default)]
        pub stack_trace: Option<String>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "t")]
    pub enum TestEvent {
        #[serde(rename = "test.case", rename_all = "camelCase")]
        TestCase {
            suite: String,
            name: String,
            status: String,
            #[serde(default)]
            duration_ms: Option<u64>,
            #[serde(default)]
            failure: Option<TestFailureEvent>,
        },
        #[serde(rename = "log", rename_all = "camelCase")]
        Log { level: String, message: String },
        #[serde(rename = "test.suite.start", rename_all = "camelCase")]
        SuiteStart { suite: String },
        #[serde(rename = "test.suite.end", rename_all = "camelCase")]
        SuiteEnd {
            suite: String,
            #[serde(default)]
            duration_ms: Option<u64>,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use serde_json::{Value, json};

    use super::*;

    // The same JSON lines are test resources for ProtocolSuite and RunParamsTest.
    macro_rules! fixture {
        ($name:literal) => {
            serde_json::from_str::<Value>(include_str!(concat!("../../../worker/protocol-fixtures/", $name, ".json")))
                .unwrap()
        };
    }

    #[test]
    fn shared_compile_worker_messages() {
        let init = compile::InitializeParams { protocol_version: crate::worker::PROTOCOL_VERSION };
        let request = envelope::Request { id: 1, method: "initialize", params: &init };
        assert_eq!(serde_json::to_value(&request).unwrap(), fixture!("initialize"));
        let response: envelope::ResultResponse<compile::InitializeResult> =
            serde_json::from_value(fixture!("initialized")).unwrap();
        assert_eq!(response.id, request.id);
        assert_eq!(response.result.protocol_version, init.protocol_version);
        assert_eq!(response.result.pid, 12345);

        let params = compile::CompileParams {
            target: "core@jvm-3".into(),
            scala_version: "3.9.0".into(),
            scala_compiler_classpath: vec!["c.jar".into()],
            scala_library_classpath: vec!["l.jar".into()],
            compiler_bridge: "b.jar".into(),
            sources: vec!["/a.scala".into()],
            classpath: vec![],
            classes_dir: "/out".into(),
            analysis_file: "/out.zip".into(),
            scalac_options: vec!["-Werror".into()],
            javac_options: vec![],
            java_home: None,
            root_paths: BTreeMap::new(),
            upstream_analyses: vec![],
        };
        let request = envelope::Request { id: 2, method: "compile", params: &params };
        assert_eq!(serde_json::to_value(&request).unwrap(), fixture!("compile"));
        let event: envelope::Notification<compile::CompileEvent> =
            serde_json::from_value(fixture!("diagnostic")).unwrap();
        assert_eq!(event.method, "event");
        let compile::CompileEvent::Diagnostic { request_id, target, message, actions, .. } = event.params else {
            panic!("expected a diagnostic");
        };
        assert_eq!(request_id, request.id);
        assert_eq!(target, params.target);
        assert_eq!(message, "boom");
        assert!(actions.is_empty());
    }

    #[test]
    fn shared_runner_messages() {
        let params = test_runner::RunParams {
            target: "core@jvm-3".into(),
            test_classes_dirs: vec!["/tests".into()],
            frameworks: vec![],
            filters: vec!["*Suite".into()],
            test_names: vec!["adds numbers".into()],
            framework_args: vec!["-o".into(), "*fast*".into()],
            parallelism: Some(i32::MAX as u32),
        };
        let run = envelope::Request { id: 3, method: "run", params: &params };
        assert_eq!(serde_json::to_value(run).unwrap(), fixture!("run"));

        let params = test_runner::DiscoverParams { target: params.target, test_classes_dirs: vec![] };
        let discover = envelope::Request { id: 4, method: "discover", params: &params };
        assert_eq!(serde_json::to_value(&discover).unwrap(), fixture!("discover"));
        let response: envelope::ResultResponse<test_runner::DiscoverResult> =
            serde_json::from_value(fixture!("discovered")).unwrap();
        assert_eq!(response.id, discover.id);
        assert_eq!(response.result.status, "ok");
        assert!(response.result.suites.is_empty());

        // Deliberately malformed at the wire boundary. Normal callers reject zero before launch.
        let bad = fixture!("invalid");
        let params: test_runner::RunParams = serde_json::from_value(bad["params"].clone()).unwrap();
        assert_eq!(params.parallelism, Some(0));
        let reply: envelope::ErrorResponse = serde_json::from_value(fixture!("error")).unwrap();
        assert_eq!(reply.id, bad["id"].as_u64());
        assert_eq!(reply.error.code, "bad_request");
        assert!(reply.error.message.contains("parallelism"));
    }

    #[test]
    fn compile_params_and_result_golden_contract() {
        let params = compile::CompileParams {
            target: "app:jvm#compile".into(),
            scala_version: "3.3.4".into(),
            scala_compiler_classpath: vec![PathBuf::from("/jars/scala3-compiler.jar")],
            scala_library_classpath: vec![PathBuf::from("/jars/scala3-library.jar")],
            compiler_bridge: PathBuf::from("/jars/scala3-sbt-bridge.jar"),
            sources: vec![PathBuf::from("/ws/src/Main.scala")],
            classpath: vec![PathBuf::from("/ws/.scpm/out/lib/classes")],
            classes_dir: PathBuf::from("/ws/.scpm/out/app/classes"),
            analysis_file: PathBuf::from("/ws/.scpm/out/app/analysis.zip"),
            scalac_options: vec!["-deprecation".into()],
            javac_options: vec![],
            java_home: None,
            root_paths: BTreeMap::from([
                ("CACHE".into(), PathBuf::from("/cache")),
                ("WS".into(), PathBuf::from("/ws")),
            ]),
            upstream_analyses: vec![compile::UpstreamAnalysis {
                classes_dir: PathBuf::from("/ws/.scpm/out/lib/classes"),
                analysis_file: PathBuf::from("/ws/.scpm/out/lib/analysis.zip"),
            }],
        };
        let wire: Value = serde_json::to_value(&params).unwrap();
        assert_eq!(
            wire,
            json!({
                "target": "app:jvm#compile",
                "scalaVersion": "3.3.4",
                "scalaCompilerClasspath": ["/jars/scala3-compiler.jar"],
                "scalaLibraryClasspath": ["/jars/scala3-library.jar"],
                "compilerBridge": "/jars/scala3-sbt-bridge.jar",
                "sources": ["/ws/src/Main.scala"],
                "classpath": ["/ws/.scpm/out/lib/classes"],
                "classesDir": "/ws/.scpm/out/app/classes",
                "analysisFile": "/ws/.scpm/out/app/analysis.zip",
                "scalacOptions": ["-deprecation"],
                "javacOptions": [],
                "rootPaths": {"CACHE": "/cache", "WS": "/ws"},
                "upstreamAnalyses": [{
                    "classesDir": "/ws/.scpm/out/lib/classes",
                    "analysisFile": "/ws/.scpm/out/lib/analysis.zip",
                }],
            })
        );
        let decoded: compile::CompileParams = serde_json::from_value(wire).unwrap();
        assert_eq!(decoded, params);

        for (raw, expected) in [
            (
                r#"{"status":"ok","durationMs":42,"compiledSources":3,"noop":false}"#,
                compile::CompileResult {
                    status: compile::CompileStatus::Ok,
                    duration_ms: 42,
                    compiled_sources: 3,
                    noop: false,
                    message: None,
                },
            ),
            (
                r#"{"status":"failed","durationMs":10,"compiledSources":1,"noop":false,"message":null}"#,
                compile::CompileResult {
                    status: compile::CompileStatus::Failed,
                    duration_ms: 10,
                    compiled_sources: 1,
                    noop: false,
                    message: None,
                },
            ),
            (
                r#"{"status":"cancelled","durationMs":5,"compiledSources":0,"noop":false}"#,
                compile::CompileResult {
                    status: compile::CompileStatus::Cancelled,
                    duration_ms: 5,
                    compiled_sources: 0,
                    noop: false,
                    message: None,
                },
            ),
            (
                r#"{"status":"crashed","durationMs":1,"compiledSources":0,"noop":true,"message":"oom"}"#,
                compile::CompileResult {
                    status: compile::CompileStatus::Crashed,
                    duration_ms: 1,
                    compiled_sources: 0,
                    noop: true,
                    message: Some("oom".into()),
                },
            ),
        ] {
            let parsed: compile::CompileResult = serde_json::from_str(raw).unwrap();
            assert_eq!(parsed, expected);
        }
    }

    #[test]
    fn compile_events_golden_contract() {
        let diag_json = r#"{
            "t": "diagnostic",
            "requestId": 7,
            "target": "app:jvm#compile",
            "severity": "error",
            "file": "/ws/src/Main.scala",
            "range": {"start": {"line": 12, "col": 5}, "end": {"line": 12, "col": 10}},
            "code": null,
            "message": "not found: value foo",
            "rendered": "12 | foo",
            "actions": [{"title": "remove", "edits": [{"file": "/ws/src/Main.scala", "range": null, "newText": ""}]}]
        }"#;
        let event: compile::CompileEvent = serde_json::from_str(diag_json).unwrap();
        match event {
            compile::CompileEvent::Diagnostic {
                request_id,
                target,
                severity,
                file,
                range,
                code,
                message,
                rendered,
                actions,
            } => {
                assert_eq!(request_id, 7);
                assert_eq!(target, "app:jvm#compile");
                assert_eq!(severity, "error");
                assert_eq!(file.as_deref(), Some("/ws/src/Main.scala"));
                assert_eq!(
                    range,
                    Some(compile::Range {
                        start: compile::Pos { line: 12, col: 5 },
                        end: compile::Pos { line: 12, col: 10 },
                    })
                );
                assert_eq!(code, None);
                assert_eq!(message, "not found: value foo");
                assert_eq!(rendered.as_deref(), Some("12 | foo"));
                assert_eq!(actions.len(), 1);
                assert_eq!(actions[0].edits[0].new_text, "");
            }
            other => panic!("unexpected event variant: {other:?}"),
        }

        let prog: compile::CompileEvent = serde_json::from_str(
            r#"{"t":"compile.progress","requestId":7,"target":"app","phase":"typer","unitsDone":2,"unitsTotal":4}"#,
        )
        .unwrap();
        assert!(matches!(prog, compile::CompileEvent::Progress { units_done: 2, units_total: 4, .. }));

        let log: compile::CompileEvent =
            serde_json::from_str(r#"{"t":"log","requestId":7,"target":"app","level":"info","message":"hi"}"#).unwrap();
        assert!(matches!(log, compile::CompileEvent::Log { level, .. } if level == "info"));
    }

    #[test]
    fn daemon_status_and_stop_golden_contract() {
        let running = daemon::DaemonStatus {
            key: "k1".into(),
            state: "running".into(),
            pid: Some(1234),
            scpm_version: Some("0.1.0".into()),
            uptime_seconds: Some(15),
            idle_seconds: Some(0),
            active_requests: Some(1),
            requests: Some(9),
            clients: Some(2),
            clients_total: Some(4),
            workspaces: Some(vec!["/ws".into()]),
            heap: Some("2g".into()),
            heap_used_bytes: Some(310 * 1024 * 1024),
            heap_committed_bytes: Some(512 * 1024 * 1024),
            heap_max_bytes: Some(2 * 1024 * 1024 * 1024),
            jvm_options: Some(vec!["-Xmx2g".into()]),
            worker_pid: Some(5678),
            worker_rss_kb: Some(409600),
            socket: Some(PathBuf::from("/tmp/k1.sock")),
            log: Some(PathBuf::from("/tmp/k1.log")),
            worker: Some(json!({"protocolVersion": 1, "pid": 5678})),
            error: None,
        };
        let wire = serde_json::to_value(&running).unwrap();
        assert_eq!(wire["activeRequests"], 1);
        assert_eq!(wire["heapUsedBytes"], 310_u64 * 1024 * 1024);
        assert_eq!(wire["heapCommittedBytes"], 512_u64 * 1024 * 1024);
        assert_eq!(wire["heapMaxBytes"], 2_u64 * 1024 * 1024 * 1024);
        assert_eq!(wire["workerRssKb"], 409600);
        assert_eq!(wire.get("error"), None);
        assert_eq!(serde_json::from_value::<daemon::DaemonStatus>(wire).unwrap(), running);

        let minimal: daemon::DaemonStatus = serde_json::from_str(r#"{"key":"k0","state":"running"}"#).unwrap();
        assert_eq!(minimal.heap_used_bytes, None);
        assert_eq!(minimal.heap_max_bytes, None);

        let stop_res: daemon::StopResult = serde_json::from_str(r#"{"activeRequests":3}"#).unwrap();
        assert_eq!(stop_res.active_requests, 3);

        let prune_res = daemon::PruneWorkspacesResult { removed: vec!["/ws/gone".into()] };
        let prune_wire = serde_json::to_value(&prune_res).unwrap();
        assert_eq!(prune_wire, json!({"removed": ["/ws/gone"]}));
        assert_eq!(serde_json::from_value::<daemon::PruneWorkspacesResult>(prune_wire).unwrap(), prune_res);
    }

    #[test]
    fn test_runner_params_results_and_events_golden_contract() {
        let params = test_runner::RunParams {
            target: "app#test".into(),
            test_classes_dirs: vec![PathBuf::from("/ws/.scpm/out/app/test-classes")],
            frameworks: vec![],
            filters: vec!["*Suite".into()],
            test_names: vec!["adds numbers".into()],
            framework_args: vec![],
            parallelism: None,
        };
        let wire = serde_json::to_value(&params).unwrap();
        assert_eq!(
            wire,
            json!({
                "target": "app#test",
                "testClassesDirs": ["/ws/.scpm/out/app/test-classes"],
                "filters": ["*Suite"],
                "testNames": ["adds numbers"],
            })
        );
        assert_eq!(serde_json::from_value::<test_runner::RunParams>(wire).unwrap(), params);

        let parallel_params = test_runner::RunParams {
            target: "app#test".into(),
            test_classes_dirs: vec![PathBuf::from("/ws/.scpm/out/app/test-classes")],
            frameworks: vec![],
            filters: vec![],
            test_names: vec![],
            framework_args: vec!["-o".into(), "*fast*".into()],
            parallelism: Some(4),
        };
        let parallel_wire = serde_json::to_value(&parallel_params).unwrap();
        assert_eq!(
            parallel_wire,
            json!({
                "target": "app#test",
                "testClassesDirs": ["/ws/.scpm/out/app/test-classes"],
                "filters": [],
                "testNames": [],
                "frameworkArgs": ["-o", "*fast*"],
                "parallelism": 4,
            })
        );
        assert_eq!(serde_json::from_value::<test_runner::RunParams>(parallel_wire).unwrap(), parallel_params);

        let run_result: test_runner::RunResult =
            serde_json::from_str(r#"{"status":"failed","passed":2,"failed":1,"skipped":0,"durationMs":88}"#).unwrap();
        assert_eq!(run_result.status, test_runner::RunStatus::Failed);
        assert_eq!(run_result.duration_ms, 88);

        let discover_result: test_runner::DiscoverResult =
            serde_json::from_str(r#"{"status":"ok","suites":[{"framework":"MUnit","classes":["app.MathSuite"]}]}"#)
                .unwrap();
        assert_eq!(discover_result.suites[0].classes, ["app.MathSuite"]);

        let case_ev: test_runner::TestEvent = serde_json::from_str(
            r#"{
                "t": "test.case",
                "requestId": 1,
                "target": "app#test",
                "suite": "app.MathSuite",
                "name": "boom",
                "status": "failed",
                "durationMs": null,
                "failure": {"message": "nope", "stackTrace": "trace", "file": "MathSuite.scala", "line": 9}
            }"#,
        )
        .unwrap();
        match case_ev {
            test_runner::TestEvent::TestCase { suite, name, status, duration_ms, failure } => {
                assert_eq!(suite, "app.MathSuite");
                assert_eq!(name, "boom");
                assert_eq!(status, "failed");
                assert_eq!(duration_ms, None);
                assert_eq!(failure.unwrap().line, Some(9));
            }
            other => panic!("unexpected test event: {other:?}"),
        }

        let unknown_line: test_runner::TestEvent = serde_json::from_str(
            r#"{"t":"test.case","suite":"app.MathSuite","name":"boom","status":"failed","failure":{"message":"nope","file":"MathSuite.scala","line":-1}}"#,
        )
        .unwrap();
        match unknown_line {
            test_runner::TestEvent::TestCase { failure, .. } => assert_eq!(failure.unwrap().line, Some(-1)),
            other => panic!("unexpected test event: {other:?}"),
        }
    }
}
