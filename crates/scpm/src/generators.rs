//! Declarative per-module code generators (`generators:` in `scpm.yaml`, issue #51).
//!
//! Responsibilities:
//! - Variable substitution (`${outDir}`, `${moduleDir}`, `${workspaceDir}`, `${scalaVersion}`,
//!   `${scalaBinaryVersion}`, `${platform}`, `${variant}`, `${toolClasspath}`).
//! - Rust-owned SHA-256 input hashing over matched `inputs` globs, `upstreamInputs`, generator
//!   config, locked `tool` artifact sha256s, and dynamic `depfile` entries from the previous run.
//! - Fast no-op path (< 2 ms) skipping unchanged generators without spawning a shell or JVM.
//! - Atomic staging under `.scpm/gen/<module>/.stage-…/` and smart sync to
//!   `.scpm/gen/<module>/<gen>[/<variant>]/` (removing stale files and preserving mtimes of
//!   byte-identical unchanged files so Zinc skips needless recompilation).
//! - Direct `tool:` invocation on the project JDK with JDK 25 Leyden AOT caching (`crate::aot`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::aot;
use crate::compile::{CompileError, Toolchain};
use crate::config::GeneratorScope;
use crate::diag::slash_path;
use crate::fetch;
use crate::graph::Graph;
use crate::install::{self, ClasspathKind, InstallError};
use crate::lockfile::ClasspathEntry;
use crate::report::{Event, Reporter, TaskStatus};
use crate::version::VersionSpec;
use crate::worker;
use crate::workspace::{GeneratorRun, ResolvedGenerator, ResolvedGeneratorTool, Variant};

static STAGE_SEQ: AtomicU64 = AtomicU64::new(1);

const STATE_VERSION: u32 = 2;

/// Persisted cache stamp at `.scpm/gen/<module>/.state/<gen>[.<variant>].json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeneratorState {
    version: u32,
    input_hash: String,
    /// Dynamic extra input files reported by `depfile` on the last run:
    /// original depfile path entry (resolved module-first, falling back to workspace root, when
    /// relative) -> sha256 hex.
    #[serde(default)]
    depfile_inputs: BTreeMap<String, String>,
}

/// Variables expanded in generator commands, args, env values, and depfile paths.
struct Vars {
    out_dir: String,
    module_dir: String,
    workspace_dir: String,
    scala_version: String,
    scala_binary_version: String,
    platform: String,
    variant: String,
    tool_classpath: String,
}

impl Vars {
    fn expand(&self, input: &str) -> String {
        input
            .replace("${outDir}", &self.out_dir)
            .replace("${moduleDir}", &self.module_dir)
            .replace("${workspaceDir}", &self.workspace_dir)
            .replace("${scalaVersion}", &self.scala_version)
            .replace("${scalaBinaryVersion}", &self.scala_binary_version)
            .replace("${platform}", &self.platform)
            .replace("${variant}", &self.variant)
            .replace("${toolClasspath}", &self.tool_classpath)
    }
}

/// Strips Windows `\\?\` verbatim prefixes for drive paths (`\\?\C:\...` -> `C:\...`) and
/// UNC paths (`\\?\UNC\server\share` -> `\\server\share`).
#[cfg(any(windows, test))]
fn strip_windows_verbatim(s: &str) -> Option<String> {
    let rest = s.strip_prefix(r"\\?\")?;
    if rest.len() >= 4 && rest[..4].eq_ignore_ascii_case(r"UNC\") {
        return Some(format!(r"\\{}", &rest[4..]));
    }
    let b = rest.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
        return Some(rest.to_string());
    }
    None
}

/// Clean path string for passing to external tools and JVMs (no Windows `\\?\` verbatim prefix).
fn clean_path(path: &Path) -> PathBuf {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        if let Some(s) = abs.to_str()
            && let Some(cleaned) = strip_windows_verbatim(s)
        {
            return PathBuf::from(cleaned);
        }
    }
    abs
}

/// Removes a staging directory when dropped unless already removed.
struct StageGuard(PathBuf);

impl Drop for StageGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// State file path for a generator: `.scpm/gen/<module>/.state/<gen>[.<variant>].json`.
fn state_path(root: &Path, v: &Variant, generator: &ResolvedGenerator) -> PathBuf {
    let name = if generator.per_variant {
        format!("{}.{}.json", generator.name, v.variant_suffix())
    } else {
        format!("{}.json", generator.name)
    };
    root.join(".scpm").join("gen").join(&v.module).join(".state").join(name)
}

/// Task label emitted to the reporter for a generator run.
fn task_name(v: &Variant, generator: &ResolvedGenerator) -> String {
    if generator.per_variant {
        format!("{}#gen:{}", v.id, generator.name)
    } else {
        format!("{}#gen:{}", v.module, generator.name)
    }
}

fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::SeqCst))
}

/// Runs all stale generators needed before compiling `variants` (in topological order).
///
/// Main-scoped generators run for every variant in `variants`. Test-scoped generators run for
/// variants in `targets` when `include_test_targets` is true. Module-scoped generators shared
/// across multiple variants of one module are deduplicated by output directory (when their
/// resolved definitions match) and run at most once per call.
///
/// Returns `Ok(true)` if all generators succeeded or were up to date, `Ok(false)` if any failed
/// or was cancelled.
pub fn run_for_compile(
    tc: &Toolchain,
    graph: &Graph,
    variants: &[String],
    targets: &BTreeSet<String>,
    include_test_targets: bool,
    reporter: &Arc<Reporter>,
    cancel: Option<&AtomicBool>,
) -> Result<bool, CompileError> {
    let mut seen_outputs: BTreeMap<PathBuf, &ResolvedGenerator> = BTreeMap::new();
    let mut all_ok = true;
    for id in variants {
        if is_cancelled(cancel) {
            return Ok(false);
        }
        let Some(v) = tc.ws.variant(id) else { continue };
        let run_test = include_test_targets && targets.contains(id);
        for generator in v.generators.values() {
            if is_cancelled(cancel) {
                return Ok(false);
            }
            if generator.scope == GeneratorScope::Test && !run_test {
                continue;
            }
            if let Some(prev) = seen_outputs.get(&generator.out_dir) {
                if *prev == generator {
                    continue;
                }
                return Err(CompileError::Setup(format!(
                    "generator `{}` in variant `{}` has a different definition from an earlier variant sharing output directory `{}`",
                    generator.name,
                    v.id,
                    generator.out_dir.display()
                )));
            }
            seen_outputs.insert(generator.out_dir.clone(), generator);
            if !run_one(tc, graph, v, generator, reporter, cancel)? {
                if is_cancelled(cancel) {
                    return Ok(false);
                }
                all_ok = false;
            }
        }
    }
    Ok(all_ok)
}

