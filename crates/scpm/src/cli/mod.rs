//! Command-line interface: top-level dispatch, error mapping, and shared workspace helpers.

mod args;
mod build;
mod deps;
mod render;

use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Parser;

use args::{Cli, Command};
use scpm_api::{check_project_jdk as check_toolchain_jdk, check_system_name};
use scpm_build::report::{Mode, RunError};
use scpm_ide::ide;
use scpm_model::diag::Diagnostics;
use scpm_model::filter;
use scpm_model::graph::Graph;
use scpm_model::lockfile::Lockfile;
use scpm_model::workspace::{self, Workspace};
use scpm_resolve::install;

/// Exit codes: 0 success, 1 the command failed (including writing its output), 2 invalid
/// configuration or usage.
pub fn main() -> ExitCode {
    let cli = Cli::parse();
    let json = cli.json;
    let is_ci = matches!(cli.command, Command::Ci { .. });
    let dir = cli.dir.clone();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure::Config(diags)) => {
            if json {
                let error = serde_json::json!({"ok": false, "error": {"kind": "config", "diagnostics": diags}});
                render::print_json(&error).unwrap_or_else(render::report_write_error);
            } else {
                eprintln!("{diags}");
                if is_ci && Mode::detect(json) == Mode::Github {
                    let prefix = ci_repo_prefix(dir.as_deref());
                    let report_diags = scpm_build::report::github::from_config_diagnostics(&diags, "ci", &prefix);
                    scpm_build::report::github::emit(&report_diags, &[], &[], "ci", false, None);
                }
            }
            ExitCode::from(2)
        }
        Err(Failure::Usage(message)) => {
            if json {
                let error = serde_json::json!({"ok": false, "error": {"kind": "usage", "message": message}});
                render::print_json(&error).unwrap_or_else(render::report_write_error);
            } else {
                eprintln!("error: {message}");
                if is_ci && Mode::detect(json) == Mode::Github {
                    let err = RunError::new(message);
                    scpm_build::report::github::emit(&[], &[], &[], "ci", false, Some(&err));
                }
            }
            ExitCode::from(2)
        }
        Err(Failure::Silent) => ExitCode::FAILURE,
        Err(Failure::Exit(code)) => ExitCode::from(code),
        // A closed pipe (`scpm ls | head`) is not an error.
        Err(Failure::Output(e)) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(Failure::Output(e)) => {
            render::report_write_error(e);
            ExitCode::FAILURE
        }
        Err(Failure::Command(message)) => {
            if json {
                let _ = render::print_json(
                    &serde_json::json!({"ok": false, "error": {"kind": "command", "message": message}}),
                );
            } else {
                eprintln!("error: {message}");
                if is_ci && Mode::detect(json) == Mode::Github {
                    let err = RunError::new(message);
                    scpm_build::report::github::emit(&[], &[], &[], "ci", false, Some(&err));
                }
            }
            ExitCode::FAILURE
        }
    }
}

pub(super) enum Failure {
    Config(Diagnostics),
    Usage(String),
    /// The command ran and failed (resolution, download, stale lock): exit code 1.
    Command(String),
    /// Failed, and the reporter already said why: exit code 1, nothing more to print.
    Silent,
    /// Pass through a child process's exit code (`scpm run`).
    Exit(u8),
    /// Writing to stdout failed.
    Output(io::Error),
}

impl From<install::InstallError> for Failure {
    fn from(e: install::InstallError) -> Self {
        scpm_api::InstallError::from(e).into()
    }
}

impl From<scpm_api::InstallError> for Failure {
    fn from(e: scpm_api::InstallError) -> Self {
        match e {
            scpm_api::InstallError::Config(d) => Failure::Config(d),
            scpm_api::InstallError::Usage(message) => Failure::Usage(message),
            other => Failure::Command(other.to_string()),
        }
    }
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Failure::Output(e)
    }
}

impl From<Diagnostics> for Failure {
    fn from(d: Diagnostics) -> Self {
        Failure::Config(d)
    }
}

