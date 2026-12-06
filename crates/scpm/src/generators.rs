//! Declarative per-module code and resource generators (`scpm.yaml` `generators:`, issue #51).
//!
//! Runs out-of-process `run:` commands or locked Maven/Coursier `tool:` JVMs (with JDK 25 Leyden
//! AOT caching), hashes inputs in pure Rust so no-op builds never boot a JVM, supports `cache: false`
//! and depfile/JSON manifests, and atomically syncs staged outputs into `.scpm/gen/`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use globset::{GlobBuilder, GlobSetBuilder};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::aot;
use crate::compile::{CompileError, Toolchain, classes_dir};
use crate::config::{GeneratorOutputKind, RunCommand};
use crate::fetch;
use crate::graph::Graph;
use crate::install::{self, ClasspathKind};
use crate::lockfile::ClasspathEntry;
use crate::report::{Event, Reporter, TaskStatus};
use crate::worker;
use crate::workspace::{Generator, GeneratorKind, ResolvedTool, Variant, Workspace};

static STAGING_SEQ: AtomicU64 = AtomicU64::new(1);

/// Uniquely identifies one generator execution in the workspace.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GenKey {
    pub module: String,
    pub generator: String,
    /// `None` for module-scoped generators (`perVariant: false`); `Some(variant_id)` when
    /// `perVariant: true`.
    pub variant: Option<String>,
}

impl GenKey {
    pub fn for_variant(v: &Variant, gen_cfg: &Generator) -> Self {
        GenKey {
            module: v.module.clone(),
            generator: gen_cfg.name.clone(),
            variant: gen_cfg.per_variant.then(|| v.id.clone()),
        }
    }

    pub fn task(&self) -> String {
        match &self.variant {
            Some(v) => format!("{v}#gen:{}", self.generator),
            None => format!("{}#gen:{}", self.module, self.generator),
        }
    }

