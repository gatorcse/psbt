use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use scpm_api::build::{Event, TaskStatus};
pub(super) use scpm_api::execution::TestRun;
use scpm_api::execution::{self, Command, Operation, Outcome, RunSpec};
use scpm_api::query::{self, CleanOutcome, OutputTarget};
use scpm_api::{CommandError, Diagnostic, Severity};
use scpm_fs::lock;
use scpm_fs::uri::{file_uri, uri_or_path};

use super::model::{Model, TargetRef};
use super::protocol::{internal, now_millis};
use super::{
    INVALID_PARAMS, INVALID_REQUEST, MSG_ERROR, MSG_INFO, MSG_LOG, MSG_WARNING, Rpc, STATUS_CANCELLED, STATUS_ERROR,
    STATUS_OK, Server,
};

/// Adds suites to a variant's runs: whole suites join the one run without case names; a suite
/// with chosen cases gets a run of its own.
pub(super) fn add_suites(runs: &mut Vec<TestRun>, suites: impl IntoIterator<Item = String>, tests: &[String]) {
    for suite in suites {
        if tests.is_empty() {
            match runs.iter_mut().find(|r| r.tests.is_empty()) {
                Some(r) if !r.suites.contains(&suite) => r.suites.push(suite),
                Some(_) => {}
                None => runs.push(TestRun { suites: vec![suite], tests: Vec::new() }),
            }
        } else {
            match runs.iter_mut().find(|r| r.suites == [suite.clone()] && !r.tests.is_empty()) {
                Some(r) => r.tests.extend(tests.iter().filter(|t| !r.tests.contains(t)).cloned().collect::<Vec<_>>()),
                None => runs.push(TestRun { suites: vec![suite], tests: tests.to_vec() }),
            }
        }
    }
}

struct Tasks {
    server: Arc<Server>,
    model: Arc<Model>,
    origin: Value,
    /// The request's cancellation flag: tasks that stop because of it finish as cancelled.
    cancelled: Arc<AtomicBool>,
    state: Mutex<TaskState>,
}

#[derive(Default)]
struct TaskState {
    /// scpm task name → BSP task id, while the task runs.
    ids: HashMap<String, String>,
    /// Compile tasks already finished in this request: a later compile pass (a request compiling
    /// test and main targets makes two) reports them again as up to date; those repeats are
    /// dropped.
    finished: std::collections::HashSet<String>,
    diagnostics: HashMap<String, Vec<Diagnostic>>,
    /// Test counts per test task: passed, failed, ignored, cancelled, skipped.
    tests: HashMap<String, [u64; 5]>,
}

impl Tasks {
    /// The BSP target of a scpm task (`core@jvm-3#compile`, `…#test-compile`, `…#test`, `…#run`).
    fn target(&self, task: &str) -> Option<(String, &'static str)> {
        let (variant, kind) = task.rsplit_once('#')?;
        let (test, kind) = match kind {
            "compile" => (false, "compile"),
            "test-compile" => (true, "compile"),
            "test" => (true, "test"),
            "run" => (false, "run"),
            _ => return None,
        };
        Some((self.model.uri(variant, test)?.clone(), kind))
    }

    fn start(&self, task: &str) -> String {
        let id = self.server.task_id();
        lock(&self.state).ids.insert(task.to_string(), id.clone());
        let (data_kind, message) = match self.target(task) {
            Some((uri, "compile")) => {
                (Some(("compile-task", json!({"target": {"uri": uri}}))), format!("Compiling {task}"))
            }
            Some((uri, "test")) => (Some(("test-task", json!({"target": {"uri": uri}}))), format!("Testing {task}")),
            _ => (None, format!("Running {task}")),
        };
        let mut params = json!({
            "taskId": {"id": id},
            "originId": self.origin, "eventTime": now_millis(), "message": message,
        });
        if let Some((kind, data)) = data_kind {
            params["dataKind"] = kind.into();
            params["data"] = data;
        }
        self.server.notify("build/taskStart", params);
        id
    }