impl From<filter::FilterError> for Failure {
    fn from(e: filter::FilterError) -> Self {
        Failure::Usage(e.to_string())
    }
}

impl From<scpm_build::worktree::WorktreeError> for Failure {
    fn from(e: scpm_build::worktree::WorktreeError) -> Self {
        match e {
            scpm_build::worktree::WorktreeError::Usage(m) => Failure::Usage(m),
            scpm_build::worktree::WorktreeError::Command(m) => Failure::Command(m),
        }
    }
}

impl From<crate::deps::DepsError> for Failure {
    fn from(e: crate::deps::DepsError) -> Self {
        match e {
            crate::deps::DepsError::Usage(m) => Failure::Usage(m),
            crate::deps::DepsError::Config(d) => Failure::Config(d),
            crate::deps::DepsError::Install(ie) => Failure::from(ie),
            crate::deps::DepsError::Command(m) => Failure::Command(m),
            crate::deps::DepsError::Rollback { source, detail } => {
                let mut failure = Failure::from(*source);
                match &mut failure {
                    Failure::Config(diags) => diags.push(scpm_model::diag::Diagnostic::new(detail)),
                    Failure::Command(m) | Failure::Usage(m) => {
                        m.push('\n');
                        m.push_str(&detail);
                    }
                    Failure::Output(e) => return Failure::Command(format!("{e}\n{detail}")),
                    Failure::Silent | Failure::Exit(_) => {
                        return Failure::Command(format!("dependency edit failed\n{detail}"));
                    }
                }
                failure
            }
        }
    }
}

impl From<scpm_import::convert::ConvertError> for Failure {
    fn from(e: scpm_import::convert::ConvertError) -> Self {
        let message = e.to_string();
        match e {
            scpm_import::convert::ConvertError::Project(d) | scpm_import::convert::ConvertError::Invalid(d) => {
                eprintln!("error: {message}");
                Failure::Config(d)
            }
            scpm_import::convert::ConvertError::Io(_) => Failure::Command(message),
            scpm_import::convert::ConvertError::Usage(_) => Failure::Usage(message),
        }
    }
}