    fn stamp_id(&self) -> String {
        let task = self.task();
        let clean: String =
            task.chars().map(|c| if c.is_ascii_alphanumeric() || "-_@.".contains(c) { c } else { '_' }).collect();
        let digest = Sha256::digest(task.as_bytes());
        format!("{clean}_{}", &fetch::hex(&digest)[..12])
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DepfileEntry {
    path: String,
    len: Option<u64>,
    sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GenStamp {
    fingerprint: String,
    #[serde(default)]
    depfile_deps: Vec<DepfileEntry>,
    #[serde(default)]
    outputs: Vec<DepfileEntry>,
}

/// Whether a generator's placeholders reference the compile classpath (so it must wait for
/// upstream `#compile` nodes in addition to upstream generators).
pub fn uses_compile_classpath(g: &Generator) -> bool {
    let has = |s: &str| s.contains("${compileClasspath}");
    match &g.kind {
        GeneratorKind::Run(RunCommand::Shell(s)) if has(s) => return true,
        GeneratorKind::Run(RunCommand::Argv(v)) if v.iter().any(|s| has(s)) => return true,
        _ => {}
    }
    g.args.iter().any(|s| has(s)) || g.env.values().any(|s| has(s))
}

/// Runs one generator (or skips it as `UpToDate` in pure Rust if cached inputs match).
/// Returns `Ok(true)` if up-to-date or succeeded, `Ok(false)` if the generator command failed or
/// was cancelled, and `Err` on setup/IO errors.
pub fn run_generator(
    tc: &Toolchain,
    graph: &Graph,
    key: &GenKey,
    reporter: &Arc<Reporter>,
    cancel: Option<&AtomicBool>,
) -> Result<bool, CompileError> {
    let task = key.task();
    if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
        reporter.emit(Event::TaskEnd {
            task,
            status: TaskStatus::Cancelled,
            duration_ms: 0,
            message: None,
            compiled_sources: None,
        });
        return Ok(false);
    }
    let (primary_variant, variants_for_key, gen_cfg) = resolve_target(tc.ws, key)?;
    let module = tc
        .ws
        .module(&key.module)
        .ok_or_else(|| CompileError::Setup(format!("unknown module `{}` for generator `{task}`", key.module)))?;
    let module_rel_dir = module.dir.as_str();
    let module_dir = if module_rel_dir == "." { tc.ws.root.clone() } else { tc.ws.root.join(module_rel_dir) };
    let output_dir = tc.ws.root.join(&gen_cfg.output_dir);
    let stamps_dir = tc.ws.root.join(".scpm/gen/.stamps");
    let stamp_path = stamps_dir.join(format!("{}.json", key.stamp_id()));

    let matched_inputs = match_inputs(&tc.ws.root, module_rel_dir, &gen_cfg.inputs).map_err(CompileError::Setup)?;
    let base_fingerprint = compute_fingerprint(tc, graph, &variants_for_key, gen_cfg, &matched_inputs)?;

    if gen_cfg.cache && output_dir.is_dir() && is_stamp_fresh(&tc.ws.root, &stamp_path, &base_fingerprint, &output_dir)?
    {
        reporter.emit(Event::TaskEnd {
            task,
            status: TaskStatus::UpToDate,
            duration_ms: 0,
            message: None,
            compiled_sources: None,
        });
        return Ok(true);
    }

    reporter.emit(Event::TaskStart { task: task.clone() });
    let started = Instant::now();

    let staging_parent = tc.ws.root.join(".scpm/gen/.staging");
    fs::create_dir_all(&staging_parent)
        .map_err(|e| CompileError::Setup(format!("cannot create {}: {e}", staging_parent.display())))?;
    let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let staging_dir = staging_parent.join(format!("{}-{}-{seq}", key.stamp_id(), std::process::id()));
    if staging_dir.exists() {
        let _ = fs::remove_dir_all(&staging_dir);
    }
    fs::create_dir_all(&staging_dir)
        .map_err(|e| CompileError::Setup(format!("cannot create {}: {e}", staging_dir.display())))?;

    let depfile_path = gen_cfg.depfile.as_deref().map(|tmpl| {
        let vars = build_vars(
            tc,
            graph,
            primary_variant,
            gen_cfg.output_kind,
            &module_dir,
            &staging_dir,
            None,
            &matched_inputs,
        );
        let expanded = expand_scalar(tmpl, &vars);
        let p = PathBuf::from(expanded);
        if p.is_absolute() { p } else { module_dir.join(p) }
    });
    if let Some(df) = &depfile_path {
        if let Some(parent) = df.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::remove_file(df);
    }

    let vars = build_vars(
        tc,
        graph,
        primary_variant,
        gen_cfg.output_kind,
        &module_dir,
        &staging_dir,
        depfile_path.as_deref(),
        &matched_inputs,
    );
    let cwd = match &gen_cfg.cwd {
        Some(rel) => module_dir.join(expand_scalar(rel, &vars)),
        None => module_dir.clone(),
    };
    let mut env_pairs: Vec<(String, String)> =
        gen_cfg.env.iter().map(|(k, v)| (k.clone(), expand_scalar(v, &vars))).collect();
    env_pairs.push(("SCPM_GEN_OUT".into(), staging_dir.display().to_string()));
    env_pairs.push(("SCPM_MODULE_DIR".into(), module_dir.display().to_string()));
    env_pairs.push(("SCPM_WORKSPACE_ROOT".into(), tc.ws.root.display().to_string()));

    let exec_result = match &gen_cfg.kind {
        GeneratorKind::Run(cmd) => run_external(cmd, &vars, &cwd, &env_pairs, &task, reporter, cancel),
        GeneratorKind::Tool(tool) => {
            run_tool(tc, tool, &gen_cfg.args, &vars, &cwd, &env_pairs, &task, reporter, cancel)
        }
    };

    let elapsed = started.elapsed().as_millis() as u64;
    let ok = match exec_result {
        Ok(ExecOutcome::Ok) => true,
        Ok(ExecOutcome::Failed(msg)) => {
            let _ = fs::remove_dir_all(&staging_dir);
            reporter.emit(Event::TaskEnd {
                task,
                status: TaskStatus::Failed,
                duration_ms: elapsed,
                message: Some(msg),
                compiled_sources: None,
            });
            return Ok(false);
        }
        Ok(ExecOutcome::Cancelled) => {
            let _ = fs::remove_dir_all(&staging_dir);
            reporter.emit(Event::TaskEnd {
                task,
                status: TaskStatus::Cancelled,
                duration_ms: elapsed,
                message: None,
                compiled_sources: None,
            });
            return Ok(false);
        }
        Err(e) => {
            let _ = fs::remove_dir_all(&staging_dir);
            reporter.emit(Event::TaskEnd {
                task,
                status: TaskStatus::Crashed,
                duration_ms: elapsed,
                message: Some(e.to_string()),
                compiled_sources: None,
            });
            return Err(e);
        }
    };
    debug_assert!(ok);

    let depfile_deps = match &depfile_path {
        Some(df) => {
            let deps = read_and_hash_depfile(&tc.ws.root, &module_dir, df).map_err(|e| {
                let _ = fs::remove_dir_all(&staging_dir);
                CompileError::Setup(format!("{task}: {e}"))
            })?;
            // Don't leave the depfile inside the generated source/resource root.
            if df.starts_with(&staging_dir) {
                let _ = fs::remove_file(df);
            }
            deps
        }
        None => Vec::new(),
    };

    // Remove the old stamp before modifying output_dir so an interrupted sync never looks fresh.
    let _ = fs::remove_file(&stamp_path);
    if let Err(e) = sync_dir(&staging_dir, &output_dir) {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(CompileError::Setup(format!("{task}: syncing {}: {e}", output_dir.display())));
    }
    let _ = fs::remove_dir_all(&staging_dir);

    if gen_cfg.cache {
        let outputs = hash_output_tree(&output_dir)?;
        write_stamp(&stamps_dir, &stamp_path, &GenStamp { fingerprint: base_fingerprint, depfile_deps, outputs })
            .map_err(|e| CompileError::Setup(format!("{task}: writing stamp: {e}")))?;
    }

    reporter.emit(Event::TaskEnd {
        task,
        status: TaskStatus::Ok,
        duration_ms: started.elapsed().as_millis() as u64,
        message: None,
        compiled_sources: None,
    });
    Ok(true)
}

fn resolve_target<'a>(
    ws: &'a Workspace,
    key: &GenKey,
) -> Result<(&'a Variant, Vec<&'a Variant>, &'a Generator), CompileError> {
    match &key.variant {
        Some(vid) => {
            let v = ws.variant(vid).ok_or_else(|| CompileError::Setup(format!("unknown variant `{vid}`")))?;
            let g = v
                .generators
                .iter()
                .find(|g| g.name == key.generator)
                .ok_or_else(|| CompileError::Setup(format!("unknown generator `{}` on `{vid}`", key.generator)))?;
            Ok((v, vec![v], g))
        }
        None => {
            let m = ws
                .module(&key.module)
                .ok_or_else(|| CompileError::Setup(format!("unknown module `{}`", key.module)))?;
            let variants: Vec<&Variant> = m.variants.iter().collect();
            let primary = m.primary_variant();
            let g = primary.generators.iter().find(|g| g.name == key.generator).ok_or_else(|| {
                CompileError::Setup(format!("unknown generator `{}` on `{}`", key.generator, key.module))
            })?;
            Ok((primary, variants, g))
        }
    }
}

struct Vars<'a> {
    out_dir: &'a Path,
    module_dir: &'a Path,
    workspace_root: &'a Path,
    name: &'a str,
    organization: Option<&'a str>,
    version: Option<&'a str>,
    variant: &'a str,
    platform: &'a str,
    scala_version: Option<&'a str>,
    scala_binary: Option<&'a str>,
    depfile: Option<&'a Path>,
    inputs: &'a [PathBuf],
    compile_classpath: Option<String>,
    upstream_resource_dirs: Option<String>,
}

