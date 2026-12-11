use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use serde_json::{Value, json};

use crate::compile::{self, Toolchain, WorkerHandle};
use crate::filter;
use crate::graph::Graph;
use crate::install::{self, ClasspathKind};
use crate::report::{Event, Mode, Reporter, TaskStatus};
use crate::testing::{self, CancelToken};
use crate::workspace::{self, Workspace};

use super::protocol::send_message;
use super::{DEFAULT_MAX_ITEMS, MAX_MESSAGE, Progress, Server, ToolError, tool_error};

impl Server {
    pub(super) fn run_tool(
        &self,
        name: &str,
        args: &Value,
        progress: Option<Value>,
        cancelled: &Arc<AtomicBool>,
        test_cancel: &CancelToken,
    ) -> Result<Value, ToolError> {
        let args = args.clone();
        let progress = progress.filter(|_| !cancelled.load(Ordering::SeqCst)).map(|t| (t, cancelled.clone()));
        match name {
            "ls" => self.ls(&args),
            "graph" => self.graph(&args),
            "config" => self.config(&args),
            "install" => self.install(&args),
            "compile" => self.compile(&args, progress),
            "test" => self.test(&args, progress, test_cancel),
            "diagnostics" => self.diagnostics(&args),
            "why" => self.why(&args),
            "classpath" => self.classpath(&args),
            "add_dependency" => self.add_dependency(&args, cancelled),
            "remove_dependency" => self.remove_dependency(&args, cancelled),
            "update" => self.update(&args, cancelled),
            "outdated" => self.outdated(&args, cancelled),
            _ => Err(tool_error(format!("unknown tool `{name}`"))),
        }
    }

    fn load(&self) -> Result<(Workspace, Graph), ToolError> {
        let ws = workspace::load(&self.start)?;
        let graph = Graph::build(&ws)?;
        Ok((ws, graph))
    }

    fn select(&self, ws: &Workspace, graph: &Graph, args: &Value) -> Result<BTreeSet<String>, ToolError> {
        let selectors = string_array(args, "targets");
        let here = self.start.canonicalize()?;
        Ok(filter::select(ws, graph, &selectors, &here)?)
    }

    pub(super) fn ls(&self, args: &Value) -> Result<Value, ToolError> {
        let (ws, graph) = self.load()?;
        let selected = self.select(&ws, &graph, args)?;
        let variants: Vec<Value> = ws
            .modules
            .iter()
            .flat_map(|m| {
                m.variants.iter().filter(|v| selected.contains(&v.id)).map(move |v| json!({"id": v.id, "dir": m.dir}))
            })
            .collect();
        let mut doc = json!({ "variants": variants });
        if !ws.warnings.is_empty() {
            doc["warnings"] = json!(ws.warnings);
        }
        Ok(doc)
    }

    fn graph(&self, args: &Value) -> Result<Value, ToolError> {
        let (ws, graph) = self.load()?;
        let selected = self.select(&ws, &graph, args)?;
        let order: Vec<&String> = graph.order.iter().filter(|id| selected.contains(*id)).collect();
        let edges: Vec<_> =
            graph.edges.iter().filter(|e| selected.contains(&e.from) && selected.contains(&e.to)).collect();
        let mut doc = json!({"order": order, "edges": edges});
        if !ws.warnings.is_empty() {
            doc["warnings"] = json!(ws.warnings);
        }
        Ok(doc)
    }

    fn config(&self, args: &Value) -> Result<Value, ToolError> {
        let (ws, graph) = self.load()?;
        let selected = self.select(&ws, &graph, args)?;
        let mut doc = json!({ "variants": ws.variants().filter(|v| selected.contains(&v.id)).collect::<Vec<_>>() });
        if !ws.warnings.is_empty() {
            doc["warnings"] = json!(ws.warnings);
        }
        Ok(doc)
    }

