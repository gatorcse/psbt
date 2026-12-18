use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{ChildStdin, Command as StdCommand, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use scpm_build::compile;
use scpm_build::sources::{self, SourcesOptions};
use scpm_build::testing;
use scpm_build::toolchain::{Toolchain, compiler_options, runtime_classpath_unchecked};
use scpm_fs::lock;
use scpm_fs::uri::uri_or_path;
use scpm_jvm::helpers::Helper;
use scpm_jvm::worker::{self, java_path};
use scpm_model::lockfile::{ClasspathEntry, ClasspathKind};
use scpm_model::out_layout::VariantOut;
use scpm_resolve::install;
use scpm_resolve::repo::{self, Repo};
use scpm_resolve::resolver::ResolveRequest;

use super::exec::{TestRun, add_suites};
use super::model::{Model, TargetRef};
use super::protocol::internal;
use super::{
    INTERNAL_ERROR, INVALID_PARAMS, MSG_ERROR, MSG_INFO, MSG_LOG, MSG_WARNING, REQUEST_CANCELLED, Rpc,
    STATUS_CANCELLED, STATUS_OK, Server,
};

const DEBUG_ADAPTER_COORD: &str = "ch.epfl.scala:scala-debug-adapter_3:4.2.13";
const COMPILE_WORKER_DEPS: &str = include_str!("../../../../worker/deps/compile-worker.txt");
const LISTENING_TIMEOUT: Duration = Duration::from_secs(30);
const STOP_GRACE: Duration = Duration::from_millis(200);

fn worker_dep_coord(artifact_prefix: &str) -> String {
    COMPILE_WORKER_DEPS
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && l.split(':').nth(1) == Some(artifact_prefix))
        .unwrap_or_else(|| panic!("worker/deps/compile-worker.txt missing {artifact_prefix}"))
        .to_string()
}

fn add_debug_central(repos: &mut Vec<Repo>, machine: &scpm_resolve::machine::Machine) {
    if repos.iter().any(|r| r.url == repo::CENTRAL_URL && !r.is_scoped()) {
        return;
    }
    // Match machine mirrors against Central's normal name before assigning
    // the routing ID. A workspace can already own that name on another URL.
    let mut central = machine.apply(vec![Repo::central()]).pop().expect("one repository");
    let mut suffix = 0;
    while repos.iter().any(|r| r.id == central.id) {
        suffix += 1;
        central.id = format!("debug-central-{suffix}");
    }
    repos.push(central);
}

fn debug_adapter_deps() -> Vec<String> {
    vec![
        DEBUG_ADAPTER_COORD.to_string(),
        worker_dep_coord("scala3-library_3"),
        worker_dep_coord("jsoniter-scala-core_3"),
    ]
}

pub(super) struct DebugSessionHandle {
    pub(super) id: u64,
    pub(super) request_flag: Arc<AtomicBool>,
    pid: u32,
    stdin: Mutex<Option<ChildStdin>>,
    stopped: AtomicBool,
    exited: Arc<AtomicBool>,
    lifecycle: Mutex<()>,
}