    fn on(&self, event: &Event) {
        match event {
            Event::TaskStart { task } | Event::TaskEnd { task, .. } if lock(&self.state).finished.contains(task) => {}
            Event::TaskStart { task } => {
                self.start(task);
            }
            Event::Diagnostic(d) => lock(&self.state).diagnostics.entry(d.task.clone()).or_default().push(d.clone()),
            Event::Log { task, level, message } => {
                if task == "workspace" && level == "warn" {
                    eprintln!("warning: {message}");
                }
                let id = lock(&self.state).ids.get(task).cloned();
                let kind = match level.as_str() {
                    "error" => MSG_ERROR,
                    "warn" | "warning" => MSG_WARNING,
                    _ => MSG_LOG,
                };
                let mut params =
                    json!({"type": kind, "originId": self.origin, "message": execution::plain_text(message)});
                if let Some(id) = id {
                    params["task"] = json!({"id": id});
                }
                self.server.notify("build/logMessage", params);
            }
            Event::TestCase(t) => {
                let parent = lock(&self.state).ids.get(&t.task).cloned();
                let slot = match t.status.as_str() {
                    "passed" | "success" => 0,
                    "failed" | "error" => 1,
                    "ignored" | "pending" => 2,
                    "canceled" => 3,
                    _ => 4,
                };
                lock(&self.state).tests.entry(t.task.clone()).or_default()[slot] += 1;
                let id = self.server.task_id();
                let name = format!("{}.{}", t.suite, t.name);
                let location = t.failure.as_ref().and_then(|f| {
                    let file = f.file.as_ref()?;
                    let line = f.line.unwrap_or(1).saturating_sub(1);
                    let pos = json!({"line": line, "character": 0});
                    Some(json!({"uri": file_uri(&self.model.display_root.join(file)), "range": {"start": pos, "end": pos}}))
                });
                let task_id = match parent {
                    Some(p) => json!({"id": id, "parents": [p]}),
                    None => json!({"id": id}),
                };
                self.server.notify(
                    "build/taskStart",
                    json!({"taskId": task_id, "originId": self.origin, "eventTime": now_millis(),
                           "message": format!("Running {name}"), "dataKind": "test-start",
                           "data": {"displayName": name, "location": location}}),
                );
                let status = [1, 2, 3, 4, 5][slot];
                let mut data = json!({"displayName": name, "status": status});
                if let Some(f) = &t.failure {
                    data["message"] = f.message.clone().into();
                }
                if let Some(l) = location {
                    data["location"] = l;
                }
                self.server.notify(
                    "build/taskFinish",
                    json!({"taskId": task_id, "originId": self.origin, "eventTime": now_millis(),
                           "message": format!("{name} {}", t.status), "status": if slot == 1 { STATUS_ERROR } else { STATUS_OK },
                           "dataKind": "test-finish", "data": data}),
                );
            }
            Event::TaskEnd { task, status, duration_ms, message, .. } => {
                self.end(task, *status, *duration_ms, message.as_deref())
            }
            _ => {}
        }
    }

