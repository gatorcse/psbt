//! `scpm console`: interactive Scala REPL on a variant's classpath (issue #47).
//!
//! Launches `dotty.tools.repl.Main` for Scala 3 or `scala.tools.nsc.MainGenericRunner` for
//! Scala 2 using the locked compiler boot closure and the variant's compiled classes,
//! resources, upstream modules, and locked dependencies.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use indexmap::IndexMap;
use serde::Serialize;

use crate::compile::{self, CompileError, Toolchain, classes_dir};
use crate::install::{self, ClasspathKind};
use crate::lockfile::ClasspathEntry;
use crate::testing::test_classes_dir;
use crate::worker;
use crate::workspace::Variant;

#[derive(Debug, thiserror::Error)]
pub enum ConsoleError {
    #[error("`{0}` is a Java-only module (`scala: none`); `scpm console` requires a Scala variant")]
    JavaOnly(String),
    #[error(transparent)]
    Compile(#[from] CompileError),
    #[error("{0}")]
    Launch(String),
}

/// Resolved JVM invocation for `scpm console` (also serialized by `--print-command --json`).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConsoleSpec {
    pub variant: String,
    pub scala_version: String,
    pub test: bool,
    pub cwd: PathBuf,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub main_class: String,
    pub compiler_classpath: Vec<PathBuf>,
    pub classpath: Vec<PathBuf>,
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub env: IndexMap<String, String>,
}

/// Builds the REPL command specification for `v`.
///
/// The caller is expected to have installed dependencies and compiled `v` (and its upstream
/// workspace modules) first. `cwd` is the effective invocation directory (selected by `-C/--dir`
/// or the current working directory).
pub fn build_spec(
    tc: &Toolchain,
    v: &Variant,
    test: bool,
    cwd: &Path,
    extra_args: &[String],
) -> Result<ConsoleSpec, ConsoleError> {
    let Some(scala) = &v.scala else {
        return Err(ConsoleError::JavaOnly(v.id.clone()));
    };

    let compiler_classpath: Vec<PathBuf> =
        repl_compiler_classpath(tc, scala)?.into_iter().map(|p| normalize_java_path(&p)).collect();
    let mut classpath: Vec<PathBuf> =
        console_classpath(tc, v, test)?.into_iter().map(|p| normalize_java_path(&p)).collect();
    // Scala 3.8+ REPL auto-imports `dotty.vendored.pprint.pprintln` from `scala3-repl_3`
    // against the REPL's `-classpath`, so include the `scala3-repl_3` jar there too.
    if scala3_uses_separate_repl(&scala.full) {
        for jar in &compiler_classpath {
            if jar.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("scala3-repl_3"))
                && !classpath.contains(jar)
            {
                classpath.push(jar.clone());
            }
        }
    }
    let compiler_opts = compile::compiler_options(tc, v, test)?;
    let repl_scalac_opts = filter_repl_scalac_options(&compiler_opts.scalac, &compiler_opts.semanticdb);

    let java = worker::java().map_err(CompileError::from)?;
    let joined_compiler_cp = join_paths_string(&compiler_classpath)?;
    let joined_variant_cp = join_paths_string(&classpath)?;

    let mut args = Vec::new();
    // Silence JDK 24+ native-access / Unsafe warnings from JLine when the user hasn't set them.
    if !v.jvm_options.iter().any(|o| o.starts_with("--enable-native-access")) {
        args.push("--enable-native-access=ALL-UNNAMED".to_string());
    }
    if java.major >= 23 && !v.jvm_options.iter().any(|o| o.starts_with("--sun-misc-unsafe-memory-access")) {
        args.push("--sun-misc-unsafe-memory-access=allow".to_string());
    }
    args.extend(v.jvm_options.iter().cloned());

    let main_class = if scala.binary == "3" {
        "dotty.tools.repl.Main".to_string()
    } else {
        "scala.tools.nsc.MainGenericRunner".to_string()
    };

    args.push("-cp".to_string());
    args.push(joined_compiler_cp);
    args.push(main_class.clone());
    args.push("-classpath".to_string());
    args.push(joined_variant_cp);
    args.extend(repl_scalac_opts);
    args.extend(extra_args.iter().cloned());

    Ok(ConsoleSpec {
        variant: v.id.clone(),
        scala_version: scala.full.clone(),
        test,
        cwd: normalize_java_path(cwd),
        program: java.path,
        args,
        main_class,
        compiler_classpath,
        classpath,
        env: v.env.clone(),
    })
}

