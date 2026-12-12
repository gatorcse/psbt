//! Dependency, manifest, lockfile, workspace query, init, convert, import, why, and config handlers.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::args::{
    ClasspathKindArg, ConfigCommand, ConvertTarget, GraphFormat, ImportSource, SchemaFile, ScopeArgs, VersionSchemeArg,
};
use super::{Failure, render};
use scpm_ide::ide;
use scpm_model::config::{ModuleFile, WorkspaceFile};
use scpm_model::filter;
use scpm_model::lockfile::Lockfile;
use scpm_model::workspace;
use scpm_resolve::install;

#[derive(Serialize)]
struct LsRow {
    id: String,
    module: String,
    dir: String,
}

#[derive(Serialize)]
struct TestkitJsonReport<'a> {
    #[serde(flatten)]
    report: &'a scpm_import::testkit::ExtractTestkitReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    install: Option<install::InstallSummary>,
}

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
                eprintln!("error: {message}");
                Failure::Config(d)
            }
            scpm_import::init::InitError::Io(_) => Failure::Command(message),
            scpm_import::init::InitError::Usage(_) => Failure::Usage(message),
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
            let opts = scpm_import::convert::ConvertOptions { module_dir };
            let report = scpm_import::convert::to_workspace(start, &opts).map_err(Failure::from)?;
            if json {
                render::print_json(&report)?;
            } else {
                render::print_convert(&report)?;
            }
            Ok(())
        }
        ConvertTarget::Testkit { module, name, module_dir, files, all, dry_run, no_install } => {
            super::reject_filter(filter, "convert testkit")?;
            let opts =
                scpm_import::testkit::ExtractTestkitOptions { module, name, dir: module_dir, files, all, dry_run };
            let mut staged = scpm_import::testkit::extract_testkit_staged(start, &opts).map_err(Failure::from)?;
            let mut install_summary = None;
            if !no_install && let Some((loaded, loaded_graph)) = staged.workspace.take() {
                let prev_lock = std::fs::read(loaded.root.join(scpm_model::lockfile::LOCK_FILE)).ok();
                let install_opts = scpm_build::toolchain::install_options();
                let (res, written_lock) =
                    scpm_build::toolchain::install_tracking_lock(&loaded, &loaded_graph, install_opts);
                let mut summary = match res {
                    Ok(s) => s,
                    Err(e) => {
                        let root = loaded.root.clone();
                        staged.rollback();
                        install::rollback_lockfile(&root, prev_lock.as_deref(), written_lock.as_deref());
                        return Err(Failure::from(e));
                    }
                };
                staged.report.warnings.extend(summary.warnings.iter().cloned());
                let refresh_target = Lockfile::read(&loaded.root).ok().flatten().and_then(|lock| {
                    scpm_build::toolchain::host_projection(&lock).ok().map(|(proj, _)| (loaded, proj))
                });
                ide::refresh_for_report(refresh_target, Some(&mut summary), &mut staged.report.warnings);
                install_summary = Some(summary);
            }
            let report = staged.finish();
            if json {
                render::print_json(&TestkitJsonReport { report: &report, install: install_summary })?;
            } else {
                render::print_extract_testkit(&report)?;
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
                    scpm_import::import::ImportError::Invalid(d) => {
                        eprintln!("error: {message}");
                        Failure::Config(d)
                    }
                    scpm_import::import::ImportError::Io(_) | scpm_import::import::ImportError::Sbt(_) => {
                        Failure::Command(message)
                    }
                    scpm_import::import::ImportError::Usage(_) => Failure::Usage(message),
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

pub(super) fn ls(start: &Path, filter: &[String], json: bool) -> Result<(), Failure> {
    let (ws, graph) = super::load(start)?;
    let selected = filter::select(&ws, &graph, filter, &super::invocation_dir(start)?)?;
    let rows: Vec<LsRow> = ws
        .modules
        .iter()
        .flat_map(|m| m.variants.iter().map(move |v| (m, v)))
        .filter(|(_, v)| selected.contains(&v.id))
        .map(|(m, v)| LsRow { id: v.id.clone(), module: m.name.clone(), dir: m.dir.clone() })
        .collect();
    if json {
        render::print_json(&rows)?;
    } else {
        let width = rows.iter().map(|r| r.id.len()).max().unwrap_or(0);
        let mut out = io::stdout().lock();
        for r in rows {
            writeln!(out, "{:width$}  {}", r.id, r.dir)?;
        }
        out.flush()?;
    }
    Ok(())
}

pub(super) fn config(
    start: &Path,
    filter: &[String],
    json: bool,
    action: Option<ConfigCommand>,
    targets: Vec<String>,
) -> Result<(), Failure> {
    match action {
        Some(ConfigCommand::Explain) => {
            let (ws, _) = super::load_quiet(start)?;
            let explanation = crate::explain::explain(&ws)?;
            if json {
                render::print_json(&explanation)?;
            } else {
                let mut out = io::stdout().lock();
                out.write_all(crate::explain::render(&explanation).as_bytes())?;
                out.flush()?;
            }
            Ok(())
        }
        None => {
            let (ws, graph) = super::load(start)?;
            let mut selectors = filter.to_vec();
            selectors.extend(targets);
            let selected = filter::select(&ws, &graph, &selectors, &super::invocation_dir(start)?)?;
            let variants: Vec<_> = ws.variants().filter(|v| selected.contains(&v.id)).collect();
            if json {
                render::print_json(&variants)?;
            } else {
                let mut out = io::stdout().lock();
                out.write_all(serde_yaml_ng::to_string(&variants).expect("variants serialize").as_bytes())?;
                out.flush()?;
            }
            Ok(())
        }
    }
}

pub(super) fn install_cmd(
    start: &Path,
    json: bool,
    frozen: bool,
    verify: bool,
    systems: Vec<String>,
    all_systems: bool,
    reset_systems: bool,
) -> Result<(), Failure> {
    let (ws, graph) = super::load_quiet(start)?;
    let frozen = frozen || scpm_fs::fs_util::in_ci();
    let toolchain_jdk_warning = super::check_toolchain_jdk(&ws, frozen)?;
    for s in &systems {
        super::check_system_name(s)?;
    }
    let restore = if all_systems {
        install::RestoreSystems::All
    } else if systems.is_empty() {
        install::RestoreSystems::Host
    } else {
        install::RestoreSystems::Also(systems)
    };
    let mut helper_warnings = Vec::new();
    if verify {
        let helper_report = scpm_jvm::helpers::verify_cached().map_err(|e| Failure::Command(e.to_string()))?;
        if helper_report.repaired > 0 {
            helper_warnings.push(format!(
                "{} cached helper jar{} did not match the built-in list and {} downloaded again",
                helper_report.repaired,
                if helper_report.repaired == 1 { "" } else { "s" },
                if helper_report.repaired == 1 { "was" } else { "were" }
            ));
        }
    }
    let mut opts = scpm_build::toolchain::install_options();
    opts.frozen = frozen;
    opts.verify = verify;
    opts.restore = restore;
    opts.reset_systems = reset_systems;
    opts.upgrade_systems = true;
    let mut summary = scpm_build::toolchain::install(&ws, &graph, opts)?;
    summary.warnings.extend(helper_warnings);
    summary.warnings.splice(0..0, ws.warnings.iter().cloned());
    if let Some(warning) = toolchain_jdk_warning {
        summary.warnings.push(warning);
    }
    if let Some(notice) = workspace::test_dep_notice(&ws) {
        summary.notes.push(notice);
    }
    if json {
        render::print_json(&summary)?;
    } else {
        render::print_install_summary(&summary)?;
    }
    if !frozen && let Some(lock) = Lockfile::read(&ws.root).map_err(|e| Failure::Command(e.to_string()))? {
        let (lock, _) = scpm_build::toolchain::host_projection(&lock)?;
        render::report_refresh(&ide::refresh(&ws, &lock));
    }
    Ok(())
}

pub(super) fn why(
    start: &Path,
    filter: &[String],
    json: bool,
    artifact: String,
    system: Option<String>,
) -> Result<(), Failure> {
    let (ws, graph) = super::load(start)?;
    let host = scpm_jvm::jdk::host().system.clone();
    if let Some(s) = &system {
        super::check_system_name(s)?;
    }
    let target = system.unwrap_or_else(|| host.clone());
    // Query-only install: re-locks if stale, restores no JARs (graph needs POMs only,
    // so `why --system S` works offline without cached JARs).
    let (lock, summary, outside_note) =
        scpm_build::toolchain::ensure_without_restore(&ws, &graph, false, Some(&target))?;
    render::report_ensure(&summary);
    let install_notices = summary.notices;
    let prior_notice = !install_notices.is_empty();
    let selected: Vec<String> =
        filter::select(&ws, &graph, filter, &super::invocation_dir(start)?)?.into_iter().collect();
    let mut report = crate::why::why(&ws, &graph, &lock, &artifact, &selected, &target, prior_notice)?;
    report.notices.extend(outside_note);
    if json {
        // The install before `why` may have taken the notice (printed on stderr); keep it here too.
        report.notices.splice(0..0, install_notices);
        report.warnings.splice(0..0, ws.warnings);
        render::print_json(&report)?;
    } else {
        // Warnings were printed by `load` and `report_ensure` already.
        for n in &report.notices {
            eprintln!("note: {n}");
        }
        let mut out = io::stdout().lock();
        if report.paths.is_empty() && report.unexplained.is_empty() && report.truncated.is_empty() {
            writeln!(out, "`{artifact}` is not on any selected classpath")?;
        }
        for p in &report.paths {
            writeln!(out, "{}", crate::why::format_path(p))?;
        }
        for t in &report.truncated {
            writeln!(out, "{}", crate::why::format_truncated(t))?;
        }
        for u in &report.unexplained {
            writeln!(
                out,
                "{}: {} is on the classpath, but the resolver reported no dependency chain to it",
                u.variant,
                u.artifacts.join(", ")
            )?;
        }
        out.flush()?;
    }
    Ok(())
}

pub(super) fn classpath(
    start: &Path,
    filter: &[String],
    json: bool,
    target: String,
    kind: ClasspathKindArg,
    frozen: bool,
    system: Option<String>,
) -> Result<(), Failure> {
    if let Some(s) = &system {
        super::check_system_name(s)?;
    }
    let (ws, graph) = super::load(start)?;
    let id = super::select_single_variant(&ws, &graph, Some(target), filter, start, "print the classpath of")?;
    let lock = match &system {
        Some(s) => {
            let (lock, summary) = scpm_build::toolchain::ensure_for(&ws, &graph, frozen, Some(s))?;
            render::report_ensure(&summary);
            lock
        }
        None => super::ensure_installed(&ws, &graph, frozen)?.0,
    };
    let files = install::classpath_files(&ws, &lock, &id, kind.into())?;
    if json {
        render::print_json(&files)?;
    } else {
        let mut out = io::stdout().lock();
        writeln!(out, "{}", scpm_jvm::jdk::join_classpath(&files))?;
        out.flush()?;
    }
    Ok(())
}

pub(super) fn graph(start: &Path, filter: &[String], json: bool, format: GraphFormat) -> Result<(), Failure> {
    let (ws, graph) = super::load(start)?;
    let selected = filter::select(&ws, &graph, filter, &super::invocation_dir(start)?)?;
    let order: Vec<&String> = graph.order.iter().filter(|id| selected.contains(*id)).collect();
    let edges: Vec<_> = graph.edges.iter().filter(|e| selected.contains(&e.from) && selected.contains(&e.to)).collect();
    let format = if json { GraphFormat::Json } else { format };
    let mut out = io::stdout().lock();
    match format {
        GraphFormat::Json => render::print_json(&serde_json::json!({"order": order, "edges": edges}))?,
        GraphFormat::Text => {
            for id in order {
                let deps: Vec<String> = graph
                    .dependencies_of(id)
                    .filter(|e| selected.contains(&e.to))
                    .map(|e| match e.scope {
                        workspace::Scope::Compile => e.to.clone(),
                        workspace::Scope::Test if e.target_test => format!("{} (test->test)", e.to),
                        scope => {
                            format!("{} ({})", e.to, serde_json::to_value(scope).expect("scope").as_str().unwrap_or(""))
                        }
                    })
                    .collect();
                if deps.is_empty() {
                    writeln!(out, "{id}")?;
                } else {
                    writeln!(out, "{id} → {}", deps.join(", "))?;
                }
            }
        }
        GraphFormat::Dot => {
            writeln!(out, "digraph scpm {{")?;
            for id in order {
                writeln!(out, "  \"{id}\";")?;
            }
            for e in edges {
                let style = if e.target_test {
                    " [style=dashed, label=\"test->test\"]"
                } else if e.scope == workspace::Scope::Test {
                    " [style=dashed]"
                } else {
                    ""
                };
                writeln!(out, "  \"{}\" -> \"{}\"{style};", e.from, e.to)?;
            }
            writeln!(out, "}}")?;
        }
    }
    out.flush()?;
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
    let opts = crate::deps::AddOptions {
        dependencies,
        filter,
        scope: scope.into_scope(),
        catalog,
        variant,
        no_install,
        dry_run,
        cancel: None,
    };
    let mut report = crate::deps::add(start, &opts)?;
    ide::refresh_for_report(report.refresh.take(), report.install.as_mut(), &mut report.warnings);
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
    let opts = crate::deps::RemoveOptions {
        dependencies,
        filter,
        scope: scope.into_scope(),
        variant,
        prune_catalog,
        no_install,
        dry_run,
        cancel: None,
    };
    let mut report = crate::deps::remove(start, &opts)?;
    ide::refresh_for_report(report.refresh.take(), report.install.as_mut(), &mut report.warnings);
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
    let opts = crate::deps::UpdateOptions {
        dependencies,
        filter,
        latest,
        pre,
        scheme: scheme.map(Into::into),
        no_install,
        dry_run,
        cancel: None,
    };
    let mut report = crate::deps::update(start, &opts)?;
    ide::refresh_for_report(report.refresh.take(), report.install.as_mut(), &mut report.warnings);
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
    let opts = crate::deps::OutdatedOptions { dependencies, filter, pre, scheme: scheme.map(Into::into), cancel: None };
    let report = crate::deps::outdated(start, &opts)?;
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
    let opts = crate::deps::DedupeOptions {
        dependencies,
        filter,
        force,
        check,
        scheme: scheme.map(Into::into),
        no_install,
        dry_run,
    };
    let mut report = crate::deps::dedupe(start, &opts)?;
    ide::refresh_for_report(report.refresh.take(), report.install.as_mut(), &mut report.warnings);
    if json {
        render::print_json(&report)?;
    } else {
        render::print_dedupe(&report)?;
    }
    if report.ok { Ok(()) } else { Err(Failure::Silent) }
}
