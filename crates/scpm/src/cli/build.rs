//! Build, compile, test, run, console, IDE, daemon, server, and worktree command handlers.

use std::io::Write;
use std::path::{Path, PathBuf};

use super::args::{DaemonAction, IdeTarget, WorktreeAction};
use super::{Failure, render};
use scpm_api::build::Mode;
use scpm_api::build::{self, Execution, Message, Operation, TestPreview, TestRequest};
use scpm_api::{CommandError, daemon, ide, launch, worktree};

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

pub(super) fn launch(
    start: &Path,
    filters: &[String],
    json: bool,
    program: launch::Program,
    request: launch::Request,
    use_daemon: bool,
) -> Result<(), Failure> {
    let show = |message: Message<'_>| show_messages(json, message);
    // Only the child or the preview may write to stdout.
    let mut execution = Execution::standalone(Mode::Text, use_daemon);
    execution.messages = Some(&show);
    let preview = request.preview;
    let report = launch::prepare(start, filters, program, request, execution).map_err(|e| build_failure(json, e))?;
    match report.outcome {
        launch::Outcome::Ready(launch) if preview => {
            render::print_launch_command(json, &launch.namespace, "main", &launch.command, None)
        }
        launch::Outcome::Ready(launch) => match exec_interactive(launch.command).map_err(Failure::Report)? {
            0 => Ok(()),
            code => Err(Failure::Exit(code.clamp(1, 255) as u8)),
        },
        launch::Outcome::CompilationFailed(outcome) => {
            if json && preview {
                render::print_json(&outcome.summary())?;
            }
            Err(Failure::Silent)
        }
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
                super::monitor::run(interval, once).map_err(Failure::Output)
            }
        }
        DaemonAction::Serve { key, classpath, jvm_options } => {
            daemon::serve(daemon::ServeArgs { key, classpath, jvm_options })
                .map_err(|e| Failure::command(e.to_string()))
        }
    }
}

pub(super) fn bsp(start: PathBuf, use_daemon: bool) -> Result<(), Failure> {
    report_server_notices();
    match scpm_bsp::serve(start, use_daemon) {
        Ok(0) => Ok(()),
        Ok(code) => Err(Failure::Exit(code.clamp(1, 255) as u8)),
        Err(e) => Err(Failure::command(e.to_string())),
    }
}

pub(super) fn mcp(start: PathBuf, use_daemon: bool) -> Result<(), Failure> {
    report_server_notices();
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

fn report_server_notices() {
    for notice in build::server_helper_notices() {
        eprintln!("note: {notice}");
    }
}

// Replace the CLI on Unix so signals and exit status belong to the launched JVM.
fn exec_interactive(mut command: std::process::Command) -> Result<i32, CommandError> {
    let program = command.get_program().to_string_lossy().into_owned();
    let failed = |error| CommandError::new(format!("cannot start {program}: {error}"));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        Err(failed(command.exec()))
    }
    #[cfg(not(unix))]
    {
        Ok(command.status().map_err(failed)?.code().unwrap_or(1))
    }
}
