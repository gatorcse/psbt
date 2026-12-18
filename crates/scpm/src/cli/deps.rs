//! Dependency, manifest, lockfile, init, convert and import handlers.

use std::path::{Path, PathBuf};

use super::args::{ConvertTarget, ImportSource, SchemaFile, ScopeArgs, VersionSchemeArg};
use super::{Failure, render};
use scpm_model::config::{ModuleFile, WorkspaceFile};

pub(super) fn init(
    start: &Path,
    json: bool,
    path: PathBuf,
    name: Option<String>,
    scala: Option<String>,
    workspace: bool,
) -> Result<(), Failure> {
    let target = start.join(&path);
    let opts = scpm_import::init::InitOptions { name, scala, workspace };
    let report = scpm_import::init::init(&target, &opts).map_err(|e| {
        let message = e.to_string();
        match e {
            // Said first, then the diagnostics that explain it.
            scpm_import::init::InitError::Invalid(d) | scpm_import::init::InitError::Workspace(d) => {
                Failure::config_with_context(message, d)
            }
            scpm_import::init::InitError::Io(_) => Failure::command(message),
            scpm_import::init::InitError::Usage(_) => Failure::usage(message),
        }
    })?;
    if json {
        render::print_json(&report)?;
    } else {
        render::print_init(&report)?;
    }
    Ok(())
}

pub(super) fn convert(start: &Path, filter: &[String], json: bool, to: ConvertTarget) -> Result<(), Failure> {
    match to {
        ConvertTarget::Workspace { module_dir } => {
            let opts = scpm_api::deps::ConvertOptions { module_dir };
            let report = scpm_api::deps::convert_workspace(start, &opts)?;
            if json {
                render::print_json(&report)?;
            } else {
                render::print_convert(&report)?;
            }
            Ok(())
        }
        ConvertTarget::Testkit { module, name, module_dir, files, all, dry_run, no_install } => {
            super::reject_filter(filter, "convert testkit")?;
            let extraction =
                scpm_api::deps::ExtractTestkitOptions { module, name, dir: module_dir, files, all, dry_run };
            let request = scpm_api::deps::TestkitRequest { extraction, no_install };
            let report = scpm_api::deps::convert_testkit(start, &request)?;
            if json {
                render::print_json(&report)?;
            } else {
                render::print_extract_testkit(&report.extraction)?;
            }
            Ok(())
        }
    }
}

pub(super) fn import(start: &Path, filter: &[String], json: bool, from: ImportSource) -> Result<(), Failure> {
    match from {
        ImportSource::Sbt { force, dry_run, no_catalog, sbt, from_export, write_export } => {
            super::reject_filter(filter, "import")?;
            let opts =
                scpm_import::import::ImportOptions { force, dry_run, no_catalog, sbt, from_export, write_export };
            let report = scpm_import::import::import_sbt(start, &opts).map_err(|e| {
                let message = e.to_string();
                match e {
                    scpm_import::import::ImportError::Invalid(d) => Failure::config_with_context(message, d),
                    scpm_import::import::ImportError::Io(_) | scpm_import::import::ImportError::Sbt(_) => {
                        Failure::command(message)
                    }
                    scpm_import::import::ImportError::Usage(_) => Failure::usage(message),
                }
            })?;
            if json {
                render::print_json(&report)?;
            } else {
                render::print_import(&report)?;
            }
            Ok(())
        }
    }
}

pub(super) fn schema(file: SchemaFile) -> Result<(), Failure> {
    let schema = match file {
        SchemaFile::Workspace => schemars::schema_for!(WorkspaceFile),
        SchemaFile::Module => schemars::schema_for!(ModuleFile),
        SchemaFile::SingleModule => scpm_model::config::single_module_schema(),
        SchemaFile::UserConfig => schemars::schema_for!(scpm_resolve::machine::UserConfigFile),
    };
    Ok(render::print_json(&schema)?)
}

pub(super) fn install_cmd(start: &Path, json: bool, request: scpm_api::InstallRequest) -> Result<(), Failure> {
    let report = scpm_api::install(start, request)?;
    if json {
        render::print_json(&report.summary)?;
    } else {
        render::print_install_summary(&report.summary)?;
    }
    render::report_updated(&report.refreshed);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn add(
    start: &Path,
    filter: Vec<String>,
    json: bool,
    dependencies: Vec<String>,
    scope: ScopeArgs,
    catalog: Option<String>,
    variant: Option<String>,
    no_install: bool,
    dry_run: bool,
) -> Result<(), Failure> {
    let opts = scpm_api::deps::AddOptions {
        dependencies,
        filter,
        scope: scope.into_scope(),
        catalog,
        variant,
        no_install,
        dry_run,
        cancel: None,
    };
    let report = scpm_api::deps::add(start, &opts)?;
    if json {
        render::print_json(&report)?;
    } else {
        render::print_add(&report)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn remove(
    start: &Path,
    filter: Vec<String>,
    json: bool,
    dependencies: Vec<String>,
    scope: ScopeArgs,
    variant: Option<String>,
    prune_catalog: bool,
    no_install: bool,
    dry_run: bool,
) -> Result<(), Failure> {
    let opts = scpm_api::deps::RemoveOptions {
        dependencies,
        filter,
        scope: scope.into_scope(),
        variant,
        prune_catalog,
        no_install,
        dry_run,
        cancel: None,
    };
    let report = scpm_api::deps::remove(start, &opts)?;
    if json {
        render::print_json(&report)?;
    } else {
        render::print_remove(&report)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn update(
    start: &Path,
    filter: Vec<String>,
    json: bool,
    dependencies: Vec<String>,
    latest: bool,
    pre: bool,
    scheme: Option<VersionSchemeArg>,
    no_install: bool,
    dry_run: bool,
) -> Result<(), Failure> {
    let opts = scpm_api::deps::UpdateOptions {
        dependencies,
        filter,
        latest,
        pre,
        scheme: scheme.map(Into::into),
        no_install,
        dry_run,
        cancel: None,
    };
    let report = scpm_api::deps::update(start, &opts)?;
    if json {
        render::print_json(&report)?;
    } else {
        render::print_update(&report)?;
    }
    Ok(())
}

pub(super) fn outdated(
    start: &Path,
    filter: Vec<String>,
    json: bool,
    dependencies: Vec<String>,
    pre: bool,
    scheme: Option<VersionSchemeArg>,
) -> Result<(), Failure> {
    let opts =
        scpm_api::deps::OutdatedOptions { dependencies, filter, pre, scheme: scheme.map(Into::into), cancel: None };
    let report = scpm_api::deps::outdated(start, &opts)?;
    if json {
        render::print_json(&report)?;
    } else {
        render::print_outdated(&report)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn dedupe(
    start: &Path,
    filter: Vec<String>,
    json: bool,
    dependencies: Vec<String>,
    force: bool,
    check: bool,
    scheme: Option<VersionSchemeArg>,
    no_install: bool,
    dry_run: bool,
) -> Result<(), Failure> {
    let opts = scpm_api::deps::DedupeOptions {
        dependencies,
        filter,
        force,
        check,
        scheme: scheme.map(Into::into),
        no_install,
        dry_run,
    };
    let report = scpm_api::deps::dedupe(start, &opts)?;
    if json {
        render::print_json(&report)?;
    } else {
        render::print_dedupe(&report)?;
    }
    if report.ok { Ok(()) } else { Err(Failure::Silent) }
}