    fn install(&self, args: &Value) -> Result<Value, ToolError> {
        let (ws, graph) = self.load()?;
        let frozen = args["frozen"].as_bool().unwrap_or(false);
        let mut summary = install::install(
            &ws,
            &graph,
            // An explicit install, as `scpm install` is: it may move the lock to the current
            // default system set.
            install::InstallOptions { frozen: frozen || install::in_ci(), upgrade_systems: true, ..Default::default() },
        )?;
        summary.warnings.splice(0..0, ws.warnings);
        Ok(serde_json::to_value(summary)?)
    }

    /// Runs `body` with a quiet reporter and the shared worker, returning the compact summary.
    fn build<F>(&self, args: &Value, command: &str, progress: Progress, body: F) -> Result<Value, ToolError>
    where
        F: FnOnce(&Toolchain, &Graph, &BTreeSet<String>, &WorkerHandle, &Arc<Reporter>) -> Result<bool, String>,
    {
        let (ws, graph) = self.load()?;
        let selected = self.select(&ws, &graph, args)?;
        let (lock, _) = install::ensure(&ws, &graph, false)?;
        let millis = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
        let run = format!("{millis}-{}-mcp", std::process::id());
        let reporter = Arc::new(Reporter::new(Mode::Quiet, &ws.root, &run));
        if let Some((token, cancelled)) = progress {
            let out = self.out.clone();
            let done = AtomicU64::new(0);
            reporter.set_listener(move |event| {
                // No progress for a cancelled request: the client has already moved on.
                if cancelled.load(Ordering::SeqCst) {
                    return;
                }
                if let Event::TaskEnd { task, status, .. } = event {
                    let n = done.fetch_add(1, Ordering::Relaxed) + 1;
                    let status = serde_json::to_value(status).unwrap_or_default();
                    let msg = json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {
                        "progressToken": token, "progress": n, "message": format!("{task}: {}", status.as_str().unwrap_or("")),
                    }});
                    send_message(&out, &msg);
                }
            });
        }
        reporter.emit(Event::RunStart { run, command: command.into() });
        for w in &ws.warnings {
            reporter.emit(Event::Log { task: "workspace".into(), level: "warn".into(), message: w.clone() });
        }
        let started = Instant::now();
        // Like the CLI, hold the workspace lock while building, so another scpm command (or
        // server) doesn't write the same outputs; released before the next call.
        let result = compile::workspace_lock(&ws.root).map_err(|e| e.to_string()).and_then(|_guard| {
            let tc = Toolchain::new(&ws, &lock).map_err(|e| e.to_string())?;
            let handle = WorkerHandle::shared(&tc, reporter.clone(), self.slot.clone(), false);
            let result = body(&tc, &graph, &selected, &handle, &reporter);
            handle.shutdown();
            result
        });
        let (ok, error) = match &result {
            Ok(ok) => (*ok, None),
            Err(e) => (false, Some(crate::report::RunError::new(e.as_str()))),
        };
        let mut doc = compact(
            reporter.finish(command, ok, started.elapsed().as_millis() as u64, error.as_ref()),
            max_items(args),
        );
        if !ws.warnings.is_empty() {
            doc["warnings"] = json!(ws.warnings);
        }
        match result {
            Ok(_) => Ok(doc),
            Err(message) => Err(ToolError { message, partial: Some(doc) }),
        }
    }

    fn compile(&self, args: &Value, progress: Progress) -> Result<Value, ToolError> {
        let tests = args["tests"].as_bool().unwrap_or(false);
        self.build(args, "compile", progress, |tc, graph, selected, handle, _| {
            compile::compile(tc, graph, selected, compile::Scope { tests, runtime: false }, handle)
                .map_err(|e| e.to_string())
        })
    }

    fn test(&self, args: &Value, progress: Progress, cancel: &CancelToken) -> Result<Value, ToolError> {
        let suites = string_array(args, "suites");
        let tests = string_array(args, "tests");
        let filtered = !suites.is_empty() || !tests.is_empty();
        let opts = testing::TestOptions {
            filters: suites,
            test_names: tests,
            timeout: Some(std::time::Duration::from_secs(args["timeoutSeconds"].as_u64().unwrap_or(1800)))
                .filter(|d| !d.is_zero()),
            ..Default::default()
        };
        self.build(args, "test", progress, |tc, graph, selected, handle, reporter| {
            // As in the CLI: clear every selected variant's report first, so a run that fails
            // before its tests start can't leave a stale passing one.
            let all: Vec<_> = selected.iter().filter_map(|id| tc.ws.variant(id)).collect();
            testing::clear_reports(tc, &all);
            let variants = testing::with_tests(tc, selected).map_err(|e| e.to_string())?;
            let runner_cp = if variants.is_empty() {
                Vec::new()
            } else {
                testing::runner_classpath(tc).map_err(|e| e.to_string())?
            };
            let scope = compile::Scope { tests: true, runtime: true };
            if !compile::compile(tc, graph, selected, scope, handle).map_err(|e| e.to_string())? {
                return Ok(false);
            }
            // As in the CLI: nothing to run is fine unless filters asked for tests.
            if variants.is_empty() {
                return if filtered { Err("no tests matched `suites` / `tests`".into()) } else { Ok(true) };
            }
            let ok = testing::run_tests(tc, &variants, &runner_cp, &opts, reporter, cancel);
            if filtered && reporter.tests_run() == 0 {
                return Err("no tests matched `suites` / `tests`".into());
            }
            Ok(ok)
        })
    }

    /// Current diagnostics of every compiled task (persisted per task), ranked and paged.
    fn diagnostics(&self, args: &Value) -> Result<Value, ToolError> {
        let ws = workspace::load(&self.start)?;
        let file = args["file"].as_str();
        let mut diags: Vec<Value> = Vec::new();
        for entry in std::fs::read_dir(ws.root.join(".scpm/out")).into_iter().flatten().flatten() {
            for name in ["fingerprint.diagnostics.json", "test-fingerprint.diagnostics.json"] {
                let Ok(bytes) = std::fs::read(entry.path().join(name)) else { continue };
                let Ok(list) = serde_json::from_slice::<Vec<Value>>(&bytes) else { continue };
                diags.extend(list.into_iter().filter(|d| {
                    file.is_none_or(|f| d["file"].as_str().is_some_and(|df| df == f || df.ends_with(&format!("/{f}"))))
                }));
            }
        }
        let total = diags.len();
        let mut diags = rank_diagnostics(diags);
        let offset = args["offset"].as_u64().unwrap_or(0) as usize;
        let max = max_items(args);
        let with_actions = args["withActions"].as_bool().unwrap_or(false);
        let page: Vec<Value> = diags
            .drain(..)
            .skip(offset)
            .take(max)
            .map(|mut d| {
                if let Some(o) = d.as_object_mut() {
                    o.remove("rendered");
                    if !with_actions {
                        o.remove("actions");
                    }
                }
                d
            })
            .collect();
        let mut doc =
            json!({"diagnostics": page, "total": total, "nextOffset": (offset + max < total).then_some(offset + max)});
        if !ws.warnings.is_empty() {
            doc["warnings"] = json!(ws.warnings);
        }
        Ok(doc)
    }

    fn why(&self, args: &Value) -> Result<Value, ToolError> {
        let (ws, graph) = self.load()?;
        let artifact = args["artifact"].as_str().unwrap_or_default();
        let selected: Vec<String> = self.select(&ws, &graph, args)?.into_iter().collect();
        let (lock, _, _) = install::ensure_without_restore(&ws, &graph, false, None)?;
        let host = &crate::system::host().system;
        let mut report = crate::why::why(&ws, &graph, &lock, artifact, &selected, host)?;
        report.warnings.splice(0..0, ws.warnings);
        Ok(serde_json::to_value(report)?)
    }

    fn classpath(&self, args: &Value) -> Result<Value, ToolError> {
        let (ws, graph) = self.load()?;
        let target = args["target"].as_str().unwrap_or_default();
        let selected = filter::select(&ws, &graph, &[target.to_string()], &self.start.canonicalize()?)?;
        let [id] = selected.iter().collect::<Vec<_>>()[..] else {
            return Err(tool_error(format!("`{target}` matches {} variants; name one", selected.len())));
        };
        let kind = match args["kind"].as_str().unwrap_or("compile") {
            "runtime" => ClasspathKind::Runtime,
            "test-compile" => ClasspathKind::TestCompile,
            "test-runtime" => ClasspathKind::TestRuntime,
            _ => ClasspathKind::Compile,
        };
        let (lock, _) = install::ensure(&ws, &graph, false)?;
        let mut doc = json!({ "paths": install::classpath_files(&ws, &lock, id, kind)? });
        if !ws.warnings.is_empty() {
            doc["warnings"] = json!(ws.warnings);
        }
        Ok(doc)
    }

    fn add_dependency(&self, args: &Value, cancelled: &Arc<AtomicBool>) -> Result<Value, ToolError> {
        let opts = crate::deps::AddOptions {
            dependencies: string_array(args, "dependencies"),
            filter: string_array(args, "targets"),
            scope: args["scope"].as_str().map(str::parse).transpose()?,
            catalog: args["catalog"].as_str().map(str::to_string),
            variant: args["variant"].as_str().map(str::to_string),
            no_install: args["noInstall"].as_bool().unwrap_or(false),
            dry_run: args["dryRun"].as_bool().unwrap_or(false),
            cancel: Some(cancelled.clone()),
        };
        let mut report = crate::deps::add(&self.start, &opts)?;
        crate::ide::refresh_for_report(report.refresh.take(), report.install.as_mut(), &mut report.warnings);
        Ok(serde_json::to_value(report)?)
    }

    fn remove_dependency(&self, args: &Value, cancelled: &Arc<AtomicBool>) -> Result<Value, ToolError> {
        let opts = crate::deps::RemoveOptions {
            dependencies: string_array(args, "dependencies"),
            filter: string_array(args, "targets"),
            scope: args["scope"].as_str().map(str::parse).transpose()?,
            variant: args["variant"].as_str().map(str::to_string),
            prune_catalog: args["pruneCatalog"].as_bool().unwrap_or(false),
            no_install: args["noInstall"].as_bool().unwrap_or(false),
            dry_run: args["dryRun"].as_bool().unwrap_or(false),
            cancel: Some(cancelled.clone()),
        };
        let mut report = crate::deps::remove(&self.start, &opts)?;
        crate::ide::refresh_for_report(report.refresh.take(), report.install.as_mut(), &mut report.warnings);
        Ok(serde_json::to_value(report)?)
    }

    fn update(&self, args: &Value, cancelled: &Arc<AtomicBool>) -> Result<Value, ToolError> {
        let scheme = args["scheme"].as_str().and_then(crate::version_scheme::parse_scheme);
        let opts = crate::deps::UpdateOptions {
            dependencies: string_array(args, "dependencies"),
            filter: string_array(args, "targets"),
            latest: args["latest"].as_bool().unwrap_or(false),
            pre: args["pre"].as_bool().unwrap_or(false),
            scheme,
            no_install: args["noInstall"].as_bool().unwrap_or(false),
            dry_run: args["dryRun"].as_bool().unwrap_or(false),
            cancel: Some(cancelled.clone()),
        };
        let mut report = crate::deps::update(&self.start, &opts)?;
        crate::ide::refresh_for_report(report.refresh.take(), report.install.as_mut(), &mut report.warnings);
        Ok(serde_json::to_value(report)?)
    }

    fn outdated(&self, args: &Value, cancelled: &Arc<AtomicBool>) -> Result<Value, ToolError> {
        let scheme = args["scheme"].as_str().and_then(crate::version_scheme::parse_scheme);
        let opts = crate::deps::OutdatedOptions {
            dependencies: string_array(args, "dependencies"),
            filter: string_array(args, "targets"),
            pre: args["pre"].as_bool().unwrap_or(false),
            scheme,
            cancel: Some(cancelled.clone()),
        };
        let report = crate::deps::outdated(&self.start, &opts)?;
        Ok(serde_json::to_value(report)?)
    }
}