#[allow(clippy::too_many_arguments)]
fn build_vars<'a>(
    tc: &'a Toolchain,
    graph: &'a Graph,
    v: &'a Variant,
    output_kind: GeneratorOutputKind,
    module_dir: &'a Path,
    out_dir: &'a Path,
    depfile: Option<&'a Path>,
    inputs: &'a [PathBuf],
) -> Vars<'a> {
    let sep = if cfg!(windows) { ";" } else { ":" };
    let cp_kind = match output_kind {
        GeneratorOutputKind::Sources | GeneratorOutputKind::Resources => ClasspathKind::Compile,
        GeneratorOutputKind::TestSources | GeneratorOutputKind::TestResources => ClasspathKind::TestCompile,
    };
    let compile_classpath = tc
        .classpath(&v.id, cp_kind)
        .ok()
        .map(|entries| entries.into_iter().map(|(_, p)| worker::java_path(&p)).collect::<Vec<_>>().join(sep));
    let mut up_res = Vec::new();
    for up_id in install::upstream_variants(graph, &v.id, cp_kind) {
        if let Some(up) = tc.ws.variant(&up_id) {
            for r in up.all_resources() {
                let abs = tc.ws.root.join(r);
                if abs.is_dir() && !up_res.contains(&abs) {
                    up_res.push(abs);
                }
            }
        }
    }
    let upstream_resource_dirs = Some(up_res.iter().map(|p| worker::java_path(p)).collect::<Vec<_>>().join(sep));
    Vars {
        out_dir,
        module_dir,
        workspace_root: &tc.ws.root,
        name: &v.module,
        organization: v.organization.as_deref(),
        version: v.version.as_deref(),
        variant: &v.id,
        platform: v.platform.as_str(),
        scala_version: v.scala.as_ref().map(|s| s.full.as_str()),
        scala_binary: v.scala.as_ref().map(|s| s.binary.as_str()),
        depfile,
        inputs,
        compile_classpath,
        upstream_resource_dirs,
    }
}

fn expand_scalar(input: &str, vars: &Vars<'_>) -> String {
    let mut out = expand_scalar_without_inputs(input, vars);
    if out.contains("${inputs}") {
        let joined = vars.inputs.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(" ");
        out = out.replace("${inputs}", &joined);
    }
    out
}

fn expand_shell(input: &str, vars: &Vars<'_>) -> String {
    let mut out = expand_scalar_without_inputs(input, vars);
    if out.contains("${inputs}") {
        let quoted = vars.inputs.iter().map(|p| shell_quote(&p.display().to_string())).collect::<Vec<_>>().join(" ");
        out = out.replace("${inputs}", &quoted);
    }
    out
}

fn expand_scalar_without_inputs(input: &str, vars: &Vars<'_>) -> String {
    let mut out = input.to_string();
    let pairs: [(&str, Option<String>); 13] = [
        ("${outDir}", Some(vars.out_dir.display().to_string())),
        ("${moduleDir}", Some(vars.module_dir.display().to_string())),
        ("${workspaceRoot}", Some(vars.workspace_root.display().to_string())),
        ("${name}", Some(vars.name.to_string())),
        ("${organization}", vars.organization.map(str::to_string)),
        ("${version}", vars.version.map(str::to_string)),
        ("${variant}", Some(vars.variant.to_string())),
        ("${platform}", Some(vars.platform.to_string())),
        ("${scalaVersion}", vars.scala_version.map(str::to_string)),
        ("${scalaBinaryVersion}", vars.scala_binary.map(str::to_string)),
        ("${depfile}", vars.depfile.map(|p| p.display().to_string())),
        ("${compileClasspath}", vars.compile_classpath.clone()),
        ("${upstreamResourceDirs}", vars.upstream_resource_dirs.clone()),
    ];
    for (pat, val) in pairs {
        if let Some(v) = val
            && out.contains(pat)
        {
            out = out.replace(pat, &v);
        }
    }
    out
}

fn expand_argv(args: &[String], vars: &Vars<'_>) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    for arg in args {
        if arg == "${inputs}" {
            out.extend(vars.inputs.iter().map(|p| p.display().to_string()));
        } else {
            out.push(expand_scalar(arg, vars));
        }
    }
    out
}