/// Removes persisted state stamps for `v`'s generators of the given scope (used by BSP `cleanCache`).
pub fn clean_state(root: &Path, v: &Variant, test: bool) -> io::Result<()> {
    let want = if test { GeneratorScope::Test } else { GeneratorScope::Main };
    for generator in v.generators.values().filter(|g| g.scope == want) {
        let path = state_path(root, v, generator);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Resolved locked tool information for a generator.
struct ResolvedBootTool {
    boot_name: String,
    classpath: Vec<PathBuf>,
    /// `(artifact_key, sha256, size)` in classpath order for deterministic hashing.
    artifacts: Vec<(String, String, u64)>,
}

fn resolve_boot_tool(
    tc: &Toolchain,
    v: &Variant,
    generator: &ResolvedGenerator,
    tool: &ResolvedGeneratorTool,
) -> Result<ResolvedBootTool, CompileError> {
    let version = match &tool.dependency.version {
        VersionSpec::Exact { version } => version.clone(),
        _ => {
            let vlock = tc.lock.variants.get(&v.id).ok_or_else(|| InstallError::Stale(vec![v.id.clone()]))?;
            let spec_key = install::generator_tool_specifier_key(&generator.name, &tool.dependency);
            vlock.specifiers.get(&spec_key).and_then(|s| s.version.clone()).ok_or_else(|| {
                CompileError::Setup(format!(
                    "generator `{}` tool `{}` has no locked version in scpm-lock.yaml; run `scpm install`",
                    generator.name, tool.dependency.coord
                ))
            })?
        }
    };
    let boot_name = install::generator_tool_boot_name(v, &tool.dependency, &version);
    let cp_lock = tc.lock.boot.get(&boot_name).ok_or_else(|| {
        CompileError::Setup(format!(
            "the lockfile has no `{boot_name}` boot entry for generator `{}`; run `scpm install`",
            generator.name
        ))
    })?;
    let mut classpath = Vec::new();
    let mut artifacts = Vec::new();
    for entry in cp_lock.common() {
        if let ClasspathEntry::Artifact(key) = entry {
            classpath.push(tc.file(key));
            let lock_art = tc
                .lock
                .artifacts
                .get(key)
                .ok_or_else(|| CompileError::Setup(format!("lockfile is missing artifact metadata for `{key}`")))?;
            artifacts.push((key.clone(), lock_art.sha256.clone(), lock_art.size));
        }
    }
    Ok(ResolvedBootTool { boot_name, classpath, artifacts })
}

/// Runs a single generator if stale (or if `cache: false`). Returns `Ok(true)` on success/up-to-date.
fn run_one(
    tc: &Toolchain,
    graph: &Graph,
    v: &Variant,
    generator: &ResolvedGenerator,
    reporter: &Arc<Reporter>,
    cancel: Option<&AtomicBool>,
) -> Result<bool, CompileError> {
    if is_cancelled(cancel) {
        return Ok(false);
    }
    let ws = tc.ws;
    let module = ws.module(&v.module).ok_or_else(|| CompileError::Setup(format!("unknown module `{}`", v.module)))?;
    let module_dir = if module.dir == "." { ws.root.clone() } else { ws.root.join(&module.dir) };
    let out_dir = ws.root.join(&generator.out_dir);
    let state_file = state_path(&ws.root, v, generator);
    let task = task_name(v, generator);

    let boot_tool = match &generator.tool {
        Some(t) => Some(resolve_boot_tool(tc, v, generator, t)?),
        None => None,
    };

    let input_hash = compute_input_hash(tc, graph, v, generator, &module_dir, boot_tool.as_ref())?;

    // Fast no-op path: skip in Rust without spawning a shell or JVM.
    if generator.cache
        && out_dir.is_dir()
        && let Some(prev) = read_state(&state_file)
        && prev.version == STATE_VERSION
        && prev.input_hash == input_hash
        && depfile_inputs_match(&ws.root, &module_dir, &prev.depfile_inputs)?
    {
        reporter.emit(Event::TaskEnd {
            task,
            status: TaskStatus::UpToDate,
            duration_ms: 0,
            compiled_sources: None,
            message: None,
        });
        return Ok(true);
    }

    if is_cancelled(cancel) {
        return Ok(false);
    }

    reporter.emit(Event::TaskStart { task: task.clone() });
    let started = Instant::now();

    let gen_root = ws.root.join(".scpm").join("gen").join(&v.module);
    fs::create_dir_all(&gen_root).map_err(|e| CompileError::Setup(format!("creating {}: {e}", gen_root.display())))?;
    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let stage_name = if generator.per_variant {
        format!(".stage-{}-{}-{}-{seq}", generator.name, v.variant_suffix(), std::process::id())
    } else {
        format!(".stage-{}-{}-{seq}", generator.name, std::process::id())
    };
    let stage_dir = gen_root.join(stage_name);
    fs::create_dir_all(&stage_dir)
        .map_err(|e| CompileError::Setup(format!("creating {}: {e}", stage_dir.display())))?;
    let _stage_guard = StageGuard(stage_dir.clone());

    let tool_classpath = match &boot_tool {
        Some(bt) => {
            let clean_cp: Vec<PathBuf> = bt.classpath.iter().map(|p| clean_path(p)).collect();
            std::env::join_paths(&clean_cp)
                .map_err(|e| CompileError::Setup(format!("joining tool classpath: {e}")))?
                .to_string_lossy()
                .into_owned()
        }
        None => String::new(),
    };
    let vars = Vars {
        out_dir: clean_path(&stage_dir).display().to_string(),
        module_dir: clean_path(&module_dir).display().to_string(),
        workspace_dir: clean_path(&ws.root).display().to_string(),
        scala_version: v.scala.as_ref().map(|s| s.full.clone()).unwrap_or_default(),
        scala_binary_version: v.scala.as_ref().map(|s| s.binary.clone()).unwrap_or_default(),
        platform: v.platform.as_str().to_string(),
        variant: v.id.clone(),
        tool_classpath,
    };

    let output = match execute_generator(generator, boot_tool.as_ref(), &vars, &module_dir, &stage_dir, cancel)? {
        RunOutcome::Completed(output) => output,
        RunOutcome::Cancelled => {
            let elapsed = started.elapsed().as_millis() as u64;
            reporter.emit(Event::TaskEnd {
                task,
                status: TaskStatus::Cancelled,
                duration_ms: elapsed,
                compiled_sources: None,
                message: Some(format!("generator `{}` cancelled", generator.name)),
            });
            return Ok(false);
        }
    };
    let elapsed = started.elapsed().as_millis() as u64;

    if !output.status.success() {
        emit_process_output(reporter, &task, &output);
        let msg = match output.status.code() {
            Some(code) => format!("generator `{}` exited with code {code}", generator.name),
            None => format!("generator `{}` terminated by signal", generator.name),
        };
        reporter.emit(Event::TaskEnd {
            task,
            status: TaskStatus::Failed,
            duration_ms: elapsed,
            compiled_sources: None,
            message: Some(msg),
        });
        return Ok(false);
    }

    // Parse dynamic depfile (if declared) BEFORE removing the staging dir so `${outDir}/...` works.
    let depfile_inputs = match &generator.depfile {
        Some(raw) => match read_depfile_hashes(&ws.root, &module_dir, &vars.expand(raw)) {
            Ok(map) => map,
            Err(msg) => {
                reporter.emit(Event::Log { task: task.clone(), level: "error".into(), message: msg.clone() });
                reporter.emit(Event::TaskEnd {
                    task,
                    status: TaskStatus::Failed,
                    duration_ms: elapsed,
                    compiled_sources: None,
                    message: Some(msg),
                });
                return Ok(false);
            }
        },
        None => BTreeMap::new(),
    };

    if is_cancelled(cancel) {
        reporter.emit(Event::TaskEnd {
            task,
            status: TaskStatus::Cancelled,
            duration_ms: elapsed,
            compiled_sources: None,
            message: Some(format!("generator `{}` cancelled", generator.name)),
        });
        return Ok(false);
    }

    // Invalidate any previous cache stamp before the first in-place mutation to `out_dir`, so a
    // partial sync failure can never leave an older stamp valid for a half-updated directory.
    match fs::remove_file(&state_file) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(CompileError::Setup(format!("invalidating generator state {}: {e}", state_file.display())));
        }
    }

    // Atomically sync staging_dir -> out_dir, removing stale files and preserving unchanged mtimes.
    sync_dir(&stage_dir, &out_dir)
        .map_err(|e| CompileError::Setup(format!("syncing generator output {}: {e}", out_dir.display())))?;

    // Persist state stamp atomically only after the full sync succeeds.
    let state = GeneratorState { version: STATE_VERSION, input_hash, depfile_inputs };
    write_state(&state_file, &state)
        .map_err(|e| CompileError::Setup(format!("writing generator state {}: {e}", state_file.display())))?;

    reporter.emit(Event::TaskEnd {
        task,
        status: TaskStatus::Ok,
        duration_ms: elapsed,
        compiled_sources: None,
        message: None,
    });
    Ok(true)
}

