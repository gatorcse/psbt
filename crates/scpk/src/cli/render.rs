//! Text and JSON report rendering helpers for the CLI.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;

use super::Failure;
use scpk_api::InstallSummary;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LaunchCommandJson {
    ok: bool,
    namespace: String,
    kind: &'static str,
    cwd: PathBuf,
    program: PathBuf,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stdin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    keep_stdin_open: Option<bool>,
}

/// Reports a failed stdout write on stderr (a closed pipe is not reported). When the output was
/// a JSON error, the exit code stays that error's.
pub(super) fn report_write_error(e: io::Error) {
    if e.kind() != io::ErrorKind::BrokenPipe {
        eprintln!("error: cannot write output: {e}");
    }
}

pub(super) fn report_ensure(summary: &InstallSummary) {
    for w in &summary.warnings {
        eprintln!("warning: {w}");
    }
    for n in &summary.notices {
        eprintln!("note: {n}");
    }
    if !summary.relocked.is_empty() || summary.fetch.downloaded > 0 {
        eprintln!("installed: {} re-locked, {} downloaded", summary.relocked.len(), summary.fetch.downloaded);
    }
}

pub(super) fn report_updated(files: &[String]) {
    if !files.is_empty() {
        eprintln!("updated {}", files.join(", "));
    }
}

pub(super) fn print_launch_command(
    json: bool,
    namespace: &str,
    kind: &'static str,
    command: &Command,
    stdin: Option<&str>,
) -> Result<(), Failure> {
    let cwd = match command.get_current_dir() {
        Some(dir) => dir.to_path_buf(),
        None => std::env::current_dir().map_err(|e| Failure::command(e.to_string()))?,
    };
    let program = PathBuf::from(command.get_program());
    let cmd_args: Vec<String> = command.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
    let env: BTreeMap<String, String> = command
        .get_envs()
        .filter_map(|(k, v)| Some((k.to_string_lossy().into_owned(), v?.to_string_lossy().into_owned())))
        .collect();
    if json {
        print_json(&LaunchCommandJson {
            ok: true,
            namespace: namespace.to_string(),
            kind,
            cwd,
            program,
            args: cmd_args,
            env,
            stdin: stdin.map(|line| format!("{line}\n")),
            keep_stdin_open: stdin.map(|_| true),
        })?;
        return Ok(());
    }
    let mut parts: Vec<String> = Vec::new();
    if !env.is_empty() {
        parts.push("env".into());
        for (k, v) in &env {
            parts.push(shell_word(&format!("{k}={v}")));
        }
    }
    parts.push(shell_word(&program.display().to_string()));
    parts.extend(cmd_args.iter().map(|a| shell_word(a)));
    let cmd_str = parts.join(" ");
    let cwd_word = shell_word(&cwd.display().to_string());
    let rendered = match stdin {
        None => format!("(cd {cwd_word} && {cmd_str})"),
        Some(req_line) => {
            let req_word = shell_word(req_line);
            let inner = format!(
                "cd {cwd_word} || exit $?; d=$(mktemp -d) || exit $?; f=\"$d/in\"; mkfifo \"$f\" || exit $?; \
                 p=; trap '[ -n \"${{p:-}}\" ] && kill \"$p\" 2>/dev/null; rm -rf \"$d\"' EXIT INT TERM; \
                 {{ printf '%s\\n' {req_word}; exec sleep 86400; }} >\"$f\" & p=$!; \
                 {cmd_str} <\"$f\"; s=$?; [ -n \"${{p:-}}\" ] && kill \"$p\" 2>/dev/null; wait \"$p\" 2>/dev/null; rm -rf \"$d\"; exit \"$s\""
            );
            format!("sh -c {}", shell_word(&inner))
        }
    };
    let mut out = io::stdout().lock();
    writeln!(out, "{rendered}")?;
    out.flush()?;
    Ok(())
}

