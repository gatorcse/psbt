//! Command expansion, locked JVM launches and cancellation.
use crate::report::{Event, Reporter};
use crate::toolchain::{CompileError, Toolchain};
use scpm_jvm::{aot, jdk, worker};
use scpm_model::config::RunCommand;
use scpm_model::graph::Graph;
use scpm_model::lockfile::ClasspathKind;
use scpm_model::out_layout::VariantOut;
use scpm_model::workspace::{Generator, ResolvedTool, Variant};
use scpm_resolve::install;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(super) struct Vars<'a> {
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
    pub(super) depfile: Option<&'a Path>,
    inputs: &'a [PathBuf],
    compile_classpath: Option<String>,
    upstream_resource_dirs: Option<String>,
}

pub(super) fn build_vars<'a>(
    tc: &'a Toolchain,
    graph: &'a Graph,
    v: &'a Variant,
    generator: &Generator,
    module_dir: &'a Path,
    out_dir: &'a Path,
    inputs: &'a [PathBuf],
) -> Result<Vars<'a>, CompileError> {
    let sep = jdk::CLASSPATH_SEP;
    let cp_kind = if generator.is_test() { ClasspathKind::TestCompile } else { ClasspathKind::Compile };
    let compile_classpath = if generator.uses_compile_classpath() {
        let mut paths: Vec<_> = tc.classpath(&v.id, cp_kind)?.into_iter().map(|(_, p)| p).collect();
        if generator.is_test() {
            paths.insert(0, VariantOut::new(&tc.ws.root, &v.id).classes());
        }
        Some(paths.iter().map(|p| worker::java_path(p)).collect::<Vec<_>>().join(sep))
    } else {
        None
    };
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
    Ok(Vars {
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
        depfile: None,
        inputs,
        compile_classpath,
        upstream_resource_dirs,
    })
}

pub(super) fn expand_scalar(input: &str, vars: &Vars<'_>) -> String {
    expand(input, vars, false)
}

fn expand_shell(input: &str, vars: &Vars<'_>) -> String {
    expand(input, vars, true)
}

// Expand only the original template. A substituted path may itself contain a placeholder.
fn expand(mut input: &str, vars: &Vars<'_>, shell: bool) -> String {
    if !input.contains("${") {
        return input.to_owned();
    }
    let pairs: [(&str, Option<String>); 13] = [
        ("${outDir}", Some(worker::java_path(vars.out_dir))),
        ("${moduleDir}", Some(worker::java_path(vars.module_dir))),
        ("${workspaceRoot}", Some(worker::java_path(vars.workspace_root))),
        ("${name}", Some(vars.name.to_string())),
        ("${organization}", vars.organization.map(str::to_string)),
        ("${version}", vars.version.map(str::to_string)),
        ("${variant}", Some(vars.variant.to_string())),
        ("${platform}", Some(vars.platform.to_string())),
        ("${scalaVersion}", vars.scala_version.map(str::to_string)),
        ("${scalaBinaryVersion}", vars.scala_binary.map(str::to_string)),
        ("${depfile}", vars.depfile.map(worker::java_path)),
        ("${compileClasspath}", vars.compile_classpath.clone()),
        ("${upstreamResourceDirs}", vars.upstream_resource_dirs.clone()),
    ];
    let mut result = String::with_capacity(input.len());
    let mut quote = None;
    let mut escaped = false;
    while let Some(ch) = input.chars().next() {
        if !escaped
            && ch == '$'
            && let Some(end) = input.find('}')
        {
            let token = &input[..=end];
            let render = |s: &str| match (shell, quote) {
                (false, _) => s.to_owned(),
                (true, None) => shell_quote(s),
                (true, Some(_)) if cfg!(windows) => s.replace('"', "\\\""),
                // Leave the enclosing quotes, insert one shell word, then resume them.
                (true, Some(q)) => format!("{q}{}{q}", shell_quote(s)),
            };
            if token == "${inputs}" {
                // Close and reopen the caller's quotes between distinct arguments.
                let sep = match quote {
                    Some('"') => "\" \"",
                    Some('\'') => "' '",
                    _ => " ",
                };
                let paths = vars.inputs.iter().map(|p| render(&worker::java_path(p))).collect::<Vec<_>>();
                result.push_str(&paths.join(sep));
                input = &input[end + 1..];
                continue;
            }
            if let Some((_, Some(value))) = pairs.iter().find(|(name, _)| *name == token) {
                result.push_str(&render(value));
                input = &input[end + 1..];
                continue;
            }
        }
        if shell {
            if escaped {
                escaped = false;
            } else if !cfg!(windows) && ch == '\\' && quote != Some('\'') {
                escaped = true;
            } else if ch == '"' || (!cfg!(windows) && ch == '\'') {
                if quote == Some(ch) {
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(ch);
                }
            }
        }
        result.push(ch);
        input = &input[ch.len_utf8()..];
    }
    result
}