fn shell_quote(s: &str) -> String {
    if cfg!(windows) {
        if s.is_empty() || s.chars().any(|c| c.is_whitespace() || "\"&|<>^%".contains(c)) {
            format!("\"{}\"", s.replace('"', "\\\""))
        } else {
            s.to_string()
        }
    } else if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "/._-:@".contains(c)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

enum ExecOutcome {
    Ok,
    Failed(String),
    Cancelled,
}

fn run_external(
    cmd_spec: &RunCommand,
    vars: &Vars<'_>,
    cwd: &Path,
    env_pairs: &[(String, String)],
    task: &str,
    reporter: &Arc<Reporter>,
    cancel: Option<&AtomicBool>,
) -> Result<ExecOutcome, CompileError> {
    let mut cmd = match cmd_spec {
        RunCommand::Shell(script) => {
            let expanded = expand_shell(script, vars);
            if cfg!(windows) {
                let mut c = Command::new("cmd");
                c.arg("/C").arg(&expanded);
                c
            } else {
                let mut c = Command::new("sh");
                c.arg("-c").arg(&expanded);
                c
            }
        }
        RunCommand::Argv(argv) => {
            let expanded = expand_argv(argv, vars);
            let (prog, rest) =
                expanded.split_first().ok_or_else(|| CompileError::Setup("empty generator command".into()))?;
            let mut c = Command::new(prog);
            c.args(rest);
            c
        }
    };
    cmd.current_dir(cwd).envs(env_pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    let (outcome, _stderr) = spawn_and_wait(cmd, task, reporter, cancel, false)?;
    Ok(outcome)
}

#[allow(clippy::too_many_arguments)]
fn run_tool(
    tc: &Toolchain,
    tool: &ResolvedTool,
    args: &[String],
    vars: &Vars<'_>,
    cwd: &Path,
    env_pairs: &[(String, String)],
    task: &str,
    reporter: &Arc<Reporter>,
    cancel: Option<&AtomicBool>,
) -> Result<ExecOutcome, CompileError> {
    let java = worker::java()?;
    let cp = tc.boot(&tool.boot_name)?;
    let sep = if cfg!(windows) { ";" } else { ":" };
    let abs_cp: Vec<PathBuf> = cp.into_iter().map(|p| std::path::absolute(&p).unwrap_or(p)).collect();
    let cp_str = abs_cp.iter().map(|p| worker::java_path(p)).collect::<Vec<_>>().join(sep);
    let flags = worker::helper_jvm_flags(&java);
    let expanded_jvm: Vec<String> = tool.jvm_options.iter().map(|o| expand_scalar(o, vars)).collect();
    let expanded_args = expand_argv(args, vars);

    let plan = aot::prepare_tool_cache(&tool.boot_name, &java, &flags, &expanded_jvm, &abs_cp, &tool.main_class, false);

    let build_cmd = |aot_args: &[String]| {
        let mut cmd = Command::new(&java.path);
        cmd.args(&flags)
            .args(&expanded_jvm)
            .args(aot_args)
            .arg("-cp")
            .arg(&cp_str)
            .arg(&tool.main_class)
            .args(&expanded_args)
            .current_dir(cwd)
            .envs(env_pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        cmd
    };

    if let Some(ref plan) = plan {
        if let Some(existing) = &plan.existing {
            let aot_args = aot::aot_jvm_args(&existing.path);
            let (outcome, stderr_lines) = spawn_and_wait(build_cmd(&aot_args), task, reporter, cancel, false)?;
            match outcome {
                ExecOutcome::Failed(_) if aot::is_aot_failure(&stderr_lines) => {
                    aot::invalidate_cache(existing);
                    let (retry_outcome, _) = spawn_and_wait(build_cmd(&[]), task, reporter, cancel, false)?;
                    return Ok(retry_outcome);
                }
                other => return Ok(other),
            }
        }
        if let Some(tmp_path) = &plan.train_tmp {
            let aot_args = [format!("-XX:AOTCacheOutput={}", tmp_path.display())];
            let (outcome, _) = spawn_and_wait(build_cmd(&aot_args), task, reporter, cancel, true)?;
            aot::finish_tool_training(plan, matches!(outcome, ExecOutcome::Ok));
            return Ok(outcome);
        }
    }

    let (outcome, _) = spawn_and_wait(build_cmd(&[]), task, reporter, cancel, false)?;
    Ok(outcome)
}

fn spawn_and_wait(
    mut cmd: Command,
    task: &str,
    reporter: &Arc<Reporter>,
    cancel: Option<&AtomicBool>,
    filter_aot_noise: bool,
) -> Result<(ExecOutcome, Vec<String>), CompileError> {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(|e| CompileError::Setup(format!("{task}: failed to start command: {e}")))?;

    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    let captured_stderr = Arc::new(Mutex::new(Vec::new()));
    let captured_stdout = Arc::new(Mutex::new(Vec::new()));

    let read_stream = |stream: Box<dyn Read + Send>, sink: Arc<Mutex<Vec<String>>>, filter_noise: bool| {
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stream);
            let mut buf = Vec::new();
            while reader.read_until(b'\n', &mut buf).is_ok_and(|n| n > 0) {
                let line =
                    String::from_utf8_lossy(buf.strip_suffix(b"\n").unwrap_or(&buf)).trim_end_matches('\r').to_string();
                buf.clear();
                if filter_noise && aot::is_aot_training_noise(&line) {
                    continue;
                }
                crate::lock(&sink).push(line);
            }
        })
    };

    let t_out = read_stream(Box::new(stdout), captured_stdout.clone(), false);
    let t_err = read_stream(Box::new(stderr), captured_stderr.clone(), filter_aot_noise);

    let status = loop {
        if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
            kill_child_tree(&mut child);
            let _ = t_out.join();
            let _ = t_err.join();
            return Ok((ExecOutcome::Cancelled, Vec::new()));
        }
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) => std::thread::sleep(Duration::from_millis(15)),
            Err(e) => {
                kill_child_tree(&mut child);
                let _ = t_out.join();
                let _ = t_err.join();
                return Err(CompileError::Setup(format!("{task}: {e}")));
            }
        }
    };
    let _ = t_out.join();
    let _ = t_err.join();

    let out_lines = crate::lock(&captured_stdout).clone();
    let err_lines = crate::lock(&captured_stderr).clone();
    if status.success() {
        Ok((ExecOutcome::Ok, err_lines))
    } else {
        for line in &out_lines {
            reporter.emit(Event::Log { task: task.to_string(), level: "info".into(), message: line.clone() });
        }
        for line in &err_lines {
            reporter.emit(Event::Log { task: task.to_string(), level: "error".into(), message: line.clone() });
        }
        let msg = match status.code() {
            Some(c) => format!("exited with code {c}"),
            None => "terminated by signal".to_string(),
        };
        Ok((ExecOutcome::Failed(msg), err_lines))
    }
}