pub(super) fn print_install_summary(s: &InstallSummary) -> io::Result<()> {
    for w in &s.warnings {
        eprintln!("warning: {w}");
    }
    for n in s.notes.iter().chain(&s.notices) {
        eprintln!("note: {n}");
    }
    let mut out = io::stdout().lock();
    let removed = if s.removed.is_empty() { String::new() } else { format!("removed {}", s.removed.join(", ")) };
    if !s.relocked.is_empty() || !s.boot_relocked.is_empty() {
        let mut what = Vec::new();
        if !s.relocked.is_empty() {
            what.push(format!("{} variant{}", s.relocked.len(), if s.relocked.len() == 1 { "" } else { "s" }));
        }
        if !s.boot_relocked.is_empty() {
            what.push(format!(
                "{} boot entr{}",
                s.boot_relocked.len(),
                if s.boot_relocked.len() == 1 { "y" } else { "ies" }
            ));
        }
        writeln!(
            out,
            "Resolved {} in {:.1}s{}{}",
            what.join(" and "),
            s.resolve_ms as f64 / 1000.0,
            if removed.is_empty() { String::new() } else { format!("; {removed}") },
            if s.lockfile_written { "; wrote scpk-lock.yaml" } else { "" }
        )?;
    } else if s.lockfile_written {
        if removed.is_empty() {
            writeln!(out, "Lockfile updated")?;
        } else {
            writeln!(out, "Lockfile updated ({removed})")?;
        }
    } else {
        writeln!(out, "Lockfile up to date ({} variants)", s.up_to_date)?;
    }
    if s.fetch.verified > 0 {
        writeln!(out, "Verified {} cached artifacts; {} re-downloaded", s.fetch.verified, s.fetch.repaired)?;
    }
    if s.fetch.downloaded > 0 {
        writeln!(
            out,
            "Downloaded {} artifact{} ({:.1} MB) in {:.1}s; {} already cached",
            s.fetch.downloaded,
            if s.fetch.downloaded == 1 { "" } else { "s" },
            s.fetch.bytes as f64 / 1_000_000.0,
            s.fetch_ms as f64 / 1000.0,
            s.fetch.present
        )?;
    } else {
        writeln!(out, "All {} artifacts cached", s.fetch.present)?;
    }
    out.flush()
}

/// What `scpk init` wrote, and what to run next (with `-C` when the root isn't the current
/// directory).
pub(super) fn print_init(report: &scpk_api::workspace::InitReport) -> io::Result<()> {
    for w in &report.warnings {
        eprintln!("warning: {w}");
    }
    let mut out = io::stdout().lock();
    let what = match report.kind {
        "single-module" => format!("Created project `{}`", report.module),
        "workspace" => format!("Created a workspace with module `{}`", report.module),
        _ => format!("Added module `{}` ({})", report.module, report.variants.join(", ")),
    };
    writeln!(out, "{what} in {}", report.root.display())?;
    for f in &report.created {
        writeln!(out, "  + {f}")?;
    }
    for f in &report.updated {
        writeln!(out, "  ~ {f}")?;
    }
    let c = dir_flag(&report.root);
    if report.kind == "single-module" {
        writeln!(out, "\nNext:\n  scpk {c}run      compile and run it\n  scpk {c}test")?;
    } else if report.kind == "workspace" {
        writeln!(out, "\nNext:\n  scpk {c}run {}      compile and run it\n  scpk {c}test", report.module)?;
    } else {
        writeln!(out, "\nNext: depend on it with `{}: workspace:*`, then `scpk {c}compile`", report.module)?;
    }
    Ok(())
}

/// `-C <root> ` for a suggested command, or nothing when the user is in `root` already. The
/// process's own directory, not `-C`'s: the suggested commands run from where the user is.
fn dir_flag(root: &Path) -> String {
    let here = std::env::current_dir().and_then(|d| d.canonicalize()).is_ok_and(|d| d == root);
    if here { String::new() } else { format!("-C {} ", shell_word(&root.display().to_string())) }
}

/// `s` as one shell word: as it is when plain, else single-quoted.
fn shell_word(s: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-".contains(c);
    if s.chars().all(plain) && !s.is_empty() { s.to_string() } else { format!("'{}'", s.replace('\'', r"'\''")) }
}

