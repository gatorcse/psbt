//! Build, compile, test, run, console, IDE, daemon, server, and worktree command handlers.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};

use super::args::{DaemonAction, IdeTarget, WorktreeAction};
use super::{Failure, render};
use scpm_api::build::Mode;
use scpm_api::build::{self, Execution, Message, Operation, TestPreview, TestRequest};
use scpm_api::compile_error;
use scpm_api::{daemon, ide, worktree};
use scpm_build::compile;
use scpm_build::session::BuildSession;
use scpm_build::testing;
use scpm_build::toolchain::Toolchain;
use scpm_model::graph::Graph;

fn show_messages(json: bool, message: Message<'_>) {
    match message {
        Message::Prepared { install, test_dep_notice } => {
            if !json && let Some(notice) = test_dep_notice {
                eprintln!("note: {notice}");
            }
            render::report_ensure(&install.summary);
            render::report_updated(&install.refreshed);
        }
        Message::PreparationFailed { warnings, test_dep_notice } => {
            if !json && let Some(notice) = test_dep_notice {
                eprintln!("note: {notice}");
            }
            for warning in warnings {
                eprintln!("warning: {warning}");
            }
        }
        Message::HelperNotice(notice) => eprintln!("note: {notice}"),
        Message::NoTests => eprintln!("no test sources in the selected modules"),
    }
}

fn build_failure(json: bool, failure: build::Failure) -> Failure {
    show_messages(
        json,
        Message::PreparationFailed { warnings: &failure.warnings, test_dep_notice: failure.test_dep_notice.as_deref() },
    );
    Failure::Report(*failure.error)
}

pub(super) fn execute(
    start: &Path,
    selectors: &[String],
    json: bool,
    operation: Operation,
    use_daemon: bool,
) -> Result<(), Failure> {
    let show = |message: Message<'_>| show_messages(json, message);
    let mut execution = Execution::standalone(Mode::detect(json), use_daemon);
    execution.messages = Some(&show);
    execution.no_match_message = "no tests matched --suite / --test";
    let report = build::execute(start, selectors, operation, execution).map_err(|e| build_failure(json, e))?;
    report.outcome.render();
    match report.outcome.result {
        Err(error) => Err(Failure::Exit(super::error_exit(error.kind))),
        Ok(false) => Err(Failure::Silent),
        Ok(true) => Ok(()),
    }
}

