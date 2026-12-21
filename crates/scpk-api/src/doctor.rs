//! `scpk doctor`: read-only health and environment diagnostics (`#42`).

use std::fs;
use std::path::Path;

use serde::Serialize;

use crate::query::{SecretInfo, explain_workspace};
use scpk_fs::fs_util;
use scpk_jvm::aot::{self, AotAvailability};
use scpk_jvm::jdk;
use scpk_jvm::worker;
use scpk_model::lockfile::{LockError, Lockfile};
use scpk_model::workspace;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Ok,
    Warn,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Check {
    pub id: String,
    pub category: &'static str,
    pub status: CheckStatus,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub help: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorSummary {
    pub passed: usize,
    pub warnings: usize,
    pub errors: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DoctorReport {
    pub ok: bool,
    pub summary: DoctorSummary,
    pub checks: Vec<Check>,
}

impl Check {
    fn ok(id: impl Into<String>, category: &'static str, message: impl Into<String>) -> Self {
        Self { id: id.into(), category, status: CheckStatus::Ok, message: message.into(), detail: None, help: None }
    }

    fn warn(id: impl Into<String>, category: &'static str, message: impl Into<String>) -> Self {
        Self { id: id.into(), category, status: CheckStatus::Warn, message: message.into(), detail: None, help: None }
    }

    fn error(id: impl Into<String>, category: &'static str, message: impl Into<String>) -> Self {
        Self { id: id.into(), category, status: CheckStatus::Error, message: message.into(), detail: None, help: None }
    }

    fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    fn with_help(mut self, help: impl Into<String>) -> Self {
        self.help = Some(help.into());
        self
    }
}

/// Runs environment, cache, daemon, and (when inside a workspace) workspace diagnostics without
/// mutating workspace files or caches.
pub fn run(start: &Path) -> DoctorReport {
    let mut checks = Vec::new();
    check_jdks_and_aot(&mut checks);
    check_caches(&mut checks);
    check_daemons(&mut checks);
    check_workspace(start, &mut checks);

    let passed = checks.iter().filter(|c| c.status == CheckStatus::Ok).count();
    let warnings = checks.iter().filter(|c| c.status == CheckStatus::Warn).count();
    let errors = checks.iter().filter(|c| c.status == CheckStatus::Error).count();
    DoctorReport { ok: errors == 0, summary: DoctorSummary { passed, warnings, errors }, checks }
}

fn split_help(msg: String) -> (String, Option<String>) {
    match msg.split_once("\n  help: ") {
        Some((head, help)) => (head.to_string(), Some(help.to_string())),
        None => (msg, None),
    }
}

fn check_jdks_and_aot(checks: &mut Vec<Check>) {
    let java = match worker::java() {
        Ok(java) => {
            let host = jdk::host();
            let check = if let Some(note) = &host.note {
                Check::warn("jdk", "jdk", format!("JDK {} (from {}); {note}", java.version, java.source))
            } else {
                Check::ok(
                    "jdk",
                    "jdk",
                    format!("JDK {} (from {}, host system {})", java.version, java.source, host.system),
                )
            };
            checks.push(check.with_detail(java.path.display().to_string()));
            Some(java)
        }
        Err(err) => {
            checks.push(
                Check::error("jdk", "jdk", format!("no usable JDK {}+ detected: {err}", worker::MIN_JAVA))
                    .with_help("install JDK 25 via `mise` or set `SCPK_JAVA_HOME` / `JAVA_HOME`"),
            );
            None
        }
    };

    if let Some(java) = java {
        let arch_check = match jdk::check_worker() {
            Ok(()) => Check::ok(
                "jdk.arch",
                "jdk",
                format!("project and compile worker JDK architectures match ({})", jdk::host().system),
            ),
            Err(msg) => {
                let (head, help) = split_help(msg);
                let mut c = Check::error("jdk.arch", "jdk", head);
                if let Some(help) = help {
                    c = c.with_help(help);
                }
                c
            }
        };
        checks.push(arch_check);

        let aot_check = match aot::availability(&java) {
            AotAvailability::Available { cache_dir, archives } => Check::ok(
                "aot",
                "jdk",
                format!(
                    "Project Leyden AOT caching is available ({archives} archive{})",
                    if archives == 1 { "" } else { "s" }
                ),
            )
            .with_detail(cache_dir.display().to_string()),
            AotAvailability::JdkTooOld { detected, min } => Check::warn(
                "aot",
                "jdk",
                format!("JDK {detected} does not support Project Leyden AOT caching (requires JDK {min}+)"),
            )
            .with_help(format!("install JDK {min}+ via `mise` for faster cold helper startup")),
            AotAvailability::DisabledByEnv => {
                Check::warn("aot", "jdk", "Project Leyden AOT caching is disabled (`SCPK_NO_AOT` is set)")
                    .with_help("unset `SCPK_NO_AOT` to re-enable AOT caching")
            }
            AotAvailability::IncompatibleAmbientEnv { vars } => Check::warn(
                "aot",
                "jdk",
                format!("Project Leyden AOT caching is bypassed by JVM flags in {}", vars.join(", ")),
            ),
            AotAvailability::NoCacheDir => {
                Check::warn("aot", "jdk", "cannot determine Project Leyden AOT cache directory")
                    .with_help("set `SCPK_AOT_DIR` to a writable directory")
            }
        };
        checks.push(aot_check);
    }
}

fn check_caches(checks: &mut Vec<Check>) {
    checks.push(check_coursier_cache_dir(&scpk_fs::cache::cache_dir()));
    match scpk_jvm::helpers::cache_dir() {
        Ok(dir) => checks.push(check_helpers_dir(&dir)),
        Err(e) => checks.push(Check::warn("cache.helpers", "cache", format!("helper JAR cache unavailable: {e}"))),
    }
    match aot::cache_dir() {
        Some(dir) => checks.push(check_aot_cache_dir(&dir)),
        None => checks.push(Check::warn("cache.aot", "cache", "AOT cache directory is unknown")),
    }
}

fn is_readonly_or_unwritable(dir: &Path, meta: &fs::Metadata) -> bool {
    if meta.permissions().readonly() {
        return true;
    }
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        if let Ok(c_path) = CString::new(dir.as_os_str().as_bytes()) {
            // SAFETY: c_path is NUL-terminated and W_OK | X_OK only queries permissions without mutating.
            let rc = unsafe { libc::access(c_path.as_ptr(), libc::W_OK | libc::X_OK) };
            if rc != 0 {
                return true;
            }
        }
    }
    false
}

fn dir_accessibility_error(id: &str, label: &str, dir: &Path) -> Option<Check> {
    if fs::symlink_metadata(dir).is_ok() {
        let Ok(meta) = fs::metadata(dir) else {
            return Some(Check::error(id, "cache", format!("{label} path is not a directory: {}", dir.display())));
        };
        if !meta.is_dir() {
            return Some(Check::error(id, "cache", format!("{label} path is not a directory: {}", dir.display())));
        }
        if let Err(e) = fs::read_dir(dir) {
            return Some(Check::error(id, "cache", format!("cannot read {label} directory {}: {e}", dir.display())));
        }
        if is_readonly_or_unwritable(dir, &meta) {
            return Some(Check::error(id, "cache", format!("{label} directory {} is read-only", dir.display())));
        }
        return None;
    }
    // Directory does not exist yet: check nearest existing ancestor.
    for ancestor in dir.ancestors().skip(1) {
        if let Ok(meta) = fs::metadata(ancestor) {
            if !meta.is_dir() {
                return Some(Check::error(
                    id,
                    "cache",
                    format!("{label} parent {} is not a directory", ancestor.display()),
                ));
            }
            if is_readonly_or_unwritable(ancestor, &meta) {
                return Some(Check::error(id, "cache", format!("{label} parent {} is read-only", ancestor.display())));
            }
            break;
        }
    }
    None
}

fn check_coursier_cache_dir(dir: &Path) -> Check {
    if let Some(err) = dir_accessibility_error("cache.coursier", "coursier cache", dir) {
        return err;
    }
    if dir.exists() {
        Check::ok("cache.coursier", "cache", "coursier artifact cache is readable and writable")
            .with_detail(dir.display().to_string())
    } else {
        Check::ok("cache.coursier", "cache", "coursier artifact cache not created yet")
            .with_detail(dir.display().to_string())
    }
}

pub(crate) fn check_helpers_dir(dir: &Path) -> Check {
    if let Some(err) = dir_accessibility_error("cache.helpers", "helper JAR cache", dir) {
        return err;
    }
    if !dir.exists() {
        return Check::ok("cache.helpers", "cache", "helper JAR cache not created yet")
            .with_detail(dir.display().to_string());
    }
    let mut jars = 0usize;
    let mut bad_verdicts = 0usize;
    let mut part_files = 0usize;
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(".jar") && path.is_file() {
            jars += 1;
        } else if name.ends_with(".scpk-sha256") && path.is_file() {
            if !fs_util::is_valid_verdict_file(&path) {
                bad_verdicts += 1;
            }
        } else if name.ends_with(".part") && path.is_file() {
            part_files += 1;
        }
    }
    if bad_verdicts > 0 || part_files > 0 {
        return Check::warn(
            "cache.helpers",
            "cache",
            format!(
                "helper JAR cache has {bad_verdicts} corrupt verdict file(s) and {part_files} leftover .part file(s)"
            ),
        )
        .with_detail(dir.display().to_string())
        .with_help("corrupt verdict files self-heal on next use, or run `scpk install --verify`");
    }
    Check::ok(
        "cache.helpers",
        "cache",
        format!("helper JAR cache is healthy ({jars} cached jar{})", if jars == 1 { "" } else { "s" }),
    )
    .with_detail(dir.display().to_string())
}