fn run(cli: Cli) -> Result<(), Failure> {
    let use_daemon = !cli.no_daemon && scpm_jvm::daemon::enabled();
    let cwd = std::env::current_dir().map_err(|e| Failure::Usage(e.to_string()))?;
    let start = match &cli.dir {
        Some(d) => cwd.join(d),
        None => cwd,
    };
    match cli.command {
        Command::Init { path, name, scala, workspace } => deps::init(&start, cli.json, path, name, scala, workspace),
        Command::Convert { to } => deps::convert(&start, &cli.filter, cli.json, to),
        Command::Import { from } => deps::import(&start, &cli.filter, cli.json, from),
        Command::Schema { file } => deps::schema(file),
        Command::Ls => deps::ls(&start, &cli.filter, cli.json),
        Command::Config { action, targets } => deps::config(&start, &cli.filter, cli.json, action, targets),
        Command::Install { frozen, verify, systems, all_systems, reset_systems } => {
            let systems = if all_systems {
                scpm_api::InstallSystems::All
            } else if systems.is_empty() {
                scpm_api::InstallSystems::Host
            } else {
                scpm_api::InstallSystems::Also(systems)
            };
            deps::install_cmd(&start, cli.json, scpm_api::InstallRequest { frozen, verify, systems, reset_systems })
        }
        Command::Ide { target } => build::ide(&start, cli.json, target),
        Command::Compile { targets, tests, frozen } => {
            build::compile(&start, &cli.filter, cli.json, targets, tests, frozen, use_daemon)
        }
        Command::Test {
            targets,
            suites,
            tests,
            suite_parallelism,
            timeout,
            jvm_opts,
            debug,
            print_command,
            frozen,
            framework_args,
        } => build::test(
            &start,
            &cli.filter,
            cli.json,
            targets,
            suites,
            tests,
            suite_parallelism,
            timeout,
            jvm_opts,
            debug,
            print_command,
            frozen,
            framework_args,
            use_daemon,
        ),
        Command::Ci { timeout } => build::ci(&start, &cli.filter, cli.json, timeout),
        Command::Run { target, main, jvm_opts, debug, print_command, frozen, args } => build::run_main(
            &start,
            &cli.filter,
            cli.json,
            target,
            main,
            jvm_opts,
            debug,
            print_command,
            frozen,
            args,
            use_daemon,
        ),
        Command::Console { target, tests, jvm_opts, debug, frozen, args } => {
            build::console(&start, &cli.filter, target, tests, jvm_opts, debug, frozen, args, use_daemon)
        }
        Command::Daemon { action } => build::daemon(cli.json, action),
        Command::Bsp => build::bsp(start, use_daemon),
        Command::Mcp => build::mcp(start, use_daemon),
        Command::Why { artifact, system } => deps::why(&start, &cli.filter, cli.json, artifact, system),
        Command::Classpath { target, kind, frozen, system } => {
            deps::classpath(&start, &cli.filter, cli.json, target, kind, frozen, system)
        }
        Command::Graph { format } => deps::graph(&start, &cli.filter, cli.json, format),
        Command::Doctor => build::doctor(&start, cli.json),
        Command::Worktree { action } => build::worktree(&start, cli.json, action),
        Command::Add { dependencies, scope, catalog, variant, no_install, dry_run } => {
            deps::add(&start, cli.filter, cli.json, dependencies, scope, catalog, variant, no_install, dry_run)
        }
        Command::Remove { dependencies, scope, variant, prune_catalog, no_install, dry_run } => {
            deps::remove(&start, cli.filter, cli.json, dependencies, scope, variant, prune_catalog, no_install, dry_run)
        }
        Command::Update { dependencies, latest, pre, scheme, no_install, dry_run } => {
            deps::update(&start, cli.filter, cli.json, dependencies, latest, pre, scheme, no_install, dry_run)
        }
        Command::Outdated { dependencies, pre, scheme } => {
            deps::outdated(&start, cli.filter, cli.json, dependencies, pre, scheme)
        }
        Command::Dedupe { dependencies, force, check, scheme, no_install, dry_run } => {
            deps::dedupe(&start, cli.filter, cli.json, dependencies, force, check, scheme, no_install, dry_run)
        }
    }
}

fn ci_repo_prefix(dir: Option<&Path>) -> String {
    let Ok(cwd) = std::env::current_dir() else { return String::new() };
    let start = match dir {
        Some(d) => cwd.join(d),
        None => cwd,
    };
    let root = workspace::find_root(&start).map(|(r, _)| r).unwrap_or_else(|_| start.canonicalize().unwrap_or(start));
    scpm_build::report::repo_prefix(&root)
}

/// Selects the single variant targeted by `scpm run`, `scpm console`, or `scpm classpath`,
/// intersecting with `-F`.
pub(super) fn select_single_variant(
    ws: &Workspace,
    graph: &Graph,
    target: Option<String>,
    global_filter: &[String],
    start: &Path,
    verb: &str,
) -> Result<String, Failure> {
    let target = match (target, &ws.modules[..]) {
        (Some(t), _) => t,
        (None, [only]) => only.name.clone(),
        (None, []) => return Err(Failure::Usage(format!("the workspace has no modules to {verb}"))),
        (None, modules) => {
            let names: Vec<&str> = modules.iter().map(|m| m.name.as_str()).collect();
            return Err(Failure::Usage(format!(
                "the workspace has {} modules; name the one to {verb}: {}",
                names.len(),
                names.join(", ")
            )));
        }
    };
    let cwd = invocation_dir(start)?;
    let mut selected = filter::select(ws, graph, std::slice::from_ref(&target), &cwd)?;
    // The global `-F` selectors narrow what the target may name.
    if !global_filter.is_empty() {
        let allowed = filter::select(ws, graph, global_filter, &cwd)?;
        selected.retain(|id| allowed.contains(id));
        if selected.is_empty() {
            return Err(Failure::Usage(format!("`{target}` is excluded by --filter")));
        }
    }
    let [id] = selected.iter().collect::<Vec<_>>()[..] else {
        return Err(Failure::Usage(format!(
            "`{target}` matches {} variants; name one: {}",
            selected.len(),
            selected.iter().cloned().collect::<Vec<_>>().join(", ")
        )));
    };
    Ok(id.clone())
}

