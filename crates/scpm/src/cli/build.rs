//! Build, compile, test, run, console, IDE, daemon, server, and worktree command handlers.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use super::args::{DaemonAction, IdeTarget, WorktreeAction};
use super::{Failure, render};
use scpm_build::compile;
use scpm_build::report::{Event, Mode, Reporter, RunError};
use scpm_build::testing;
use scpm_ide::ide;
use scpm_model::filter;
use scpm_model::graph::Graph;
use scpm_model::lockfile::Lockfile;
use scpm_model::workspace::{self, Workspace};
use scpm_resolve::install;

pub(super) fn compile(
    start: &Path,
    filter: &[String],
    json: bool,
    targets: Vec<String>,
    tests: bool,
    frozen: bool,
    use_daemon: bool,
) -> Result<(), Failure> {
    let (ws, graph) = super::load(start)?;
    if let Some(warning) = super::check_toolchain_jdk(&ws, frozen || scpm_fs::fs_util::in_ci())? {
        eprintln!("warning: {warning}");
    }
    if tests {
        super::maybe_print_test_dep_notice(&ws, json);
    }
    let mut selectors = filter.to_vec();
    selectors.extend(targets);
    let selected = filter::select(&ws, &graph, &selectors, &super::invocation_dir(start)?)?;
    let (lock, _) = super::ensure_installed(&ws, &graph, frozen)?;
    let _guard = compile::workspace_lock(&ws.root).map_err(|e| Failure::Command(e.to_string()))?;
    let started = std::time::Instant::now();
    let run_id = super::new_run_id();
    let reporter = Arc::new(Reporter::new(Mode::detect(json), &ws.root, &run_id));
    reporter.emit(Event::RunStart { run: run_id, command: "compile".into() });
    let result = compile::Toolchain::new(&ws, &lock).and_then(|tc| {
        report_helper_notice(scpm_jvm::helpers::Helper::CompileWorker);
        let handle = compile::WorkerHandle::with_daemon(&tc, reporter.clone(), use_daemon);
        let result = compile::compile(&tc, &graph, &selected, compile::Scope { tests, runtime: false }, &handle);
        handle.shutdown();
        result
    });
    let elapsed = started.elapsed().as_millis() as u64;
    match result {
        Ok(ok) => {
            reporter.finish("compile", ok, elapsed, None);
            if ok { Ok(()) } else { Err(Failure::Silent) }
        }
        // The reporter includes the error, so JSON output stays one document.
        Err(e) => {
            let err = run_error_from_compile(&e);
            reporter.finish("compile", false, elapsed, Some(&err));
            Err(Failure::Silent)
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn test(
    start: &Path,
    filter: &[String],
    json: bool,
    targets: Vec<String>,
    suites: Vec<String>,
    tests: Vec<String>,
    suite_parallelism: Option<u32>,
    timeout: Option<u64>,
    jvm_opts: Vec<String>,
    debug: Option<u16>,
    print_command: bool,
    frozen: bool,
    framework_args: Vec<String>,
    use_daemon: bool,
) -> Result<(), Failure> {
    let (ws, graph) = super::load(start)?;
    if let Some(warning) = super::check_toolchain_jdk(&ws, frozen || scpm_fs::fs_util::in_ci())? {
        eprintln!("warning: {warning}");
    }
    if !print_command {
        super::maybe_print_test_dep_notice(&ws, json);
    }
    let mut selectors = filter.to_vec();
    selectors.extend(targets);
    let selected = filter::select(&ws, &graph, &selectors, &super::invocation_dir(start)?)?;
    let mut extra_jvm_options = jvm_opts;
    if let Some(port) = debug {
        extra_jvm_options.push(testing::jdwp_option(port));
    }
    if print_command {
        let lock = super::install_quietly(&ws, &graph, frozen)?;
        return print_test_command(
            &ws,
            &graph,
            &lock,
            &selected,
            suites,
            tests,
            framework_args,
            suite_parallelism,
            debug.is_some(),
            extra_jvm_options,
            json,
            use_daemon,
        );
    }
    let (lock, _) = super::ensure_installed(&ws, &graph, frozen)?;
    let ws_lock = compile::workspace_lock(&ws.root).map_err(|e| Failure::Command(e.to_string()))?;
    let started = std::time::Instant::now();
    let run_id = super::new_run_id();
    let reporter = Arc::new(Reporter::new(Mode::detect(json), &ws.root, &run_id));
    reporter.emit(Event::RunStart { run: run_id, command: "test".into() });
    let opts = testing::TestOptions {
        filters: suites,
        test_names: tests,
        framework_args,
        suite_parallelism,
        timeout: test_timeout(timeout, debug.is_some()),
        report_name: None,
        extra_jvm_options,
        debug: debug.is_some(),
    };
    let (ok, error) = compile_and_test(&ws, &graph, &lock, &selected, &opts, &reporter, use_daemon, Some(ws_lock));
    reporter.finish("test", ok, started.elapsed().as_millis() as u64, error.as_ref());
    if ok { Ok(()) } else { Err(Failure::Silent) }
}

pub(super) fn ci(start: &Path, filter: &[String], json: bool, timeout: u64) -> Result<(), Failure> {
    // A foreground worker, as design §3.2 has it for CI, whether or not the CI system sets
    // `CI=true` (Jenkins, TeamCity and Azure Pipelines don't): a shared daemon would idle on
    // after the build.
    let use_daemon = false;
    let (ws, graph) = super::load(start)?;
    super::maybe_print_test_dep_notice(&ws, json);
    let selected = filter::select(&ws, &graph, filter, &super::invocation_dir(start)?)?;
    let started = std::time::Instant::now();
    // Always frozen, in CI or not: CI builds what was committed. With an up-to-date lock this only
    // restores from the lock, so it never runs the resolver. Frozen also leaves IDE files alone.
    let installed = if let Some(msg) =
        scpm_jvm::jdk::check_toolchain_jdk(ws.config.toolchain.jdk.as_deref()).message(ws.settings_file())
    {
        Err(RunError::new(msg).in_file(ws.settings_file()))
    } else {
        match scpm_build::toolchain::ensure(&ws, &graph, true) {
            Ok((lock, summary)) => {
                render::report_ensure(&summary);
                Ok(lock)
            }
            // Config / credential errors exit 2 directly; a stale lock or failed download goes into
            // the run's single summary.
            Err(e) => {
                let run_err = run_error_from_install(&e);
                if let Failure::Config(diags) = Failure::from(e) {
                    return Err(Failure::Config(diags));
                }
                Err(run_err)
            }
        }
    };
    // Held until the run's log is written, as for `compile` and `test`, so another command in this
    // checkout never builds or writes `.scpm/runs` at the same time; a failed install's summary is
    // written under it too.
    let _guard = compile::workspace_lock(&ws.root).map_err(|e| Failure::Command(e.to_string()))?;
    let run_id = super::new_run_id();
    let reporter = Arc::new(Reporter::new(Mode::detect(json), &ws.root, &run_id));
    reporter.emit(Event::RunStart { run: run_id, command: "ci".into() });
    let opts =
        testing::TestOptions { timeout: (timeout > 0).then(|| Duration::from_secs(timeout)), ..Default::default() };
    let (ok, error) = match installed {
        Ok(lock) => compile_and_test(&ws, &graph, &lock, &selected, &opts, &reporter, use_daemon, None),
        Err(err) => {
            // As a run that gets as far as testing does: no report is left from before.
            testing::clear_reports_of(&ws.root, selected.iter().map(String::as_str));
            (false, Some(err))
        }
    };
    reporter.finish("ci", ok, started.elapsed().as_millis() as u64, error.as_ref());
    if ok { Ok(()) } else { Err(Failure::Silent) }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_main(
    start: &Path,
    filter: &[String],
    json: bool,
    target: Option<String>,
    main: Option<String>,
    jvm_opts: Vec<String>,
    debug: Option<u16>,
    print_command: bool,
    frozen: bool,
    args: Vec<String>,
    use_daemon: bool,
) -> Result<(), Failure> {
    let (ws, graph) = super::load(start)?;
    if let Some(warning) = super::check_toolchain_jdk(&ws, frozen || scpm_fs::fs_util::in_ci())? {
        eprintln!("warning: {warning}");
    }
    let id = super::select_single_variant(&ws, &graph, target, filter, start, "run")?;
    let lock = if print_command {
        super::install_quietly(&ws, &graph, frozen)?
    } else {
        super::ensure_installed(&ws, &graph, frozen)?.0
    };
    let tc = compile::Toolchain::new(&ws, &lock).map_err(|e| Failure::Command(e.to_string()))?;
    let v = ws.variant(&id).expect("selected ids exist");
    compile_variant_for_launch(
        &tc,
        &graph,
        &v.id,
        compile::Scope { tests: false, runtime: true },
        "run",
        json && print_command,
        use_daemon,
    )?;
    let mut extra_jvm_options = jvm_opts;
    if let Some(port) = debug {
        extra_jvm_options.push(testing::jdwp_option(port));
    }
    if print_command {
        let main = main.as_deref().or(v.main_class.as_deref()).ok_or_else(|| {
            Failure::Command(format!("{} has no `mainClass`; set it in scpm.yaml or pass --main", v.module))
        })?;
        let cmd = testing::main_command(&tc, v, main, &extra_jvm_options, &args)
            .map_err(|e| Failure::Command(e.to_string()))?;
        let launch_cwd = std::env::current_dir().map_err(|e| Failure::Command(e.to_string()))?;
        let program = PathBuf::from(cmd.get_program());
        let cmd_args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        return render::print_launch_command(json, &v.id, "main", &launch_cwd, &program, &cmd_args, &v.env, None);
    }
    match testing::exec_main_with(&tc, v, main.as_deref(), &extra_jvm_options, &args) {
        Ok(0) => Ok(()),
        Ok(code) => Err(Failure::Exit(code.clamp(1, 255) as u8)),
        Err(e) => Err(Failure::Command(e.to_string())),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn console(
    start: &Path,
    filter: &[String],
    target: Option<String>,
    tests: bool,
    jvm_opts: Vec<String>,
    debug: Option<u16>,
    frozen: bool,
    args: Vec<String>,
    use_daemon: bool,
) -> Result<(), Failure> {
    let (ws, graph) = super::load(start)?;
    if let Some(warning) = super::check_toolchain_jdk(&ws, frozen || scpm_fs::fs_util::in_ci())? {
        eprintln!("warning: {warning}");
    }
    let id = super::select_single_variant(&ws, &graph, target, filter, start, "start a console for")?;
    let v = ws.variant(&id).expect("selected ids exist");
    if v.platform != scpm_model::platform::Platform::Jvm {
        return Err(Failure::Usage(format!(
            "`{}` targets {} (`scpm console` only supports JVM variants)",
            v.id, v.platform
        )));
    }
    if v.scala.is_none() {
        return Err(Failure::Usage(format!("`{}` is a Java-only variant (`scala: none`) and has no Scala REPL", v.id)));
    }
    let (lock, _) = super::ensure_installed(&ws, &graph, frozen)?;
    let tc = compile::Toolchain::new(&ws, &lock).map_err(|e| Failure::Command(e.to_string()))?;
    {
        let _guard = compile::workspace_lock(&ws.root).map_err(|e| Failure::Command(e.to_string()))?;
        // Build output goes to stderr only; stdout and stdin belong to the REPL.
        report_helper_notice(scpm_jvm::helpers::Helper::CompileWorker);
        let run_id = super::new_run_id();
        let reporter = Arc::new(Reporter::new(Mode::Text, &ws.root, &run_id));
        let handle = compile::WorkerHandle::with_daemon(&tc, reporter.clone(), use_daemon);
        let target: BTreeSet<String> = [v.id.clone()].into();
        let compiled = compile::compile(&tc, &graph, &target, compile::Scope { tests, runtime: true }, &handle);
        // Stop the compile worker before the REPL starts.
        handle.shutdown();
        if !compiled.map_err(|e| Failure::Command(e.to_string()))? {
            return Err(Failure::Silent);
        }
    }
    let mut extra_jvm_options = jvm_opts;
    if let Some(port) = debug {
        extra_jvm_options.push(testing::jdwp_option(port));
    }
    let opts = scpm_build::console::ConsoleOptions { tests, extra_jvm_options: &extra_jvm_options, args: &args };
    match scpm_build::console::exec_console(&tc, v, &opts) {
        Ok(0) => Ok(()),
        Ok(code) => Err(Failure::Exit(code.clamp(1, 255) as u8)),
        Err(e) => Err(Failure::Command(e.to_string())),
    }
}

pub(super) fn ide(start: &Path, json: bool, target: IdeTarget) -> Result<(), Failure> {
    match target {
        IdeTarget::MetalsV2 { output, write_importer, force, sources, frozen } => {
            let (ws, graph) = super::load_quiet(start)?;
            let lock = super::install_quietly(&ws, &graph, frozen)?;
            let tc = compile::Toolchain::new(&ws, &lock).map_err(|e| Failure::Command(e.to_string()))?;
            let opts = ide::metals::Options {
                output: output.map(|o| start.join(o)),
                sources: sources.options(),
                write_importer,
                force,
            };
            let mut s = ide::metals::generate(&tc, &opts).map_err(|e| Failure::Command(e.to_string()))?;
            s.warnings.splice(0..0, ws.warnings);
            if json {
                render::print_json(&s)?;
            } else {
                for w in &s.warnings {
                    eprintln!("warning: {w}");
                }
                println!(
                    "{} {} ({} namespaces, {} dependency modules; sources jars: {} cached, {} fetched, {} unavailable)",
                    if s.written { "Wrote" } else { "Up to date:" },
                    s.path,
                    s.namespaces,
                    s.dependency_modules,
                    s.sources.cached,
                    s.sources.fetched,
                    s.sources.missing
                );
                if let Some(imp) = &s.importer {
                    println!("Importer script: {imp}");
                }
            }
            Ok(())
        }
        IdeTarget::Bsp { force } => {
            let (root, _) = workspace::find_root(start)?;
            let exe = ide::bsp::invoked_exe().map_err(|e| Failure::Command(e.to_string()))?;
            let s = ide::bsp::setup(&root, &exe, force).map_err(|e| Failure::Command(e.to_string()))?;
            if ide::idea::generated_before(&root) {
                eprintln!(
                    "warning: this workspace also has IntelliJ project files from `scpm ide idea`; importing it over BSP replaces that setup (open one or the other, and delete `.idea/` before a BSP import)"
                );
            }
            if json {
                render::print_json(&s)?;
            } else {
                println!("{} {} (runs {} bsp)", if s.written { "Wrote" } else { "Up to date:" }, s.path, exe.display());
            }
            Ok(())
        }
        IdeTarget::Idea(args) => {
            let (ws, graph) = super::load_quiet(start)?;
            let lock = super::install_quietly(&ws, &graph, args.frozen)?;
            let tc = compile::Toolchain::new(&ws, &lock).map_err(|e| Failure::Command(e.to_string()))?;
            let mut s =
                ide::idea::generate(&tc, &ide::idea::Options { sources: args.sources.options(), force: args.force })
                    .map_err(|e| Failure::Command(e.to_string()))?;
            if let Some(w) = s.skipped_warning() {
                s.warnings.insert(0, w);
            }
            s.warnings.splice(0..0, ws.warnings);
            if json {
                render::print_json(&s)?;
            } else {
                for w in &s.warnings {
                    eprintln!("warning: {w}");
                }
                for (module, variant) in &s.modules {
                    println!("{module}: {variant}");
                }
                println!(
                    "{} IntelliJ module{}, {} libraries; {} file{} written, {} removed, {} skipped (open the workspace directory in IntelliJ)",
                    s.modules.len(),
                    if s.modules.len() == 1 { "" } else { "s" },
                    s.libraries,
                    s.written.len(),
                    if s.written.len() == 1 { "" } else { "s" },
                    s.removed.len(),
                    s.skipped.len()
                );
            }
            Ok(())
        }
    }
}

pub(super) fn daemon(json: bool, action: DaemonAction) -> Result<(), Failure> {
    match action {
        DaemonAction::Ls => {
            let daemons = scpm_jvm::daemon::list();
            if json {
                render::print_json(&daemons)?;
            } else if daemons.is_empty() {
                println!("no daemons running");
            } else {
                for d in daemons {
                    let pid = d.pid.map_or_else(|| "?".to_string(), |p| p.to_string());
                    if d.state != "running" {
                        println!("{}  pid {pid}  {}", d.key, d.state);
                        continue;
                    }
                    let rss = d.worker_rss_kb.map_or_else(|| "?".to_string(), |kb| format!("{}M", kb / 1024));
                    let worker_pid = d.worker_pid.map_or_else(|| "?".to_string(), |p| p.to_string());
                    println!(
                        "{}  pid {pid}  worker {worker_pid} ({rss} of {} heap)  up {}s  idle {}s  {} active  {} requests  {} client(s)  {} workspace(s)",
                        d.key,
                        d.heap.as_deref().unwrap_or("?"),
                        d.uptime_seconds.unwrap_or(0),
                        d.idle_seconds.unwrap_or(0),
                        d.active_requests.unwrap_or(0),
                        d.requests.unwrap_or(0),
                        d.clients.unwrap_or(0),
                        d.workspaces.as_ref().map_or(0, Vec::len)
                    );
                }
            }
            Ok(())
        }
        DaemonAction::Stop { force } => {
            let (n, failed) = scpm_jvm::daemon::stop_all(force, |msg| eprintln!("{msg}"));
            if json {
                render::print_json(&serde_json::json!({"stopped": n, "failed": failed}))?;
            } else {
                println!("stopped {n} daemon{}", if n == 1 { "" } else { "s" });
            }
            if failed.is_empty() { Ok(()) } else { Err(Failure::Silent) }
        }
        DaemonAction::Logs { tail } => {
            let Some(log) = scpm_jvm::daemon::logs().into_iter().next() else {
                return Err(Failure::Command("no daemon logs".into()));
            };
            let text =
                std::fs::read_to_string(&log).map_err(|e| Failure::Command(format!("{}: {e}", log.display())))?;
            let lines: Vec<&str> = text.lines().collect();
            let from = tail.map_or(0, |n| lines.len().saturating_sub(n));
            if json {
                render::print_json(&serde_json::json!({"log": log, "lines": &lines[from..]}))?;
                return Ok(());
            }
            eprintln!("==> {} <==", log.display());
            let mut out = std::io::stdout().lock();
            for line in &lines[from..] {
                writeln!(out, "{line}")?;
            }
            out.flush()?;
            Ok(())
        }
        DaemonAction::Top { interval, once } => {
            if !interval.is_finite() || interval <= 0.0 {
                return Err(Failure::Usage("--interval must be a positive finite number".into()));
            }
            if json {
                render::print_json(&scpm_jvm::daemon::top::collect_snapshot())?;
                Ok(())
            } else {
                scpm_jvm::daemon::top::run(interval, once).map_err(Failure::Output)
            }
        }
        DaemonAction::Serve { key, classpath, jvm_options } => {
            scpm_jvm::daemon::serve(scpm_jvm::daemon::ServeArgs { key, classpath, jvm_options })
                .map_err(|e| Failure::Command(e.to_string()))
        }
    }
}

pub(super) fn bsp(start: PathBuf, use_daemon: bool) -> Result<(), Failure> {
    report_helper_notice(scpm_jvm::helpers::Helper::CompileWorker);
    report_helper_notice(scpm_jvm::helpers::Helper::TestRunner);
    match scpm_ide::bsp::serve(start, use_daemon) {
        Ok(0) => Ok(()),
        Ok(code) => Err(Failure::Exit(code.clamp(1, 255) as u8)),
        Err(e) => Err(Failure::Command(e.to_string())),
    }
}

pub(super) fn mcp(start: PathBuf, use_daemon: bool) -> Result<(), Failure> {
    report_helper_notice(scpm_jvm::helpers::Helper::CompileWorker);
    report_helper_notice(scpm_jvm::helpers::Helper::TestRunner);
    crate::mcp::serve(start, use_daemon).map_err(|e| Failure::Command(e.to_string()))?;
    Ok(())
}

pub(super) fn doctor(start: &Path, json: bool) -> Result<(), Failure> {
    let report = crate::doctor::run(start);
    if json {
        render::print_json(&report)?;
    } else {
        let mut out = std::io::stdout().lock();
        out.write_all(crate::doctor::render(&report).as_bytes())?;
        out.flush()?;
    }
    if report.ok { Ok(()) } else { Err(Failure::Silent) }
}

pub(super) fn worktree(start: &Path, json: bool, action: WorktreeAction) -> Result<(), Failure> {
    match action {
        WorktreeAction::Add { path, branch, new_branch, force_branch, detach, no_seed, from } => {
            let report = scpm_build::worktree::add(
                start,
                &scpm_build::worktree::AddOptions { path, branch, new_branch, force_branch, detach, no_seed, from },
            )?;
            if json {
                render::print_json(&report)?;
            } else {
                let mut out = std::io::stdout().lock();
                out.write_all(scpm_build::worktree::render_add(&report).as_bytes())?;
                out.flush()?;
            }
            Ok(())
        }
        WorktreeAction::Prune { dry_run } => {
            let report = scpm_build::worktree::prune(start, scpm_build::worktree::PruneOptions { dry_run })?;
            for w in &report.warnings {
                eprintln!("warning: {w}");
            }
            if json {
                render::print_json(&report)?;
            } else {
                let mut out = std::io::stdout().lock();
                out.write_all(scpm_build::worktree::render_prune(&report).as_bytes())?;
                out.flush()?;
            }
            Ok(())
        }
    }
}

fn test_timeout(explicit: Option<u64>, debug: bool) -> Option<Duration> {
    match explicit {
        Some(0) => None,
        Some(secs) => Some(Duration::from_secs(secs)),
        None if debug => None,
        None => Some(Duration::from_secs(testing::DEFAULT_TEST_TIMEOUT_SECS)),
    }
}

#[allow(clippy::too_many_arguments)]
fn compile_variant_for_launch(
    tc: &compile::Toolchain,
    graph: &Graph,
    variant_id: &str,
    scope: compile::Scope,
    command: &str,
    json_on_error: bool,
    use_daemon: bool,
) -> Result<(), Failure> {
    let _guard = compile::workspace_lock(&tc.ws.root).map_err(|e| Failure::Command(e.to_string()))?;
    let started = std::time::Instant::now();
    // Build output goes to stderr only; stdout belongs to the launched program or `--print-command`.
    let run_id = super::new_run_id();
    let reporter = Arc::new(Reporter::new(Mode::Text, &tc.ws.root, &run_id));
    if json_on_error {
        reporter.emit(Event::RunStart { run: run_id, command: command.into() });
    }
    let handle = compile::WorkerHandle::with_daemon(tc, reporter.clone(), use_daemon);
    report_helper_notice(scpm_jvm::helpers::Helper::CompileWorker);
    let target: BTreeSet<String> = [variant_id.to_string()].into();
    let compiled = compile::compile(tc, graph, &target, scope, &handle);
    // Stop the compile worker handle before launching or printing the command.
    handle.shutdown();
    let elapsed = started.elapsed().as_millis() as u64;
    match compiled {
        Ok(true) => {
            if json_on_error {
                reporter.finish(command, true, elapsed, None);
            }
            Ok(())
        }
        Ok(false) => {
            if json_on_error {
                let doc = reporter.finish(command, false, elapsed, None);
                render::print_json(&doc)?;
            }
            Err(Failure::Silent)
        }
        Err(e) => {
            if json_on_error {
                let err = run_error_from_compile(&e);
                reporter.finish(command, false, elapsed, Some(&err));
            }
            Err(Failure::Command(e.to_string()))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn print_test_command(
    ws: &Workspace,
    graph: &Graph,
    lock: &Lockfile,
    selected: &BTreeSet<String>,
    suites: Vec<String>,
    tests: Vec<String>,
    framework_args: Vec<String>,
    suite_parallelism: Option<u32>,
    debug: bool,
    extra_jvm_options: Vec<String>,
    json: bool,
    use_daemon: bool,
) -> Result<(), Failure> {
    let tc = compile::Toolchain::new(ws, lock).map_err(|e| Failure::Command(e.to_string()))?;
    let variants = testing::with_tests(&tc, selected).map_err(|e| Failure::Command(e.to_string()))?;
    let [v] = variants.as_slice() else {
        if variants.is_empty() {
            return Err(Failure::Command("no test sources in the selected modules".into()));
        }
        let ids: Vec<&str> = variants.iter().map(|v| v.id.as_str()).collect();
        return Err(Failure::Usage(format!(
            "`--print-command` matches {} test variants; name one: {}",
            ids.len(),
            ids.join(", ")
        )));
    };
    let runner_cp = testing::runner_classpath(&tc).map_err(|e| Failure::Command(e.to_string()))?;
    report_helper_notice(scpm_jvm::helpers::Helper::TestRunner);
    compile_variant_for_launch(
        &tc,
        graph,
        &v.id,
        compile::Scope { tests: true, runtime: true },
        "test",
        json,
        use_daemon,
    )?;
    let mut classpath = runner_cp;
    classpath.extend(testing::runtime_classpath(&tc, v, true).map_err(|e| Failure::Command(e.to_string()))?);
    let java = scpm_jvm::worker::java().map_err(|e| Failure::Command(e.to_string()))?;
    let joined = std::env::join_paths(&classpath).map_err(|e| Failure::Command(e.to_string()))?;
    let mut cmd_args = v.jvm_options.clone();
    cmd_args.extend(extra_jvm_options);
    cmd_args.push("-cp".into());
    cmd_args.push(joined.to_string_lossy().into_owned());
    cmd_args.push("scpm.testrunner.Main".into());
    let test_cwd = ws.test_working_dir(v);
    let opts = testing::TestOptions { suite_parallelism, debug, ..Default::default() };
    let params = scpm_jvm::rpc::test_runner::RunParams {
        target: v.id.clone(),
        test_classes_dirs: vec![scpm_model::out_layout::VariantOut::new(&ws.root, &v.id).test_classes()],
        frameworks: Vec::new(),
        filters: suites,
        test_names: tests,
        framework_args,
        parallelism: testing::effective_suite_parallelism(v, &opts),
    };
    let req_line = serde_json::to_string(&serde_json::json!({
        "id": 1,
        "method": "run",
        "params": params,
    }))
    .map_err(|e| Failure::Command(e.to_string()))?;
    let namespace = format!("{}:test", v.id);
    render::print_launch_command(json, &namespace, "test", &test_cwd, &java.path, &cmd_args, &v.env, Some(&req_line))
}

/// `scpm test` and `scpm ci` after the install: compiles `selected` with test sources (and the
/// runtime classpath), then runs the tests of those that have any (JUnit reports included).
/// Returns whether everything passed, and an error for the summary that isn't a task result.
#[allow(clippy::too_many_arguments)]
fn compile_and_test(
    ws: &Workspace,
    graph: &Graph,
    lock: &Lockfile,
    selected: &BTreeSet<String>,
    opts: &testing::TestOptions,
    reporter: &Arc<Reporter>,
    use_daemon: bool,
    ws_lock: Option<std::fs::File>,
) -> (bool, Option<RunError>) {
    let tc = match compile::Toolchain::new(ws, lock) {
        Ok(tc) => tc,
        Err(e) => {
            // Toolchain setup failed (e.g., missing JDK); clear stale reports before returning.
            // On the normal path, `testing::compile_and_test` clears them first.
            testing::clear_reports_of(&ws.root, selected.iter().map(String::as_str));
            return (false, Some(run_error_from_compile(&e)));
        }
    };
    let cancel = testing::CancelToken::new();
    match testing::compile_and_test(
        &tc,
        graph,
        selected,
        opts,
        reporter,
        &cancel,
        testing::CompileWorker::OneShot { use_daemon },
        ws_lock,
        Some(report_helper_notice),
    ) {
        Ok(testing::CompileAndTestOutcome::Passed) => (true, None),
        Ok(testing::CompileAndTestOutcome::Failed) => (false, None),
        Ok(testing::CompileAndTestOutcome::NoTests) => {
            eprintln!("no test sources in the selected modules");
            (true, None)
        }
        Ok(testing::CompileAndTestOutcome::NoFilteredMatch) => {
            (false, Some(RunError::new("no tests matched --suite / --test")))
        }
        Err(e) => (false, Some(run_error_from_compile(&e))),
    }
}

fn report_helper_notice(helper: scpm_jvm::helpers::Helper) {
    if let Ok(jars) = scpm_jvm::worker::helper_jars(helper)
        && let Some(n) = jars.notice
    {
        eprintln!("note: {n}");
    }
}

fn install_error_is_lockfile(e: &install::InstallError) -> bool {
    match e {
        install::InstallError::Stale(_) | install::InstallError::CorruptLock(_) | install::InstallError::Lock(_) => {
            true
        }
        install::InstallError::Systems(msg) | install::InstallError::Resolve(msg) => {
            msg.starts_with(scpm_model::lockfile::LOCK_FILE)
        }
        install::InstallError::WithNotice { error, .. } => install_error_is_lockfile(error),
        _ => false,
    }
}

fn run_error_from_install(e: &install::InstallError) -> RunError {
    let err = RunError::new(e.to_string());
    if install_error_is_lockfile(e) { err.in_file(scpm_model::lockfile::LOCK_FILE) } else { err }
}

fn run_error_from_compile(e: &compile::CompileError) -> RunError {
    match e {
        compile::CompileError::Install(ie) => run_error_from_install(ie),
        other => RunError::new(other.to_string()),
    }
}