fn check_aot_cache_dir(dir: &Path) -> Check {
    if let Some(err) = dir_accessibility_error("cache.aot", "AOT cache", dir) {
        return err;
    }
    if !dir.exists() {
        return Check::ok("cache.aot", "cache", "AOT cache not created yet").with_detail(dir.display().to_string());
    }
    let inspection = aot::inspect_cache_dir(dir);
    if inspection.stale_temps > 0 {
        return Check::warn(
            "cache.aot",
            "cache",
            format!("AOT cache has {} leftover .aot.tmp-* file(s)", inspection.stale_temps),
        )
        .with_detail(dir.display().to_string());
    }
    Check::ok(
        "cache.aot",
        "cache",
        format!(
            "AOT cache is healthy ({} archive{})",
            inspection.archives,
            if inspection.archives == 1 { "" } else { "s" }
        ),
    )
    .with_detail(dir.display().to_string())
}

fn check_daemons(checks: &mut Vec<Check>) {
    if !scpk_jvm::daemon::SUPPORTED {
        checks.push(Check::ok(
            "daemons",
            "daemon",
            "shared compile daemon is not supported on this platform; foreground workers are used",
        ));
        return;
    }
    if scpk_jvm::daemon::existing_dir().is_none() {
        checks.push(Check::ok("daemons", "daemon", "no compile daemons running"));
        return;
    }
    let daemons = scpk_jvm::daemon::list_read_only();
    let failures = scpk_jvm::daemon::recent_failures();
    let unhealthy: Vec<String> = daemons
        .iter()
        .filter(|d| d.state != "running")
        .map(|d| format!("{} (pid {}, {})", d.key, d.pid.map_or_else(|| "?".into(), |p| p.to_string()), d.state))
        .collect();
    if !unhealthy.is_empty() || !failures.is_empty() {
        let mut details = unhealthy;
        details.extend(failures.iter().map(|(k, r)| format!("failed {k}: {r}")));
        checks.push(
            Check::warn("daemons", "daemon", "compile daemon state has warnings")
                .with_detail(details.join("\n"))
                .with_help("run `scpk daemon stop --force` or inspect `scpk daemon logs`"),
        );
        return;
    }
    let msg = if daemons.is_empty() {
        "no compile daemons running".to_string()
    } else {
        format!("{} compile daemon{} running cleanly", daemons.len(), if daemons.len() == 1 { "" } else { "s" })
    };
    checks.push(Check::ok("daemons", "daemon", msg));
}