    fn end(&self, task: &str, status: TaskStatus, duration_ms: u64, message: Option<&str>) {
        let started = lock(&self.state).ids.get(task).cloned();
        let id = started.unwrap_or_else(|| self.start(task));
        {
            let mut state = lock(&self.state);
            state.ids.remove(task);
            // Only compile tasks repeat across passes; a variant's test task legitimately runs
            // once per runner request (per-suite selections), and each run is reported.
            if task.ends_with("#compile") || task.ends_with("#test-compile") {
                state.finished.insert(task.to_string());
            }
        }
        let target = self.target(task);
        // A task the cancel stopped (killed, or skipped after one was): cancelled, not an error.
        let status = match status {
            TaskStatus::Crashed | TaskStatus::Skipped | TaskStatus::Failed if self.cancelled.load(Ordering::SeqCst) => {
                TaskStatus::Cancelled
            }
            s => s,
        };
        let code = match status {
            TaskStatus::Ok | TaskStatus::UpToDate => STATUS_OK,
            TaskStatus::Cancelled | TaskStatus::Skipped => STATUS_CANCELLED,
            TaskStatus::Failed | TaskStatus::Crashed => STATUS_ERROR,
        };
        let text = match status {
            TaskStatus::Ok => format!("{task} done"),
            TaskStatus::UpToDate => format!("{task} up to date"),
            TaskStatus::Failed => format!("{task} failed"),
            TaskStatus::Skipped => format!("{task} skipped (an upstream target failed)"),
            TaskStatus::Cancelled => format!("{task} cancelled"),
            TaskStatus::Crashed => format!("{task} crashed: {}", message.unwrap_or("")),
        };
        if status == TaskStatus::Crashed
            && let Some(m) = message
        {
            self.server.log_message(MSG_ERROR, format!("{task} crashed: {m}"), Some(&self.origin));
        }
        let mut params = json!({"taskId": {"id": id}, "originId": self.origin,
                                "eventTime": now_millis(), "message": text, "status": code});
        match target {
            Some((uri, "compile")) => {
                let diags = lock(&self.state).diagnostics.remove(task).unwrap_or_default();
                let diags = match status {
                    TaskStatus::Ok | TaskStatus::Failed => Some(diags),
                    // Nothing compiled: the task's current diagnostics are the persisted ones.
                    TaskStatus::UpToDate => Some(self.persisted(task)),
                    _ => None,
                };
                let (mut errors, mut warnings) = (0, 0);
                if let Some(diags) = diags {
                    errors = diags.iter().filter(|d| d.severity == Severity::Error).count();
                    warnings = diags.iter().filter(|d| d.severity == Severity::Warning).count();
                    self.server.publish(&self.model.display_root, &uri, &self.origin, &diags);
                }
                params["dataKind"] = "compile-report".into();
                params["data"] = json!({"target": {"uri": uri}, "originId": self.origin, "errors": errors,
                                        "warnings": warnings, "time": duration_ms, "noOp": status == TaskStatus::UpToDate});
            }
            Some((uri, "test")) => {
                let c = lock(&self.state).tests.remove(task).unwrap_or_default();
                params["dataKind"] = "test-report".into();
                params["data"] = json!({"target": {"uri": uri}, "originId": self.origin, "passed": c[0], "failed": c[1],
                                        "ignored": c[2], "cancelled": c[3], "skipped": c[4], "time": duration_ms});
            }
            _ => {}
        }
        self.server.notify("build/taskFinish", params);
    }

    /// Diagnostics `scpm compile` saved for an up-to-date task.
    fn persisted(&self, task: &str) -> Vec<Diagnostic> {
        let Some((variant, kind)) = task.rsplit_once('#') else { return Vec::new() };
        query::cached_diagnostics(&self.model.project, OutputTarget { variant, test: kind == "test-compile" })
    }
}

/// `refs` resolved against `model` (a build's own, which may have reloaded since the request
/// was checked): a target that no longer exists fails the build instead of being skipped.
fn current_targets(model: &Model, refs: &[TargetRef]) -> Result<Vec<TargetRef>, String> {
    refs.iter()
        .map(|r| {
            model.by_uri.get(&r.uri).cloned().ok_or_else(|| {
                format!("build target `{}` no longer exists (the workspace changed); re-import the build", r.uri)
            })
        })
        .collect()
}

