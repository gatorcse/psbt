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
use scpm_api::{CommandError, ErrorKind, check_project_jdk as check_toolchain_jdk, check_system_name};
use scpm_build::report::Mode;
use scpm_ide::ide;
use scpm_model::diag::Diagnostics;
use scpm_model::filter;
use scpm_model::graph::Graph;
use scpm_model::lockfile::ProjectedLock;
use scpm_model::workspace::{self, Workspace};
use scpm_resolve::install;

/// Exit codes: 0 success, 1 the command failed (including writing its output), 2 invalid
/// configuration or usage.
pub fn main() -> ExitCode {
    let cli = Cli::parse();
    let json = cli.json;
    let is_ci = matches!(cli.command, Command::Ci { .. });
    let dir = cli.dir.clone();
    match scpm_api::with_lock_wait_listener(|message| eprintln!("{message}"), || run(cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure::Report(error)) => {
            if json {
                let doc = serde_json::json!({"ok": false, "error": error});
                render::print_json(&doc).unwrap_or_else(render::report_write_error);
            } else {
                let github = is_ci && Mode::detect(false) == Mode::Github;
                if let Some(diags) = &error.diagnostics {
                    eprintln!("{diags}");
                    if github {
                        let prefix = ci_repo_prefix(dir.as_deref());
                        let report_diags = scpm_build::report::github::from_config_diagnostics(diags, "ci", &prefix);
                        scpm_build::report::github::emit(&report_diags, &[], &[], "ci", false, None);
                    }
                } else {
                    eprintln!("error: {}", error.message);
                    if github {
                        scpm_build::report::github::emit(&[], &[], &[], "ci", false, Some(&error));
                    }
                }
            }
            ExitCode::from(error_exit(error.kind))
        }
        Err(Failure::Silent) => ExitCode::FAILURE,
        Err(Failure::Exit(code)) => ExitCode::from(code),
        // A closed pipe (`scpm ls | head`) is not an error.
        Err(Failure::Output(e)) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(Failure::Output(e)) => {
            render::report_write_error(e);
            ExitCode::FAILURE
        }
    }
}

fn error_exit(kind: ErrorKind) -> u8 {
    match kind {
        ErrorKind::Config | ErrorKind::Usage => 2,
        ErrorKind::Command => 1,
    }
}

pub(super) enum Failure {
    Report(CommandError),
    /// Failed, and the reporter already said why: exit code 1, nothing more to print.
    Silent,
    /// Pass through a reported error or child process exit code.
    Exit(u8),
    /// Writing to stdout failed.
    Output(io::Error),
}

impl Failure {
    fn config_with_context(context: String, diagnostics: Diagnostics) -> Self {
        // Preserve the introductory line on stderr and include it in the JSON message too.
        eprintln!("error: {context}");
        let mut error = CommandError::from(diagnostics);
        error.message = format!("{context}\n{}", error.message);
        Self::Report(error)
    }

    fn usage(message: String) -> Self {
        Self::Report(CommandError::usage(message))
    }

    fn command(message: String) -> Self {
        Self::Report(CommandError::new(message))
    }
}

impl From<install::InstallError> for Failure {
    fn from(e: install::InstallError) -> Self {
        scpm_api::InstallError::from(e).into()
    }
}

impl From<scpm_api::InstallError> for Failure {
    fn from(e: scpm_api::InstallError) -> Self {
        Self::Report(e.into())
    }
}

impl From<scpm_build::toolchain::CompileError> for Failure {
    fn from(e: scpm_build::toolchain::CompileError) -> Self {
        Self::Report(scpm_api::compile_error(e))
    }
}

impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Failure::Output(e)
    }
}

impl From<Diagnostics> for Failure {
    fn from(d: Diagnostics) -> Self {
        Failure::Report(d.into())
    }
}

impl From<filter::FilterError> for Failure {
    fn from(e: filter::FilterError) -> Self {
        Failure::usage(e.to_string())
    }
}

impl From<scpm_build::worktree::WorktreeError> for Failure {
    fn from(e: scpm_build::worktree::WorktreeError) -> Self {
        match e {
            scpm_build::worktree::WorktreeError::Usage(m) => Failure::usage(m),
            scpm_build::worktree::WorktreeError::Command(m) => Failure::command(m),
        }
    }
}

impl From<crate::deps::DepsError> for Failure {
    fn from(e: crate::deps::DepsError) -> Self {
        Self::Report(e.into())
    }
}

