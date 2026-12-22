//! Dependency, manifest, lockfile, init, convert and import handlers.

use std::path::{Path, PathBuf};

use super::args::{ConvertTarget, ImportSource, SchemaFile, ScopeArgs, VersionSchemeArg};
use super::{Failure, render};
use scpk_api::workspace;

pub(super) fn init(
    start: &Path,
    json: bool,
    path: PathBuf,
    name: Option<String>,
    scala: Option<String>,
    workspace: bool,
) -> Result<(), Failure> {
    let opts = workspace::InitOptions { name, scala, workspace };
    let report = workspace::init(start, &path, &opts)?;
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
            let opts = scpk_api::deps::ConvertOptions { module_dir };
            let report = scpk_api::deps::convert_workspace(start, &opts)?;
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
                scpk_api::deps::ExtractTestkitOptions { module, name, dir: module_dir, files, all, dry_run };
            let request = scpk_api::deps::TestkitRequest { extraction, no_install };
            let report = scpk_api::deps::convert_testkit(start, &request)?;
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
            let opts = workspace::ImportOptions { force, dry_run, no_catalog, sbt, from_export, write_export };
            let report = workspace::import_sbt(start, &opts)?;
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
    let schema = workspace::schema(match file {
        SchemaFile::Workspace => workspace::SchemaFile::Workspace,
        SchemaFile::Module => workspace::SchemaFile::Module,
        SchemaFile::SingleModule => workspace::SchemaFile::SingleModule,
        SchemaFile::UserConfig => workspace::SchemaFile::UserConfig,
    });
    Ok(render::print_json(&schema)?)
}

pub(super) fn install_cmd(start: &Path, json: bool, request: scpk_api::InstallRequest) -> Result<(), Failure> {
    let report = scpk_api::install(start, request)?;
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
    let opts = scpk_api::deps::AddOptions {
        dependencies,
        filter,
        scope: scope.into_scope(),
        catalog,
        variant,
        no_install,
        dry_run,
        cancel: None,
    };
    let report = scpk_api::deps::add(start, &opts)?;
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
    let opts = scpk_api::deps::RemoveOptions {
        dependencies,
        filter,
        scope: scope.into_scope(),
        variant,
        prune_catalog,
        no_install,
        dry_run,
        cancel: None,
    };
    let report = scpk_api::deps::remove(start, &opts)?;
    if json {
        render::print_json(&report)?;
    } else {
        render::print_remove(&report)?;
    }
    Ok(())
}

pub(super) fn eject(
    start: &Path,
    filter: Vec<String>,
    json: bool,
    args: super::args::EjectArgs,
) -> Result<(), Failure> {
    let opts = scpk_api::deps::EjectOptions {
        dependencies: args.dependencies,
        filter,
        scope: if args.compile { Some(scpk_api::deps::DepScope::Compile) } else { args.scope.into_scope() },
        no_install: args.no_install,
        dry_run: args.dry_run,
        cancel: None,
    };
    let report = scpk_api::deps::eject(start, &opts)?;
    if json {
        render::print_json(&report)?;
    } else {
        render::print_eject(&report)?;
    }
    Ok(())
}

pub(super) fn update(
    start: &Path,
    filter: Vec<String>,
    json: bool,
    args: super::args::UpdateArgs,
) -> Result<(), Failure> {
    let pins = match (args.id, args.from, args.to, args.batch) {
        (None, None, None, None) => None,
        (Some(id), Some(from), Some(to), None) => Some(vec![scpk_api::deps::TargetedPin { id, from, to }]),
        (None, None, None, Some(file)) => {
            let path = start.join(file);
            let data = std::fs::read(&path)
                .map_err(|e| Failure::usage(format!("cannot read batch {}: {e}", path.display())))?;
            Some(
                serde_json::from_slice(&data)
                    .map_err(|e| Failure::usage(format!("invalid batch in {}: {e}", path.display())))?,
            )
        }
        _ => return Err(Failure::usage("use --id, --from and --to together, or --batch FILE alone".into())),
    };
    let opts = scpk_api::deps::UpdateOptions {
        dependencies: args.dependencies,
        pins,
        filter,
        latest: args.latest,
        pre: args.pre,
        scheme: args.scheme.map(Into::into),
        no_install: args.no_install,
        dry_run: args.dry_run,
        cancel: None,
    };
    let report = scpk_api::deps::update(start, &opts)?;
    if json {
        render::print_json(&report)?;
    } else {
        render::print_update(&report)?;
    }
    Ok(())
}

pub(super) fn inventory(start: &Path, filter: &[String], json: bool, locked: bool) -> Result<(), Failure> {
    let report = scpk_api::deps::inventory(start, filter, locked)?;
    if json {
        render::print_json(&report)?;
    } else {
        render::print_inventory(&report)?;
    }
    Ok(())
}

pub(super) fn candidates(
    start: &Path,
    filter: &[String],
    json: bool,
    id: &str,
    opts: scpk_api::deps::CandidateOptions,
) -> Result<(), Failure> {
    super::reject_filter(filter, "candidates")?;
    let report = scpk_api::deps::candidates_with_options(start, id, opts)?;
    if json {
        render::print_json(&report)?;
    } else {
        render::print_candidates(&report)?;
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
        scpk_api::deps::OutdatedOptions { dependencies, filter, pre, scheme: scheme.map(Into::into), cancel: None };
    let report = scpk_api::deps::outdated(start, &opts)?;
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
    let opts = scpk_api::deps::DedupeOptions {
        dependencies,
        filter,
        force,
        check,
        scheme: scheme.map(Into::into),
        no_install,
        dry_run,
    };
    let report = scpk_api::deps::dedupe(start, &opts)?;
    if json {
        render::print_json(&report)?;
    } else {
        render::print_dedupe(&report)?;
    }
    if report.ok { Ok(()) } else { Err(Failure::Silent) }
}