fn emit_process_output(reporter: &Arc<Reporter>, task: &str, output: &Output) {
    for (bytes, level) in [(&output.stdout, "info"), (&output.stderr, "error")] {
        if bytes.is_empty() {
            continue;
        }
        for line in String::from_utf8_lossy(bytes).lines() {
            reporter.emit(Event::Log { task: task.to_string(), level: level.to_string(), message: line.to_string() });
        }
    }
}

enum RunOutcome {
    Completed(Output),
    Cancelled,
}

fn kill_process_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        // SAFETY: plain syscall targeting the process group created by `process_group(0)`.
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &child.id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn run_command_cancellable(
    cmd: &mut Command,
    cancel: Option<&AtomicBool>,
    start_err: impl FnOnce(io::Error) -> CompileError,
) -> Result<RunOutcome, CompileError> {
    if is_cancelled(cancel) {
        return Ok(RunOutcome::Cancelled);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Own process group so cancelling kills shell children (e.g. `sh -c "sleep ..."`).
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(start_err)?;
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe.take() {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let err_thread = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe.take() {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });

    let mut poll = Duration::from_millis(2);
    let status = loop {
        if is_cancelled(cancel) {
            kill_process_tree(&mut child);
            let _ = out_thread.join();
            let _ = err_thread.join();
            return Ok(RunOutcome::Cancelled);
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                std::thread::sleep(poll);
                poll = (poll * 2).min(Duration::from_millis(15));
            }
            Err(e) => {
                kill_process_tree(&mut child);
                let _ = out_thread.join();
                let _ = err_thread.join();
                return Err(CompileError::Setup(format!("waiting for generator: {e}")));
            }
        }
    };
    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    if is_cancelled(cancel) {
        return Ok(RunOutcome::Cancelled);
    }
    Ok(RunOutcome::Completed(Output { status, stdout, stderr }))
}

fn dir_is_empty(dir: &Path) -> bool {
    fs::read_dir(dir).is_ok_and(|mut it| it.next().is_none())
}

fn clear_dir(dir: &Path) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

