//! Compile a main program or REPL and prepare its command. Preparation never
//! starts the program. Callers choose whether to inspect, spawn or exec it.

use std::path::Path;
use std::process::Command;

use scpm_build::{console, testing, toolchain::Toolchain};
use scpm_model::graph::Graph;
use scpm_model::workspace;

use crate::build::{BuildOutcome, Execution, Failure, Message};
use crate::prepare::ImplicitInstall;
use crate::{CommandError, InstallError, InstallReport, query};

#[derive(Debug)]
pub enum Program {
    /// Omit the class to use the module's configured main class.
    Main {
        class: Option<String>,
    },
    Console {
        tests: bool,
    },
}

#[derive(Debug, Default)]
pub struct Request {
    pub target: Option<String>,
    pub frozen: bool,
    /// Suppress managed IDE writes for a command-only preview.
    pub preview: bool,
    pub jvm_options: Vec<String>,
    pub debug_port: Option<u16>,
    pub args: Vec<String>,
}

pub struct Report<'a> {
    pub install: InstallReport,
    pub outcome: Outcome<'a>,
}

pub enum Outcome<'a> {
    Ready(Launch),
    CompilationFailed(BuildOutcome<'a>),
}

pub struct Launch {
    pub namespace: String,
    pub command: Command,
}

impl Launch {
    /// Hand the current terminal to this JVM. On Unix this replaces the calling
    /// process, preserving signals and exit status. Embedders can instead spawn
    /// the command with their own stdio configuration.
    pub fn exec_interactive(mut self) -> Result<i32, CommandError> {
        let program = self.command.get_program().to_string_lossy().into_owned();
        let failed = |error| CommandError::new(format!("cannot start {program}: {error}"));
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            Err(failed(self.command.exec()))
        }
        #[cfg(not(unix))]
        {
            Ok(self.command.status().map_err(failed)?.code().unwrap_or(1))
        }
    }
}

pub(crate) fn jvm_options(mut options: Vec<String>, debug_port: Option<u16>) -> Vec<String> {
    if let Some(port) = debug_port {
        options.push(testing::jdwp_option(port));
    }
    options
}

/// Select one variant, intersect it with the caller's filters, install the
/// workspace and compile the runtime classpath before constructing the JVM command.
pub fn prepare<'a>(
    start: &Path,
    filters: &[String],
    program: Program,
    request: Request,
    mut execution: Execution<'a>,
) -> Result<Report<'a>, Failure> {
    let ws = workspace::load(start).map_err(CommandError::from)?;
    let graph = Graph::build(&ws).map_err(CommandError::from)?;
    let setup = ImplicitInstall::check(&ws, request.frozen, execution.cancelled(), None)?;
    let (name, verb, tests) = match program {
        Program::Main { .. } => ("run", "run", false),
        Program::Console { tests } => ("console", "start a console for", tests),
    };
    let id = query::select_single_variant(&ws, &graph, request.target, filters, start, verb)
        .map_err(|error| setup.failure(error))?;
    let variant = ws.variant(&id).expect("selected ids exist");
    if matches!(program, Program::Console { .. }) {
        console::validate_console(variant).map_err(|error| setup.failure(InstallError::Usage(error)))?;
    }
    let (lock, install) = setup.finish(&graph, request.preview)?;
    execution.emit(Message::Prepared { install: &install, test_dep_notice: None });
    let tc = Toolchain::new(&ws, &lock)?;
    if let Some(outcome) = execution.compile_for_launch(&tc, &graph, &id, tests, name)? {
        return Ok(Report { install, outcome: Outcome::CompilationFailed(outcome) });
    }
    let jvm_options = jvm_options(request.jvm_options, request.debug_port);
    let command = match program {
        Program::Main { class } => {
            let main = class.as_deref().or(variant.main_class.as_deref()).ok_or_else(|| {
                CommandError::new(format!("{} has no `mainClass`; set it in scpm.yaml or pass --main", variant.module))
            })?;
            testing::main_command(&tc, variant, main, &jvm_options, &request.args)?
        }
        Program::Console { tests } => {
            let options = console::ConsoleOptions { tests, extra_jvm_options: &jvm_options, args: &request.args };
            console::console_command(&tc, variant, &options)?
        }
    };
    Ok(Report { install, outcome: Outcome::Ready(Launch { namespace: id, command }) })
}
