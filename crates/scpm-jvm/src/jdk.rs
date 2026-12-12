//! JDK discovery, `release`-file parsing, and platform JVM constants.

use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use crate::error::WorkerError;

/// The oldest JDK scpm supports for helper JVMs and compilation (worker bytecode targets 17).
pub const MIN_JAVA: u32 = 17;

/// Name of the `java` executable on the current platform (`java.exe` on Windows, `java` elsewhere).
pub const JAVA_EXE: &str = if cfg!(windows) { "java.exe" } else { "java" };

/// JVM classpath separator on the current platform (`;` on Windows, `:` elsewhere).
pub const CLASSPATH_SEP: &str = if cfg!(windows) { ";" } else { ":" };

/// Joins classpath entries using the current platform's [`CLASSPATH_SEP`].
pub fn join_classpath<I, P>(paths: I) -> String
where
    I: IntoIterator<Item = P>,
    P: AsRef<Path>,
{
    paths.into_iter().map(|p| p.as_ref().display().to_string()).collect::<Vec<_>>().join(CLASSPATH_SEP)
}

/// Kills the process group (on Unix) or process tree (on Windows) rooted at `pid`.
pub fn kill_process_group(pid: u32) {
    #[cfg(unix)]
    if let Ok(pgid) = i32::try_from(pid)
        && pgid > 0
    {
        // SAFETY: plain syscall on a process group we started; a negative pid targets its group.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
        }
    }
    // No process groups: kill the process tree.
    #[cfg(not(unix))]
    let _ = Command::new("taskkill")
        .args(["/T", "/F", "/PID", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Parsed JDK `<home>/release` metadata (`KEY="value"` / `KEY=value` lines).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReleaseFile {
    entries: BTreeMap<String, String>,
}

impl ReleaseFile {
    /// Parses a JDK `release` file's contents.
    pub fn parse(text: &str) -> Self {
        let mut entries = BTreeMap::new();
        for (key, val) in scpm_model::system::release_entries(text) {
            entries.entry(key.to_string()).or_insert_with(|| val.to_string());
        }
        Self { entries }
    }

    /// Reads and parses `<home>/release`, returning `None` if the file cannot be read.
    pub fn read(home: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(home.join("release")).ok()?;
        Some(Self::parse(&text))
    }

    /// Returns the value for `key` if present.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries.get(key).map(String::as_str)
    }

    /// Returns the non-empty `JAVA_VERSION` field from this `release` file.
    pub fn java_version(&self) -> Option<&str> {
        self.get("JAVA_VERSION").filter(|v| !v.is_empty())
    }

    /// What `java -version` would report, from a JDK `release` file: `JAVA_VERSION` (`25.0.2`,
    /// `21`, `1.8.0_402`; quoted or not), plus the pre-release tag that `java -version` shows and
    /// `JAVA_VERSION` omits (`25-ea`), taken from `JAVA_RUNTIME_VERSION` (`25-ea+3-2345`).
    /// `None` unless `JAVA_VERSION` starts with a version number.
    pub fn runtime_java_version(&self) -> Option<String> {
        let version = self.get("JAVA_VERSION")?;
        if major_version(version) == 0 {
            return None;
        }
        // JEP 223: `$VNUM(-$PRE)?(+$BUILD)?(-$OPT)?`; `java -version` prints `$VNUM(-$PRE)?`.
        // Pre-9 strings (`1.8.0_402-b06`) have no `$PRE`.
        let pre = self.get("JAVA_RUNTIME_VERSION").filter(|_| !version.starts_with("1.")).and_then(|full| {
            let rest = full.split('+').next()?.strip_prefix(version)?.strip_prefix('-')?;
            let pre = rest.split('-').next()?;
            (!pre.is_empty() && pre.chars().all(|c| c.is_ascii_alphanumeric())).then(|| pre.to_string())
        });
        Some(match pre {
            Some(pre) => format!("{version}-{pre}"),
            None => version.to_string(),
        })
    }

    /// Canonical deterministic representation of all parsed entries for cache fingerprinting.
    pub fn fingerprint(&self) -> String {
        let mut out = String::new();
        for (k, v) in &self.entries {
            out.push_str(k);
            out.push('=');
            out.push_str(v);
            out.push('\n');
        }
        out
    }
}

/// Non-empty `JAVA_VERSION` from `<home>/release`.
pub fn java_version_of_home(home: &Path) -> Option<String> {
    ReleaseFile::read(home)?.java_version().map(str::to_string)
}

/// The JDK used for helper JVMs and forked runs.
#[derive(Debug, Clone)]
pub struct Java {
    pub path: PathBuf,
    /// Where `path` came from, for error messages (e.g. `JAVA_HOME`).
    pub source: String,
    /// Full version, e.g. `25.0.2`.
    pub version: String,
    pub major: u32,
}

/// The first executable file named `name` in the directories of `path` (a `PATH` value),
/// skipping non-executable entries the way process spawning does.
pub fn find_in_path(path: &std::ffi::OsStr, name: &Path) -> Option<PathBuf> {
    // Absolute (symlinks kept): a relative `PATH` entry must name the same file after a child
    // is started in another directory (test JVMs run in their module directory).
    env::split_paths(path)
        .map(|d| d.join(name))
        .find(|p| is_executable(p))
        .map(|p| std::path::absolute(&p).unwrap_or(p))
}

/// [`find_in_path`] on `$PATH`.
pub fn find_on_path(name: &Path) -> Option<PathBuf> {
    find_in_path(&env::var_os("PATH")?, name)
}

fn is_executable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

/// A bare executable name resolved on `PATH` (so the probe, the launch and fingerprints all use
/// the same file); paths are kept as they are.
fn on_path(exe: PathBuf) -> PathBuf {
    if exe.components().count() == 1 { find_on_path(&exe).unwrap_or(exe) } else { exe }
}

/// Finds `java`: `SCPM_JAVA_HOME`, `JAVA_HOME`, then `PATH`; checks its version once per process.
pub fn java() -> Result<Java, WorkerError> {
    static JAVA: OnceLock<Result<Java, WorkerError>> = OnceLock::new();
    JAVA.get_or_init(detect_java).clone()
}

fn detect_java() -> Result<Java, WorkerError> {
    // `SCPM_JAVA` names the executable itself (the daemon gets the exact one its key was
    // computed for, which needn't be `<home>/bin/java`); otherwise `<home>/bin/java`, then PATH.
    let explicit =
        env::var_os("SCPM_JAVA").filter(|j| !j.is_empty()).map(|j| (PathBuf::from(j), "$SCPM_JAVA".to_string()));
    let (path, source) = explicit
        .or_else(|| {
            ["SCPM_JAVA_HOME", "JAVA_HOME"].iter().find_map(|var| {
                let home = env::var_os(var).filter(|h| !h.is_empty())?;
                Some((Path::new(&home).join("bin").join(JAVA_EXE), format!("${var}")))
            })
        })
        .unwrap_or_else(|| (PathBuf::from(JAVA_EXE), "PATH".to_string()));
    let path = on_path(path);
    let version = java_version(&path, &source)?;
    let major = major_version(&version);
    if major < MIN_JAVA {
        return Err(WorkerError::Setup(format!(
            "{} (from {source}) is Java {}; scpm needs JDK {MIN_JAVA} or newer (set SCPM_JAVA_HOME)",
            path.display(),
            if version.is_empty() { "of unknown version".to_string() } else { version }
        )));
    }
    Ok(Java { path, source, version, major })
}

/// The `java` binary of the JDK at `home` itself (`<home>/bin/java`), never a shim or wrapper
/// on PATH, which may behave differently in another environment (a sealed one, say). Its version
/// comes from `<home>/release`, else from running that binary; JDK [`MIN_JAVA`] or newer.
/// `source` says where `home` came from, for messages.
pub fn java_in_home(home: &Path, source: &str) -> Result<Java, WorkerError> {
    let path = home.join("bin").join(JAVA_EXE);
    if !is_executable(&path) {
        return Err(WorkerError::Setup(format!(
            "{} (from {source}) is not a JDK: it has no executable bin/{JAVA_EXE}\n  help: point SCPM_JAVA_HOME at a JDK {MIN_JAVA}+",
            home.display()
        )));
    }
    let version = match ReleaseFile::read(home).and_then(|r| r.runtime_java_version()) {
        Some(v) => v,
        None => java_version(&path, source)?,
    };
    let major = major_version(&version);
    if major < MIN_JAVA {
        return Err(WorkerError::Setup(format!(
            "{} (from {source}) is Java {}; scpm needs JDK {MIN_JAVA} or newer (set SCPM_JAVA_HOME)",
            path.display(),
            if version.is_empty() { "of unknown version".to_string() } else { version }
        )));
    }
    Ok(Java { path, source: source.to_string(), version, major })
}

/// The version `java -version` reports for `java`, read from its JDK's `release` file when it
/// has a usable one (no JVM start); otherwise by running `java -version`.
fn java_version(java: &Path, source: &str) -> Result<String, WorkerError> {
    if let Some(version) = release_version(java) {
        return Ok(version);
    }
    let out = Command::new(java).arg("-version").output().map_err(|e| WorkerError::Spawn {
        java: format!("{} (from {source})", java.display()),
        message: format!("{e}; install a JDK {MIN_JAVA}+ or set SCPM_JAVA_HOME / JAVA_HOME"),
    })?;
    // `openjdk version "25.0.2" 2026-01-20` or `java version "1.8.0_402"`.
    // The ` version "…"` line (other output, e.g. from JAVA_TOOL_OPTIONS, may contain quotes).
    let text = String::from_utf8_lossy(&out.stderr);
    Ok(parse_java_version(&text).unwrap_or_default())
}

/// `25` from `25.0.2` or `25-ea`, `8` from `1.8.0_402`; 0 if there is no number.
fn major_version(version: &str) -> u32 {
    match version.split(['.', '-', '+']).collect::<Vec<_>>().as_slice() {
        ["1", minor, ..] => minor.parse().unwrap_or(0),
        [major, ..] => major.parse().unwrap_or(0),
        _ => 0,
    }
}

/// The version in the `release` file of the JDK `java` belongs to: `<home>/release`, where
/// `<home>/bin/java` is `java` with a bare name looked up on `PATH` (as spawning does) and
/// symlinks resolved. `None` when `java` is not an executable in a `bin` directory or the file
/// is missing or has no usable `JAVA_VERSION`; a wrapper script outside a JDK has none.
fn release_version(java: &Path) -> Option<String> {
    let java = if java.components().count() == 1 { find_on_path(java)? } else { java.to_path_buf() };
    let java = java.canonicalize().ok().filter(|p| is_executable(p))?;
    let bin = java.parent().filter(|b| b.file_name().is_some_and(|n| n == "bin"))?;
    ReleaseFile::read(bin.parent()?)?.runtime_java_version()
}

/// `25.0.2` from `openjdk version "25.0.2" 2026-01-20` (and `java -version` noise around it).
fn parse_java_version(output: &str) -> Option<String> {
    output
        .lines()
        .find_map(|l| l.split_once(" version \""))
        .and_then(|(_, rest)| rest.split('"').next())
        .map(str::to_string)
}

/// The executable `SCPM_JAVA` names, as `detect_java` runs it: a bare name is looked up on
/// `path`, and symlinks are resolved. `None` when `SCPM_JAVA` is unset or empty.
fn explicit_java(explicit: Option<OsString>, path: Option<&OsString>) -> Option<PathBuf> {
    let exe = PathBuf::from(explicit.filter(|j| !j.is_empty())?);
    let exe = if exe.components().count() == 1 {
        // Executable-aware, like process spawning: a non-executable `java` earlier on PATH is skipped.
        path.and_then(|p| find_in_path(p, &exe)).unwrap_or(exe)
    } else {
        exe
    };
    Some(exe.canonicalize().unwrap_or(exe))
}

/// The home directory of the JDK scpm runs, found without starting a JVM, in `detect_java`'s
/// order: the `SCPM_JAVA` executable's home, `SCPM_JAVA_HOME`, `JAVA_HOME`, then the `java` on
/// `PATH` with symlinks resolved. `None` if there is none.
pub fn java_home() -> Option<PathBuf> {
    java_home_from(
        env::var_os("SCPM_JAVA"),
        &[env::var_os("SCPM_JAVA_HOME"), env::var_os("JAVA_HOME")],
        env::var_os("PATH"),
    )
}

/// The home of exactly the JDK `detect_java` runs: like [`java_home`], except that when
/// `SCPM_JAVA` is set and no home can be derived from it, `None` rather than another JDK's.
pub fn detected_java_home() -> Option<PathBuf> {
    detected_java_home_from(
        env::var_os("SCPM_JAVA"),
        &[env::var_os("SCPM_JAVA_HOME"), env::var_os("JAVA_HOME")],
        env::var_os("PATH"),
    )
}

fn detected_java_home_from(
    explicit: Option<OsString>,
    homes: &[Option<OsString>],
    path: Option<OsString>,
) -> Option<PathBuf> {
    match explicit.filter(|j| !j.is_empty()) {
        Some(java) => explicit_java(Some(java), path.as_ref())
            .and_then(|java| java.parent()?.parent().map(Path::to_path_buf))
            .filter(|home| home.join("bin").join(JAVA_EXE).is_file())
            .map(|home| home.canonicalize().unwrap_or(home)),
        // Exactly what `detect_java` picks: the first non-empty home variable, else the
        // executable `java` that `find_in_path` finds on PATH (skipping non-executable files).
        None => selected_java_home(|var| match var {
            "SCPM_JAVA_HOME" => homes.first().cloned().flatten(),
            "JAVA_HOME" => homes.get(1).cloned().flatten(),
            "PATH" => path.clone(),
            _ => None,
        })
        .map(|home| home.canonicalize().unwrap_or(home)),
    }
}

fn java_home_from(explicit: Option<OsString>, homes: &[Option<OsString>], path: Option<OsString>) -> Option<PathBuf> {
    // `<home>/bin/java`; a version manager's shim resolves to the manager, not a JDK.
    let home_of = |java: &Path| {
        java.parent()?.parent().map(Path::to_path_buf).filter(|home| home.join("bin").join(JAVA_EXE).is_file())
    };
    let from_explicit = explicit_java(explicit, path.as_ref()).and_then(|java| home_of(&java));
    let from_env = || {
        homes
            .iter()
            .flatten()
            .filter(|h| !h.is_empty())
            .map(PathBuf::from)
            .find(|home| home.join("bin").join(JAVA_EXE).is_file())
    };
    let from_path = || {
        env::split_paths(path.as_ref()?)
            .map(|d| d.join(JAVA_EXE))
            .find(|p| p.is_file())
            .and_then(|p| p.canonicalize().ok())
            .and_then(|p| home_of(&p))
            .filter(|home| home.join("release").is_file())
    };
    from_explicit.or_else(from_env).or_else(from_path).map(|home| home.canonicalize().unwrap_or(home))
}

/// An identity of the JDK for build fingerprints, found without starting a JVM when possible:
/// the `release` file of the JDK that `detect_java` uses (`SCPM_JAVA`, `SCPM_JAVA_HOME`,
/// `JAVA_HOME`, or the resolved `java` on `PATH`). Falls back to running `java -version`, never
/// to another JDK's `release` file.
pub fn java_identity() -> Result<String, WorkerError> {
    // Same precedence as `detect_java`: an explicit `SCPM_JAVA` executable comes first, so
    // switching it changes the fingerprint even while `JAVA_HOME` is set.
    // A bare name runs whatever PATH finds, so identify that, not the literal name.
    if let Some(real) = explicit_java(env::var_os("SCPM_JAVA"), env::var_os("PATH").as_ref()) {
        let version = real.parent().and_then(Path::parent).and_then(java_version_of_home);
        return Ok(match version {
            Some(v) => format!("{} JAVA_VERSION=\"{v}\"", real.display()),
            None => format!("{} {}", real.display(), java()?.version),
        });
    }
    if let Some(id) = selected_java_home(|v| env::var_os(v)).as_deref().and_then(release_identity) {
        return Ok(id);
    }
    let java = java()?;
    Ok(format!("{} {}", java.path.display(), java.version))
}

/// The JDK home `detect_java` picks when `SCPM_JAVA` is unset, with the same precedence: the
/// first non-empty of `SCPM_JAVA_HOME` and `JAVA_HOME`, else the home of the `java` found on
/// `PATH`.
fn selected_java_home(var: impl Fn(&str) -> Option<std::ffi::OsString>) -> Option<PathBuf> {
    if let Some(home) = ["SCPM_JAVA_HOME", "JAVA_HOME"].iter().find_map(|v| var(v).filter(|h| !h.is_empty())) {
        return Some(PathBuf::from(home));
    }
    find_in_path(&var("PATH")?, Path::new(JAVA_EXE))
        .and_then(|p| p.canonicalize().ok())
        .and_then(|p| p.parent()?.parent().map(Path::to_path_buf))
}

/// `<home> JAVA_VERSION="…"` from a JDK home's `release` file, if it has one.
fn release_identity(home: &Path) -> Option<String> {
    let v = java_version_of_home(home)?;
    Some(format!("{} JAVA_VERSION=\"{v}\"", home.display()))
}

/// The project JDK: the JDK that runs `run` and `test`. Until scpm provisions `toolchain.jdk`
/// itself (design §6.3), that is the JDK `detect_java` finds, so this is its home. When
/// `SCPM_JAVA` names a `java` with no JDK home around it, there is none (never another JDK's).
pub fn project_jdk() -> Option<PathBuf> {
    detected_java_home()
}

/// The JDK the compile worker runs on: the one `detect_java` finds.
pub fn worker_jdk() -> Option<PathBuf> {
    detected_java_home()
}

/// The host system: the project JDK's, read from its `release` file, else (with a note) the OS
/// and architecture scpm runs on. Computed once per process.
pub fn host() -> &'static scpm_model::system::Host {
    static HOST: OnceLock<scpm_model::system::Host> = OnceLock::new();
    let scpm_java = env::var_os("SCPM_JAVA").filter(|j| !j.is_empty()).map(PathBuf::from);
    HOST.get_or_init(|| scpm_model::system::host_from(project_jdk(), scpm_model::system::own(), scpm_java))
}