fn kill_child_tree(child: &mut Child) {
    #[cfg(unix)]
    // SAFETY: plain syscall targeting the process group created by `process_group(0)`.
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Resolves a module-relative input glob pattern into a workspace-relative glob pattern.
fn to_workspace_glob(module_rel_dir: &str, pat: &str) -> String {
    let pat = pat.trim_start_matches("./").replace('\\', "/");
    if module_rel_dir == "." {
        return pat;
    }
    let parts: Vec<&str> = pat.split('/').collect();
    let first_glob = parts.iter().position(|s| s.contains(['*', '?', '[', ']', '{', '}'])).unwrap_or(parts.len());
    let mut prefix = PathBuf::from(module_rel_dir);
    for seg in &parts[..first_glob] {
        match *seg {
            "" | "." => {}
            ".." => {
                prefix.pop();
            }
            s => prefix.push(s),
        }
    }
    let mut out =
        if prefix.as_os_str().is_empty() { String::new() } else { prefix.to_string_lossy().replace('\\', "/") };
    if first_glob < parts.len() {
        let rest = parts[first_glob..].join("/");
        if out.is_empty() {
            out = rest;
        } else {
            out.push('/');
            out.push_str(&rest);
        }
    }
    out
}

fn is_literal_glob(pat: &str) -> bool {
    !pat.contains(['*', '?', '[', ']', '{', '}'])
}

fn literal_prefix(pat: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for seg in pat.split('/').filter(|s| !s.is_empty()) {
        if seg.contains(['*', '?', '[', ']', '{', '}']) {
            break;
        }
        out.push(seg);
    }
    out
}

/// Finds all workspace files matching `patterns` (relative to `module_rel_dir`), sorted and
/// deduplicated.
pub fn match_inputs(root: &Path, module_rel_dir: &str, patterns: &[String]) -> Result<Vec<PathBuf>, String> {
    if patterns.is_empty() {
        return Ok(Vec::new());
    }
    let mut include = GlobSetBuilder::new();
    let mut exclude = GlobSetBuilder::new();
    let mut walk_roots: BTreeSet<PathBuf> = BTreeSet::new();
    let mut literal_files: BTreeSet<PathBuf> = BTreeSet::new();

    for raw in patterns {
        let (negated, pat) = match raw.strip_prefix('!') {
            Some(p) => (true, p),
            None => (false, raw.as_str()),
        };
        let ws_pat = to_workspace_glob(module_rel_dir, pat);
        if negated {
            let g = GlobBuilder::new(&ws_pat)
                .literal_separator(true)
                .build()
                .map_err(|e| format!("invalid glob `{raw}`: {e}"))?;
            exclude.add(g);
            continue;
        }
        if is_literal_glob(&ws_pat) {
            let p = if ws_pat.is_empty() { root.to_path_buf() } else { root.join(&ws_pat) };
            match fs::metadata(&p) {
                Ok(m) if m.is_file() => {
                    let g = GlobBuilder::new(&ws_pat)
                        .literal_separator(true)
                        .build()
                        .map_err(|e| format!("invalid glob `{raw}`: {e}"))?;
                    include.add(g);
                    literal_files.insert(PathBuf::from(&ws_pat));
                }
                Ok(m) if m.is_dir() => {
                    let dir_glob = if ws_pat.is_empty() { "**".to_string() } else { format!("{ws_pat}/**") };
                    let g = GlobBuilder::new(&dir_glob)
                        .literal_separator(true)
                        .build()
                        .map_err(|e| format!("invalid glob `{raw}`: {e}"))?;
                    include.add(g);
                    walk_roots.insert(PathBuf::from(&ws_pat));
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("{}: {e}", p.display())),
            }
        } else {
            let g = GlobBuilder::new(&ws_pat)
                .literal_separator(true)
                .build()
                .map_err(|e| format!("invalid glob `{raw}`: {e}"))?;
            include.add(g);
            walk_roots.insert(literal_prefix(&ws_pat));
        }
    }

    let include = include.build().map_err(|e| format!("building input globs: {e}"))?;
    let exclude = exclude.build().map_err(|e| format!("building exclude globs: {e}"))?;

    let mut matched: BTreeSet<PathBuf> = BTreeSet::new();
    for rel in literal_files {
        if !exclude.is_match(&rel) {
            matched.insert(root.join(rel));
        }
    }

    let roots_filtered: Vec<PathBuf> = walk_roots
        .iter()
        .filter(|r| {
            !walk_roots.iter().any(|other| other != *r && (other.as_os_str().is_empty() || r.starts_with(other)))
        })
        .cloned()
        .collect();

    for wr in roots_filtered {
        let abs_wr = if wr.as_os_str().is_empty() { root.to_path_buf() } else { root.join(&wr) };
        match fs::metadata(&abs_wr) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{}: {e}", abs_wr.display())),
        }
        let walker = ignore::WalkBuilder::new(&abs_wr)
            .hidden(true)
            .git_ignore(false)
            .git_exclude(false)
            .git_global(false)
            .ignore(false)
            .parents(false)
            .follow_links(false)
            .filter_entry(|e| !matches!(e.file_name().to_str(), Some(".git" | "target" | "node_modules" | ".scpm")))
            .build();
        for entry in walker {
            let entry = entry.map_err(|e| format!("{}: {e}", abs_wr.display()))?;
            if entry.file_type().is_some_and(|ft| ft.is_file()) {
                let rel = entry.path().strip_prefix(root).unwrap_or(entry.path());
                let rel_slash = PathBuf::from(rel.to_string_lossy().replace('\\', "/"));
                if include.is_match(&rel_slash) && !exclude.is_match(&rel_slash) {
                    matched.insert(entry.path().to_path_buf());
                }
            }
        }
    }
    Ok(matched.into_iter().collect())
}

fn portable_path(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(rel) if rel.as_os_str().is_empty() => "${WS}".to_string(),
        Ok(rel) => format!("${{WS}}/{}", rel.to_string_lossy().replace('\\', "/")),
        Err(_) => path.to_string_lossy().replace('\\', "/"),
    }
}

fn hash_file_entry(h: &mut Sha256, tag: &str, root: &Path, path: &Path) -> Result<(), CompileError> {
    let meta = fs::metadata(path).map_err(|e| CompileError::Setup(format!("{}: {e}", path.display())))?;
    let digest = fetch::sha256_file(path).map_err(|e| CompileError::Setup(format!("{}: {e}", path.display())))?;
    h.update(format!("{tag} {} {} {digest}\n", portable_path(root, path), meta.len()));
    Ok(())
}

fn walk_files_sorted(dir: &Path) -> Result<Vec<PathBuf>, CompileError> {
    match fs::metadata(dir) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Ok(Vec::new()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(CompileError::Setup(format!("{}: {e}", dir.display()))),
    }
    let mut files = Vec::new();
    for entry in ignore::WalkBuilder::new(dir).standard_filters(false).hidden(false).build() {
        let entry = entry.map_err(|e| CompileError::Setup(format!("{}: {e}", dir.display())))?;
        if entry.file_type().is_some_and(|ft| ft.is_file()) {
            files.push(entry.into_path());
        }
    }
    files.sort();
    Ok(files)
}