fn execute_generator(
    generator: &ResolvedGenerator,
    boot_tool: Option<&ResolvedBootTool>,
    vars: &Vars,
    module_dir: &Path,
    stage_dir: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<RunOutcome, CompileError> {
    let env_pairs: Vec<(String, String)> = generator.env.iter().map(|(k, v)| (k.clone(), vars.expand(v))).collect();

    if let Some(run) = &generator.run {
        let mut cmd = match run {
            GeneratorRun::Shell { command } => {
                let expanded = vars.expand(command);
                #[cfg(windows)]
                let c = {
                    let mut c = Command::new("cmd");
                    c.args(["/C", &expanded]);
                    c
                };
                #[cfg(not(windows))]
                let c = {
                    let mut c = Command::new("sh");
                    c.arg("-c").arg(&expanded);
                    if !generator.args.is_empty() {
                        c.arg("_");
                        for a in &generator.args {
                            c.arg(vars.expand(a));
                        }
                    }
                    c
                };
                c
            }
            GeneratorRun::Argv { argv } => {
                let expanded: Vec<String> = argv.iter().chain(&generator.args).map(|a| vars.expand(a)).collect();
                let mut c = Command::new(&expanded[0]);
                c.args(&expanded[1..]);
                c
            }
        };
        cmd.current_dir(module_dir)
            .envs(env_pairs.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        return run_command_cancellable(&mut cmd, cancel, |e| {
            CompileError::Setup(format!("cannot start generator `{}`: {e}", generator.name))
        });
    }

    // Direct `tool:` invocation using the project JDK + optional JDK 25 Leyden AOT caching.
    let tool = generator.tool.as_ref().expect("generator has run or tool");
    let bt = boot_tool.expect("boot_tool resolved when tool is set");
    let main = tool.main_class.as_deref().ok_or_else(|| {
        CompileError::Setup(format!("generator `{}` uses `tool` without `run` and has no `mainClass`", generator.name))
    })?;
    let java = worker::java()?;
    let jvm_opts: Vec<String> = tool.jvm_options.iter().map(|o| vars.expand(o)).collect();
    let app_args: Vec<String> = tool.args.iter().chain(&generator.args).map(|a| vars.expand(a)).collect();
    let clean_cp: Vec<PathBuf> = bt.classpath.iter().map(|p| clean_path(p)).collect();
    let joined_cp =
        std::env::join_paths(&clean_cp).map_err(|e| CompileError::Setup(format!("joining tool classpath: {e}")))?;

    let run_java = |extra_jvm: &[String]| -> Result<RunOutcome, CompileError> {
        let mut cmd = Command::new(&java.path);
        cmd.args(&jvm_opts)
            .args(extra_jvm)
            .arg("-cp")
            .arg(&joined_cp)
            .arg(main)
            .args(&app_args)
            .current_dir(module_dir)
            .envs(env_pairs.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        run_command_cancellable(&mut cmd, cancel, |e| {
            CompileError::Setup(format!("cannot start {} for generator `{}`: {e}", java.path.display(), generator.name))
        })
    };

    if let Some(plan) = aot::plan_tool_cache(&bt.boot_name, &java, &jvm_opts, &clean_cp, main, &env_pairs) {
        if let Some(archive) = &plan.existing {
            // Route VM startup/AOT diagnostics to stderr so stdout stays empty on archive-load failure.
            let mut aot_args = vec![
                "-XX:+DisplayVMOutputToStderr".to_string(),
                "-Xlog:disable".to_string(),
                "-Xlog:all=warning:stderr".to_string(),
            ];
            aot_args.extend(aot::aot_jvm_args(&archive.path));
            let output = match run_java(&aot_args)? {
                RunOutcome::Completed(output) => output,
                RunOutcome::Cancelled => return Ok(RunOutcome::Cancelled),
            };
            if output.status.success() {
                return Ok(RunOutcome::Completed(output));
            }
            // Only retry without AOT if archive loading failed before the tool produced any output.
            if output.stdout.is_empty() && dir_is_empty(stage_dir) && looks_like_aot_failure(&output.stderr) {
                aot::invalidate_cache(archive);
                clear_dir(stage_dir)
                    .map_err(|e| CompileError::Setup(format!("clearing {}: {e}", stage_dir.display())))?;
                return run_java(&[]);
            }
            return Ok(RunOutcome::Completed(output));
        }
        if let Some(training) = aot::begin_tool_training(&plan) {
            let train_args = [
                "-XX:+DisplayVMOutputToStderr".to_string(),
                "-Xlog:disable".to_string(),
                "-Xlog:all=warning:stderr".to_string(),
                training.jvm_arg(),
            ];
            let outcome = run_java(&train_args)?;
            let success = matches!(&outcome, RunOutcome::Completed(o) if o.status.success());
            training.finish(success);
            return Ok(outcome);
        }
    }

    run_java(&[])
}

fn looks_like_aot_failure(stderr: &[u8]) -> bool {
    let text = String::from_utf8_lossy(stderr);
    text.contains("Unable to use AOT cache")
        || text.contains("processing the AOT cache")
        || text.contains("processing the shared archive file")
        || text.contains("Loading static archive failed")
        || text.contains("Unable to map shared spaces")
        || (text.contains("Error occurred during initialization of VM")
            && (text.contains("AOT") || text.contains("CDS") || text.contains("shared archive")))
}

/// Computes the deterministic SHA-256 input hash for a generator.
fn compute_input_hash(
    tc: &Toolchain,
    graph: &Graph,
    v: &Variant,
    generator: &ResolvedGenerator,
    module_dir: &Path,
    boot_tool: Option<&ResolvedBootTool>,
) -> Result<String, CompileError> {
    let mut h = Sha256::new();
    h.update(b"scpm-gen-v1\n");

    // 1. Generator YAML definition & variant context (if per-variant).
    let def_json = serde_json::to_vec(generator).expect("generator serializes");
    h.update(b"def\0");
    h.update(&def_json);
    h.update(b"\n");
    if generator.per_variant {
        let scala_full = v.scala.as_ref().map(|s| s.full.as_str()).unwrap_or("");
        let scala_bin = v.scala.as_ref().map(|s| s.binary.as_str()).unwrap_or("");
        h.update(format!("variant\0{}\0{}\0{scala_full}\0{scala_bin}\n", v.id, v.platform.as_str()));
    }

    // 2. Locked tool artifact sha256s.
    if let Some(bt) = boot_tool {
        h.update(format!("tool-boot\0{}\n", bt.boot_name));
        for (key, sha, size) in &bt.artifacts {
            h.update(format!("tool-art\0{key}\0{sha}\0{size}\n"));
        }
    }

    // 3. Matched `inputs` globs in module_dir.
    if !generator.inputs.is_empty() {
        let files = collect_glob_matches(module_dir, &generator.inputs)?;
        for (rel, path) in files {
            hash_file_entry(&mut h, "input", &rel, &path)?;
        }
    }

    // 4. Upstream workspace module `upstreamInputs` + upstream locked JAR sha256s.
    if !generator.upstream_inputs.is_empty() {
        let kind =
            if generator.scope == GeneratorScope::Test { ClasspathKind::TestCompile } else { ClasspathKind::Compile };
        let upstream_vars = install::upstream_variants(graph, &v.id, kind);
        let mut upstream_modules: BTreeSet<String> = BTreeSet::new();
        for up_id in &upstream_vars {
            if let Some(up_v) = tc.ws.variant(up_id) {
                upstream_modules.insert(up_v.module.clone());
            }
        }
        for up_mod_name in upstream_modules {
            let Some(up_mod) = tc.ws.module(&up_mod_name) else { continue };
            let up_dir = if up_mod.dir == "." { tc.ws.root.clone() } else { tc.ws.root.join(&up_mod.dir) };
            let files = collect_glob_matches(&up_dir, &generator.upstream_inputs)?;
            for (rel, path) in files {
                hash_file_entry(&mut h, &format!("upstream:{up_mod_name}"), &rel, &path)?;
            }
        }
        // Also mix in locked compile classpath artifact sha256s when upstreamInputs is used.
        if let Some(vlock) = tc.lock.variants.get(&v.id) {
            for entry in kind.entries(vlock) {
                if let ClasspathEntry::Artifact(key) = entry
                    && let Some(art) = tc.lock.artifacts.get(key)
                {
                    h.update(format!("upstream-jar\0{key}\0{}\0{}\n", art.sha256, art.size));
                }
            }
        }
    }

    Ok(fetch::hex(&h.finalize()))
}

fn hash_file_entry(h: &mut Sha256, kind: &str, rel: &str, path: &Path) -> Result<(), CompileError> {
    let mut file = File::open(path).map_err(|e| CompileError::Setup(format!("{}: {e}", path.display())))?;
    let meta = file.metadata().map_err(|e| CompileError::Setup(format!("{}: {e}", path.display())))?;
    h.update(format!("{kind}\0{rel}\0{}\0", meta.len()));
    let mut buf = [0u8; 16384];
    loop {
        let n = file.read(&mut buf).map_err(|e| CompileError::Setup(format!("{}: {e}", path.display())))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    h.update(b"\n");
    Ok(())
}

const PRUNED_DIRS: [&str; 6] = [".scpm", ".git", ".idea", ".metals", ".bsp", "target"];

fn is_glob_meta(s: &str) -> bool {
    s.contains(['*', '?', '[', ']', '{', '}'])
}

/// Computes which default-pruned directories are explicitly named by positive `patterns`:
/// - `exact_rel_dirs`: exact relative directory prefixes (e.g. `"target"`, `"sub/target"`) before
///   any wildcard segment.
/// - `any_depth_names`: directory names from `PRUNED_DIRS` explicitly named after a wildcard
///   segment or inside brace alternatives (e.g. `**/target/**`, `{target,src}/**`).
fn explicit_pruned_overrides(patterns: &[String]) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut exact_rel_dirs = BTreeSet::new();
    let mut any_depth_names = BTreeSet::new();
    for raw in patterns {
        if raw.starts_with('!') {
            continue;
        }
        let mut saw_glob = false;
        let mut prefix = String::new();
        for seg in raw.split(['/', '\\']) {
            if seg.is_empty() || seg == "." {
                continue;
            }
            if is_glob_meta(seg) {
                saw_glob = true;
                if let Some(inner) = seg.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                    for alt in inner.split(',') {
                        if PRUNED_DIRS.contains(&alt) {
                            any_depth_names.insert(alt.to_string());
                        }
                    }
                }
                continue;
            }
            if !saw_glob {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(seg);
                if PRUNED_DIRS.contains(&seg) {
                    exact_rel_dirs.insert(prefix.clone());
                }
            } else if PRUNED_DIRS.contains(&seg) {
                any_depth_names.insert(seg.to_string());
            }
        }
    }
    (exact_rel_dirs, any_depth_names)
}

/// Collects all files under `base_dir` matching positive globs and not excluded by `!` globs.
/// Returns sorted `(rel_slash_path, abs_path)` pairs.
fn collect_glob_matches(base_dir: &Path, patterns: &[String]) -> Result<Vec<(String, PathBuf)>, CompileError> {
    if !base_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut include_builder = GlobSetBuilder::new();
    let mut exclude_builder = GlobSetBuilder::new();
    let mut has_include = false;
    for raw in patterns {
        if let Some(neg) = raw.strip_prefix('!') {
            let g = Glob::new(neg).map_err(|e| CompileError::Setup(format!("invalid glob `{raw}`: {e}")))?;
            exclude_builder.add(g);
        } else {
            let g = Glob::new(raw).map_err(|e| CompileError::Setup(format!("invalid glob `{raw}`: {e}")))?;
            include_builder.add(g);
            has_include = true;
        }
    }
    if !has_include {
        return Ok(Vec::new());
    }
    let include: GlobSet =
        include_builder.build().map_err(|e| CompileError::Setup(format!("building input globs: {e}")))?;
    let exclude: GlobSet =
        exclude_builder.build().map_err(|e| CompileError::Setup(format!("building exclude globs: {e}")))?;

    let base_dir_owned = base_dir.to_path_buf();
    let (explicit_rel_dirs, explicit_any_names) = explicit_pruned_overrides(patterns);
    let walker = ignore::WalkBuilder::new(base_dir)
        .standard_filters(false)
        .hidden(false)
        .filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_type().is_some_and(|ft| ft.is_dir())
                && let Some(name) = entry.file_name().to_str()
                && PRUNED_DIRS.contains(&name)
            {
                if explicit_any_names.contains(name) {
                    return true;
                }
                if let Ok(rel) = entry.path().strip_prefix(&base_dir_owned)
                    && explicit_rel_dirs.contains(&slash_path(rel))
                {
                    return true;
                }
                return false;
            }
            true
        })
        .build();

    let mut matched = Vec::new();
    for entry in walker {
        let entry = entry.map_err(|e| CompileError::Setup(format!("scanning {}: {e}", base_dir.display())))?;
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let path = entry.path();
        let Ok(rel) = path.strip_prefix(base_dir) else { continue };
        let rel_slash = slash_path(rel);
        if include.is_match(&rel_slash) && !exclude.is_match(&rel_slash) {
            matched.push((rel_slash, path.to_path_buf()));
        }
    }
    matched.sort_by(|a, b| a.0.cmp(&b.0));
    matched.dedup_by(|a, b| a.0 == b.0);
    Ok(matched)
}