impl DebugSessionHandle {
    pub(super) fn stop(&self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        // Closing stdin signals `DebugMain` to close the adapter cleanly before escalating.
        drop(lock(&self.stdin).take());
        let deadline = Instant::now() + STOP_GRACE;
        while !self.exited.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let _lifecycle = lock(&self.lifecycle);
        if !self.exited.load(Ordering::SeqCst) {
            worker::kill_process_group(self.pid);
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DebugSpec {
    mode: String,
    name: String,
    scala_version: Option<String>,
    java_home: Option<String>,
    java_bin: String,
    working_directory: String,
    env: HashMap<String, String>,
    jvm_options: Vec<String>,
    main_class: Option<String>,
    arguments: Vec<String>,
    runtime_classpath: Vec<String>,
    test_runner_classpath: Vec<String>,
    test_run: Option<TestRunSpec>,
    scala_compiler_classpath: Vec<String>,
    modules: Vec<ModuleSpec>,
    libraries: Vec<LibrarySpec>,
    unmanaged_entries: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TestRunSpec {
    target: String,
    test_classes_dirs: Vec<String>,
    filters: Vec<String>,
    test_names: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ModuleSpec {
    name: String,
    scala_version: Option<String>,
    scalac_options: Vec<String>,
    classes_dir: String,
    source_dirs: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LibrarySpec {
    artifact_id: String,
    version: String,
    path: String,
    source_jar: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "event")]
enum AdapterEvent {
    #[serde(rename = "listening")]
    Listening { uri: String },
    #[serde(rename = "log")]
    Log { level: String, message: String },
}

#[derive(Deserialize)]
struct AdapterResolveRequest {
    id: u64,
    #[allow(dead_code)]
    method: String,
    deps: Vec<String>,
}

#[derive(Serialize)]
struct AdapterResolveResponse {
    id: u64,
    jars: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

struct LaunchConfig {
    mode: &'static str,
    target: TargetRef,
    main_class: Option<String>,
    arguments: Vec<String>,
    jvm_options: Vec<String>,
    env: HashMap<String, String>,
    working_directory: PathBuf,
    test_filters: Vec<String>,
    test_names: Vec<String>,
}

fn string_list(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
}

fn merge_env(target: &mut HashMap<String, String>, v: &Value) {
    if let Some(obj) = v.as_object() {
        for (k, val) in obj {
            if let Some(s) = val.as_str() {
                target.insert(k.clone(), s.to_string());
            }
        }
    } else if let Some(arr) = v.as_array() {
        for entry in arr {
            if let Some((k, val)) = entry.as_str().and_then(|s| s.split_once('=')) {
                target.insert(k.to_string(), val.to_string());
            }
        }
    }
}

fn parse_launch_config(model: &Model, params: &Value) -> Rpc<LaunchConfig> {
    let refs = Server::refs(model, &params["targets"], true)?;
    let target = match params["dataKind"].as_str() {
        Some("scala-test-suites" | "scala-test-suites-selection") => {
            refs.iter().find(|r| r.test).cloned().or_else(|| refs.into_iter().next())
        }
        _ => refs.into_iter().next(),
    }
    .ok_or_else(|| (INVALID_PARAMS, "`targets` must contain at least one build target".into()))?;
    let v = model.variant(&target);
    let mut env: HashMap<String, String> = v.env.iter().map(|(k, val)| (k.clone(), val.clone())).collect();
    merge_env(&mut env, &params["environmentVariables"]);
    let test_cwd = model.ws.test_working_dir_under(&model.display_root, v);

    match params["dataKind"].as_str() {
        Some("scala-attach-remote") => Ok(LaunchConfig {
            mode: "attach",
            target,
            main_class: None,
            arguments: Vec::new(),
            jvm_options: Vec::new(),
            env,
            working_directory: model.display_root.clone(),
            test_filters: Vec::new(),
            test_names: Vec::new(),
        }),
        Some("scala-main-class") | None => {
            if target.test {
                return Err((INVALID_PARAMS, format!("{} is a test target; use a test debug dataKind", target.uri)));
            }
            let data = &params["data"];
            let main_class = data["class"]
                .as_str()
                .map(str::to_string)
                .or_else(|| v.main_class.clone())
                .ok_or_else(|| (INVALID_PARAMS, format!("{} has no `mainClass`; pass a scala-main-class", v.id)))?;
            let arguments = if data["arguments"].is_array() {
                string_list(&data["arguments"])
            } else {
                string_list(&params["arguments"])
            };
            let mut extra_jvm = string_list(&data["jvmOptions"]);
            if extra_jvm.starts_with(&v.jvm_options) {
                extra_jvm.drain(..v.jvm_options.len());
            }
            let mut jvm_options = v.jvm_options.clone();
            jvm_options.extend(extra_jvm);
            merge_env(&mut env, &data["environmentVariables"]);
            let working_directory = data["workingDirectory"]
                .as_str()
                .or_else(|| params["workingDirectory"].as_str())
                .map(uri_or_path)
                .unwrap_or_else(|| model.display_root.clone());
            Ok(LaunchConfig {
                mode: "main",
                target,
                main_class: Some(main_class),
                arguments,
                jvm_options,
                env,
                working_directory,
                test_filters: Vec::new(),
                test_names: Vec::new(),
            })
        }
        Some("scala-test-suites") => {
            let filters = string_list(&params["data"]);
            Ok(LaunchConfig {
                mode: "test",
                target,
                main_class: None,
                arguments: Vec::new(),
                jvm_options: v.jvm_options.clone(),
                env,
                working_directory: test_cwd,
                test_filters: filters,
                test_names: Vec::new(),
            })
        }
        Some("scala-test-suites-selection") => {
            let data = &params["data"];
            let mut runs: Vec<TestRun> = Vec::new();
            for suite in data["suites"].as_array().into_iter().flatten() {
                let tests = string_list(&suite["tests"]);
                add_suites(&mut runs, suite["className"].as_str().map(str::to_string), &tests);
            }
            let (test_filters, test_names) = match runs.len() {
                0 => (Vec::new(), Vec::new()),
                1 => {
                    let run = runs.remove(0);
                    (run.suites, run.tests)
                }
                _ => {
                    return Err((
                        INVALID_PARAMS,
                        "a single debug session runs one JVM; heterogeneous per-test selections across multiple suites must be started in separate sessions"
                            .into(),
                    ));
                }
            };
            let mut extra_jvm = string_list(&data["jvmOptions"]);
            if extra_jvm.starts_with(&v.jvm_options) {
                extra_jvm.drain(..v.jvm_options.len());
            }
            let mut jvm_options = v.jvm_options.clone();
            jvm_options.extend(extra_jvm);
            merge_env(&mut env, &data["environmentVariables"]);
            let working_directory = data["workingDirectory"]
                .as_str()
                .or_else(|| params["workingDirectory"].as_str())
                .map(uri_or_path)
                .unwrap_or(test_cwd);
            Ok(LaunchConfig {
                mode: "test",
                target,
                main_class: None,
                arguments: Vec::new(),
                jvm_options,
                env,
                working_directory,
                test_filters,
                test_names,
            })
        }
        Some(other) => Err((INVALID_PARAMS, format!("unsupported debugSession/start `dataKind`: {other}"))),
    }
}

fn build_debug_spec(model: &Model, tc: &Toolchain, cfg: &LaunchConfig) -> Rpc<DebugSpec> {
    let v = model.variant(&cfg.target);
    let is_test = cfg.mode == "test" || cfg.target.test;
    let kind = if is_test { ClasspathKind::TestRuntime } else { ClasspathKind::Runtime };
    let vlock = model.lock.variant(&v.id).ok_or_else(|| internal(install::InstallError::Stale(vec![v.id.clone()])))?;

    let mut modules = Vec::new();
    let mut unmanaged_entries = Vec::new();
    let push_resources = |dirs: &[PathBuf], out: &mut Vec<String>| {
        for d in dirs {
            let abs = model.display_root.join(d);
            if abs.is_dir() {
                let s = java_path(&abs);
                if !out.contains(&s) {
                    out.push(s);
                }
            }
        }
    };

    let mut push_module = |m: &scpm_model::workspace::Variant, test: bool| -> Rpc<()> {
        let opts = compiler_options(tc, m, test).map_err(internal)?;
        let out_dir = VariantOut::new(&model.ws.root, &m.id).classes_for(test);
        let (res, src_dirs, name) = if test {
            (&m.test_resources, &m.test_sources, format!("{}:test", m.id))
        } else {
            (&m.resources, &m.sources, m.id.clone())
        };
        push_resources(res, &mut unmanaged_entries);
        modules.push(ModuleSpec {
            name,
            scala_version: m.scala.as_ref().map(|s| s.full.clone()),
            scalac_options: opts.scalac,
            classes_dir: java_path(&model.display_path(&out_dir)),
            source_dirs: src_dirs.iter().map(|d| java_path(&model.display_root.join(d))).collect(),
        });
        Ok(())
    };

    if is_test {
        push_module(v, true)?;
    }
    push_module(v, false)?;

    for up_target in install::upstream_targets(&model.graph, &v.id, kind) {
        if let Some(up) = model.ws.variant(&up_target.variant) {
            push_module(up, up_target.test)?;
        }
    }

    let jar_keys: BTreeSet<String> = kind
        .entries(vlock)
        .into_iter()
        .filter_map(|e| match e {
            ClasspathEntry::Artifact(k) if sources::is_jar(k) => Some(k.clone()),
            _ => None,
        })
        .collect();
    let (sources_map, _) =
        sources::sources_jars(tc, &jar_keys, SourcesOptions { fetch: false, refresh: false }, &mut Vec::new());

    let mut libraries = Vec::new();
    let mut seen_libs = BTreeSet::new();
    for entry in kind.entries(vlock) {
        let ClasspathEntry::Artifact(key) = entry else { continue };
        if !sources::is_jar(key) || !seen_libs.insert(key.clone()) {
            continue;
        }
        let mut parts = key.split(':');
        let Some(_org) = parts.next() else { continue };
        let Some(artifact_id) = parts.next() else { continue };
        let Some(version) = parts.next() else { continue };
        let path = tc.file(key).map_err(internal)?;
        let source_jar = sources::sources_module(key).and_then(|m| sources_map.get(&m)).map(|p| java_path(p));
        libraries.push(LibrarySpec {
            artifact_id: artifact_id.to_string(),
            version: version.to_string(),
            path: java_path(&path),
            source_jar,
        });
    }

    let runtime_classpath = runtime_classpath_unchecked(tc, v, is_test)
        .map_err(internal)?
        .into_iter()
        .map(|p| java_path(&model.display_path(&p)))
        .collect();

    let test_runner_classpath = if cfg.mode == "test" {
        testing::runner_classpath(tc).map_err(internal)?.iter().map(|p| java_path(p)).collect()
    } else {
        Vec::new()
    };

    let test_run = (cfg.mode == "test").then(|| TestRunSpec {
        target: v.id.clone(),
        test_classes_dirs: vec![java_path(&model.display_path(&VariantOut::new(&model.ws.root, &v.id).test_classes()))],
        filters: cfg.test_filters.clone(),
        test_names: cfg.test_names.clone(),
    });

    let scala_compiler_classpath = v
        .scala
        .as_ref()
        .and_then(|s| tc.boot(&format!("scala-compiler@{}", s.full)).ok())
        .map(|jars| jars.iter().map(|p| java_path(p)).collect())
        .unwrap_or_default();

    let java = worker::java().map_err(internal)?;
    Ok(DebugSpec {
        mode: cfg.mode.to_string(),
        name: if is_test { format!("{}:test", v.id) } else { v.id.clone() },
        scala_version: v.scala.as_ref().map(|s| s.full.clone()),
        java_home: worker::java_home().map(|p| java_path(&p)),
        java_bin: java_path(&java.path),
        working_directory: java_path(&cfg.working_directory),
        env: cfg.env.clone(),
        jvm_options: cfg.jvm_options.clone(),
        main_class: cfg.main_class.clone(),
        arguments: cfg.arguments.clone(),
        runtime_classpath,
        test_runner_classpath,
        test_run,
        scala_compiler_classpath,
        modules,
        libraries,
        unmanaged_entries,
    })
}

impl Server {
    pub(super) fn stop_debug_sessions(&self) {
        let sessions: Vec<Arc<DebugSessionHandle>> = lock(&self.debug_sessions).drain().map(|(_, s)| s).collect();
        for s in sessions {
            s.stop();
        }
    }

    pub(super) fn stop_debug_sessions_for_request(&self, flag: &Arc<AtomicBool>) {
        let matched: Vec<Arc<DebugSessionHandle>> = {
            let mut sessions = lock(&self.debug_sessions);
            let ids: Vec<u64> =
                sessions.iter().filter(|(_, s)| Arc::ptr_eq(&s.request_flag, flag)).map(|(id, _)| *id).collect();
            ids.into_iter().filter_map(|id| sessions.remove(&id)).collect()
        };
        for s in matched {
            s.stop();
        }
    }

    fn stopping(&self, flag: &Arc<AtomicBool>) -> bool {
        flag.load(Ordering::SeqCst) || self.shutdown.load(Ordering::SeqCst) || self.exiting.load(Ordering::SeqCst)
    }

    fn resolve_tool_jars(&self, model: &Model, deps: &[String]) -> Result<Vec<PathBuf>, String> {
        {
            let cache = lock(&self.debug_tool_cache);
            if let Some(paths) = cache.get(deps)
                && paths.iter().all(|p| p.is_file())
            {
                return Ok(paths.clone());
            }
        }
        let (mut repos, machine) = install::repositories(&model.ws).map_err(|e| e.to_string())?;
        add_debug_central(&mut repos, machine);
        let req = ResolveRequest::helpers(deps, true).map_err(|e| e.to_string())?;
        let host = scpm_jvm::jdk::host().system.clone();
        let cache_dir = scpm_fs::cache::cache_dir();
        let results = scpm_resolve::resolver::Resolver::shared()
            .resolve(machine, &[&req], std::slice::from_ref(&host), model.lock.jdk(), &repos, &cache_dir)
            .map_err(|e| e.to_string())?;
        let resolution = results.into_iter().next().ok_or("resolver returned no result")??;
        let mut paths = Vec::new();
        for art in resolution.artifacts() {
            if !paths.contains(&art.file) {
                paths.push(art.file.clone());
            }
        }
        lock(&self.debug_tool_cache).insert(deps.to_vec(), paths.clone());
        Ok(paths)
    }

    fn debug_adapter_classpath(&self, model: &Model) -> Result<Vec<PathBuf>, String> {
        let worker_jar = worker::helper_jar(Helper::CompileWorker).map_err(|e| e.to_string())?;
        let mut cp = vec![worker_jar];
        cp.extend(self.resolve_tool_jars(model, &debug_adapter_deps())?);
        Ok(cp)
    }

    pub(super) fn debug_session_start(
        self: &Arc<Self>,
        params: &Value,
        key: &str,
        flag: &Arc<AtomicBool>,
    ) -> Rpc<Value> {
        let origin = params.get("originId").cloned().unwrap_or(Value::Null);
        let initial_model = self.model_fresh()?;
        let initial_cfg = parse_launch_config(&initial_model, params)?;

        let model = if initial_cfg.mode != "attach" {
            let is_test = initial_cfg.mode == "test" || initial_cfg.target.test;
            let mut compiled_model: Option<Arc<Model>> = None;
            let status = self.build(key, flag, &origin, "compile", |b| {
                compiled_model = Some(b.model.clone());
                let mut target_set = BTreeSet::new();
                target_set.insert(initial_cfg.target.variant.clone());
                let scope = compile::Scope { tests: is_test, runtime: true };
                compile::compile(b.tc, &b.model.graph, &target_set, scope, b.handle).map_err(|e| e.to_string())
            })?;
            if flag.load(Ordering::SeqCst) || status == STATUS_CANCELLED {
                return Err((REQUEST_CANCELLED, "request cancelled".into()));
            }
            if status != STATUS_OK {
                return Err((INTERNAL_ERROR, "compilation failed before starting debug session".into()));
            }
            compiled_model.ok_or_else(|| internal("build did not produce a model"))?
        } else {
            initial_model
        };

        let cfg = parse_launch_config(&model, params)?;
        let tc = Toolchain::new(&model.ws, &model.lock).map_err(internal)?;
        let spec = build_debug_spec(&model, &tc, &cfg)?;
        let spec_json = serde_json::to_string(&spec).map_err(internal)?;

        let adapter_cp = self.debug_adapter_classpath(&model).map_err(internal)?;
        if self.stopping(flag) {
            return Err((REQUEST_CANCELLED, "request cancelled".into()));
        }

        let cp_str = adapter_cp.iter().map(|p| java_path(p)).collect::<Vec<_>>().join(scpm_jvm::jdk::CLASSPATH_SEP);
        let java = worker::java().map_err(internal)?;
        let mut cmd = StdCommand::new(&java.path);
        cmd.arg("-Djava.net.preferIPv4Stack=true")
            .arg("-cp")
            .arg(cp_str)
            .arg("scpm.debug.DebugMain")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        let mut child = cmd.spawn().map_err(|e| internal(format!("cannot start debug adapter: {e}")))?;
        let pid = child.id();
        let stdin = child.stdin.take().expect("piped");
        let stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");

        let session_id = self.next_debug_session.fetch_add(1, Ordering::Relaxed) + 1;
        let exited = Arc::new(AtomicBool::new(false));
        let handle = Arc::new(DebugSessionHandle {
            id: session_id,
            request_flag: flag.clone(),
            pid,
            stdin: Mutex::new(Some(stdin)),
            stopped: AtomicBool::new(false),
            exited: exited.clone(),
            lifecycle: Mutex::new(()),
        });

        struct StartGuard<'a> {
            server: &'a Server,
            session_id: u64,
            handle: Arc<DebugSessionHandle>,
            unwaited_child: Option<std::process::Child>,
            active: bool,
        }
        impl Drop for StartGuard<'_> {
            fn drop(&mut self) {
                if !self.active {
                    return;
                }
                lock(&self.server.debug_sessions).remove(&self.session_id);
                if let Some(mut child) = self.unwaited_child.take() {
                    self.handle.stopped.store(true, Ordering::SeqCst);
                    drop(lock(&self.handle.stdin).take());
                    let _lifecycle = lock(&self.handle.lifecycle);
                    if !self.handle.exited.load(Ordering::SeqCst) {
                        worker::kill_process_group(self.handle.pid);
                        let _ = child.wait();
                        self.handle.exited.store(true, Ordering::SeqCst);
                    }
                } else {
                    self.handle.stop();
                }
            }
        }
        let mut guard =
            StartGuard { server: self, session_id, handle: handle.clone(), unwaited_child: Some(child), active: true };

        {
            let mut sessions = lock(&self.debug_sessions);
            if self.stopping(flag) {
                return Err((REQUEST_CANCELLED, "request cancelled".into()));
            }
            sessions.insert(session_id, handle.clone());
        }

        {
            let mut stdin_guard = lock(&handle.stdin);
            if let Some(w) = stdin_guard.as_mut()
                && let Err(e) = writeln!(w, "{spec_json}").and_then(|()| w.flush())
            {
                drop(stdin_guard);
                return Err(internal(format!("failed to send debug spec: {e}")));
            }
        }

        let mut child = guard.unwaited_child.take().expect("child still owned until reader thread starts");
        let (listen_tx, listen_rx) = mpsc::channel::<Result<String, String>>();
        {
            let server = self.clone();
            let model = model.clone();
            let handle = handle.clone();
            let exited = exited.clone();
            let listen_tx = listen_tx.clone();
            let origin = origin.clone();
            std::thread::spawn(move || {
                let mut sent_listening = false;
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    if let Ok(ev) = serde_json::from_str::<AdapterEvent>(&line) {
                        match ev {
                            AdapterEvent::Listening { uri } => {
                                if !sent_listening {
                                    sent_listening = true;
                                    let _ = listen_tx.send(Ok(uri));
                                }
                            }
                            AdapterEvent::Log { level, message } => {
                                let kind = match level.as_str() {
                                    "error" => MSG_ERROR,
                                    "warn" | "warning" => MSG_WARNING,
                                    "info" => MSG_INFO,
                                    _ => MSG_LOG,
                                };
                                server.log_message(kind, message, Some(&origin));
                            }
                        }
                    } else if let Ok(req) = serde_json::from_str::<AdapterResolveRequest>(&line) {
                        let resp = match server.resolve_tool_jars(&model, &req.deps) {
                            Ok(paths) => AdapterResolveResponse {
                                id: req.id,
                                jars: paths.iter().map(|p| java_path(p)).collect(),
                                error: None,
                            },
                            Err(e) => AdapterResolveResponse { id: req.id, jars: Vec::new(), error: Some(e) },
                        };
                        if let Ok(resp_json) = serde_json::to_string(&resp)
                            && let Some(w) = lock(&handle.stdin).as_mut()
                        {
                            let _ = writeln!(w, "{resp_json}");
                            let _ = w.flush();
                        }
                    } else {
                        server.log_message(MSG_LOG, line, Some(&origin));
                    }
                }
                if !sent_listening {
                    let _ = listen_tx.send(Err("debug adapter exited before listening".into()));
                }
                {
                    // Serialize process-group signals against `child.wait()` so `stop()` cannot
                    // signal a recycled PID after reaping.
                    let _lifecycle = lock(&handle.lifecycle);
                    worker::kill_process_group(handle.pid);
                    let _ = child.wait();
                    exited.store(true, Ordering::SeqCst);
                }
                lock(&server.debug_sessions).remove(&handle.id);
            });
        }
        {
            let server = self.clone();
            let origin = origin.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stderr).lines() {
                    let Ok(line) = line else { break };
                    if !line.trim().is_empty() {
                        server.log_message(MSG_LOG, line, Some(&origin));
                    }
                }
            });
        }

        let deadline = Instant::now() + LISTENING_TIMEOUT;
        let uri = loop {
            if self.stopping(flag) {
                return Err((REQUEST_CANCELLED, "request cancelled".into()));
            }
            match listen_rx.recv_timeout(Duration::from_millis(50)) {
                Ok(Ok(uri)) => break uri,
                Ok(Err(e)) => return Err((INTERNAL_ERROR, e)),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err((INTERNAL_ERROR, "debug adapter stopped unexpectedly".into()));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if Instant::now() >= deadline {
                        return Err((INTERNAL_ERROR, "timed out waiting for debug adapter to listen".into()));
                    }
                }
            }
        };