/// The compile worker's JDK must be the host system's: macros and compiler plugins run inside
/// it and load natives from the compile classpath, which is the host's projection (design §5.4).
pub fn check_worker() -> Result<(), String> {
    let host = host();
    let (Some(project), Some(worker)) = (&host.jdk, worker_jdk()) else { return Ok(()) };
    scpm_model::system::check_worker_system(
        project,
        &host.system,
        &worker,
        scpm_model::system::of_jdk(&worker).as_deref(),
    )
}

/// Result of comparing the detected JDK against `toolchain.jdk`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolchainJdkCheck {
    Ok,
    Mismatch {
        configured: String,
        expected_major: u32,
        detected_major: u32,
        detected_version: String,
        detected_path: PathBuf,
        detected_source: String,
    },
    Missing {
        configured: String,
        expected_major: u32,
        detail: String,
    },
}

impl ToolchainJdkCheck {
    /// Formats a user-facing diagnostic message when the detected JDK does not satisfy
    /// `toolchain.jdk`, naming `settings_file` (`scpm.yaml` or `scpm-workspace.yaml`).
    pub fn message(&self, settings_file: &str) -> Option<String> {
        match self {
            ToolchainJdkCheck::Ok => None,
            ToolchainJdkCheck::Mismatch {
                configured,
                expected_major,
                detected_version,
                detected_path,
                detected_source,
                ..
            } => Some(format!(
                "toolchain.jdk in {settings_file} requires JDK {expected_major} (`{configured}`), but {} (from \
                 {detected_source}) is Java {detected_version}\n  help: activate JDK {expected_major} via `mise` or \
                 set `SCPM_JAVA_HOME` / `SCPM_JAVA`",
                detected_path.display()
            )),
            ToolchainJdkCheck::Missing { configured, expected_major, detail } => Some(format!(
                "toolchain.jdk in {settings_file} requires JDK {expected_major} (`{configured}`), but no compatible \
                 JDK was found ({detail})\n  help: install JDK {expected_major} via `mise` or set `SCPM_JAVA_HOME` / \
                 `SCPM_JAVA`",
            )),
        }
    }
}

