use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use serde_json::{Value, json};

use scpm_api::{BuildPlan, BuildRequest, CommandError, compile_error};
use scpm_build::compile;
use scpm_build::report::{Event, TaskStatus};
use scpm_build::session::BuildSession;
use scpm_build::testing::{self, CancelToken};
use scpm_build::toolchain::Toolchain;
use scpm_model::filter;
use scpm_model::graph::Graph;
use scpm_model::lockfile::ClasspathKind;
use scpm_model::workspace::{self, Workspace};
use scpm_resolve::install;

use super::protocol::send_message;
use super::{DEFAULT_MAX_ITEMS, MAX_MESSAGE, Progress, Server, ToolError};

fn add_build_messages(doc: &mut Value, warnings: &[String], test_dep_notice: Option<String>) {
    if !warnings.is_empty() {
        doc["warnings"] = json!(warnings);
    }
    if let Some(note) = test_dep_notice {
        doc["notes"] = json!([note]);
    }
}

impl From<scpm_api::PreparationError> for ToolError {
    fn from(failure: scpm_api::PreparationError) -> Self {
        let error = CommandError::from(failure.error);
        let mut doc = json!({"error": error});
        add_build_messages(&mut doc, &failure.warnings, failure.test_dep_notice);
        ToolError { partial: Some(doc), ..error.into() }
    }
}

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
            "compile" => self.compile(&args, progress, cancelled),
            "test" => self.test(&args, progress, cancelled, test_cancel),
            "diagnostics" => self.diagnostics(&args),
            "why" => self.why(&args),
            "classpath" => self.classpath(&args),
            "add_dependency" => self.add_dependency(&args, cancelled),
            "remove_dependency" => self.remove_dependency(&args, cancelled),
            "update" => self.update(&args, cancelled),
            "outdated" => self.outdated(&args, cancelled),
            _ => Err(ToolError::usage(format!("unknown tool `{name}`"))),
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
        let request =
            scpm_api::InstallRequest { frozen: args["frozen"].as_bool().unwrap_or(false), ..Default::default() };
        let report = scpm_api::install(&self.start, request)?;
        Ok(serde_json::to_value(report.summary)?)
    }

    /// Runs `body` with a quiet reporter and the shared worker, returning the compact summary.
    fn build<F>(
        &self,
        args: &Value,
        request: BuildRequest,
        progress: Progress,
        cancelled: &AtomicBool,
        body: F,
    ) -> Result<Value, ToolError>
    where
        F: FnOnce(&Toolchain, &Graph, &BTreeSet<String>, &mut BuildSession) -> Result<bool, CommandError>,
    {
        let plan = BuildPlan::select(&self.start, &string_array(args, "targets"))?;
        let build = plan.prepare(request, Some(cancelled))?;
        let summary = &build.install.summary;
        let Some(mut session) =
            BuildSession::shared(plan.root(), request.command(), &self.slot, cancelled).map_err(compile_error)?
        else {
            // The protocol suppresses responses to cancelled requests.
            return Err(CommandError::new("cancelled").into());
        };
        let reporter = session.reporter();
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
        for w in &summary.warnings {
            reporter.emit(Event::Log { task: "workspace".into(), level: "warn".into(), message: w.clone() });
        }
        let result = Toolchain::new(build.workspace, &build.lock)
            .map_err(compile_error)
            .and_then(|tc| body(&tc, build.graph, build.selected, &mut session));
        let outcome = session.finish(result);
        let mut doc = compact(outcome.summary(), max_items(args));
        add_build_messages(&mut doc, &summary.warnings, build.test_dep_notice);
        if !summary.notices.is_empty() {
            doc["notices"] = json!(summary.notices);
        }
        match outcome.result {
            Ok(_) => Ok(doc),
            Err(error) => Err(ToolError { partial: Some(doc), ..error.into() }),
        }
    }

    fn compile(&self, args: &Value, progress: Progress, cancelled: &AtomicBool) -> Result<Value, ToolError> {
        let tests = args["tests"].as_bool().unwrap_or(false);
        let request = BuildRequest::Compile { tests, frozen: false };
        self.build(args, request, progress, cancelled, |tc, graph, selected, session| {
            compile::compile(tc, graph, selected, compile::Scope { tests, runtime: false }, &session.worker(tc))
                .map_err(compile_error)
        })
    }

    fn test(
        &self,
        args: &Value,
        progress: Progress,
        cancelled: &AtomicBool,
        cancel: &CancelToken,
    ) -> Result<Value, ToolError> {
        let suites = string_array(args, "suites");
        let tests = string_array(args, "tests");
        let suite_parallelism = match args.get("suiteParallelism").and_then(Value::as_u64) {
            Some(0) => return Err(ToolError::usage("`suiteParallelism` must be at least 1")),
            Some(n) if n > i32::MAX as u64 => {
                return Err(ToolError::usage(format!("`suiteParallelism` must be at most {}", i32::MAX)));
            }
            Some(n) => Some(n as u32),
            None => None,
        };
        let opts = testing::TestOptions {
            filters: suites,
            test_names: tests,
            framework_args: string_array(args, "frameworkArgs"),
            suite_parallelism,
            timeout: Some(std::time::Duration::from_secs(
                args["timeoutSeconds"].as_u64().unwrap_or(testing::DEFAULT_TEST_TIMEOUT_SECS),
            ))
            .filter(|d| !d.is_zero()),
            ..Default::default()
        };
        let request = BuildRequest::Test { preview: false, frozen: false };
        self.build(args, request, progress, cancelled, |tc, graph, selected, session| match testing::compile_and_test(
            tc, graph, selected, &opts, session, cancel, None,
        )
        .map_err(compile_error)?
        {
            testing::CompileAndTestOutcome::Passed | testing::CompileAndTestOutcome::NoTests => Ok(true),
            testing::CompileAndTestOutcome::Failed => Ok(false),
            testing::CompileAndTestOutcome::NoFilteredMatch => {
                Err(CommandError::new("no tests matched `suites` / `tests`"))
            }
        })
    }

    /// Current diagnostics of every compiled task (persisted per task), ranked and paged.
    fn diagnostics(&self, args: &Value) -> Result<Value, ToolError> {
        let request = scpm_api::DiagnosticsRequest { file: args["file"].as_str() };
        let report = scpm_api::diagnostics(&self.start, request)?;
        let total = report.diagnostics.len();
        let offset = args["offset"].as_u64().unwrap_or(0) as usize;
        let max = max_items(args);
        let with_actions = args["withActions"].as_bool().unwrap_or(false);
        let page: Vec<_> = report
            .diagnostics
            .into_iter()
            .skip(offset)
            .take(max)
            .map(|mut d| {
                d.rendered = None;
                if !with_actions {
                    d.actions.clear();
                }
                if let Some(short) = truncate_message(&d.message) {
                    d.message = short;
                }
                d
            })
            .collect();
        let next = offset.saturating_add(page.len());
        let mut doc = json!({"diagnostics": page, "total": total, "nextOffset": (next < total).then_some(next)});
        if !report.warnings.is_empty() {
            doc["warnings"] = json!(report.warnings);
        }
        Ok(doc)
    }

    fn why(&self, args: &Value) -> Result<Value, ToolError> {
        let (ws, graph) = self.load()?;
        let artifact = args["artifact"].as_str().unwrap_or_default();
        let selected: Vec<String> = self.select(&ws, &graph, args)?.into_iter().collect();
        let installed = scpm_build::toolchain::ensure_without_restore(&ws, &graph, false, None)?;
        let mut report = crate::why::why(&ws, &graph, &installed.lock, artifact, &selected, false)?;
        report.notices.extend(installed.outside_note);
        report.warnings.splice(0..0, ws.warnings);
        Ok(serde_json::to_value(report)?)
    }

    fn classpath(&self, args: &Value) -> Result<Value, ToolError> {
        let (ws, graph) = self.load()?;
        let target = args["target"].as_str().unwrap_or_default();
        let selected = filter::select(&ws, &graph, &[target.to_string()], &self.start.canonicalize()?)?;
        let [id] = selected.iter().collect::<Vec<_>>()[..] else {
            return Err(ToolError::usage(format!("`{target}` matches {} variants; name one", selected.len())));
        };
        let kind: ClasspathKind = args["kind"].as_str().unwrap_or("compile").parse().map_err(ToolError::usage)?;
        let lock = scpm_build::toolchain::ensure(&ws, &graph, false)?.lock;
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
            scope: args["scope"].as_str().map(str::parse).transpose().map_err(ToolError::usage)?,
            catalog: args["catalog"].as_str().map(str::to_string),
            variant: args["variant"].as_str().map(str::to_string),
            no_install: args["noInstall"].as_bool().unwrap_or(false),
            dry_run: args["dryRun"].as_bool().unwrap_or(false),
            cancel: Some(cancelled.clone()),
        };
        let mut report = crate::deps::add(&self.start, &opts)?;
        scpm_ide::ide::refresh_for_report(report.refresh.take(), report.install.as_mut(), &mut report.warnings);
        Ok(serde_json::to_value(report)?)
    }

    fn remove_dependency(&self, args: &Value, cancelled: &Arc<AtomicBool>) -> Result<Value, ToolError> {
        let opts = crate::deps::RemoveOptions {
            dependencies: string_array(args, "dependencies"),
            filter: string_array(args, "targets"),
            scope: args["scope"].as_str().map(str::parse).transpose().map_err(ToolError::usage)?,
            variant: args["variant"].as_str().map(str::to_string),
            prune_catalog: args["pruneCatalog"].as_bool().unwrap_or(false),
            no_install: args["noInstall"].as_bool().unwrap_or(false),
            dry_run: args["dryRun"].as_bool().unwrap_or(false),
            cancel: Some(cancelled.clone()),
        };
        let mut report = crate::deps::remove(&self.start, &opts)?;
        scpm_ide::ide::refresh_for_report(report.refresh.take(), report.install.as_mut(), &mut report.warnings);
        Ok(serde_json::to_value(report)?)
    }

    fn update(&self, args: &Value, cancelled: &Arc<AtomicBool>) -> Result<Value, ToolError> {
        let scheme = args["scheme"].as_str().and_then(scpm_model::version_scheme::parse_scheme);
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
        scpm_ide::ide::refresh_for_report(report.refresh.take(), report.install.as_mut(), &mut report.warnings);
        Ok(serde_json::to_value(report)?)
    }

    fn outdated(&self, args: &Value, cancelled: &Arc<AtomicBool>) -> Result<Value, ToolError> {
        let scheme = args["scheme"].as_str().and_then(scpm_model::version_scheme::parse_scheme);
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
        // The reporter already ranked the full diagnostics in the same order as the cache query.
        let more = items.len().saturating_sub(max);
        items.truncate(max);
        // Quick-fix actions are bulky; `diagnostics` with `withActions` returns them.
        for d in items.iter_mut() {
            if let Some(o) = d.as_object_mut() {
                o.remove("actions");
            }
            if let Some(short) = d["message"].as_str().and_then(truncate_message) {
                d["message"] = short.into();
            }
        }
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