fn read_state(path: &Path) -> Option<GeneratorState> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_state(path: &Path, state: &GeneratorState) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let bytes = serde_json::to_vec_pretty(state).map_err(io::Error::other)?;
    let tmp = path.with_extension(format!("tmp-{}-{}", std::process::id(), STAGE_SEQ.fetch_add(1, Ordering::Relaxed)));
    let mut f = File::create(&tmp)?;
    f.write_all(&bytes)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path)
}

/// Checks whether every dynamic depfile input recorded on the last run still has the same SHA-256.
fn depfile_inputs_match(
    ws_root: &Path,
    module_dir: &Path,
    expected: &BTreeMap<String, String>,
) -> Result<bool, CompileError> {
    for (stored_path, expected_sha) in expected {
        let path = resolve_dep_path(ws_root, module_dir, stored_path);
        match fetch::sha256_file(&path) {
            Ok(actual) if actual == *expected_sha => {}
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(CompileError::Setup(format!("{}: {e}", path.display()))),
        }
    }
    Ok(true)
}

/// Resolves a depfile entry path: absolute paths stay as-is; relative paths resolve module-first
/// and fall back to the workspace root only when the module-local file is absent.
fn resolve_dep_path(ws_root: &Path, module_dir: &Path, entry: &str) -> PathBuf {
    let p = Path::new(entry);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        let from_mod = module_dir.join(p);
        if from_mod.is_file() { from_mod } else { ws_root.join(p) }
    }
}

/// Reads and parses a Make `.d` depfile or JSON manifest, returning each input's SHA-256 hash.
fn read_depfile_hashes(
    ws_root: &Path,
    module_dir: &Path,
    depfile_str: &str,
) -> Result<BTreeMap<String, String>, String> {
    let p = Path::new(depfile_str);
    let depfile_path = if p.is_absolute() { p.to_path_buf() } else { module_dir.join(p) };
    let text = fs::read_to_string(&depfile_path)
        .map_err(|e| format!("cannot read generator depfile {}: {e}", depfile_path.display()))?;
    let raw_paths =
        parse_depfile(&text).map_err(|e| format!("invalid generator depfile {}: {e}", depfile_path.display()))?;
    let mut hashes = BTreeMap::new();
    for raw in raw_paths {
        let candidate = Path::new(&raw);
        let resolved = resolve_dep_path(ws_root, module_dir, &raw);
        let sha = fetch::sha256_file(&resolved)
            .map_err(|e| format!("cannot hash depfile input `{raw}` ({}): {e}", resolved.display()))?;
        let key = if candidate.is_absolute() { clean_path(candidate).display().to_string() } else { raw };
        hashes.insert(key, sha);
    }
    Ok(hashes)
}

