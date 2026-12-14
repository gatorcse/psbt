use std::path::Path;

use scpm_build::toolchain;
use scpm_ide::ide;
use scpm_jvm::{helpers, jdk};
use scpm_model::diag::Diagnostics;
use scpm_model::graph::Graph;
use scpm_model::lockfile::{LOCK_FILE, LockError, Lockfile};
use scpm_model::{system, workspace};
use scpm_resolve::install::{InstallError as EngineError, InstallSummary, RestoreSystems};
use scpm_resolve::repo::RepoError;

/// Systems whose artifacts to restore. Explicit installation always includes the host.
#[derive(Debug, Default)]
pub enum InstallSystems {
    #[default]
    Host,
    Also(Vec<String>),
    All,
}

#[derive(Debug, Default)]
pub struct InstallRequest {
    /// Require an up-to-date lock. CI implies frozen mode.
    pub frozen: bool,
    /// Verify cached artifacts and embedded helpers, repairing mismatches.
    pub verify: bool,
    pub systems: InstallSystems,
    /// Reset a previously recorded default system set to the current one.
    pub reset_systems: bool,
}

#[derive(Debug)]
pub struct InstallReport {
    /// Complete install summary, including workspace and IDE warnings.
    pub summary: InstallSummary,
    /// Changed managed files, reported separately from the existing JSON summary.
    pub refreshed: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    #[error(transparent)]
    Config(#[from] Diagnostics),
    #[error("{0}")]
    Usage(String),
    #[error("{message}")]
    ProjectJdk { file: &'static str, message: String },
    #[error(transparent)]
    Helper(#[from] helpers::HelperError),
    #[error(transparent)]
    Install(Box<EngineError>),
}

impl From<EngineError> for InstallError {
    fn from(error: EngineError) -> Self {
        match error {
            EngineError::MachineConfig(d) | EngineError::Workspace(d) => Self::Config(d),
            EngineError::Repo(RepoError::CredentialClash(d)) => Self::Config(d.into()),
            other => Self::Install(Box::new(other)),
        }
    }
}

impl From<InstallError> for crate::CommandError {
    fn from(error: InstallError) -> Self {
        match error {
            InstallError::Config(d) => d.into(),
            InstallError::Usage(message) => Self::usage(message),
            InstallError::ProjectJdk { file, message } => Self::new(message).in_file(file),
            InstallError::Install(e) if install_error_is_lockfile(&e) => Self::new(e.to_string()).in_file(LOCK_FILE),
            other => Self::new(other.to_string()),
        }
    }
}

fn install_error_is_lockfile(e: &EngineError) -> bool {
    match e {
        // The install guard also uses LockError::Write for .scpm and its install.lock.
        EngineError::Lock(LockError::Write { path, .. }) => path.ends_with(LOCK_FILE),
        EngineError::Stale(_) | EngineError::CorruptLock(_) | EngineError::Lock(_) => true,
        EngineError::Systems(msg) | EngineError::Resolve(msg) => msg.starts_with(LOCK_FILE),
        EngineError::WithNotice { error, .. } => install_error_is_lockfile(error),
        _ => false,
    }
}

/// Validate an explicitly requested system before verification or network access.
pub fn check_system_name(name: &str) -> Result<(), InstallError> {
    if system::known(name).is_none() {
        return Err(InstallError::Usage(format!("unknown system `{name}`; known systems: {}", system::known_names())));
    }
    Ok(())
}

/// Check the project's declared JDK major. Worker architecture is checked separately by the build layer.
pub fn check_project_jdk(ws: &workspace::Workspace, strict: bool) -> Result<Option<String>, InstallError> {
    let file = ws.settings_file();
    let check = jdk::check_toolchain_jdk(ws.config.toolchain.jdk.as_deref());
    match check.message(file) {
        Some(message) if strict => Err(InstallError::ProjectJdk { file, message }),
        warning => Ok(warning),
    }
}

/// Run an explicit install and finish its managed-file updates before returning.
pub fn install(start: &Path, request: InstallRequest) -> Result<InstallReport, InstallError> {
    let ws = workspace::load(start)?;
    let graph = Graph::build(&ws)?;
    let frozen = request.frozen || scpm_fs::fs_util::in_ci();
    let jdk_warning = check_project_jdk(&ws, frozen)?;

    let mut opts = toolchain::install_options();
    opts.frozen = frozen;
    opts.verify = request.verify;
    opts.restore = match request.systems {
        InstallSystems::Host => RestoreSystems::Host,
        InstallSystems::All => RestoreSystems::All,
        InstallSystems::Also(systems) => {
            for system in &systems {
                check_system_name(system)?;
            }
            RestoreSystems::Also(systems)
        }
    };
    opts.reset_systems = request.reset_systems;
    // Only an explicit install may move a lock to a newer default set.
    opts.upgrade_systems = true;

    let repaired = if request.verify { helpers::verify_cached()?.repaired } else { 0 };
    let mut summary = toolchain::install(&ws, &graph, opts)?;
    summary.warnings.splice(0..0, ws.warnings.iter().cloned());
    if repaired > 0 {
        let (suffix, verb) = if repaired == 1 { ("", "was") } else { ("s", "were") };
        summary.warnings.push(format!(
            "{repaired} cached helper jar{suffix} did not match the built-in list and {verb} downloaded again"
        ));
    }
    summary.warnings.extend(jdk_warning);
    summary.notes.extend(workspace::test_dep_notice(&ws));

    let mut report = InstallReport { summary, refreshed: Vec::new() };
    if !frozen {
        match refresh_managed_files(&ws) {
            Ok(result) => {
                report.summary.warnings.extend(result.warnings);
                report.refreshed = result.written;
            }
            Err(e) => report.summary.warnings.push(format!("could not update IDE files: {e}")),
        }
    }
    Ok(report)
}

// IDE generation is best effort, including reading the installed lock for host projection.
// Once installation returns the projected snapshot (#185), the extra read can go away.
fn refresh_managed_files(ws: &workspace::Workspace) -> Result<ide::Refreshed, InstallError> {
    let Some(lock) = Lockfile::read(&ws.root).map_err(EngineError::from)? else {
        return Ok(ide::Refreshed::default());
    };
    let (lock, _) = toolchain::host_projection(&lock)?;
    Ok(ide::refresh(ws, &lock))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error_file(error: EngineError) -> Option<String> {
        let command: crate::CommandError = InstallError::from(error).into();
        command.file
    }

    #[test]
    fn install_guard_writes_do_not_blame_the_workspace_lockfile() {
        let root = Path::new("project");
        for path in [root.join(LOCK_FILE), root.join(".scpm"), root.join(".scpm").join("install.lock")] {
            let expected = (path == root.join(LOCK_FILE)).then_some(LOCK_FILE);
            let error = LockError::Write { path, source: std::io::Error::other("write failed") };
            assert_eq!(error_file(EngineError::Lock(error)).as_deref(), expected);
        }
    }

    #[test]
    fn only_lockfile_prefixed_system_and_resolver_messages_get_a_location() {
        for make_error in [EngineError::Systems, EngineError::Resolve] {
            let error = make_error(format!("{LOCK_FILE} is missing an entry"));
            assert_eq!(error_file(error).as_deref(), Some(LOCK_FILE));
            assert_eq!(error_file(make_error(format!("failed before reading {LOCK_FILE}"))), None);
        }
    }
}