pub(super) fn print_convert(report: &scpk_api::deps::ConvertReport) -> io::Result<()> {
    for w in &report.warnings {
        eprintln!("warning: {w}");
    }
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "Converted {} into a workspace; module `{}` is now in {}",
        report.root.display(),
        report.module,
        report.module_dir
    )?;
    for m in &report.moved {
        writeln!(out, "  > {} -> {}", m.from, m.to)?;
    }
    for f in &report.created {
        writeln!(out, "  + {f}")?;
    }
    for f in &report.removed {
        writeln!(out, "  - {f}")?;
    }
    if !report.workspace_keys.is_empty() {
        writeln!(out, "Moved to {}: {}", scpk_api::workspace::WORKSPACE_FILE, report.workspace_keys.join(", "))?;
    }
    let c = dir_flag(&report.root);
    let scala = report.new_module_scala.as_ref().map(|v| format!(" --scala {v}")).unwrap_or_default();
    writeln!(out, "\nIts tests now run with {} as the working directory.", report.module_dir)?;
    match report.modules_pattern.strip_suffix("/*") {
        Some(parent) => writeln!(out, "Next: add a module with `scpk {c}init {}/<name>{scala}`", shell_word(parent))?,
        None => writeln!(
            out,
            "Next: to add modules, widen `modules:` in {} (it lists only {}), then run `scpk {c}init <dir>{scala}`",
            scpk_api::workspace::WORKSPACE_FILE,
            report.module_dir
        )?,
    }
    Ok(())
}

pub(super) fn print_extract_testkit(report: &scpk_api::deps::ExtractTestkitReport) -> io::Result<()> {
    for w in &report.warnings {
        eprintln!("warning: {w}");
    }
    let mut out = io::stdout().lock();
    let verb = if report.dry_run { "Dry run: would extract" } else { "Extracted" };
    writeln!(
        out,
        "{verb} testkit `{}` in {} from `{}`",
        report.testkit_module, report.testkit_dir, report.source_module
    )?;
    for f in &report.created {
        writeln!(out, "  + {f}")?;
    }
    for f in &report.updated {
        writeln!(out, "  ~ {f}")?;
    }
    for m in &report.files_moved {
        writeln!(out, "  > {} -> {}", m.from, m.to)?;
    }
    if !report.rewritten_dependents.is_empty() {
        writeln!(out, "Rewrote testDependencies in: {}", report.rewritten_dependents.join(", "))?;
    }
    if !report.dry_run {
        let c = dir_flag(&report.root);
        writeln!(out, "\nNext:\n  scpk {c}test")?;
    }
    out.flush()
}

pub(super) fn print_import(report: &scpk_api::workspace::ImportReport) -> io::Result<()> {
    for w in &report.warnings {
        eprintln!("warning [{}]: {}", w.scope, w.message);
        if let Some(help) = &w.help {
            eprintln!("  help: {help}");
        }
    }
    let mut out = io::stdout().lock();
    let sbt_note = if report.sbt_version.is_empty() { String::new() } else { format!(" (sbt {})", report.sbt_version) };
    let prefix = if report.dry_run { "Dry run: would import" } else { "Imported" };
    writeln!(
        out,
        "{prefix} {} sbt build with {} module{}{} in {}",
        report.kind,
        report.modules.len(),
        if report.modules.len() == 1 { "" } else { "s" },
        sbt_note,
        report.root.display()
    )?;
    for m in &report.modules {
        writeln!(out, "  * {} ({}) [{}]", m.name, m.dir, m.variants.join(", "))?;
    }
    if !report.skipped_aggregates.is_empty() {
        writeln!(out, "Skipped empty aggregate projects: {}", report.skipped_aggregates.join(", "))?;
    }
    for f in &report.created {
        writeln!(out, "  + {f}")?;
    }
    for f in &report.updated {
        writeln!(out, "  ~ {f}")?;
    }
    let non_builtin_plugins: Vec<_> =
        report.plugin_mappings.iter().filter(|p| !scpk_api::workspace::is_builtin_sbt_plugin(&p.plugin)).collect();
    if !non_builtin_plugins.is_empty() {
        writeln!(out, "\nPlugin mappings:")?;
        for p in non_builtin_plugins {
            writeln!(out, "  - {} ({:?}): {}", p.display_name, p.kind, p.summary)?;
        }
    }
    if !report.dry_run {
        let c = dir_flag(&report.root);
        writeln!(out, "\nNext:\n  scpk {c}install\n  scpk {c}compile\n  scpk {c}test")?;
    }
    out.flush()
}