/// Parses either a JSON manifest (`["a", "b"]`, `{"inputs": [...]}`, or `{"dependencies": [...]}`)
/// or a Make `.d` depfile (`target: dep1 dep2 \n dep3`).
pub fn parse_depfile(text: &str) -> Result<Vec<String>, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if trimmed.starts_with('[') || trimmed.starts_with('{') {
        let val: serde_json::Value =
            serde_json::from_str(trimmed).map_err(|e| format!("invalid JSON manifest: {e}"))?;
        let arr = match &val {
            serde_json::Value::Array(a) => a,
            serde_json::Value::Object(obj) => {
                obj.get("inputs").or_else(|| obj.get("dependencies")).and_then(serde_json::Value::as_array).ok_or_else(
                    || "JSON manifest object must contain an `inputs` or `dependencies` array".to_string(),
                )?
            }
            _ => return Err("JSON manifest must be an array or object".to_string()),
        };
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let s = item.as_str().ok_or_else(|| "JSON manifest entries must be strings".to_string())?;
            if !s.is_empty() {
                out.push(s.to_string());
            }
        }
        out.sort();
        out.dedup();
        return Ok(out);
    }
    Ok(parse_make_depfile(text))
}

/// Parses Make `.d` depfile syntax: handles `\<newline>` continuations, `#` comments,
/// target `:` separator (preserving Windows `C:\...` drive letters), and `\ ` escaped spaces.
fn parse_make_depfile(text: &str) -> Vec<String> {
    // Join backslash line continuations.
    let mut joined = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                joined.push(' ');
                i += 2;
                continue;
            }
            if i + 2 < bytes.len() && bytes[i + 1] == b'\r' && bytes[i + 2] == b'\n' {
                joined.push(' ');
                i += 3;
                continue;
            }
        }
        let ch = text[i..].chars().next().unwrap();
        joined.push(ch);
        i += ch.len_utf8();
    }

    let mut deps = Vec::new();
    for line in joined.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some(colon_idx) = find_make_colon(trimmed) else { continue };
        let rhs = &trimmed[colon_idx + 1..];
        tokenize_make_paths(rhs, &mut deps);
    }
    deps.sort();
    deps.dedup();
    deps
}