fn compute_fingerprint(
    tc: &Toolchain,
    graph: &Graph,
    variants: &[&Variant],
    gen_cfg: &Generator,
    matched_inputs: &[PathBuf],
) -> Result<String, CompileError> {
    let mut h = Sha256::new();
    let v0 = variants[0];
    h.update("gen-v1\n");
    h.update(format!(
        "module={}\ngen={}\nperVariant={}\noutputKind={:?}\n",
        v0.module, gen_cfg.name, gen_cfg.per_variant, gen_cfg.output_kind
    ));
    h.update(format!("org={:?}\nver={:?}\n", v0.organization, v0.version));
    h.update(format!("variant={}\nplatform={}\nscala={:?}\n", v0.id, v0.platform, v0.scala.as_ref().map(|s| &s.full)));
    // Config fields (exact YAML semantics).
    let cfg_json = serde_json::json!({
        "kind": &gen_cfg.kind,
        "args": &gen_cfg.args,
        "inputs": &gen_cfg.inputs,
        "depfile": &gen_cfg.depfile,
        "env": &gen_cfg.env,
        "cwd": &gen_cfg.cwd,
    });
    h.update(serde_json::to_vec(&cfg_json).expect("gen config serializes"));
    h.update(b"\n");

    // Tool identity + locked JAR sha256s.
    if let GeneratorKind::Tool(tool) = &gen_cfg.kind {
        let java_id = worker::java_identity()?;
        h.update(format!("java={java_id}\nboot={}\n", tool.boot_name));
        let boot_cp = tc.lock.boot.get(&tool.boot_name).ok_or_else(|| {
            CompileError::Setup(format!("the lockfile has no `{}` boot entry; run `scpm install`", tool.boot_name))
        })?;
        for entry in boot_cp.common() {
            if let ClasspathEntry::Artifact(key) = entry {
                let sha = tc.lock.artifacts.get(key).map_or("", |a| a.sha256.as_str());
                h.update(format!("tooljar {key} {sha}\n"));
            }
        }
    }

    // Matched input files.
    for path in matched_inputs {
        hash_file_entry(&mut h, "in", &tc.ws.root, path)?;
    }

    // Upstream locked JARs + workspace schema/resource/generator outputs.
    let cp_kind = match gen_cfg.output_kind {
        GeneratorOutputKind::Sources | GeneratorOutputKind::Resources => ClasspathKind::Compile,
        GeneratorOutputKind::TestSources | GeneratorOutputKind::TestResources => ClasspathKind::TestCompile,
    };
    let mut locked_jars: BTreeMap<String, String> = BTreeMap::new();
    let mut upstream_ids: BTreeSet<String> = BTreeSet::new();
    for v in variants {
        if let Some(vlock) = tc.lock.variants.get(&v.id) {
            for entry in cp_kind.entries(vlock) {
                if let ClasspathEntry::Artifact(k) = entry {
                    let sha = tc.lock.artifacts.get(k).map_or_default(|a| a.sha256.clone());
                    locked_jars.insert(k.clone(), sha);
                }
            }
        }
        upstream_ids.extend(install::upstream_variants(graph, &v.id, cp_kind));
    }
    for (k, sha) in locked_jars {
        h.update(format!("jar {k} {sha}\n"));
    }

    let hash_classes = uses_compile_classpath(gen_cfg);
    let mut schema_files: BTreeSet<PathBuf> = BTreeSet::new();
    for up_id in upstream_ids {
        let Some(up) = tc.ws.variant(&up_id) else { continue };
        for res in &up.resources {
            schema_files.extend(walk_files_sorted(&tc.ws.root.join(res))?);
        }
        let up_mod_dir = tc.ws.module(&up.module).map(|m| m.dir.as_str()).unwrap_or(".");
        for up_gen in &up.generators {
            if matches!(up_gen.output_kind, GeneratorOutputKind::Sources | GeneratorOutputKind::Resources) {
                for p in match_inputs(&tc.ws.root, up_mod_dir, &up_gen.inputs).map_err(CompileError::Setup)? {
                    schema_files.insert(p);
                }
                schema_files.extend(walk_files_sorted(&tc.ws.root.join(&up_gen.output_dir))?);
            }
        }
        if hash_classes {
            schema_files.extend(walk_files_sorted(&classes_dir(&tc.ws.root, &up_id))?);
        }
    }
    for path in schema_files {
        hash_file_entry(&mut h, "up", &tc.ws.root, &path)?;
    }

    Ok(fetch::hex(&h.finalize()))
}

fn hash_output_tree(output_dir: &Path) -> Result<Vec<DepfileEntry>, CompileError> {
    let files = walk_files_sorted(output_dir)?;
    let mut entries = Vec::with_capacity(files.len());
    for abs in files {
        let rel = abs.strip_prefix(output_dir).unwrap_or(&abs);
        let rel_str = crate::diag::slash_path(rel);
        let meta = fs::metadata(&abs).map_err(|e| CompileError::Setup(format!("{}: {e}", abs.display())))?;
        let sha = fetch::sha256_file(&abs).map_err(|e| CompileError::Setup(format!("{}: {e}", abs.display())))?;
        entries.push(DepfileEntry { path: rel_str, len: Some(meta.len()), sha256: Some(sha) });
    }
    Ok(entries)
}

fn is_stamp_fresh(root: &Path, stamp_path: &Path, expected_fp: &str, output_dir: &Path) -> Result<bool, CompileError> {
    let Ok(bytes) = fs::read(stamp_path) else {
        return Ok(false);
    };
    let Ok(stamp) = serde_json::from_slice::<GenStamp>(&bytes) else {
        return Ok(false);
    };
    if stamp.fingerprint != expected_fp {
        return Ok(false);
    }
    for entry in &stamp.depfile_deps {
        let p = if let Some(rel) = entry.path.strip_prefix("${WS}/") {
            root.join(rel)
        } else if entry.path == "${WS}" {
            root.to_path_buf()
        } else {
            PathBuf::from(&entry.path)
        };
        let (cur_len, cur_sha) = match fs::metadata(&p) {
            Ok(m) if m.is_file() => {
                let sha = fetch::sha256_file(&p).map_err(|e| CompileError::Setup(format!("{}: {e}", p.display())))?;
                (Some(m.len()), Some(sha))
            }
            _ => (None, None),
        };
        if (cur_len, cur_sha.as_deref()) != (entry.len, entry.sha256.as_deref()) {
            return Ok(false);
        }
    }
    Ok(hash_output_tree(output_dir)? == stamp.outputs)
}

fn write_stamp(stamps_dir: &Path, stamp_path: &Path, stamp: &GenStamp) -> io::Result<()> {
    fs::create_dir_all(stamps_dir)?;
    let mut tmp = tempfile::Builder::new().prefix(".stamp-").suffix(".tmp").tempfile_in(stamps_dir)?;
    serde_json::to_writer(&mut tmp, stamp)?;
    tmp.flush()?;
    tmp.persist(stamp_path).map_err(|e| e.error)?;
    Ok(())
}

