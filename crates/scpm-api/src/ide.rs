//! Explicit IDE generation. The install step deliberately skips automatic
//! refresh so generation happens exactly once and honors the requested options.
use std::path::{Path, PathBuf};

use crate::{CommandError, InstallError, InstallSummary, compile_error};
use scpm_build::toolchain::{self, Toolchain};
use scpm_ide::ide::{bsp, idea, metals};
use scpm_model::{graph::Graph, workspace};

pub use scpm_build::sources::SourcesOptions;
pub use scpm_ide::ide::{bsp::Setup, idea::Summary as IdeaReport, metals::Summary as MetalsReport};

#[derive(Debug, Default)]
pub struct MetalsRequest {
    pub frozen: bool,
    pub output: Option<PathBuf>,
    pub sources: SourcesOptions,
    pub write_importer: bool,
    pub force: bool,
}

#[derive(Debug, Default)]
pub struct IdeaRequest {
    pub frozen: bool,
    pub sources: SourcesOptions,
    pub force: bool,
}

#[derive(Debug)]
pub struct BspReport {
    pub setup: Setup,
    pub warning: Option<&'static str>,
}

/// Pass the path of the scpm binary to register. The host embedding the
/// library may itself be an IDE or another executable.
pub fn setup_bsp(start: &Path, executable: &Path, force: bool) -> Result<BspReport, CommandError> {
    let (root, _) = workspace::find_root(start)?;
    let setup = bsp::setup(&root, executable, force).map_err(|e| CommandError::new(e.to_string()))?;
    let warning = idea::generated_before(&root).then_some(
        "this workspace also has IntelliJ project files from `scpm ide idea`; importing it over BSP replaces that setup (open one or the other, and delete `.idea/` before a BSP import)"
    );
    Ok(BspReport { setup, warning })
}

/// Resolve the invoking binary for the CLI, retaining symlinks in argv[0].
pub fn invoked_exe() -> Result<PathBuf, CommandError> {
    bsp::invoked_exe().map_err(|e| CommandError::new(e.to_string()))
}

fn generate<T>(
    start: &Path,
    frozen: bool,
    installed: impl FnOnce(&InstallSummary),
    generate: impl FnOnce(&Toolchain<'_>) -> Result<T, CommandError>,
) -> Result<T, CommandError> {
    let ws = workspace::load(start)?;
    let graph = Graph::build(&ws)?;
    let current = toolchain::ensure(&ws, &graph, frozen).map_err(InstallError::from)?;
    installed(&current.summary);
    let tc = Toolchain::new(&ws, &current.lock).map_err(compile_error)?;
    generate(&tc)
}

/// The listener receives the install result even if generation later fails.
pub fn metals(
    start: &Path,
    request: MetalsRequest,
    installed: impl FnOnce(&InstallSummary),
) -> Result<MetalsReport, CommandError> {
    generate(start, request.frozen, installed, |tc| {
        let options = metals::Options {
            output: request.output.map(|path| start.join(path)),
            sources: request.sources,
            write_importer: request.write_importer,
            force: request.force,
        };
        let mut report = metals::generate(tc, &options).map_err(|e| CommandError::new(e.to_string()))?;
        report.warnings.splice(0..0, tc.ws.warnings.iter().cloned());
        Ok(report)
    })
}

/// Generate IntelliJ files and report skipped unmanaged files exactly once.
pub fn idea(
    start: &Path,
    request: IdeaRequest,
    installed: impl FnOnce(&InstallSummary),
) -> Result<IdeaReport, CommandError> {
    generate(start, request.frozen, installed, |tc| {
        let mut report = idea::generate(tc, &idea::Options { sources: request.sources, force: request.force })
            .map_err(|e| CommandError::new(e.to_string()))?;
        if let Some(warning) = report.skipped_warning() {
            report.warnings.insert(0, warning);
        }
        report.warnings.splice(0..0, tc.ws.warnings.iter().cloned());
        Ok(report)
    })
}