fn run_spec(model: &Model, params: &Value) -> Rpc<RunSpec> {
    let target = Server::refs(model, &json!([params["target"]]), true)?.remove(0);
    let variant = model.target(&target);
    let data = (params["dataKind"] == "scala-main-class").then(|| params["data"].clone());
    let main = data
        .as_ref()
        .and_then(|d| d["class"].as_str().map(str::to_string))
        .or_else(|| variant.main_class().map(str::to_string))
        .ok_or_else(|| (INVALID_PARAMS, format!("{} has no `mainClass`; pass a scala-main-class", target.variant)))?;
    let strings = |v: &Value| -> Vec<String> {
        v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
    };
    let args = match &data {
        Some(d) if d["arguments"].is_array() => strings(&d["arguments"]),
        _ => strings(&params["arguments"]),
    };
    // `scalaMainClasses` hands out the variant's own `jvmOptions`, and the launch adds them
    // again: a client echoing them back would apply each twice (two `-javaagent`s). Drop that
    // echoed prefix; options the client added are kept.
    let mut jvm_options = data.as_ref().map(|d| strings(&d["jvmOptions"])).unwrap_or_default();
    if jvm_options.starts_with(variant.jvm_options()) {
        jvm_options.drain(..variant.jvm_options().len());
    }
    let mut env: Vec<(String, String)> = params["environmentVariables"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
        .collect();
    if let Some(d) = &data {
        env.extend(strings(&d["environmentVariables"]).iter().filter_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            Some((k.to_string(), v.to_string()))
        }));
    }
    let cwd = params["workingDirectory"].as_str().map(uri_or_path).unwrap_or_else(|| model.display_root.clone());
    Ok(RunSpec { variant: target.variant, main, args, jvm_options, env, cwd })
}

fn compile_targets(refs: Vec<TargetRef>, runtime: bool) -> Operation {
    let mut mains = std::collections::BTreeSet::new();
    let mut tests = std::collections::BTreeSet::new();
    for r in refs {
        if r.test {
            tests.insert(r.variant);
        } else {
            mains.insert(r.variant);
        }
    }
    Operation::Compile { mains, tests, runtime }
}