/// Parses a Makefile `.d` depfile or JSON manifest (`["a", ...]` or `{"inputs": ["a", ...]}`)
/// and hashes each referenced dependency file.
fn read_and_hash_depfile(root: &Path, module_dir: &Path, path: &Path) -> Result<Vec<DepfileEntry>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("reading configured depfile {}: {e}", path.display()))?;
    let raw_paths = parse_depfile(&text).map_err(|e| format!("parsing depfile {}: {e}", path.display()))?;
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for raw in raw_paths {
        let p = PathBuf::from(&raw);
        let resolved = if p.is_absolute() {
            p
        } else {
            let in_mod = module_dir.join(&p);
            if in_mod.exists() { in_mod } else { root.join(&p) }
        };
        let norm = portable_path(root, &resolved);
        if !seen.insert(norm.clone()) {
            continue;
        }
        let (len, sha256) = match fs::metadata(&resolved) {
            Ok(m) if m.is_file() => {
                let digest = fetch::sha256_file(&resolved).map_err(|e| format!("{}: {e}", resolved.display()))?;
                (Some(m.len()), Some(digest))
            }
            _ => (None, None),
        };
        out.push(DepfileEntry { path: norm, len, sha256 });
    }
    Ok(out)
}

/// Parses either a JSON depfile (`["a", ...]` / `{"inputs": [...]}`) or a Makefile `.d` depfile.
pub fn parse_depfile(text: &str) -> Result<Vec<String>, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if trimmed.starts_with('[') || trimmed.starts_with('{') {
        let val: serde_json::Value = serde_json::from_str(trimmed).map_err(|e| e.to_string())?;
        let arr = match &val {
            serde_json::Value::Array(a) => a,
            serde_json::Value::Object(obj) => obj
                .get("inputs")
                .and_then(serde_json::Value::as_array)
                .ok_or_else(|| "JSON depfile object must have an `inputs` string array".to_string())?,
            _ => return Err("JSON depfile must be an array or `{ \"inputs\": [...] }`".into()),
        };
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let s = item.as_str().ok_or_else(|| "JSON depfile entries must be strings".to_string())?;
            if !s.is_empty() {
                out.push(s.to_string());
            }
        }
        return Ok(out);
    }

    // Makefile `.d` format: join backslash-newline continuations, split at rule `:`, unescape deps.
    let mut logical = String::with_capacity(text.len());
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(prefix) = line.strip_suffix('\\') {
            logical.push_str(prefix);
            logical.push(' ');
        } else {
            logical.push_str(line);
            logical.push('\n');
        }
    }

    let mut deps = Vec::new();
    for rule in logical.lines() {
        let rule = rule.trim();
        if rule.is_empty() || rule.starts_with('#') {
            continue;
        }
        let Some(rhs) = split_make_rule_rhs(rule) else { continue };
        deps.extend(split_make_tokens(rhs));
    }
    Ok(deps)
}

fn split_make_rule_rhs(rule: &str) -> Option<&str> {
    let bytes = rule.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b':' {
            // Skip Windows drive prefix like `C:\...` or `C:/...`.
            let is_drive = i == 1 && bytes[0].is_ascii_alphabetic() && matches!(bytes.get(2), Some(b'\\' | b'/'));
            if !is_drive {
                return Some(&rule[i + 1..]);
            }
        }
        i += 1;
    }
    None
}