/// Checks whether the detected JDK matches `toolchain.jdk` when configured.
pub fn check_toolchain_jdk(configured: Option<&str>) -> ToolchainJdkCheck {
    check_toolchain_jdk_with(configured, java())
}

pub(crate) fn check_toolchain_jdk_with(
    configured: Option<&str>,
    detected: Result<Java, WorkerError>,
) -> ToolchainJdkCheck {
    let Some(spec) = configured else {
        return ToolchainJdkCheck::Ok;
    };
    let Some(expected_major) =
        scpm_model::version::jdk_major(spec).and_then(|m| m.parse::<u32>().ok()).filter(|&m| m > 0)
    else {
        return ToolchainJdkCheck::Ok;
    };
    let configured = spec.to_string();
    match detected {
        Ok(java) if java.major == expected_major => ToolchainJdkCheck::Ok,
        Ok(java) => ToolchainJdkCheck::Mismatch {
            configured,
            expected_major,
            detected_major: java.major,
            detected_version: java.version,
            detected_path: java.path,
            detected_source: java.source,
        },
        Err(err) => ToolchainJdkCheck::Missing { configured, expected_major, detail: err.to_string() },
    }
}

#[cfg(test)]
mod version_tests {
    use super::{CLASSPATH_SEP, ReleaseFile, java_version_of_home, join_classpath, parse_java_version};
    use std::path::Path;