fn string_array(args: &Value, key: &str) -> Vec<String> {
    args[key].as_array().into_iter().flatten().filter_map(|v| v.as_str().map(str::to_string)).collect()
}

fn max_items(args: &Value) -> usize {
    args["maxItems"].as_u64().map_or(DEFAULT_MAX_ITEMS, |n| n.max(1) as usize)
}

fn truncate_message(m: &str) -> Option<String> {
    if m.len() <= MAX_MESSAGE {
        return None;
    }
    let cut = m.char_indices().take_while(|(i, _)| *i < MAX_MESSAGE).last().map_or(0, |(i, c)| i + c.len_utf8());
    Some(format!("{}…", &m[..cut]))
}

/// Errors before warnings before info; messages shortened.
fn rank_diagnostics(mut diags: Vec<Value>) -> Vec<Value> {
    let rank = |d: &Value| match d["severity"].as_str() {
        Some("error") => 0,
        Some("warning") => 1,
        _ => 2,
    };
    diags.sort_by_key(rank);
    for d in &mut diags {
        if let Some(short) = d["message"].as_str().and_then(truncate_message) {
            d["message"] = short.into();
        }
    }
    diags
}

/// Keeps results token-frugal: tasks summarised to counts plus problems, ranked and capped
/// lists with counts of what was left out (design §9.3).
pub(super) fn compact(mut doc: Value, max: usize) -> Value {
    if let Some(tasks) = doc.get_mut("tasks").and_then(Value::as_array_mut) {
        let count = |s: TaskStatus| {
            let s = serde_json::to_value(s).unwrap_or_default();
            tasks.iter().filter(|t| t["status"] == s).count()
        };
        let (total, up_to_date, ok, skipped) =
            (tasks.len(), count(TaskStatus::UpToDate), count(TaskStatus::Ok), count(TaskStatus::Skipped));
        let mut problems: Vec<Value> =
            tasks.drain(..).filter(|t| !matches!(t["status"].as_str(), Some("upToDate" | "ok" | "skipped"))).collect();
        let more = problems.len().saturating_sub(max);
        problems.truncate(max);
        doc["tasks"] =
            json!({"total": total, "ok": ok, "upToDate": up_to_date, "skipped": skipped, "problems": problems});
        if more > 0 {
            doc["tasks"]["moreProblems"] = more.into();
        }
    }
    if let Some(items) = doc.get_mut("diagnostics").and_then(Value::as_array_mut) {
        // Quick-fix actions are bulky; `diagnostics` with `withActions` returns them.
        for d in items.iter_mut() {
            if let Some(o) = d.as_object_mut() {
                o.remove("actions");
            }
        }
        let ranked = rank_diagnostics(std::mem::take(items));
        let more = ranked.len().saturating_sub(max);
        doc["diagnostics"] = Value::Array(ranked.into_iter().take(max).collect());
        if more > 0 {
            doc["moreDiagnostics"] = more.into();
        }
    }
    if let Some(failures) = doc.pointer_mut("/tests/failures").and_then(Value::as_array_mut) {
        for f in failures.iter_mut() {
            if let Some(short) = f.pointer("/failure/message").and_then(Value::as_str).and_then(truncate_message) {
                f["failure"]["message"] = short.into();
            }
        }
        let extra = failures.len().saturating_sub(max);
        failures.truncate(max);
        if extra > 0 {
            doc["tests"]["moreFailures"] = extra.into();
        }
    }
    doc
}