fn edit_scope(scope: &str, location: &scpk_api::deps::EditLocation) -> String {
    let path = match &location.variant {
        Some(key) => format!("variants.{key}.{scope}"),
        None => scope.to_string(),
    };
    if location.variants.is_empty() { path } else { format!("{path} for {}", location.variants.join(", ")) }
}

pub(super) fn print_add(report: &scpk_api::deps::AddReport) -> io::Result<()> {
    for w in &report.warnings {
        eprintln!("warning: {w}");
    }
    let mut out = io::stdout().lock();
    let prefix = if report.dry_run { "Dry run: would add" } else { "Added" };
    for c in &report.changes {
        let ver = c.resolved_version.as_deref().map_or(String::new(), |v| format!(" ({v})"));
        writeln!(out, "{prefix} {} = {}{ver} in {} ({})", c.coord, c.spec, c.file, edit_scope(&c.scope, &c.location))?;
    }
    if let Some(s) = &report.install {
        print_deps_install_line(&mut out, s)?;
    }
    out.flush()
}

pub(super) fn print_remove(report: &scpk_api::deps::RemoveReport) -> io::Result<()> {
    for w in &report.warnings {
        eprintln!("warning: {w}");
    }
    let mut out = io::stdout().lock();
    let prefix = if report.dry_run { "Dry run: would remove" } else { "Removed" };
    for c in &report.changes {
        writeln!(out, "{prefix} {} from {} ({})", c.coord, c.file, edit_scope(&c.scope, &c.location))?;
    }
    if let Some(s) = &report.install {
        print_deps_install_line(&mut out, s)?;
    }
    out.flush()
}

pub(super) fn print_eject(report: &scpk_api::deps::EjectReport) -> io::Result<()> {
    for warning in &report.warnings {
        eprintln!("warning: {warning}");
    }
    let mut out = io::stdout().lock();
    if report.changes.is_empty() {
        writeln!(out, "No catalog references to eject")?;
    }
    let prefix = if report.dry_run { "Would eject" } else { "Ejected" };
    for c in &report.changes {
        writeln!(
            out,
            "{prefix} {} from catalog {} ({}) → local pin {} in {} at {} for {} ({})",
            c.coord,
            c.catalog,
            c.from,
            c.to,
            c.file,
            c.path.join("."),
            c.module,
            c.variants.join(", ")
        )?;
    }
    if let Some(s) = &report.install {
        print_deps_install_line(&mut out, s)?;
    }
    out.flush()
}

pub(super) fn print_update(report: &scpk_api::deps::UpdateReport) -> io::Result<()> {
    for w in &report.warnings {
        eprintln!("warning: {w}");
    }
    let mut out = io::stdout().lock();
    if report.changes.is_empty() {
        writeln!(out, "No dependency versions changed")?;
        return out.flush();
    }
    let prefix = if report.dry_run { "Dry run: would update" } else { "Updated" };
    for c in &report.changes {
        writeln!(
            out,
            "{prefix} {} {} → {} in {} ({}, {}) for {}",
            c.coord,
            c.from,
            c.to,
            c.file,
            version_source(&c.source, &c.bundles),
            c.scheme,
            c.variants.join(", ")
        )?;
    }
    if let Some(s) = &report.install {
        print_deps_install_line(&mut out, s)?;
    }
    out.flush()
}

fn version_source(source: &str, bundles: &[String]) -> String {
    if bundles.is_empty() || source.starts_with("bundles.") {
        source.to_owned()
    } else {
        format!("{source} via bundles [{}]", bundles.join(", "))
    }
}

pub(super) fn print_inventory(report: &scpk_api::deps::Inventory) -> io::Result<()> {
    use scpk_api::deps::Resolution;
    for w in &report.warnings {
        eprintln!("warning: {w}");
    }
    let mut out = io::stdout().lock();
    let status = match report.resolution {
        Resolution::Missing => "missing",
        Resolution::Stale => "stale",
        Resolution::Current { .. } => "current",
    };
    writeln!(out, "scpk-lock.yaml {status}")?;
    for dep in &report.dependencies {
        writeln!(
            out,
            "{}  {}  {} ({})",
            dep.coord,
            dep.current.as_deref().unwrap_or("bom"),
            dep.file,
            dep.path.join(".")
        )?;
    }
    for (variant, deps) in &report.workspace_dependencies {
        for dep in deps {
            writeln!(
                out,
                "{}  workspace:{}  {} ({})",
                dep.module,
                if dep.test { "test" } else { "*" },
                variant,
                dep.scope.key()
            )?;
        }
    }
    out.flush()
}