fn expand_argv(args: &[String], vars: &Vars<'_>) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    for arg in args {
        if arg == "${inputs}" {
            out.extend(vars.inputs.iter().map(|p| worker::java_path(p)));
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

pub(super) enum ExecOutcome {
    UpToDate,
    Ok,
    Failed(String),
    Cancelled,
}

pub(super) fn run_external(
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
    let (outcome, _stderr) = spawn_and_wait(cmd, task, reporter, cancel, Attempt::Plain)?;
    Ok(outcome)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_tool(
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
    let java = jdk::java()?;
    let cp = tc.boot(&tool.boot_name)?;
    let sep = jdk::CLASSPATH_SEP;
    let abs_cp: Vec<PathBuf> = cp.into_iter().map(|p| std::path::absolute(&p).unwrap_or(p)).collect();
    let cp_str = abs_cp.iter().map(|p| worker::java_path(p)).collect::<Vec<_>>().join(sep);
    let flags = worker::helper_jvm_flags(&java);
    let expanded_jvm: Vec<String> = tool.jvm_options.iter().map(|o| expand_scalar(o, vars)).collect();
    let expanded_args = expand_argv(args, vars);

    // Never key a long-lived archive on the random staging directory or a changing input list.
    let plan = if stable_aot_options(&tool.jvm_options) {
        aot::prepare_tool_cache(&tool.boot_name, &java, &flags, &expanded_jvm, &abs_cp, &tool.main_class, false)
    } else {
        None
    };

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
            let (outcome, stderr_lines) =
                spawn_and_wait(build_cmd(&aot_args), task, reporter, cancel, Attempt::Cached)?;
            match outcome {
                ExecOutcome::Failed(_) if aot::is_aot_failure(&stderr_lines) => {
                    aot::invalidate_cache(existing);
                    let (retry_outcome, _) = spawn_and_wait(build_cmd(&[]), task, reporter, cancel, Attempt::Plain)?;
                    return Ok(retry_outcome);
                }
                other => return Ok(other),
            }
        }
        if let Some(tmp_path) = &plan.train_tmp {
            let aot_args = [format!("-XX:AOTCacheOutput={}", tmp_path.display())];
            let (outcome, _) = spawn_and_wait(build_cmd(&aot_args), task, reporter, cancel, Attempt::Training)?;
            aot::finish_tool_training(plan, matches!(outcome, ExecOutcome::Ok));
            return Ok(outcome);
        }
    }

    let (outcome, _) = spawn_and_wait(build_cmd(&[]), task, reporter, cancel, Attempt::Plain)?;
    Ok(outcome)
}

fn stable_aot_options(options: &[String]) -> bool {
    !options.iter().any(|opt| ["${outDir}", "${depfile}", "${inputs}"].iter().any(|key| opt.contains(key)))
}

#[derive(Clone, Copy, PartialEq)]
enum Attempt {
    Plain,
    Cached,
    Training,
}

fn spawn_and_wait(
    mut cmd: Command,
    task: &str,
    reporter: &Arc<Reporter>,
    cancel: Option<&AtomicBool>,
    attempt: Attempt,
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
                scpm_fs::lock(&sink).push(line);
            }
        })
    };

    let t_out = read_stream(Box::new(stdout), captured_stdout.clone(), false);
    let t_err = read_stream(Box::new(stderr), captured_stderr.clone(), attempt == Attempt::Training);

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

    let out_lines = scpm_fs::lock(&captured_stdout).clone();
    let err_lines = scpm_fs::lock(&captured_stderr).clone();
    if status.success() {
        Ok((ExecOutcome::Ok, err_lines))
    } else {
        // Only the final attempt should produce user-visible failure diagnostics.
        if attempt != Attempt::Cached || !aot::is_aot_failure(&err_lines) {
            for line in &out_lines {
                reporter.emit(Event::Log { task: task.to_string(), level: "info".into(), message: line.clone() });
            }
            for line in &err_lines {
                reporter.emit(Event::Log { task: task.to_string(), level: "error".into(), message: line.clone() });
            }
        }
        let msg = match status.code() {
            Some(c) => format!("exited with code {c}"),
            None => "terminated by signal".to_string(),
        };
        Ok((ExecOutcome::Failed(msg), err_lines))
    }
}

fn kill_child_tree(child: &mut Child) {
    jdk::kill_process_group(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aot_requires_stable_jvm_options() {
        assert!(stable_aot_options(&["-Xmx256m".into(), "-Dmodule=${moduleDir}".into()]));
        for option in ["-Doutput=${outDir}/data", "-Ddep=${depfile}", "-Dlist=${inputs}"] {
            assert!(!stable_aot_options(&[option.into()]));
        }
    }
}