fn check_workspace(start: &Path, checks: &mut Vec<Check>) {
    // An accessible directory outside a workspace is fine. A missing path,
    // non-directory or inaccessible directory is a failed health check.
    let root = match start.canonicalize().and_then(|path| fs::read_dir(&path).map(|_| path)) {
        Ok(path) => path,
        Err(error) => {
            checks.push(Check::error("workspace", "workspace", format!("cannot access {}: {error}", start.display())));
            return;
        }
    };
    if workspace::find_root(&root).is_err() {
        checks.push(Check::ok("workspace", "workspace", "no workspace found; skipping workspace checks"));
        return;
    }
    let ws = match workspace::load(&root) {
        Ok(ws) => ws,
        Err(diags) => {
            checks.push(
                Check::error("workspace", "workspace", "workspace configuration has errors")
                    .with_detail(diags.to_string())
                    .with_help("fix the workspace configuration errors"),
            );
            return;
        }
    };

    let variants = ws.variants().count();
    let modules = ws.modules.len();
    let ws_summary = format!(
        "{modules} module{}, {variants} variant{}",
        if modules == 1 { "" } else { "s" },
        if variants == 1 { "" } else { "s" },
    );
    if ws.warnings.is_empty() {
        checks.push(Check::ok("workspace", "workspace", format!("workspace loaded ({ws_summary})")));
    } else {
        checks.push(
            Check::warn(
                "workspace",
                "workspace",
                format!("workspace loaded with {} warning(s) ({ws_summary})", ws.warnings.len()),
            )
            .with_detail(ws.warnings.join("\n")),
        );
    }

    let lock = Lockfile::read(&ws.root).and_then(|lock| {
        if let Some(lock) = &lock {
            scpk_resolve::lock_graph::Index::read(lock)?;
        }
        Ok(lock)
    });
    match lock {
        Ok(Some(_)) => checks.push(Check::ok("lockfile", "workspace", "scpk-lock.yaml is readable")),
        Ok(None) => checks.push(
            Check::warn("lockfile", "workspace", "scpk-lock.yaml not found")
                .with_help("run `scpk install` to generate the lockfile"),
        ),
        Err(e @ LockError::Graphs(_)) => checks.push(
            Check::error("lockfile", "workspace", e.to_string())
                .with_help("restore a valid v2 lock from version control and run `scpk install`"),
        ),
        Err(e) => checks.push(
            Check::error("lockfile", "workspace", e.to_string())
                .with_help("run `scpk install` locally to regenerate scpk-lock.yaml"),
        ),
    }

    if let Some(configured) = ws.config.toolchain.jdk.as_deref() {
        let res = jdk::check_toolchain_jdk(Some(configured));
        let settings = ws.setting_file("toolchain");
        let check = match res.message(settings) {
            None => Check::ok("jdk.toolchain", "jdk", format!("detected JDK matches `toolchain.jdk` (`{configured}`)")),
            Some(msg) => {
                let (head, help) = split_help(msg);
                let mut c = match res {
                    jdk::ToolchainJdkCheck::Mismatch { .. } => Check::warn("jdk.toolchain", "jdk", head),
                    jdk::ToolchainJdkCheck::Missing { .. } => Check::error("jdk.toolchain", "jdk", head),
                    jdk::ToolchainJdkCheck::Ok => unreachable!(),
                };
                if let Some(help) = help {
                    c = c.with_help(help);
                }
                c
            }
        };
        checks.push(check);
    }

    match explain_workspace(&ws) {
        Ok(explanation) => {
            let mut proxy_errors = Vec::new();
            let mut cred_warnings = Vec::new();
            let check_secret = |label: &str, repo_id: &str, s: &SecretInfo, out: &mut Vec<String>| match s {
                SecretInfo::Env { name, set: false } => {
                    out.push(format!("{repo_id}: {label} environment variable `{name}` is not set"));
                }
                SecretInfo::File { path, exists: false } => {
                    out.push(format!("{repo_id}: {label} file `{path}` does not exist"));
                }
                _ => {}
            };
            for r in &explanation.repositories {
                if let Some(err) = &r.proxy_error {
                    proxy_errors.push(format!("{}: {err}", r.id));
                }
                if let Some(c) = &r.credentials {
                    if let Some(user) = &c.user {
                        check_secret("username", &r.id, user, &mut cred_warnings);
                    }
                    check_secret(
                        if c.kind == "bearer" { "bearer token" } else { "password" },
                        &r.id,
                        &c.secret,
                        &mut cred_warnings,
                    );
                }
            }
            cred_warnings.extend(explanation.warnings);
            if !proxy_errors.is_empty() {
                checks.push(
                    Check::error("credentials", "credentials", "repository proxy configuration has errors")
                        .with_detail(proxy_errors.join("\n"))
                        .with_help("run `scpk config explain` for details"),
                );
            } else if !cred_warnings.is_empty() {
                checks.push(
                    Check::warn("credentials", "credentials", "repository credential configuration has warnings")
                        .with_detail(cred_warnings.join("\n"))
                        .with_help("run `scpk config explain` for details"),
                );
            } else {
                let n = explanation.repositories.len();
                checks.push(Check::ok(
                    "credentials",
                    "credentials",
                    format!(
                        "{n} repositor{} configured; credentials and proxies look healthy",
                        if n == 1 { "y" } else { "ies" }
                    ),
                ));
            }
        }
        Err(e) => checks.push(
            Check::error("credentials", "credentials", format!("failed to inspect repositories: {e}"))
                .with_help("run `scpk config explain` for details"),
        ),
    }

    let mut scala3_count = 0usize;
    let mut below_floor = Vec::new();
    for v in ws.variants() {
        if let Some(scala) = &v.scala
            && scala.binary == "3"
        {
            scala3_count += 1;
            if below_metals_v2_floor(&scala.full) {
                below_floor.push(format!("{} ({})", v.id, scala.full));
            }
        }
    }
    if !below_floor.is_empty() {
        checks.push(
            Check::warn(
                "metals.scala3",
                "ide",
                format!(
                    "{} Scala 3 variant{} below the Metals v2 fast-navigation floor (3.3.8+ LTS / 3.8.4+)",
                    below_floor.len(),
                    if below_floor.len() == 1 { " is" } else { "s are" }
                ),
            )
            .with_detail(below_floor.join(", "))
            .with_help("upgrade Scala 3 to 3.3.8+ (LTS) or 3.8.4+ for Metals v2 sourcepath-based fast navigation"),
        );
    } else if scala3_count > 0 {
        checks.push(Check::ok(
            "metals.scala3",
            "ide",
            format!("all {scala3_count} Scala 3 variant(s) meet the Metals v2 floor (3.3.8+ LTS / 3.8.4+)"),
        ));
    }

    let test_edges = workspace::test_to_test_edges(&ws);
    if !test_edges.is_empty() {
        let mut targets: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        let detail: Vec<String> = test_edges
            .iter()
            .map(|(from, to)| {
                targets.insert(to.as_str());
                format!("{from} -> {to}")
            })
            .collect();
        let first_target = targets.iter().next().copied().unwrap_or("<module>");
        checks.push(
            Check::warn(
                "workspace.test-to-test",
                "workspace",
                format!("{} module dependency edge(s) use `workspace:test` (test->test)", test_edges.len()),
            )
            .with_detail(detail.join(", "))
            .with_help(format!(
                "extract shared test helpers into a regular module (e.g. `scpk convert testkit {first_target}`) \
                 for better incremental caching and IDE support"
            )),
        );
    }
}