pub(super) fn print_candidates(report: &scpk_api::deps::CandidateReport) -> io::Result<()> {
    let mut out = io::stdout().lock();
    for warning in &report.warnings {
        eprintln!("warning: {warning}");
    }
    writeln!(out, "{} (current {})", report.coord, report.current)?;
    for candidate in &report.candidates {
        match &candidate.released_at {
            Some(date) => writeln!(out, "  {}  {date}", candidate.version)?,
            None => writeln!(out, "  {}", candidate.version)?,
        }
    }
    Ok(())
}

pub(super) fn print_outdated(report: &scpk_api::deps::OutdatedReport) -> io::Result<()> {
    for w in &report.warnings {
        eprintln!("warning: {w}");
    }
    let mut out = io::stdout().lock();
    if report.outdated.is_empty() {
        writeln!(out, "All {} checked dependencies are up to date", report.checked)?;
        return out.flush();
    }
    let w_coord = report.outdated.iter().map(|e| e.coord.len()).max().unwrap_or(10).max(10);
    let w_cur = report.outdated.iter().map(|e| e.current.len()).max().unwrap_or(7).max(7);
    let w_compat =
        report.outdated.iter().map(|e| e.compatible.as_deref().unwrap_or("-").len()).max().unwrap_or(10).max(10);
    let w_latest = report.outdated.iter().map(|e| e.latest.as_deref().unwrap_or("-").len()).max().unwrap_or(6).max(6);
    writeln!(
        out,
        "{:w_coord$}  {:w_cur$}  {:w_compat$}  {:w_latest$}  {:22}  SOURCE",
        "DEPENDENCY", "CURRENT", "COMPATIBLE", "LATEST", "SCHEME"
    )?;
    for e in &report.outdated {
        writeln!(
            out,
            "{:w_coord$}  {:w_cur$}  {:w_compat$}  {:w_latest$}  {:22}  {} ({})",
            e.coord,
            e.current,
            e.compatible.as_deref().unwrap_or("-"),
            e.latest.as_deref().unwrap_or("-"),
            e.scheme.to_string(),
            version_source(&e.source, &e.bundles),
            e.scope
        )?;
    }
    out.flush()
}

pub(super) fn print_dedupe(report: &scpk_api::deps::DedupeReport) -> io::Result<()> {
    for w in &report.warnings {
        eprintln!("warning: {w}");
    }
    let mut out = io::stdout().lock();
    if report.changes.is_empty() && report.conflicts.is_empty() {
        writeln!(out, "No versions to unify within the selection")?;
        return out.flush();
    }
    let prefix = if report.dry_run { "Would unify" } else { "Unified" };
    for c in &report.changes {
        writeln!(
            out,
            "{prefix} {} {} → {} in {} ({}, {}) for {}",
            c.coord,
            c.from,
            c.to,
            c.file,
            version_source(&c.source, &c.bundles),
            c.scheme,
            c.variants.join(", ")
        )?;
    }
    for c in &report.conflicts {
        writeln!(out, "conflict: {}", c.message)?;
    }
    if let Some(s) = &report.install {
        print_deps_install_line(&mut out, s)?;
    }
    out.flush()
}

fn print_deps_install_line(out: &mut impl Write, s: &InstallSummary) -> io::Result<()> {
    if !s.relocked.is_empty() || s.fetch.downloaded > 0 {
        writeln!(
            out,
            "Locked {} variant{}, downloaded {} artifact{}",
            s.relocked.len(),
            if s.relocked.len() == 1 { "" } else { "s" },
            s.fetch.downloaded,
            if s.fetch.downloaded == 1 { "" } else { "s" }
        )?;
    }
    Ok(())
}

pub(super) fn print_json<T: Serialize + ?Sized>(value: &T) -> io::Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, value)?;
    writeln!(out)?;
    out.flush()
}