/// Finds the unescaped `:` separating Make targets from prerequisites (skipping Windows drive
/// colons like `C:\...` or `C:/...` and escaped `\:` colons).
fn find_make_colon(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'#' {
            return None;
        }
        if bytes[i] == b':' {
            let is_drive_letter = i >= 1
                && bytes[i - 1].is_ascii_alphabetic()
                && (i == 1 || bytes[i - 2].is_ascii_whitespace())
                && matches!(bytes.get(i + 1), Some(b'\\' | b'/'));
            if !is_drive_letter {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn tokenize_make_paths(rhs: &str, out: &mut Vec<String>) {
    let mut cur = String::new();
    let mut chars = rhs.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '#' => break,
            '\\' => match chars.peek().copied() {
                Some(' ' | '\t' | '#' | ':' | '\\') => {
                    cur.push(chars.next().unwrap());
                }
                _ => cur.push('\\'),
            },
            '$' if chars.peek() == Some(&'$') => {
                chars.next();
                cur.push('$');
            }
            c if c.is_ascii_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
}

/// Ensures `parent` (which must be under `out_dir`) exists as a directory, removing any
/// conflicting non-directory ancestor inside `out_dir` first.
fn ensure_parent_dir(out_dir: &Path, parent: &Path) -> io::Result<()> {
    if let Ok(rel) = parent.strip_prefix(out_dir) {
        let mut cur = out_dir.to_path_buf();
        for comp in rel.components() {
            cur.push(comp);
            if let Ok(meta) = fs::symlink_metadata(&cur)
                && !meta.is_dir()
            {
                fs::remove_file(&cur)?;
            }
        }
    }
    fs::create_dir_all(parent)
}

/// Synchronizes `stage_dir` into `out_dir`:
/// - Unchanged byte-identical files are left untouched in `out_dir` (preserving their mtimes!).
/// - New or changed files are atomically renamed into `out_dir`.
/// - Files and empty directories that disappeared from `stage_dir` are removed from `out_dir`.
/// - Handles file-to-directory and directory-to-file path transitions cleanly.
pub fn sync_dir(stage_dir: &Path, out_dir: &Path) -> io::Result<()> {
    fs::create_dir_all(out_dir)?;

    let mut staged_files: BTreeSet<PathBuf> = BTreeSet::new();
    let mut staged_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    walk_tree(stage_dir, stage_dir, &mut staged_files, &mut staged_dirs)?;

    let mut existing_files: BTreeSet<PathBuf> = BTreeSet::new();
    let mut existing_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    walk_tree(out_dir, out_dir, &mut existing_files, &mut existing_dirs)?;

    // Remove files that are no longer produced FIRST so file -> directory and directory -> file
    // transitions never leave conflicting regular files blocking `create_dir_all` or cause
    // `EISDIR`/`ENOTDIR` during cleanup.
    for rel in existing_files.difference(&staged_files) {
        let p = out_dir.join(rel);
        match fs::remove_file(&p) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }

    // Remove directories that are no longer needed, deepest first, before moving new files into
    // place (so a directory that became a file is already gone).
    let mut stale_dirs: Vec<PathBuf> = existing_dirs.difference(&staged_dirs).cloned().collect();
    stale_dirs.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for rel in stale_dirs {
        let p = out_dir.join(rel);
        let _ = fs::remove_dir(&p);
    }

    // Copy/move new or modified files; skip byte-identical ones to preserve mtimes.
    for rel in &staged_files {
        let src = stage_dir.join(rel);
        let dst = out_dir.join(rel);
        if let Some(parent) = dst.parent() {
            ensure_parent_dir(out_dir, parent)?;
        }
        if fs::symlink_metadata(&dst).is_ok_and(|m| m.is_file()) && files_identical(&src, &dst)? {
            continue;
        }
        let prev_meta = fs::symlink_metadata(&dst).ok().filter(|m| m.is_file());
        if fs::symlink_metadata(&dst).is_ok_and(|m| m.is_dir()) {
            fs::remove_dir_all(&dst)?;
        }
        if fs::rename(&src, &dst).is_err() {
            // Fallback across filesystems: write temp next to dst then rename.
            let tmp = dst.with_extension(format!("tmp-{}", std::process::id()));
            fs::copy(&src, &tmp)?;
            fs::rename(&tmp, &dst)?;
        }
        // On filesystems with coarse mtime granularity (e.g. 1–4 ms jiffies), a fast generator
        // replacing a file with same-length different bytes can land on the exact same mtime.
        if let Some(prev) = prev_meta
            && let Ok(now_meta) = fs::metadata(&dst)
            && prev.len() == now_meta.len()
            && prev.modified().ok() == now_meta.modified().ok()
            && let Ok(prev_t) = prev.modified()
            && let Ok(f) = fs::OpenOptions::new().write(true).open(&dst)
        {
            let _ = f.set_modified(prev_t + std::time::Duration::from_millis(1));
        }
    }

    Ok(())
}

fn walk_tree(root: &Path, dir: &Path, files: &mut BTreeSet<PathBuf>, dirs: &mut BTreeSet<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let rel = path.strip_prefix(root).expect("under root").to_path_buf();
        let ft = entry.file_type()?;
        if ft.is_dir() {
            dirs.insert(rel);
            walk_tree(root, &path, files, dirs)?;
        } else {
            files.insert(rel);
        }
    }
    Ok(())
}

fn files_identical(a: &Path, b: &Path) -> io::Result<bool> {
    let ma = fs::metadata(a)?;
    let mb = fs::metadata(b)?;
    if ma.len() != mb.len() {
        return Ok(false);
    }
    let mut fa = File::open(a)?;
    let mut fb = File::open(b)?;
    let mut ba = [0u8; 16384];
    let mut bb = [0u8; 16384];
    loop {
        let na = fa.read(&mut ba)?;
        let nb = fb.read(&mut bb)?;
        if na != nb || ba[..na] != bb[..nb] {
            return Ok(false);
        }
        if na == 0 {
            return Ok(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    #[test]
    fn parses_make_and_json_depfiles() {
        let make = "\
# comment
out/A.scala out/B.scala: \\
  src/a.proto \\
  src/dir\\ with\\ space/b.proto \\
  src/c$$1.proto
out/C.scala: src/d.proto
";
        assert_eq!(
            parse_depfile(make).unwrap(),
            vec!["src/a.proto", "src/c$1.proto", "src/d.proto", "src/dir with space/b.proto"]
        );

        // Windows drive letters on target side must not split early.
        let win = "C:\\out\\A.scala: C:\\in\\a.proto C:\\in\\b.proto\n";
        assert_eq!(parse_depfile(win).unwrap(), vec!["C:\\in\\a.proto", "C:\\in\\b.proto"]);

        // Rule-separating colon without trailing whitespace, Windows multi-target drive letters,
        // escaped colons, inline `#` comments, and escaped `\#` hashes.
        let compact = "\
out.scala:schema.proto
C:\\out\\A.scala:src/win1.proto
out/A.scala D:/out/B.scala:src/win2.proto # trailing comment
out\\:named.scala: src/a\\#1.proto src/b.proto#inline comment
ignored # comment: not_a_dep.proto
";
        assert_eq!(
            parse_depfile(compact).unwrap(),
            vec!["schema.proto", "src/a#1.proto", "src/b.proto", "src/win1.proto", "src/win2.proto"]
        );

        assert_eq!(parse_depfile(r#"["b.txt", "a.txt", "a.txt"]"#).unwrap(), vec!["a.txt", "b.txt"]);
        assert_eq!(parse_depfile(r#"{"inputs": ["x.sql", "y.sql"]}"#).unwrap(), vec!["x.sql", "y.sql"]);
        assert_eq!(parse_depfile(r#"{"dependencies": ["z.graphql"]}"#).unwrap(), vec!["z.graphql"]);
    }

    #[test]
    fn sync_dir_handles_file_to_dir_and_dir_to_file_transitions() {
        let tmp = tempfile::tempdir().unwrap();
        let stage = tmp.path().join("stage");
        let out = tmp.path().join("out");

        // 1. File -> Directory transition: `out/foo` was a file, now `stage/foo/Bar.scala` is a file inside dir `foo`.
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("foo"), "old file\n").unwrap();
        fs::create_dir_all(stage.join("foo")).unwrap();
        fs::write(stage.join("foo/Bar.scala"), "package foo\nobject Bar\n").unwrap();

        sync_dir(&stage, &out).unwrap();
        assert!(out.join("foo").is_dir());
        assert_eq!(fs::read_to_string(out.join("foo/Bar.scala")).unwrap(), "package foo\nobject Bar\n");

        // 2. Directory -> File transition: `out/foo/Bar.scala` was a directory tree, now `stage/foo` is a file.
        let stage2 = tmp.path().join("stage2");
        fs::create_dir_all(&stage2).unwrap();
        fs::write(stage2.join("foo"), "now a file\n").unwrap();

        sync_dir(&stage2, &out).unwrap();
        assert!(out.join("foo").is_file());
        assert_eq!(fs::read_to_string(out.join("foo")).unwrap(), "now a file\n");
    }

    #[test]
    fn strip_windows_verbatim_handles_drive_and_unc_paths() {
        assert_eq!(strip_windows_verbatim(r"\\?\C:\work\dir"), Some(r"C:\work\dir".into()));
        assert_eq!(strip_windows_verbatim(r"\\?\UNC\server\share\dir"), Some(r"\\server\share\dir".into()));
        assert_eq!(strip_windows_verbatim(r"\\?\unc\server\share"), Some(r"\\server\share".into()));
        assert_eq!(strip_windows_verbatim(r"\\?\Volume{1234}\foo"), None);
        assert_eq!(strip_windows_verbatim(r"C:\work\dir"), None);
    }

    #[test]
    fn collect_glob_matches_honors_explicit_pruned_dirs_while_pruning_broad_globs() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path();
        fs::create_dir_all(base.join("schemas")).unwrap();
        fs::create_dir_all(base.join("target/schemas")).unwrap();
        fs::create_dir_all(base.join("other/target")).unwrap();
        fs::create_dir_all(base.join(".scpm/custom")).unwrap();
        fs::create_dir_all(base.join(".git")).unwrap();

        fs::write(base.join("schemas/c.proto"), "c").unwrap();
        fs::write(base.join("target/schemas/a.proto"), "a").unwrap();
        fs::write(base.join("other/target/d.proto"), "d").unwrap();
        fs::write(base.join(".scpm/custom/b.proto"), "b").unwrap();
        fs::write(base.join(".git/e.proto"), "e").unwrap();

        // Broad glob still prunes default build/VCS dirs.
        let broad: Vec<String> =
            collect_glob_matches(base, &["**/*.proto".into()]).unwrap().into_iter().map(|(rel, _)| rel).collect();
        assert_eq!(broad, vec!["schemas/c.proto"]);

        // Explicit `target/schemas/**` enters `target/` while still pruning `other/target/` and `.git/`.
        let explicit_target: Vec<String> =
            collect_glob_matches(base, &["target/schemas/**/*.proto".into(), "**/*.proto".into()])
                .unwrap()
                .into_iter()
                .map(|(rel, _)| rel)
                .collect();
        assert_eq!(explicit_target, vec!["schemas/c.proto", "target/schemas/a.proto"]);

        // Explicit `.scpm/custom/**` enters `.scpm/`.
        let explicit_scpm: Vec<String> = collect_glob_matches(base, &[".scpm/custom/**/*.proto".into()])
            .unwrap()
            .into_iter()
            .map(|(rel, _)| rel)
            .collect();
        assert_eq!(explicit_scpm, vec![".scpm/custom/b.proto"]);

        // Explicit `**/target/**` allows nested `other/target/`.
        let nested_target: Vec<String> = collect_glob_matches(base, &["**/target/**/*.proto".into()])
            .unwrap()
            .into_iter()
            .map(|(rel, _)| rel)
            .collect();
        assert_eq!(nested_target, vec!["other/target/d.proto", "target/schemas/a.proto"]);
    }

    #[test]
    fn depfile_relative_entries_resolve_module_first_on_write_and_validate() {
        let tmp = tempfile::tempdir().unwrap();
        let ws_root = tmp.path();
        let mod_dir = ws_root.join("modules/app");
        fs::create_dir_all(&mod_dir).unwrap();

        fs::write(ws_root.join("shared.proto"), "ws-v1").unwrap();
        let depfile = mod_dir.join("gen.d");
        fs::write(&depfile, "Out.scala: shared.proto\n").unwrap();

        // Initially absent in module_dir -> falls back to ws_root and retains original relative key.
        let hashes = read_depfile_hashes(ws_root, &mod_dir, "gen.d").unwrap();
        assert!(hashes.contains_key("shared.proto"), "expected original relative key: {hashes:?}");
        assert!(depfile_inputs_match(ws_root, &mod_dir, &hashes).unwrap());

        // Creating a module-local file with different content shadows ws_root and invalidates cache.
        fs::write(mod_dir.join("shared.proto"), "mod-v2").unwrap();
        assert!(!depfile_inputs_match(ws_root, &mod_dir, &hashes).unwrap());

        // Re-reading hashes now hashes the module-local file.
        let hashes2 = read_depfile_hashes(ws_root, &mod_dir, "gen.d").unwrap();
        assert!(depfile_inputs_match(ws_root, &mod_dir, &hashes2).unwrap());

        // Editing the shadowed ws_root file leaves cache valid while module-local file exists.
        fs::write(ws_root.join("shared.proto"), "ws-v3").unwrap();
        assert!(depfile_inputs_match(ws_root, &mod_dir, &hashes2).unwrap());

        // Removing the module-local file falls back to ws_root (different content) -> invalidates!
        fs::remove_file(mod_dir.join("shared.proto")).unwrap();
        assert!(!depfile_inputs_match(ws_root, &mod_dir, &hashes2).unwrap());
    }

    #[test]
    fn looks_like_aot_failure_only_matches_vm_aot_load_errors() {
        assert!(looks_like_aot_failure(b"Error occurred during initialization of VM\nUnable to use AOT cache.\n"));
        assert!(looks_like_aot_failure(
            b"[0.005s][error][aot] An error has occurred while processing the AOT cache.\n"
        ));
        assert!(looks_like_aot_failure(b"An error has occurred while processing the shared archive file.\n"));
        assert!(looks_like_aot_failure(b"Loading static archive failed.\n"));

        // Arbitrary generator tool error messages mentioning AOT/CDS terms must not trigger retries.
        assert!(!looks_like_aot_failure(b"error: field AOTCache missing in schema.proto\n"));
        assert!(!looks_like_aot_failure(b"error: invalid value for shared archive flag\n"));
        assert!(!looks_like_aot_failure(b"Exception in thread \"main\" java.lang.IllegalArgumentException: AOTMode\n"));
    }

    #[test]
    #[cfg(unix)]
    fn run_command_cancellable_stops_running_process() {
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = cancel.clone();
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            cancel_bg.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30"]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let outcome = run_command_cancellable(&mut cmd, Some(&cancel), |e| CompileError::Setup(e.to_string())).unwrap();
        trigger.join().unwrap();
        assert!(matches!(outcome, RunOutcome::Cancelled));
        assert!(started.elapsed() < Duration::from_secs(5), "cancel took too long: {:?}", started.elapsed());
    }

    #[test]
    fn sync_dir_preserves_unchanged_mtime_and_cleans_stale_files() {
        let tmp = tempfile::tempdir().unwrap();
        let stage = tmp.path().join("stage");
        let out = tmp.path().join("out");

        fs::create_dir_all(out.join("pkg")).unwrap();
        let keep = out.join("pkg/Keep.scala");
        let stale = out.join("pkg/Stale.scala");
        let stale_dir = out.join("oldpkg");
        fs::create_dir_all(&stale_dir).unwrap();
        fs::write(&keep, "object Keep\n").unwrap();
        fs::write(&stale, "object Stale\n").unwrap();
        fs::write(stale_dir.join("Gone.scala"), "object Gone\n").unwrap();

        // Backdate `keep` so we can verify its mtime is preserved untouched.
        let past = SystemTime::now() - Duration::from_secs(120);
        File::open(&keep).unwrap().set_modified(past).unwrap();
        let expected_mtime = fs::metadata(&keep).unwrap().modified().unwrap();

        fs::create_dir_all(stage.join("pkg")).unwrap();
        fs::write(stage.join("pkg/Keep.scala"), "object Keep\n").unwrap();
        fs::write(stage.join("pkg/Added.scala"), "object Added\n").unwrap();

        sync_dir(&stage, &out).unwrap();

        assert!(keep.is_file());
        assert_eq!(fs::metadata(&keep).unwrap().modified().unwrap(), expected_mtime, "unchanged file keeps mtime");
        assert_eq!(fs::read_to_string(out.join("pkg/Added.scala")).unwrap(), "object Added\n");
        assert!(!stale.exists(), "deleted file removed");
        assert!(!stale_dir.exists(), "empty stale dir removed");
    }

    #[test]
    fn variable_substitution_replaces_all_placeholders() {
        let vars = Vars {
            out_dir: "/ws/.scpm/gen/app/.stage".into(),
            module_dir: "/ws/modules/app".into(),
            workspace_dir: "/ws".into(),
            scala_version: "3.9.0".into(),
            scala_binary_version: "3".into(),
            platform: "jvm".into(),
            variant: "app@jvm-3".into(),
            tool_classpath: "/cache/a.jar:/cache/b.jar".into(),
        };
        assert_eq!(
            vars.expand(
                "--out ${outDir} --mod ${moduleDir} --ws ${workspaceDir} \
                 --sv ${scalaVersion} --sbv ${scalaBinaryVersion} --p ${platform} \
                 --v ${variant} --cp ${toolClasspath}"
            ),
            "--out /ws/.scpm/gen/app/.stage --mod /ws/modules/app --ws /ws \
             --sv 3.9.0 --sbv 3 --p jvm \
             --v app@jvm-3 --cp /cache/a.jar:/cache/b.jar"
        );
    }
}