pub(super) fn preview_test(
    start: &Path,
    selectors: &[String],
    json: bool,
    test: TestRequest,
    use_daemon: bool,
) -> Result<(), Failure> {
    let show = |message: Message<'_>| show_messages(json, message);
    let mut execution = Execution::standalone(Mode::Text, use_daemon);
    execution.messages = Some(&show);
    match build::preview_test(start, selectors, test, execution).map_err(|e| build_failure(json, e))? {
        TestPreview::Ready { namespace, command, stdin } => {
            render::print_launch_command(json, &namespace, "test", &command, Some(&stdin))
        }
        TestPreview::CompilationFailed(outcome) => {
            if json {
                render::print_json(&outcome.summary())?;
            }
            Err(Failure::Silent)
        }
    }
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
    let tc = Toolchain::new(&ws, &lock)?;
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
            Failure::command(format!("{} has no `mainClass`; set it in scpm.yaml or pass --main", v.module))
        })?;
        let cmd = testing::main_command(&tc, v, main, &extra_jvm_options, &args)?;
        return render::print_launch_command(json, &v.id, "main", &cmd, None);
    }
    match testing::exec_main_with(&tc, v, main.as_deref(), &extra_jvm_options, &args) {
        Ok(0) => Ok(()),
        Ok(code) => Err(Failure::Exit(code.clamp(1, 255) as u8)),
        Err(e) => Err(e.into()),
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
        return Err(Failure::usage(format!(
            "`{}` targets {} (`scpm console` only supports JVM variants)",
            v.id, v.platform
        )));
    }
    if v.scala.is_none() {
        return Err(Failure::usage(format!("`{}` is a Java-only variant (`scala: none`) and has no Scala REPL", v.id)));
    }
    let (lock, _) = super::ensure_installed(&ws, &graph, frozen)?;
    let tc = Toolchain::new(&ws, &lock)?;
    compile_variant_for_launch(
        &tc,
        &graph,
        &v.id,
        compile::Scope { tests, runtime: true },
        "console",
        false,
        use_daemon,
    )?;
    let mut extra_jvm_options = jvm_opts;
    if let Some(port) = debug {
        extra_jvm_options.push(testing::jdwp_option(port));
    }
    let opts = scpm_build::console::ConsoleOptions { tests, extra_jvm_options: &extra_jvm_options, args: &args };
    match scpm_build::console::exec_console(&tc, v, &opts) {
        Ok(0) => Ok(()),
        Ok(code) => Err(Failure::Exit(code.clamp(1, 255) as u8)),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn ide(start: &Path, json: bool, target: IdeTarget) -> Result<(), Failure> {
    match target {
        IdeTarget::MetalsV2 { output, write_importer, force, sources, frozen } => {
            let opts = ide::MetalsRequest { output, write_importer, force, sources: sources.options(), frozen };
            let s = ide::metals(start, opts, render::report_ensure).map_err(Failure::Report)?;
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
            let exe = ide::invoked_exe().map_err(Failure::Report)?;
            let ide::BspReport { setup: s, warning } = ide::setup_bsp(start, &exe, force).map_err(Failure::Report)?;
            if let Some(warning) = warning {
                eprintln!("warning: {warning}");
            }
            if json {
                render::print_json(&s)?;
            } else {
                println!("{} {} (runs {} bsp)", if s.written { "Wrote" } else { "Up to date:" }, s.path, exe.display());
            }
            Ok(())
        }
        IdeTarget::Idea(args) => {
            let opts = ide::IdeaRequest { sources: args.sources.options(), force: args.force, frozen: args.frozen };
            let s = ide::idea(start, opts, render::report_ensure).map_err(Failure::Report)?;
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
            let daemons = daemon::list();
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
            let report = daemon::stop(force, |msg| eprintln!("{msg}"));
            let n = report.stopped;
            if json {
                render::print_json(&report)?;
            } else {
                println!("stopped {n} daemon{}", if n == 1 { "" } else { "s" });
            }
            if report.failed.is_empty() { Ok(()) } else { Err(Failure::Silent) }
        }
        DaemonAction::Logs { tail } => {
            let report = daemon::logs(tail).map_err(Failure::Report)?;
            if json {
                return Ok(render::print_json(&report)?);
            }
            eprintln!("==> {} <==", report.log.display());
            let mut out = std::io::stdout().lock();
            for line in report.lines {
                writeln!(out, "{line}")?;
            }
            out.flush()?;
            Ok(())
        }
        DaemonAction::Top { interval, once } => {
            if !interval.is_finite() || interval <= 0.0 {
                return Err(Failure::usage("--interval must be a positive finite number".into()));
            }
            if json {
                render::print_json(&daemon::collect_snapshot())?;
                Ok(())
            } else {
                daemon::run_monitor(interval, once).map_err(Failure::Output)
            }
        }
        DaemonAction::Serve { key, classpath, jvm_options } => {
            daemon::serve(daemon::ServeArgs { key, classpath, jvm_options })
                .map_err(|e| Failure::command(e.to_string()))
        }
    }
}

pub(super) fn bsp(start: PathBuf, use_daemon: bool) -> Result<(), Failure> {
    report_helper_notice(scpm_jvm::helpers::Helper::CompileWorker);
    report_helper_notice(scpm_jvm::helpers::Helper::TestRunner);
    match scpm_bsp::serve(start, use_daemon) {
        Ok(0) => Ok(()),
        Ok(code) => Err(Failure::Exit(code.clamp(1, 255) as u8)),
        Err(e) => Err(Failure::command(e.to_string())),
    }
}

pub(super) fn mcp(start: PathBuf, use_daemon: bool) -> Result<(), Failure> {
    report_helper_notice(scpm_jvm::helpers::Helper::CompileWorker);
    report_helper_notice(scpm_jvm::helpers::Helper::TestRunner);
    crate::mcp::serve(start, use_daemon).map_err(|e| Failure::command(e.to_string()))?;
    Ok(())
}

pub(super) fn doctor(start: &Path, json: bool) -> Result<(), Failure> {
    let report = scpm_api::doctor::run(start);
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
            let report = worktree::add(
                start,
                &worktree::AddOptions { path, branch, new_branch, force_branch, detach, no_seed, from },
            )
            .map_err(Failure::Report)?;
            if json {
                render::print_json(&report)?;
            } else {
                let mut out = std::io::stdout().lock();
                out.write_all(worktree::render_add(&report).as_bytes())?;
                out.flush()?;
            }
            Ok(())
        }
        WorktreeAction::Prune { dry_run } => {
            let report = worktree::prune(start, worktree::PruneOptions { dry_run }).map_err(Failure::Report)?;
            for w in &report.warnings {
                eprintln!("warning: {w}");
            }
            if json {
                render::print_json(&report)?;
            } else {
                let mut out = std::io::stdout().lock();
                out.write_all(worktree::render_prune(&report).as_bytes())?;
                out.flush()?;
            }
            Ok(())
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn compile_variant_for_launch(
    tc: &Toolchain,
    graph: &Graph,
    variant_id: &str,
    scope: compile::Scope,
    command: &str,
    json_on_error: bool,
    use_daemon: bool,
) -> Result<(), Failure> {
    // Task output goes to stderr. The child or preview owns stdout and must
    // never be preceded by a build summary, even in GitHub Actions.
    let mut session = BuildSession::start(&tc.ws.root, command, Mode::Text, use_daemon)?;
    report_helper_notice(scpm_jvm::helpers::Helper::CompileWorker);
    let target: BTreeSet<String> = [variant_id.to_string()].into();
    let compiled = compile::compile(tc, graph, &target, scope, &session.worker(tc));
    let outcome = session.finish(compiled.map_err(compile_error));
    match outcome.result {
        Ok(true) => Ok(()),
        Ok(false) => {
            if json_on_error {
                render::print_json(&outcome.summary())?;
            }
            Err(Failure::Silent)
        }
        Err(error) => Err(Failure::Report(error)),
    }
}

fn report_helper_notice(helper: scpm_jvm::helpers::Helper) {
    if let Ok(jars) = scpm_jvm::worker::helper_jars(helper)
        && let Some(n) = jars.notice
    {
        eprintln!("note: {n}");
    }
}