/// The canonical directory scpm runs in; path selectors are relative to it.
pub(super) fn invocation_dir(start: &Path) -> Result<PathBuf, Failure> {
    start.canonicalize().map_err(|e| Failure::Usage(format!("cannot access {}: {e}", start.display())))
}

pub(super) fn reject_filter(filter: &[String], command: &str) -> Result<(), Failure> {
    if filter.is_empty() {
        Ok(())
    } else {
        Err(Failure::Usage(format!("`--filter` (`-F`) is not supported by `scpm {command}`")))
    }
}

pub(super) fn maybe_print_test_dep_notice(ws: &Workspace, json: bool) {
    if !json && let Some(notice) = workspace::test_dep_notice(ws) {
        eprintln!("note: {notice}");
    }
}

pub(super) fn load(start: &Path) -> Result<(Workspace, Graph), Failure> {
    let (ws, graph) = load_quiet(start)?;
    for w in &ws.warnings {
        eprintln!("warning: {w}");
    }
    Ok((ws, graph))
}

pub(super) fn load_quiet(start: &Path) -> Result<(Workspace, Graph), Failure> {
    let ws = workspace::load(start)?;
    let graph = Graph::build(&ws)?;
    Ok((ws, graph))
}

/// Install-before-run (design §5.4): re-lock and fetch as needed (frozen in CI), then read the
/// lock. Outside frozen mode, IDE files scpm maintains are refreshed too: config edits that
/// don't re-lock (scalacOptions, sources, `ide.primary`, …) reach them as well. The refresh
/// uses cached sources jars only (no resolver calls), and returns at once when there are no IDE
/// files. Warnings and notices are printed on stderr; the notices are returned too, for `--json`
/// reports.
pub(super) fn ensure_installed(
    ws: &Workspace,
    graph: &Graph,
    frozen: bool,
) -> Result<(Lockfile, Vec<String>), Failure> {
    let (lock, summary) = scpm_build::toolchain::ensure(ws, graph, frozen)?;
    render::report_ensure(&summary);
    if !frozen && !scpm_fs::fs_util::in_ci() {
        render::report_refresh(&ide::refresh(ws, &lock));
    }
    Ok((lock, summary.notices))
}

/// Install-before-run without the IDE refresh (for the commands that generate IDE files).
pub(super) fn install_quietly(ws: &Workspace, graph: &Graph, frozen: bool) -> Result<Lockfile, Failure> {
    let (lock, summary) = scpm_build::toolchain::ensure(ws, graph, frozen)?;
    render::report_ensure(&summary);
    Ok(lock)
}

/// A sortable, unique id for a command run: `<unix millis>-<pid>`.
pub(super) fn new_run_id() -> String {
    let millis = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
    format!("{millis}-{}", std::process::id())
}

#[test]
fn rollback_keeps_the_original_configuration_diagnostic_and_classification() {
    use crate::deps::DepsError;
    use scpm_fs::journal::WriteError;
    let original = scpm_model::diag::Diagnostic::new("invalid version").in_file("scpm.yaml");
    for error in [
        DepsError::Config(original.clone().into()),
        DepsError::Install(install::InstallError::Workspace(original.clone().into())),
    ] {
        let error = error.with_rollback(
            Path::new("."),
            vec![WriteError("newer save".into()), WriteError("disk full".into())],
            None,
        );
        let Failure::Config(diags) = Failure::from(error) else { panic!("lost config error") };
        assert_eq!(diags.0[0], original);
        assert!(diags.0[1].message.contains("newer save"));
        assert!(diags.0[1].message.contains("disk full"));
    }
}