impl From<scpm_import::convert::ConvertError> for Failure {
    fn from(e: scpm_import::convert::ConvertError) -> Self {
        let message = e.to_string();
        match e {
            scpm_import::convert::ConvertError::Project(d) | scpm_import::convert::ConvertError::Invalid(d) => {
                Failure::config_with_context(message, d)
            }
            scpm_import::convert::ConvertError::Io(_) => Failure::command(message),
            scpm_import::convert::ConvertError::Usage(_) => Failure::usage(message),
        }
    }
}

fn run(cli: Cli) -> Result<(), Failure> {
    use scpm_api::build::{Operation, TestRequest};
    let use_daemon = !cli.no_daemon && scpm_jvm::daemon::enabled();
    let cwd = std::env::current_dir().map_err(|e| Failure::usage(e.to_string()))?;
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
            let mut selectors = cli.filter;
            selectors.extend(targets);
            build::execute(&start, &selectors, cli.json, Operation::Compile { tests, frozen }, use_daemon)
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
        } => {
            let mut selectors = cli.filter;
            selectors.extend(targets);
            let test = TestRequest {
                suites,
                tests,
                suite_parallelism: suite_parallelism.map(u64::from),
                timeout_seconds: timeout,
                jvm_options: jvm_opts,
                debug_port: debug,
                frozen,
                framework_args,
            };
            if print_command {
                build::preview_test(&start, &selectors, cli.json, test, use_daemon)
            } else {
                build::execute(&start, &selectors, cli.json, Operation::Test(test), use_daemon)
            }
        }
        Command::Ci { timeout } => {
            build::execute(&start, &cli.filter, cli.json, Operation::Ci { timeout_seconds: timeout }, use_daemon)
        }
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
        (None, []) => return Err(Failure::usage(format!("the workspace has no modules to {verb}"))),
        (None, modules) => {
            let names: Vec<&str> = modules.iter().map(|m| m.name.as_str()).collect();
            return Err(Failure::usage(format!(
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
            return Err(Failure::usage(format!("`{target}` is excluded by --filter")));
        }
    }
    let [id] = selected.iter().collect::<Vec<_>>()[..] else {
        return Err(Failure::usage(format!(
            "`{target}` matches {} variants; name one: {}",
            selected.len(),
            selected.iter().cloned().collect::<Vec<_>>().join(", ")
        )));
    };
    Ok(id.clone())
}

/// The canonical directory scpm runs in; path selectors are relative to it.
pub(super) fn invocation_dir(start: &Path) -> Result<PathBuf, Failure> {
    start.canonicalize().map_err(|e| Failure::usage(format!("cannot access {}: {e}", start.display())))
}

pub(super) fn reject_filter(filter: &[String], command: &str) -> Result<(), Failure> {
    if filter.is_empty() {
        Ok(())
    } else {
        Err(Failure::usage(format!("`--filter` (`-F`) is not supported by `scpm {command}`")))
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

/// Install-before-run (design §5.4): re-lock and fetch as needed (frozen in CI), returning the
/// installed projection. Outside frozen mode, IDE files scpm maintains are refreshed too: config edits that
/// don't re-lock (scalacOptions, sources, `ide.primary`, …) reach them as well. The refresh
/// uses cached sources jars only (no resolver calls), and returns at once when there are no IDE
/// files. Warnings and notices are printed on stderr; the notices are returned too, for `--json`
/// reports.
pub(super) fn ensure_installed(
    ws: &Workspace,
    graph: &Graph,
    frozen: bool,
) -> Result<(ProjectedLock, Vec<String>), Failure> {
    let scpm_resolve::install::Installed { lock, summary, .. } = scpm_build::toolchain::ensure(ws, graph, frozen)?;
    render::report_ensure(&summary);
    if !frozen && !scpm_fs::fs_util::in_ci() {
        render::report_refresh(&ide::refresh(ws, &lock));
    }
    Ok((lock, summary.notices))
}

/// Install-before-run without the IDE refresh (for the commands that generate IDE files).
pub(super) fn install_quietly(ws: &Workspace, graph: &Graph, frozen: bool) -> Result<ProjectedLock, Failure> {
    let scpm_resolve::install::Installed { lock, summary, .. } = scpm_build::toolchain::ensure(ws, graph, frozen)?;
    render::report_ensure(&summary);
    Ok(lock)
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
        let Failure::Report(CommandError { kind: ErrorKind::Config, message, diagnostics: Some(diags), .. }) =
            Failure::from(error)
        else {
            panic!("lost config error")
        };
        assert_eq!(message, format!("{}\n{}", original, diags.0[1]));
        assert_eq!(diags.0[0], original);
        assert!(diags.0[1].message.contains("newer save"));
        assert!(diags.0[1].message.contains("disk full"));
    }
}