/// Launches the Scala REPL with inherited stdin/stdout/stderr. On Unix this replaces the
/// current process with the JVM (`exec`), so TTY control, JLine, and signals work natively.
pub fn exec(spec: &ConsoleSpec) -> Result<i32, ConsoleError> {
    let mut cmd = Command::new(&spec.program);
    cmd.current_dir(&spec.cwd).args(&spec.args).envs(spec.env.iter());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = cmd.exec();
        Err(ConsoleError::Launch(format!("cannot start {}: {err}", spec.program.display())))
    }
    #[cfg(not(unix))]
    {
        let status =
            cmd.status().map_err(|e| ConsoleError::Launch(format!("cannot start {}: {e}", spec.program.display())))?;
        Ok(status.code().unwrap_or(1))
    }
}

/// Renders `spec` as a single shell-friendly command line for `--print-command`.
pub fn render_command(spec: &ConsoleSpec) -> String {
    let mut parts = Vec::with_capacity(1 + spec.args.len());
    parts.push(shell_quote(&spec.program.display().to_string()));
    for a in &spec.args {
        parts.push(shell_quote(a));
    }
    parts.join(" ")
}

fn shell_quote(s: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "/._-:=+@,".contains(c);
    if !s.is_empty() && s.chars().all(safe) { s.to_string() } else { format!("'{}'", s.replace('\'', r"'\''")) }
}

/// Scala 3.8+ split `dotty.tools.repl.Main` out of `scala3-compiler_3` into `scala3-repl_3`.
pub fn scala3_uses_separate_repl(full: &str) -> bool {
    let Some((major, minor, _, _)) = crate::selector::full_version_parts(full) else {
        return false;
    };
    major == "3" && minor.parse::<u32>().is_ok_and(|m| m >= 8)
}

/// Resolves the boot classpath that provides the Scala REPL main class:
/// - Scala 2 and Scala 3.0–3.7: the locked `scala-compiler@<version>` boot closure.
/// - Scala 3.8+: `org.scala-lang:scala3-repl_3:<version>` (resolved on demand via the sidecar
///   into the shared coursier cache, keeping `scpm-lock.yaml` lean).
fn repl_compiler_classpath(
    tc: &Toolchain,
    scala: &crate::workspace::ScalaVersion,
) -> Result<Vec<PathBuf>, ConsoleError> {
    if !scala3_uses_separate_repl(&scala.full) {
        return Ok(tc.boot(&format!("scala-compiler@{}", scala.full))?);
    }
    let (repos, machine) = install::repositories(tc.ws).map_err(CompileError::from)?;
    let cache = crate::cache::cache_dir();
    let host = crate::system::host().system.clone();
    let jdk = tc.lock.jdk.clone();
    let req = crate::resolver::ResolveRequest {
        dependencies: vec![
            format!("org.scala-lang:scala3-repl_3:{}", scala.full),
            format!("org.scala-lang:scala3-library_3:{}", scala.full),
        ],
        jdk_version: Some(jdk.clone()),
        ..Default::default()
    };
    let sidecar =
        crate::resolver::Sidecar::start(machine).map_err(|e| ConsoleError::Launch(format!("resolver sidecar: {e}")))?;
    let resolved = sidecar.resolve(&[&req], std::slice::from_ref(&host), &jdk, &repos, &cache);
    sidecar.shutdown();
    let results = resolved.map_err(|e| ConsoleError::Launch(format!("resolving scala3-repl_3: {e}")))?;
    let resolution = results
        .into_iter()
        .next()
        .ok_or_else(|| ConsoleError::Launch("resolver returned no result for scala3-repl_3".into()))?
        .map_err(|e| ConsoleError::Launch(format!("resolving org.scala-lang:scala3-repl_3:{}: {e}", scala.full)))?;
    let artifacts = resolution.artifacts();
    if artifacts.is_empty() {
        return Err(ConsoleError::Launch("resolver returned no classpath for scala3-repl_3".into()));
    }
    Ok(artifacts.into_iter().map(|a| a.file.clone()).collect())
}