/// Metals v2's sourcepath-based fast navigation requires Scala 3.3.8+ (LTS) or 3.8.4+.
/// Scala 2.x variants return `false`.
pub(crate) fn below_metals_v2_floor(version: &str) -> bool {
    let (core, pre) = match version.split_once('-') {
        Some((core, suffix)) => (core, Some(suffix)),
        None => (version, None),
    };
    let mut parts = core.split('.');
    let Some(Ok(major)) = parts.next().map(str::parse::<u32>) else {
        return false;
    };
    if major != 3 {
        return false;
    }
    let Some(Ok(minor)) = parts.next().map(str::parse::<u32>) else {
        return false;
    };
    let patch = parts.next().and_then(|p| p.parse::<u32>().ok()).unwrap_or(0);
    match minor {
        0..=2 => true,
        3 => patch < 8 || (patch == 8 && pre.is_some()),
        4..=7 => true,
        8 => patch < 4 || (patch == 4 && pre.is_some()),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_distinguishes_missing_paths_from_an_empty_directory() {
        let dir = tempfile::tempdir().unwrap();
        let mut checks = Vec::new();
        check_workspace(dir.path(), &mut checks);
        assert_eq!(checks[0].status, CheckStatus::Ok);
        let missing = dir.path().join("missing");
        checks.clear();
        check_workspace(&missing, &mut checks);
        assert_eq!(checks[0].status, CheckStatus::Error);
        assert!(checks[0].message.contains("missing"));
        fs::write(&missing, "file").unwrap();
        checks.clear();
        check_workspace(&missing, &mut checks);
        assert_eq!(checks[0].status, CheckStatus::Error);
    }

    #[test]
    fn metals_v2_floor_versions() {
        for ok in ["2.13.18", "2.12.20", "3.3.8", "3.3.9", "3.8.4", "3.8.5", "3.9.0", "3.10.0"] {
            assert!(!below_metals_v2_floor(ok), "{ok} should meet the Metals v2 floor");
        }
        for below in ["3.0.2", "3.2.2", "3.3.0", "3.3.7", "3.3.8-RC1", "3.4.2", "3.7.4", "3.8.3", "3.8.4-RC1"] {
            assert!(below_metals_v2_floor(below), "{below} should be below the Metals v2 floor");
        }
    }

    #[test]
    fn corrupt_helper_verdict_is_warned() {
        let dir = tempfile::tempdir().unwrap();
        let jar = dir.path().join("abc.jar");
        fs::write(&jar, b"jar").unwrap();
        let verdict = fs_util::verdict_path(&jar);
        fs::write(&verdict, b"{not valid json").unwrap();
        let check = check_helpers_dir(dir.path());
        assert_eq!(check.status, CheckStatus::Warn, "{check:?}");
        assert!(check.message.contains("1 corrupt verdict file(s)"), "{check:?}");
    }

    #[test]
    fn aot_cache_counts_temp_leftovers_without_counting_archives() {
        use std::time::{Duration, SystemTime};

        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("compile-worker-abc123.aot");
        let lock = dir.path().join("compile-worker-abc123.lock");
        fs::write(&archive, b"aot").unwrap();
        fs::write(&lock, b"").unwrap();

        let healthy = check_aot_cache_dir(dir.path());
        assert_eq!(healthy.status, CheckStatus::Ok, "{healthy:?}");
        assert!(healthy.message.contains("1 archive)"), "{healthy:?}");

        // Fresh .aot.tmp-* within grace age (active training) must not warn.
        let leftover = dir.path().join("compile-worker-abc123.aot.tmp-1234-1");
        fs::write(&leftover, b"tmp").unwrap();
        let active = check_aot_cache_dir(dir.path());
        assert_eq!(active.status, CheckStatus::Ok, "{active:?}");
        assert!(active.message.contains("1 archive)"), "{active:?}");

        // Once older than STALE_LEFTOVER_AGE, it is reported as a leftover without counting the .aot archive.
        let stale_mtime = SystemTime::now() - Duration::from_secs(120);
        fs::OpenOptions::new().write(true).open(&leftover).unwrap().set_modified(stale_mtime).unwrap();
        let warned = check_aot_cache_dir(dir.path());
        assert_eq!(warned.status, CheckStatus::Warn, "{warned:?}");
        assert!(warned.message.contains("1 leftover .aot.tmp-* file(s)"), "{warned:?}");
    }

    #[cfg(unix)]
    #[test]
    fn cache_dir_checks_follow_symlinks_and_require_write_access() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("real-cache");
        fs::create_dir(&target).unwrap();
        let link = tmp.path().join("link-cache");
        symlink(&target, &link).unwrap();

        let ok = check_coursier_cache_dir(&link);
        assert_eq!(ok.status, CheckStatus::Ok, "{ok:?}");

        // Read-only existing directory must fail even when readable.
        let ro = tmp.path().join("ro-cache");
        fs::create_dir(&ro).unwrap();
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();
        let err = check_coursier_cache_dir(&ro);
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(err.status, CheckStatus::Error, "{err:?}");
        assert!(err.message.contains("read-only"), "{err:?}");

        // Dangling symlink must fail.
        let dangling = tmp.path().join("dangling-cache");
        symlink(tmp.path().join("missing-target"), &dangling).unwrap();
        let err = check_coursier_cache_dir(&dangling);
        assert_eq!(err.status, CheckStatus::Error, "{err:?}");
        assert!(err.message.contains("not a directory"), "{err:?}");

        // Missing cache beneath a mode-0600 parent (writable but not searchable) must fail for
        // non-root users; root bypasses DAC permissions via `access(W_OK | X_OK)`. Mode-0700 passes.
        let parent = tmp.path().join("parent-perm");
        fs::create_dir(&parent).unwrap();
        let missing_child = parent.join("nested/cache");
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o600)).unwrap();
        let check_0600 = check_coursier_cache_dir(&missing_child);
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
        // SAFETY: geteuid has no preconditions and cannot fail.
        if unsafe { libc::geteuid() != 0 } {
            assert_eq!(check_0600.status, CheckStatus::Error, "{check_0600:?}");
            assert!(check_0600.message.contains("read-only"), "{check_0600:?}");
        } else {
            assert_eq!(check_0600.status, CheckStatus::Ok, "{check_0600:?}");
        }

        let ok = check_coursier_cache_dir(&missing_child);
        assert_eq!(ok.status, CheckStatus::Ok, "{ok:?}");
    }
}