    #[test]
    #[cfg(unix)]
    fn path_lookup_skips_non_executable_files() {
        use std::os::unix::fs::PermissionsExt;
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(a.path().join("java"), "not a program").unwrap();
        std::fs::write(b.path().join("java"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(b.path().join("java"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths([a.path(), b.path()]).unwrap();
        assert_eq!(super::find_in_path(&path, Path::new("java")), Some(b.path().join("java")));
    }

    #[test]
    #[cfg(unix)]
    fn path_lookup_returns_absolute_paths_for_relative_entries() {
        use std::os::unix::fs::PermissionsExt;
        let cwd = std::env::current_dir().unwrap();
        let dir = tempfile::tempdir_in(&cwd).unwrap();
        std::fs::write(dir.path().join("java"), "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(dir.path().join("java"), std::fs::Permissions::from_mode(0o755)).unwrap();
        let relative = dir.path().strip_prefix(&cwd).unwrap();
        let found = super::find_in_path(relative.as_os_str(), Path::new("java")).unwrap();
        assert!(found.is_absolute(), "{}", found.display());
        assert_eq!(found, cwd.join(relative).join("java"));
    }

    #[test]
    fn java_versions_ignore_unrelated_quotes() {
        let out = "Picked up JAVA_TOOL_OPTIONS: -Dfoo=\"bar baz\"\nopenjdk version \"25.0.2\" 2026-01-20 LTS\n";
        assert_eq!(parse_java_version(out).as_deref(), Some("25.0.2"));
        assert_eq!(parse_java_version("java version \"1.8.0_402\"").as_deref(), Some("1.8.0_402"));
    }

    #[test]
    fn release_files_give_the_version_java_reports() {
        let v = |text: &str| ReleaseFile::parse(text).runtime_java_version();
        assert_eq!(v("IMPLEMENTOR=\"Eclipse Adoptium\"\nJAVA_VERSION=\"25.0.5\"\n").as_deref(), Some("25.0.5"));
        assert_eq!(v("JAVA_VERSION=\"17\"").as_deref(), Some("17"));
        assert_eq!(v("JAVA_VERSION=\"21.0.2\"\r\n").as_deref(), Some("21.0.2"));
        assert_eq!(v("JAVA_VERSION=25\n").as_deref(), Some("25"));
        assert_eq!(
            v("JAVA_VERSION=\"1.8.0_402\"\nJAVA_RUNTIME_VERSION=\"1.8.0_402-b06\"").as_deref(),
            Some("1.8.0_402")
        );
        // `JAVA_VERSION_DATE` is not `JAVA_VERSION`.
        assert_eq!(v("JAVA_VERSION_DATE=\"2026-01-20\"\nJAVA_VERSION=\"25.0.2\"").as_deref(), Some("25.0.2"));
        // GA builds: `java -version` prints `JAVA_VERSION`; pre-release builds add the tag.
        let ga = "JAVA_RUNTIME_VERSION=\"25.0.5.1+2-LTS\"\nJAVA_VERSION=\"25.0.5.1\"";
        assert_eq!(v(ga).as_deref(), Some("25.0.5.1"));
        assert_eq!(v("JAVA_VERSION=\"26\"\nJAVA_RUNTIME_VERSION=\"26-ea+3-2345\"").as_deref(), Some("26-ea"));
        assert_eq!(
            v("JAVA_VERSION=\"25\"\nJAVA_RUNTIME_VERSION=\"25-internal-adhoc.me.jdk\"").as_deref(),
            Some("25-internal")
        );
        // Nothing usable: the caller runs `java -version`.
        assert_eq!(v(""), None);
        assert_eq!(v("JAVA_VERSION=\"\""), None);
        assert_eq!(v("JAVA_VERSION=\"unknown\""), None);
        assert_eq!(v("IMPLEMENTOR=\"x\""), None);
    }

    #[test]
    fn release_file_handles_comments_whitespace_and_missing_values() {
        let text = "# comment\n  JAVA_VERSION = \"21.0.4\"  \r\nOS_NAME=Linux\nEMPTY=\"\"\nMODULES=\"a=b\"\n";
        let rf = ReleaseFile::parse(text);
        assert_eq!(rf.get("JAVA_VERSION"), Some("21.0.4"));
        assert_eq!(rf.get("OS_NAME"), Some("Linux"));
        assert_eq!(rf.get("EMPTY"), Some(""));
        assert_eq!(rf.get("MODULES"), Some("a=b"));

        let home = tempfile::tempdir().unwrap();
        assert_eq!(java_version_of_home(home.path()), None);
        std::fs::write(home.path().join("release"), "JAVA_VERSION=\"\"\n").unwrap();
        assert_eq!(java_version_of_home(home.path()), None);
        std::fs::write(home.path().join("release"), "  JAVA_VERSION = \"25.0.1\"\n").unwrap();
        assert_eq!(java_version_of_home(home.path()).as_deref(), Some("25.0.1"));
    }

    #[test]
    fn join_classpath_uses_platform_separator() {
        assert_eq!(join_classpath::<[&Path; 0], &Path>([]), "");
        assert_eq!(join_classpath([Path::new("a.jar"), Path::new("b.jar")]), format!("a.jar{CLASSPATH_SEP}b.jar"));
    }

    #[cfg(unix)]
    #[test]
    fn java_version_reads_release_and_falls_back_to_the_probe() {
        use super::java_version;
        use std::os::unix::fs::PermissionsExt;
        // A fake JDK whose `java` reports 21.0.3 when run.
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join("bin")).unwrap();
        let java = home.path().join("bin/java");
        std::fs::write(&java, "#!/bin/sh\necho 'openjdk version \"21.0.3\" 2024-04-16' >&2\n").unwrap();
        std::fs::set_permissions(&java, std::fs::Permissions::from_mode(0o755)).unwrap();
        // No `release` file: the probe runs.
        assert_eq!(java_version(&java, "$JAVA_HOME").unwrap(), "21.0.3");
        // A `release` file without a usable `JAVA_VERSION`: still the probe.
        std::fs::write(home.path().join("release"), "IMPLEMENTOR=\"x\"\n").unwrap();
        assert_eq!(java_version(&java, "$JAVA_HOME").unwrap(), "21.0.3");
        // With one, `java` is not started; also through a symlink from another `bin`.
        std::fs::write(home.path().join("release"), "JAVA_VERSION=\"25.0.2\"\n").unwrap();
        assert_eq!(java_version(&java, "$JAVA_HOME").unwrap(), "25.0.2");
        let link = tempfile::tempdir().unwrap();
        std::fs::create_dir(link.path().join("bin")).unwrap();
        std::os::unix::fs::symlink(&java, link.path().join("bin/java")).unwrap();
        assert_eq!(java_version(&link.path().join("bin/java"), "$JAVA_HOME").unwrap(), "25.0.2");
        // A non-executable `java` is not trusted: spawning reports it as before.
        std::fs::set_permissions(&java, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = java_version(&java, "$JAVA_HOME").unwrap_err().to_string();
        assert!(err.contains("(from $JAVA_HOME)"), "{err}");
    }

    #[test]
    fn java_identity_reads_only_the_selected_home() {
        use super::{release_identity, selected_java_home};
        use std::ffi::OsString;
        let selected = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::fs::write(other.path().join("release"), "JAVA_VERSION=\"21.0.1\"\n").unwrap();
        let env = |v: &str| match v {
            "SCPM_JAVA_HOME" => Some(OsString::from(selected.path())),
            "JAVA_HOME" => Some(OsString::from(other.path())),
            _ => None,
        };
        // SCPM_JAVA_HOME wins even though only JAVA_HOME has a release file.
        let home = selected_java_home(env).unwrap();
        assert_eq!(home, selected.path());
        assert_eq!(release_identity(&home), None);

        let env = |v: &str| (v == "JAVA_HOME").then(|| OsString::from(other.path()));
        let home = selected_java_home(env).unwrap();
        assert!(release_identity(&home).unwrap().ends_with("JAVA_VERSION=\"21.0.1\""));
    }
}

#[cfg(test)]
mod java_home_tests {
    use super::{JAVA_EXE, detected_java_home_from, find_in_path, java_home_from};
    use std::ffi::OsString;
    use std::fs;
    use std::path::{Path, PathBuf};

    /// A fake JDK at `dir/name`: `bin/java` and a `release` file.
    fn jdk(dir: &Path, name: &str) -> PathBuf {
        let home = dir.join(name);
        fs::create_dir_all(home.join("bin")).unwrap();
        let java = home.join("bin").join(JAVA_EXE);
        fs::write(&java, "").unwrap();
        // PATH lookup skips non-executable files, as process spawning does.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&java, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(home.join("release"), "JAVA_VERSION=\"21\"\n").unwrap();
        home.canonicalize().unwrap()
    }

    #[test]
    fn scpm_java_comes_before_the_home_variables() {
        let dir = tempfile::tempdir().unwrap();
        let (j21, j17) = (jdk(dir.path(), "jdk21"), jdk(dir.path(), "jdk17"));
        let homes = [None, Some(OsString::from(&j17))];
        let explicit = Some(j21.join("bin").join(JAVA_EXE).into_os_string());
        assert_eq!(java_home_from(explicit, &homes, None), Some(j21.clone()));
        // A bare name resolves through PATH, as `detect_java` runs it.
        let path = Some(j21.join("bin").into_os_string());
        assert_eq!(java_home_from(Some(OsString::from(JAVA_EXE)), &homes, path.clone()), Some(j21.clone()));
        // Unset or unresolvable: the home variables, then PATH.
        assert_eq!(java_home_from(None, &homes, path.clone()), Some(j17));
        assert_eq!(java_home_from(Some("".into()), &[None, None], path.clone()), Some(j21));
        assert_eq!(java_home_from(Some("/nowhere/bin/java".into()), &[None, None], None), None);
    }

    /// The host system is read from the JDK `detect_java` runs, never from another one.
    #[test]
    fn the_detected_home_follows_scpm_java_strictly() {
        let dir = tempfile::tempdir().unwrap();
        let (j21, j17) = (jdk(dir.path(), "jdk21"), jdk(dir.path(), "jdk17"));
        let homes = [None, Some(OsString::from(&j17))];
        let path = Some(j21.join("bin").into_os_string());
        let explicit = Some(j21.join("bin").join(JAVA_EXE).into_os_string());
        assert_eq!(detected_java_home_from(explicit, &homes, None), Some(j21.clone()));
        assert_eq!(detected_java_home_from(Some(OsString::from(JAVA_EXE)), &homes, path.clone()), Some(j21.clone()));
        // `SCPM_JAVA` names a java without a JDK home: no home, not JAVA_HOME's.
        let wrapper = dir.path().join("java-wrapper");
        fs::write(&wrapper, "").unwrap();
        assert_eq!(detected_java_home_from(Some(wrapper.into_os_string()), &homes, path.clone()), None);
        assert_eq!(
            java_home_from(Some(dir.path().join("java-wrapper").into_os_string()), &homes, None),
            Some(j17.clone())
        );
        assert_eq!(detected_java_home_from(None, &homes, path), Some(j17));
    }

    /// On PATH, the home is that of the `java` `detect_java` runs: a non-executable `java`
    /// earlier on PATH is skipped, as spawning skips it.
    #[cfg(unix)]
    #[test]
    fn the_detected_home_on_path_skips_non_executable_javas() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let (x64, arm) = (jdk(dir.path(), "jdk-x64"), jdk(dir.path(), "jdk-arm"));
        fs::set_permissions(x64.join("bin/java"), fs::Permissions::from_mode(0o644)).unwrap();
        let path = std::env::join_paths([x64.join("bin"), arm.join("bin")]).unwrap();
        assert_eq!(find_in_path(&path, Path::new("java")), Some(arm.join("bin/java")), "what detect_java runs");
        assert_eq!(detected_java_home_from(None, &[None, None], Some(path)), Some(arm));
    }
}

#[cfg(test)]
mod toolchain_check_tests {
    use super::{Java, ToolchainJdkCheck, WorkerError, check_toolchain_jdk_with};
    use std::path::PathBuf;

    #[test]
    fn toolchain_jdk_check_reports_match_mismatch_and_missing() {
        let ok_java = |major, version: &str| {
            Ok(Java {
                path: PathBuf::from("/jdk/bin/java"),
                source: "$JAVA_HOME".into(),
                version: version.into(),
                major,
            })
        };
        assert_eq!(check_toolchain_jdk_with(None, ok_java(25, "25.0.2")), ToolchainJdkCheck::Ok);
        assert_eq!(check_toolchain_jdk_with(Some("temurin:21.0.5"), ok_java(21, "21.0.2")), ToolchainJdkCheck::Ok);

        let mismatch = check_toolchain_jdk_with(Some("temurin:21"), ok_java(25, "25.0.2"));
        let msg = mismatch.message("scpm-workspace.yaml").unwrap();
        assert!(msg.contains("toolchain.jdk in scpm-workspace.yaml requires JDK 21 (`temurin:21`)"), "{msg}");
        assert!(msg.contains("Java 25.0.2") && msg.contains("mise") && msg.contains("SCPM_JAVA_HOME"), "{msg}");

        let missing = check_toolchain_jdk_with(Some("25"), Err(WorkerError::Setup("no java found".into())));
        let single_msg = missing.message("scpm.yaml").unwrap();
        assert!(single_msg.contains("toolchain.jdk in scpm.yaml requires JDK 25 (`25`)"), "{single_msg}");
        assert!(single_msg.contains("no java found") && single_msg.contains("mise"), "{single_msg}");
    }
}