/// Strips Windows verbatim prefixes (`\\?\C:\...` -> `C:\...` and `\\?\UNC\server\share` ->
/// `\\server\share`) so Windows `\\?\` paths are never handed to Java.
fn normalize_java_path(path: &Path) -> PathBuf {
    if cfg!(windows)
        && let Some(clean) = path.to_str().and_then(strip_windows_verbatim_prefix)
    {
        return PathBuf::from(clean);
    }
    path.to_path_buf()
}

fn strip_windows_verbatim_prefix(path: &str) -> Option<String> {
    let rest = path.strip_prefix(r"\\?\")?;
    if rest.get(..4).is_some_and(|p| p.eq_ignore_ascii_case(r"UNC\")) {
        let unc = &rest[4..];
        return (!unc.is_empty()).then(|| format!(r"\\{unc}"));
    }
    let b = rest.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
        return Some(rest.to_string());
    }
    None
}

fn join_paths_string(paths: &[PathBuf]) -> Result<String, ConsoleError> {
    let normalized: Vec<PathBuf> = paths.iter().map(|p| normalize_java_path(p)).collect();
    std::env::join_paths(&normalized)
        .map(|os| os.to_string_lossy().into_owned())
        .map_err(|e| ConsoleError::Launch(format!("cannot build classpath: {e}")))
}

/// Builds the REPL classpath for `v`:
/// - `test = false`: `v`'s classes & resources + `Runtime` entries + any `Compile`-only
///   (`providedDependencies`) entries not already present.
/// - `test = true`: `v`'s test classes (when present) & test resources + `v`'s main classes &
///   resources + `TestRuntime` entries (which already include compile, runtime, provided, and test).
fn console_classpath(tc: &Toolchain, v: &Variant, test: bool) -> Result<Vec<PathBuf>, CompileError> {
    let ws = tc.ws;
    let resources =
        |dirs: &[PathBuf]| -> Vec<PathBuf> { dirs.iter().map(|r| ws.root.join(r)).filter(|p| p.is_dir()).collect() };

    let mut cp = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push_unique = |p: PathBuf| {
        if seen.insert(p.clone()) {
            cp.push(p);
        }
    };

    if test {
        let test_classes = test_classes_dir(&ws.root, &v.id);
        let has_test_sources = !compile::source_files(&ws.root, &v.all_test_sources())?.is_empty();
        if has_test_sources && !test_classes.exists() {
            return Err(CompileError::Setup(format!(
                "{} is missing; run `scpm compile --tests`",
                test_classes.display()
            )));
        }
        if test_classes.is_dir() {
            push_unique(test_classes);
        }
        for r in resources(&v.all_test_resources()) {
            push_unique(r);
        }
    }

    let main_classes = classes_dir(&ws.root, &v.id);
    if !main_classes.exists() {
        return Err(CompileError::Setup(format!("{} is missing; run `scpm compile`", main_classes.display())));
    }
    push_unique(main_classes);
    for r in resources(&v.all_resources()) {
        push_unique(r);
    }

    let vlock = tc.lock.variants.get(&v.id).ok_or_else(|| install::InstallError::Stale(vec![v.id.clone()]))?;
    let primary_kind = if test { ClasspathKind::TestRuntime } else { ClasspathKind::Runtime };
    let mut add_entries = |entries: Vec<&ClasspathEntry>| -> Result<(), CompileError> {
        for entry in entries {
            match entry {
                ClasspathEntry::Module { module } => {
                    let dir = classes_dir(&ws.root, module);
                    if !dir.exists() {
                        return Err(CompileError::Setup(format!("{} is missing; run `scpm compile`", dir.display())));
                    }
                    push_unique(dir);
                    if let Some(up) = ws.variant(module) {
                        for r in resources(&up.all_resources()) {
                            push_unique(r);
                        }
                    }
                }
                ClasspathEntry::Artifact(key) => {
                    let file = tc.file(key);
                    if !file.exists() {
                        return Err(CompileError::Setup(format!("{} is missing; run `scpm install`", file.display())));
                    }
                    push_unique(file);
                }
            }
        }
        Ok(())
    };

    add_entries(primary_kind.entries(vlock))?;
    if !test {
        // Also surface `providedDependencies` (on Compile but not Runtime) in the REPL.
        add_entries(ClasspathKind::Compile.entries(vlock))?;
    }
    Ok(cp)
}

/// Drops compiler options that are incompatible with or counterproductive in an interactive REPL:
/// - SemanticDB options appended by `compile::compiler_options`
/// - `-Werror` / `-Xfatal-warnings` (warnings shouldn't abort interactive REPL lines)
/// - `-classpath` / `-cp` / `-d` (managed by the REPL launcher itself)
pub fn filter_repl_scalac_options(scalac: &[String], semanticdb: &[String]) -> Vec<String> {
    let base = if !semanticdb.is_empty() && scalac.ends_with(semanticdb) {
        &scalac[..scalac.len() - semanticdb.len()]
    } else {
        scalac
    };

    let mut out = Vec::with_capacity(base.len());
    let mut i = 0;
    while i < base.len() {
        let opt = &base[i];
        if matches!(opt.as_str(), "-Werror" | "-Xfatal-warnings") {
            i += 1;
            continue;
        }
        if matches!(opt.as_str(), "-classpath" | "-cp" | "-d") {
            // Skip the flag and its value argument.
            i += 2;
            continue;
        }
        if opt.starts_with("-classpath:") || opt.starts_with("-cp:") || opt.starts_with("-d:") {
            i += 1;
            continue;
        }
        out.push(opt.clone());
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_incompatible_repl_scalac_options() {
        let semanticdb = vec![
            "-Xsemanticdb".to_string(),
            "-sourceroot".to_string(),
            "/ws".to_string(),
            "-semanticdb-target".to_string(),
            "/ws/.scpm/out/a/classes".to_string(),
        ];
        let mut scalac = vec![
            "-deprecation".to_string(),
            "-Werror".to_string(),
            "-Xfatal-warnings".to_string(),
            "-feature".to_string(),
            "-d".to_string(),
            "/tmp/out".to_string(),
            "-classpath".to_string(),
            "/tmp/cp".to_string(),
            "-cp:/tmp/cp2".to_string(),
            "-Xplugin:/cache/kind-projector.jar".to_string(),
        ];
        scalac.extend(semanticdb.iter().cloned());

        assert_eq!(
            filter_repl_scalac_options(&scalac, &semanticdb),
            vec!["-deprecation", "-feature", "-Xplugin:/cache/kind-projector.jar"]
        );
    }

    #[test]
    fn detects_scala3_separate_repl_artifact() {
        assert!(!scala3_uses_separate_repl("2.13.18"));
        assert!(!scala3_uses_separate_repl("3.3.7"));
        assert!(!scala3_uses_separate_repl("3.7.4"));
        assert!(scala3_uses_separate_repl("3.8.0"));
        assert!(scala3_uses_separate_repl("3.9.0"));
    }

    #[test]
    fn shell_quote_handles_plain_and_special_args() {
        assert_eq!(shell_quote("-classpath"), "-classpath");
        assert_eq!(shell_quote("/a/b:/c/d"), "/a/b:/c/d");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn strips_windows_verbatim_drive_and_unc_prefixes() {
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\C:\ws\.scpm\out\app\classes").as_deref(),
            Some(r"C:\ws\.scpm\out\app\classes")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\UNC\server\share\libs\dep.jar").as_deref(),
            Some(r"\\server\share\libs\dep.jar")
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\unc\server\share\dep.jar").as_deref(),
            Some(r"\\server\share\dep.jar")
        );
        assert_eq!(strip_windows_verbatim_prefix(r"C:\ws\dep.jar"), None);
        assert_eq!(strip_windows_verbatim_prefix(r"\\?\C:"), None);
        assert_eq!(strip_windows_verbatim_prefix(r"\\?\UNC\"), None);
        assert_eq!(strip_windows_verbatim_prefix("/unix/path/dep.jar"), None);
    }
}