fn split_make_tokens(rhs: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut chars = rhs.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.peek().copied() {
                Some(' ' | '\t' | '#' | ':' | '\\') => {
                    cur.push(chars.next().expect("peeked"));
                }
                _ => cur.push('\\'),
            },
            '$' if chars.peek() == Some(&'$') => {
                chars.next();
                cur.push('$');
            }
            c if c.is_ascii_whitespace() => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

/// Syncs `staging` into `target`: preserves mtimes of unchanged files, atomically replaces changed
/// files, and removes files/directories that no longer exist in `staging`.
pub fn sync_dir(staging: &Path, target: &Path) -> io::Result<()> {
    fs::create_dir_all(target)?;
    let mut staged_rel_files: BTreeSet<PathBuf> = BTreeSet::new();
    let mut staged_rel_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut queue = VecDeque::from([PathBuf::new()]);

    while let Some(rel_dir) = queue.pop_front() {
        let src_dir = if rel_dir.as_os_str().is_empty() { staging.to_path_buf() } else { staging.join(&rel_dir) };
        let dst_dir = if rel_dir.as_os_str().is_empty() { target.to_path_buf() } else { target.join(&rel_dir) };
        if !rel_dir.as_os_str().is_empty() && fs::symlink_metadata(&dst_dir).is_ok_and(|m| !m.is_dir()) {
            fs::remove_file(&dst_dir)?;
        }
        fs::create_dir_all(&dst_dir)?;
        for entry in fs::read_dir(&src_dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let rel_path = if rel_dir.as_os_str().is_empty() { PathBuf::from(&name) } else { rel_dir.join(&name) };
            let src_path = entry.path();
            let dst_path = dst_dir.join(&name);
            let ft = entry.file_type()?;
            if ft.is_dir() {
                staged_rel_dirs.insert(rel_path.clone());
                queue.push_back(rel_path);
            } else if ft.is_file() {
                staged_rel_files.insert(rel_path);
                if files_identical(&src_path, &dst_path)? {
                    continue;
                }
                if fs::symlink_metadata(&dst_path).is_ok_and(|m| m.is_dir()) {
                    fs::remove_dir_all(&dst_path)?;
                }
                fs::rename(&src_path, &dst_path).or_else(|_| {
                    let mut tmp = tempfile::Builder::new().prefix(".sync-").suffix(".tmp").tempfile_in(&dst_dir)?;
                    let mut src_f = File::open(&src_path)?;
                    io::copy(&mut src_f, &mut tmp)?;
                    tmp.flush()?;
                    tmp.persist(&dst_path).map_err(|e| e.error)?;
                    Ok::<(), io::Error>(())
                })?;
            }
        }
    }

    // Remove stale files and directories in `target` that weren't in `staging`.
    prune_stale_tree(target, Path::new(""), &staged_rel_files, &staged_rel_dirs)?;
    Ok(())
}

fn files_identical(a: &Path, b: &Path) -> io::Result<bool> {
    let Ok(ma) = fs::metadata(a) else { return Ok(false) };
    let Ok(mb) = fs::metadata(b) else { return Ok(false) };
    if !ma.is_file() || !mb.is_file() || ma.len() != mb.len() {
        return Ok(false);
    }
    let mut fa = File::open(a)?;
    let mut fb = File::open(b)?;
    let mut ba = [0u8; 8192];
    let mut bb = [0u8; 8192];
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

fn prune_stale_tree(
    root: &Path,
    rel_dir: &Path,
    keep_files: &BTreeSet<PathBuf>,
    keep_dirs: &BTreeSet<PathBuf>,
) -> io::Result<()> {
    let cur_dir = if rel_dir.as_os_str().is_empty() { root.to_path_buf() } else { root.join(rel_dir) };
    for entry in fs::read_dir(&cur_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let rel = if rel_dir.as_os_str().is_empty() { PathBuf::from(&name) } else { rel_dir.join(&name) };
        let p = entry.path();
        let ft = entry.file_type()?;
        if ft.is_dir() {
            if !keep_dirs.contains(&rel) {
                fs::remove_dir_all(&p)?;
            } else {
                prune_stale_tree(root, &rel, keep_files, keep_dirs)?;
            }
        } else if !keep_files.contains(&rel) {
            fs::remove_file(&p)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_makefile_and_json_depfiles() {
        let make = "out/A.scala out/B.scala: src/a.proto \\\n  src/my\\ dir/b.proto src/c.proto\n";
        assert_eq!(parse_depfile(make).unwrap(), vec!["src/a.proto", "src/my dir/b.proto", "src/c.proto"]);

        let win = "C:\\out\\A.scala: C:\\src\\a.proto D:/shared/b.proto\n";
        assert_eq!(parse_depfile(win).unwrap(), vec!["C:\\src\\a.proto", "D:/shared/b.proto"]);

        assert_eq!(parse_depfile(r#"["x.proto", "y.proto"]"#).unwrap(), vec!["x.proto", "y.proto"]);
        assert_eq!(parse_depfile(r#"{"inputs": ["a.smithy", "b.smithy"]}"#).unwrap(), vec!["a.smithy", "b.smithy"]);
        assert!(parse_depfile(r#"{"other": []}"#).is_err());
    }

    #[test]
    fn match_inputs_handles_globs_negations_and_parent_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("shared/sub")).unwrap();
        fs::create_dir_all(root.join("modules/app/proto/internal")).unwrap();
        fs::write(root.join("shared/common.proto"), "syntax = \"proto3\";").unwrap();
        fs::write(root.join("shared/sub/extra.proto"), "syntax = \"proto3\";").unwrap();
        fs::write(root.join("modules/app/proto/svc.proto"), "syntax = \"proto3\";").unwrap();
        fs::write(root.join("modules/app/proto/internal/secret.proto"), "syntax = \"proto3\";").unwrap();
        fs::write(root.join("modules/app/proto/README.md"), "ignored").unwrap();

        let matched = match_inputs(
            root,
            "modules/app",
            &["proto/**/*.proto".into(), "!proto/internal/**".into(), "../../shared/**/*.proto".into()],
        )
        .unwrap();
        let rels: Vec<String> =
            matched.iter().map(|p| p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/")).collect();
        assert_eq!(rels, vec!["modules/app/proto/svc.proto", "shared/common.proto", "shared/sub/extra.proto",]);
    }

    #[test]
    fn sync_dir_preserves_unchanged_mtime_and_prunes_stale_files() {
        let tmp = tempfile::tempdir().unwrap();
        let staging = tmp.path().join("staging");
        let target = tmp.path().join("target");
        fs::create_dir_all(staging.join("pkg")).unwrap();
        fs::write(staging.join("pkg/Keep.scala"), "object Keep").unwrap();
        fs::write(staging.join("pkg/Old.scala"), "object Old").unwrap();
        sync_dir(&staging, &target).unwrap();

        let keep_mtime = fs::metadata(target.join("pkg/Keep.scala")).unwrap().modified().unwrap();
        // Wait briefly? Even without sleeping, `files_identical` skips the rename/write completely.
        fs::create_dir_all(staging.join("pkg")).unwrap();
        fs::write(staging.join("pkg/Keep.scala"), "object Keep").unwrap();
        fs::write(staging.join("pkg/New.scala"), "object New").unwrap();
        let _ = fs::remove_file(staging.join("pkg/Old.scala"));
        sync_dir(&staging, &target).unwrap();

        assert_eq!(fs::metadata(target.join("pkg/Keep.scala")).unwrap().modified().unwrap(), keep_mtime);
        assert!(!target.join("pkg/Old.scala").exists());
        assert_eq!(fs::read_to_string(target.join("pkg/New.scala")).unwrap(), "object New");
    }

    #[test]
    fn sync_dir_replaces_file_with_directory_and_directory_with_file() {
        let tmp = tempfile::tempdir().unwrap();
        let s1 = tmp.path().join("s1");
        let s2 = tmp.path().join("s2");
        let target = tmp.path().join("target");

        fs::create_dir_all(&s1).unwrap();
        fs::write(s1.join("Node"), "file").unwrap();
        sync_dir(&s1, &target).unwrap();
        assert!(target.join("Node").is_file());

        fs::create_dir_all(s2.join("Node")).unwrap();
        fs::write(s2.join("Node/Leaf.scala"), "object Leaf").unwrap();
        sync_dir(&s2, &target).unwrap();
        assert!(target.join("Node").is_dir());
        assert_eq!(fs::read_to_string(target.join("Node/Leaf.scala")).unwrap(), "object Leaf");

        let s3 = tmp.path().join("s3");
        fs::create_dir_all(&s3).unwrap();
        fs::write(s3.join("Node"), "file").unwrap();
        sync_dir(&s3, &target).unwrap();
        assert!(target.join("Node").is_file());
        assert_eq!(fs::read_to_string(target.join("Node")).unwrap(), "file");
    }
}