        if self.stopping(flag) {
            return Err((REQUEST_CANCELLED, "request cancelled".into()));
        }
        guard.active = false;
        Ok(json!({"uri": uri}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bsp::model::test_model;

    #[test]
    fn debugger_fallback_avoids_workspace_repository_ids() {
        let machine = scpm_resolve::machine::Machine::none();
        let mut repos = vec![
            Repo { url: "https://internal.example/".into(), ..Repo::central() },
            Repo { id: "debug-central-1".into(), url: "https://other.example/".into(), ..Repo::central() },
        ];
        add_debug_central(&mut repos, &machine);
        add_debug_central(&mut repos, &machine);
        assert_eq!(repos.len(), 3);
        assert_eq!(repos[2].id, "debug-central-2");
        assert_eq!(repos[2].url, repo::CENTRAL_URL);
    }

    #[test]
    fn test_launch_config_prefers_test_target_and_uses_display_root() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src/test/scala");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(dir.path().join("scpm.yaml"), "name: demo\nscala: \"3.9.0\"\n").unwrap();
        std::fs::write(src_dir.join("MainSuite.scala"), "class MainSuite\n").unwrap();

        let (mut model, _) = test_model(dir.path());
        let display_link = dir.path().join("client-link");
        model.display_root = display_link.clone();
        let main_uri = model.uri("demo@jvm-3", false).expect("main target").clone();
        let test_uri = model.uri("demo@jvm-3", true).expect("test target").clone();

        let suites_cfg = parse_launch_config(
            &model,
            &json!({
                "targets": [{"uri": main_uri}, {"uri": test_uri}],
                "dataKind": "scala-test-suites",
                "data": ["MainSuite"]
            }),
        )
        .unwrap();
        assert_eq!(suites_cfg.mode, "test");
        assert!(suites_cfg.target.test);
        assert_eq!(suites_cfg.target.uri, test_uri);
        assert_eq!(suites_cfg.test_filters, vec!["MainSuite"]);
        assert!(suites_cfg.working_directory.starts_with(&display_link));

        let selection_cfg = parse_launch_config(
            &model,
            &json!({
                "targets": [{"uri": main_uri}, {"uri": test_uri}],
                "dataKind": "scala-test-suites-selection",
                "data": {"suites": [{"className": "MainSuite", "tests": ["works"]}]}
            }),
        )
        .unwrap();
        assert_eq!(selection_cfg.mode, "test");
        assert!(selection_cfg.target.test);
        assert_eq!(selection_cfg.target.uri, test_uri);
        assert_eq!(selection_cfg.test_filters, vec!["MainSuite"]);
        assert_eq!(selection_cfg.test_names, vec!["works"]);
        assert!(selection_cfg.working_directory.starts_with(&display_link));

        let multi_suites_cfg = parse_launch_config(
            &model,
            &json!({
                "targets": [{"uri": test_uri}],
                "dataKind": "scala-test-suites",
                "data": ["app.MainSuite", "app.ExtraSuite"]
            }),
        )
        .unwrap();
        assert_eq!(multi_suites_cfg.test_filters, vec!["app.MainSuite", "app.ExtraSuite"]);
        assert!(multi_suites_cfg.test_names.is_empty());

        let multi_selection_whole = parse_launch_config(
            &model,
            &json!({
                "targets": [{"uri": test_uri}],
                "dataKind": "scala-test-suites-selection",
                "data": {"suites": [{"className": "app.MainSuite", "tests": []}, {"className": "app.ExtraSuite", "tests": []}]}
            }),
        )
        .unwrap();
        assert_eq!(multi_selection_whole.test_filters, vec!["app.MainSuite", "app.ExtraSuite"]);
        assert!(multi_selection_whole.test_names.is_empty());

        let empty_selection = parse_launch_config(
            &model,
            &json!({
                "targets": [{"uri": test_uri}],
                "dataKind": "scala-test-suites-selection",
                "data": {"suites": []}
            }),
        )
        .unwrap();
        assert!(empty_selection.test_filters.is_empty());
        assert!(empty_selection.test_names.is_empty());
    }
}