impl Server {
    fn request(&self, flag: &Arc<AtomicBool>) -> Rpc<execution::Request<'_>> {
        #[cfg(test)]
        if let Some(queued) = tests::QUEUED.take() {
            queued.send(()).unwrap();
        }
        self.executor.request(flag).ok_or_else(|| (INVALID_REQUEST, "the server is shutting down".into()))
    }

    /// Re-check target URIs after waiting for the executor. A debug launch
    /// must use exactly the model against which its compilation ran.
    fn build(
        self: &Arc<Self>,
        flag: &Arc<AtomicBool>,
        origin: &Value,
        command: Command,
        resolve: impl FnOnce(&Model) -> Result<Operation, String>,
    ) -> Rpc<(u8, Option<Arc<Model>>)> {
        let request = self.request(flag)?;
        if flag.load(Ordering::SeqCst) {
            return Ok((STATUS_CANCELLED, None));
        }
        let model = self.model_fresh()?;
        let tasks = Tasks {
            server: self.clone(),
            model: model.clone(),
            origin: origin.clone(),
            cancelled: flag.clone(),
            state: Mutex::default(),
        };
        let operation = resolve(&model)
            .unwrap_or_else(|message| Operation::Rejected { command, error: CommandError::usage(message) });
        let outcome = request
            .execute(&model.project, operation, Arc::new(move |e| tasks.on(e)))
            .map_err(|e| internal(e.message))?;
        let status = match outcome {
            _ if flag.load(Ordering::SeqCst) => STATUS_CANCELLED,
            Outcome::Cancelled => STATUS_CANCELLED,
            Outcome::NoTests => {
                self.log_message(MSG_INFO, "no test sources in the selected targets".into(), Some(origin));
                STATUS_OK
            }
            Outcome::Succeeded => STATUS_OK,
            Outcome::Failed => STATUS_ERROR,
            Outcome::Error(error) => {
                self.log_message(MSG_ERROR, error.message.clone(), Some(origin));
                self.notify(
                    "build/showMessage",
                    json!({"type": MSG_ERROR, "originId": origin, "message": error.message}),
                );
                STATUS_ERROR
            }
        };
        Ok((status, Some(model)))
    }

    pub(super) fn compile_for_debug(
        self: &Arc<Self>,
        flag: &Arc<AtomicBool>,
        origin: &Value,
        target: &TargetRef,
        tests: bool,
    ) -> Rpc<(u8, Option<Arc<Model>>)> {
        self.build(flag, origin, Command::Compile, |model| {
            let mut target = current_targets(model, std::slice::from_ref(target))?;
            target[0].test = tests;
            Ok(compile_targets(target, true))
        })
    }

    pub(super) fn compile(self: &Arc<Self>, params: &Value, flag: &Arc<AtomicBool>) -> Rpc<Value> {
        let origin = params.get("originId").cloned().unwrap_or(Value::Null);
        let refs = Self::refs(&*self.model_fresh()?, &params["targets"], true)?;
        // Nothing to compile (Metals pings with an empty compile): no need to wait for a build.
        if refs.is_empty() {
            return Ok(json!({"originId": origin, "statusCode": STATUS_OK}));
        }
        let (status, _) = self.build(flag, &origin, Command::Compile, |model| {
            Ok(compile_targets(current_targets(model, &refs)?, false))
        })?;
        Ok(json!({"originId": origin, "statusCode": status}))
    }

    pub(super) fn test(self: &Arc<Self>, params: &Value, flag: &Arc<AtomicBool>) -> Rpc<Value> {
        let origin = params.get("originId").cloned().unwrap_or(Value::Null);
        let model = self.model_fresh()?;
        let refs = Self::refs(&model, &params["targets"], true)?;
        // Which suites (and cases) to run, per variant; absent = all. Test names apply to every
        // suite of a runner request, so whole suites share one run and each suite with chosen
        // cases gets its own (selecting `A.foo` and `B.bar` must not also run `A.bar`).
        let mut selection: HashMap<String, Vec<TestRun>> = HashMap::new();
        let mut only_listed = false;
        match params["dataKind"].as_str() {
            Some("scala-test") => {
                let listed = params.pointer("/data/testClasses").and_then(Value::as_array);
                // A selection was given: only what it names runs, even if that is nothing current.
                only_listed = listed.is_some_and(|l| !l.is_empty());
                for item in listed.into_iter().flatten() {
                    let uri = item.pointer("/target/uri").and_then(Value::as_str).unwrap_or_default();
                    if let Some(r) = model.by_uri.get(uri) {
                        let classes = item["classes"].as_array().into_iter().flatten().filter_map(Value::as_str);
                        add_suites(selection.entry(r.variant.clone()).or_default(), classes.map(str::to_string), &[]);
                    }
                }
            }
            Some("scala-test-suites") => {
                let classes: Vec<String> = params["data"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                for r in &refs {
                    add_suites(selection.entry(r.variant.clone()).or_default(), classes.iter().cloned(), &[]);
                }
            }
            Some("scala-test-suites-selection") => {
                for suite in params.pointer("/data/suites").and_then(Value::as_array).into_iter().flatten() {
                    let tests: Vec<String> = suite["tests"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                    for r in &refs {
                        let runs = selection.entry(r.variant.clone()).or_default();
                        add_suites(runs, suite["className"].as_str().map(str::to_string), &tests);
                    }
                }
            }
            _ => {}
        }
        let framework_args: Vec<String> = params["arguments"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        if only_listed && selection.is_empty() {
            return Err((
                INVALID_PARAMS,
                "the scala-test selection names no current build target (re-run test discovery)".into(),
            ));
        }
        let (status, _) = self.build(flag, &origin, Command::Test, |model| {
            let runs = current_targets(model, &refs)?
                .into_iter()
                .map(|r| r.variant)
                .filter_map(|id| match selection.get(&id) {
                    Some(runs) => Some((id, runs.clone())),
                    None if only_listed => None,
                    None => Some((id, vec![TestRun::default()])),
                })
                .collect();
            Ok(Operation::Test { runs, framework_args })
        })?;
        Ok(json!({"originId": origin, "statusCode": status}))
    }

    pub(super) fn run(self: &Arc<Self>, params: &Value, flag: &Arc<AtomicBool>) -> Rpc<Value> {
        let origin = params.get("originId").cloned().unwrap_or(Value::Null);
        // Checked now for a quick answer, and again against the build's own model.
        run_spec(&*self.model_fresh()?, params)?;
        let (status, _) = self.build(flag, &origin, Command::Run, |model| {
            run_spec(model, params).map(Operation::Run).map_err(|(_, message)| message)
        })?;
        Ok(json!({"originId": origin, "statusCode": status}))
    }

    pub(super) fn clean_cache(self: &Arc<Self>, params: &Value, flag: &Arc<AtomicBool>) -> Rpc<Value> {
        // A reload can replace the targets while cleanup is queued.
        let request = self.request(flag)?;
        if flag.load(Ordering::SeqCst) {
            return Ok(json!({"cleaned":false}));
        }
        let model = self.model_fresh()?;
        let refs = Self::refs(&model, &params["targets"], true)?;
        let targets: Vec<_> = refs.iter().map(TargetRef::output).collect();
        let result = request.clean(&model.project, &targets);
        Ok(match result.map_err(|e| internal(e.message))? {
            CleanOutcome::CancelledBeforeStart => json!({"cleaned":false}),
            CleanOutcome::Cancelled { failures } => {
                // The protocol sends REQUEST_CANCELLED instead of this result.
                // Report any failures already observed via a notification.
                for failure in failures {
                    self.log_message(MSG_WARNING, failure, params.get("originId"));
                }
                json!({"cleaned":false,"message":"cancelled"})
            }
            CleanOutcome::Finished { failures } if failures.is_empty() => {
                json!({"cleaned":true,"message":format!("cleaned {} target(s)",refs.len())})
            }
            CleanOutcome::Finished { failures } => json!({"cleaned":false,"message":failures.join("; ")}),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bsp::model::test_model;
    use std::sync::mpsc;
    use std::time::Duration;

    // A one-shot signal on the cleanup thread makes a reload between dispatch
    // and acquiring the executor deterministic without delaying other tests.
    thread_local! {
        pub(super) static QUEUED: std::cell::Cell<Option<mpsc::Sender<()>>> = const { std::cell::Cell::new(None) };
    }

    #[test]
    fn queued_cleanup_validates_targets_against_the_reloaded_model() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let server = Arc::new(Server::new(root.clone(), Box::new(std::io::sink())));
        let reload = |name: &str| {
            std::fs::write(root.join("scpm.yaml"), format!("name: {name}\nscala: none\n")).unwrap();
            let (model, cache) = test_model(&root);
            *lock(&server.model) = Some(Arc::new(model));
            *lock(&server.stamp_cache) = Some(cache);
        };
        reload("demo");
        let uri = server.model_fresh().unwrap().uri("demo@jvm", false).unwrap().clone();
        let output = root.join(".scpm").join("out").join("demo@jvm");
        std::fs::create_dir_all(&output).unwrap();
        let fingerprint = output.join("fingerprint");
        std::fs::write(&fingerprint, "preserve me").unwrap();
        let params = json!({"targets": [{"uri": uri}]});
        let result = std::thread::scope(|scope| {
            let busy = server.executor.request(&Arc::default()).unwrap();
            let (tx, rx) = mpsc::channel();
            let queued = scope.spawn(|| {
                QUEUED.set(Some(tx));
                server.clean_cache(&params, &Arc::default())
            });
            rx.recv_timeout(Duration::from_secs(5)).unwrap();
            reload("renamed");
            drop(busy);
            queued.join().unwrap()
        });
        assert_eq!(result.unwrap_err(), (INVALID_PARAMS, format!("unknown build target `{uri}`")));
        assert!(fingerprint.exists());
    }

    #[test]
    fn cancelled_cleanup_skips_model_discovery() {
        let dir = tempfile::tempdir().unwrap();
        let server = Arc::new(Server::new(dir.path().to_owned(), Box::new(std::io::sink())));
        let flag = Arc::new(AtomicBool::new(true));
        let result = server.clean_cache(&json!({"targets": []}), &flag).unwrap();
        assert_eq!(result, json!({"cleaned": false}));
        assert_eq!(lock(&server.stamp_stats).load_calls, 0);
    }
}
