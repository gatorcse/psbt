//! Linking Scala.js and Scala Native variants via the compile worker (Issue #46).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::compile::{CompileError, Toolchain, WorkerHandle};
use crate::config::{JsConfig, JsLinkMode, JsModuleKind, NativeConfig, NativeGc, NativeLto, NativeMode};
use crate::fetch;
use crate::install;
use crate::platform::Platform;
use crate::report::{Event, Mode, Reporter, TaskStatus};
use crate::rpc::compile::{CompileStatus, LinkJsParams, LinkNativeParams};
use crate::testing::runtime_classpath;
use crate::worker;
use crate::workspace::Variant;

/// The result of linking a Scala.js or Scala Native variant.
#[derive(Debug, Clone)]
pub struct LinkedOutput {
    /// Linked `.js` entry file (Scala.js) or native executable binary (Scala Native).
    pub path: PathBuf,
    /// True when the inputs matched the previous link fingerprint and linking was skipped.
    pub noop: bool,
}

/// `.scpm/out/<id>/link` or `.scpm/out/<id>/test-link`.
pub fn link_dir(root: &Path, id: &str, test: bool) -> PathBuf {
    root.join(".scpm").join("out").join(id).join(if test { "test-link" } else { "link" })
}

/// Effective Scala.js module kind for `v`.
pub fn js_module_kind(v: &Variant) -> JsModuleKind {
    v.js.as_ref().and_then(|j| j.module_kind).unwrap_or_default()
}

/// Strips Windows `\\?\` verbatim prefixes for drive paths (`\\?\C:\...` -> `C:\...`) and
/// UNC paths (`\\?\UNC\server\share` -> `\\server\share`).
fn strip_windows_verbatim(path: &str) -> Option<String> {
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

/// Clean absolute path for passing to external tools and JVMs (no Windows `\\?\` verbatim prefix).
fn clean_path(path: &Path) -> PathBuf {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    if cfg!(windows)
        && let Some(plain) = abs.to_str().and_then(strip_windows_verbatim)
    {
        return PathBuf::from(plain);
    }
    abs
}

fn launch_key(payload: &serde_json::Value) -> String {
    let digest = Sha256::digest(payload.to_string().as_bytes());
    fetch::hex(&digest)[..16].to_string()
}

/// Fingerprint-scoped output subdirectory `.scpm/out/<id>/(link|test-link)/<launch_key>/<fp_prefix>`
/// so cache hits reuse the exact directory and re-linking after input changes never overwrites a
/// previously published directory that a concurrent launcher may still be executing.
fn fp_output_dir(launch_dir: &Path, fp: &str) -> PathBuf {
    launch_dir.join(&fp[..fp.len().min(16)])
}

/// Isolated launch directory under `.scpm/out/<id>/(link|test-link)/<key>` for a Scala.js launch
/// configuration (each fingerprint gets its own subdirectory via [`fp_output_dir`]).
fn js_launch_dir(
    root: &Path,
    id: &str,
    test: bool,
    main_class: Option<&str>,
    args: &[String],
    module_kind: JsModuleKind,
    optimize: bool,
) -> PathBuf {
    let key = launch_key(&serde_json::json!([test, main_class, args, module_kind.as_str(), optimize]));
    link_dir(root, id, test).join(key)
}

/// Isolated output subdirectory under `.scpm/out/<id>/(link|test-link)/<key>` for a Scala Native
/// launch configuration.
#[allow(clippy::too_many_arguments)]
fn native_launch_dir(
    root: &Path,
    id: &str,
    test: bool,
    main_class: Option<&str>,
    mode: NativeMode,
    gc: NativeGc,
    lto: NativeLto,
    compile_options: &[String],
    linking_options: &[String],
) -> PathBuf {
    let key = launch_key(&serde_json::json!([
        test,
        main_class,
        mode.as_str(),
        gc.as_str(),
        lto.as_str(),
        compile_options,
        linking_options,
    ]));
    link_dir(root, id, test).join(key)
}

/// Finds Node.js (`SCPM_NODE`, else `node` on `PATH`).
pub fn find_node() -> Result<PathBuf, CompileError> {
    if let Some(explicit) = env::var_os("SCPM_NODE").filter(|s| !s.is_empty()) {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Ok(clean_path(&p));
        }
        return Err(CompileError::Setup(format!(
            "SCPM_NODE points to {}, which does not exist\n  help: point SCPM_NODE at a Node.js executable or unset it",
            p.display()
        )));
    }
    let exe = if cfg!(windows) { "node.exe" } else { "node" };
    worker::find_on_path(Path::new(exe)).map(|p| clean_path(&p)).ok_or_else(|| {
        CompileError::Setup(
            "running Scala.js requires Node.js (`node`) on PATH\n  help: install Node.js (e.g. via mise) or set SCPM_NODE"
                .into(),
        )
    })
}

/// Finds `clang` and `clang++` (`CLANG_PATH` / `CLANGPP_PATH`, else on `PATH`).
pub fn find_clang() -> Result<(PathBuf, PathBuf), CompileError> {
    let find = |var: &str, name: &str| -> Result<PathBuf, CompileError> {
        if let Some(explicit) = env::var_os(var).filter(|s| !s.is_empty()) {
            let p = PathBuf::from(explicit);
            if p.is_file() {
                return Ok(clean_path(&p));
            }
            return Err(CompileError::Setup(format!("{var} points to {}, which does not exist", p.display())));
        }
        let exe = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
        worker::find_on_path(Path::new(&exe)).map(|p| clean_path(&p)).ok_or_else(|| {
            CompileError::Setup(format!(
                "linking Scala Native requires `{name}` on PATH\n  help: install LLVM/Clang (on macOS: `xcode-select --install`; on Linux: install `clang`)"
            ))
        })
    };
    Ok((find("CLANG_PATH", "clang")?, find("CLANGPP_PATH", "clang++")?))
}

/// Links a Scala.js or Scala Native variant using `worker`, skipping if inputs are unchanged.
pub fn link_variant(
    tc: &Toolchain,
    v: &Variant,
    main_class: Option<&str>,
    args: &[String],
    test: bool,
    full_override: bool,
    worker: &WorkerHandle,
) -> Result<LinkedOutput, CompileError> {
    match v.platform {
        Platform::Jvm => Err(CompileError::Setup(format!("{} is a JVM variant and does not need linking", v.id))),
        Platform::Js => link_js(tc, v, main_class, args, test, full_override, worker),
        Platform::Native => link_native(tc, v, main_class, test, full_override, worker),
    }
}

/// Ensures `v`'s main output is linked (no JVM start if the fingerprint already matches).
pub fn ensure_linked_main(
    tc: &Toolchain,
    v: &Variant,
    main_class: Option<&str>,
    args: &[String],
) -> Result<PathBuf, CompileError> {
    if let Some(cached) = check_cached_link(tc, v, main_class, args, false, false)? {
        return Ok(cached);
    }
    let reporter = Arc::new(Reporter::new(Mode::Text, &tc.ws.root, "link"));
    let handle = WorkerHandle::new(tc, reporter);
    let res = link_variant(tc, v, main_class, args, false, false, &handle);
    handle.shutdown();
    res.map(|o| o.path)
}

/// Ensures `v`'s test output is linked (no JVM start if the fingerprint already matches).
pub fn ensure_linked_test(tc: &Toolchain, v: &Variant, reporter: &Arc<Reporter>) -> Result<PathBuf, CompileError> {
    if let Some(cached) = check_cached_link(tc, v, None, &[], true, false)? {
        return Ok(cached);
    }
    let handle = WorkerHandle::new(tc, reporter.clone());
    let res = link_variant(tc, v, None, &[], true, false, &handle);
    handle.shutdown();
    res.map(|o| o.path)
}

/// Links `v` while emitting `TaskStart`/`TaskEnd` events on `reporter` (used by `scpm test`,
/// `scpm ci`, and `scpm link`).
#[allow(clippy::too_many_arguments)]
pub fn link_variant_reported(
    tc: &Toolchain,
    v: &Variant,
    main_class: Option<&str>,
    args: &[String],
    test: bool,
    full_override: bool,
    worker: &WorkerHandle,
    reporter: &Arc<Reporter>,
) -> Result<LinkedOutput, CompileError> {
    let task = format!("{}#{}", v.id, if test { "link-test" } else { "link" });
    reporter.emit(Event::TaskStart { task: task.clone() });
    let started = Instant::now();
    match link_variant(tc, v, main_class, args, test, full_override, worker) {
        Ok(out) => {
            let status = if out.noop { TaskStatus::Skipped } else { TaskStatus::Ok };
            reporter.emit(Event::TaskEnd {
                task,
                status,
                duration_ms: started.elapsed().as_millis() as u64,
                compiled_sources: None,
                message: None,
            });
            Ok(out)
        }
        Err(e) => {
            reporter.emit(Event::TaskEnd {
                task,
                status: TaskStatus::Failed,
                duration_ms: started.elapsed().as_millis() as u64,
                compiled_sources: None,
                message: Some(e.to_string()),
            });
            Err(e)
        }
    }
}

fn check_cached_link(
    tc: &Toolchain,
    v: &Variant,
    main_class: Option<&str>,
    args: &[String],
    test: bool,
    full_override: bool,
) -> Result<Option<PathBuf>, CompileError> {
    let (out_dir, fp) = match v.platform {
        Platform::Jvm => return Ok(None),
        Platform::Js => {
            let cp = runtime_classpath(tc, v, test)?;
            let sjs = install::scala_js_version(tc.ws);
            let linker_cp = tc.boot(&install::scalajs_linker_boot(sjs))?;
            let (module_kind, optimize) = effective_js_opts(v.js.as_ref(), test, full_override);
            let launch_dir = js_launch_dir(&tc.ws.root, &v.id, test, main_class, args, module_kind, optimize);
            let fp = js_fingerprint(v, &cp, &linker_cp, main_class, args, test, module_kind, optimize)?;
            let out_dir = fp_output_dir(&launch_dir, &fp);
            (out_dir, fp)
        }
        Platform::Native => {
            let cp = runtime_classpath(tc, v, test)?;
            let sn = install::scala_native_version(tc.ws);
            let tools_cp = tc.boot(&install::scalanative_tools_boot(sn))?;
            let (clang, clang_pp) = find_clang()?;
            let (mode, gc, lto, c_opts, l_opts) = effective_native_opts(v.native.as_ref(), test, full_override);
            let launch_dir = native_launch_dir(&tc.ws.root, &v.id, test, main_class, mode, gc, lto, &c_opts, &l_opts);
            let fp = native_fingerprint(
                v, &cp, &tools_cp, main_class, test, mode, gc, lto, &clang, &clang_pp, &c_opts, &l_opts,
            )?;
            let out_dir = fp_output_dir(&launch_dir, &fp);
            (out_dir, fp)
        }
    };
    Ok(read_cached(&out_dir, &fp))
}

fn effective_js_opts(cfg: Option<&JsConfig>, test: bool, full_override: bool) -> (JsModuleKind, bool) {
    let module_kind = cfg.and_then(|j| j.module_kind).unwrap_or_default();
    let optimize = !test && (full_override || cfg.and_then(|j| j.mode).unwrap_or(JsLinkMode::Fast).is_full());
    (module_kind, optimize)
}

fn effective_native_opts(
    cfg: Option<&NativeConfig>,
    test: bool,
    full_override: bool,
) -> (NativeMode, NativeGc, NativeLto, Vec<String>, Vec<String>) {
    let mode = if test {
        NativeMode::Debug
    } else if full_override {
        NativeMode::ReleaseFull
    } else {
        cfg.and_then(|n| n.mode).unwrap_or_default()
    };
    let gc = cfg.and_then(|n| n.gc).unwrap_or_default();
    let lto = if test { NativeLto::None } else { cfg.and_then(|n| n.lto).unwrap_or_default() };
    let compile_options = cfg.map(|n| n.compile_options.clone()).unwrap_or_default();
    let linking_options = cfg.map(|n| n.linking_options.clone()).unwrap_or_default();
    (mode, gc, lto, compile_options, linking_options)
}

fn link_js(
    tc: &Toolchain,
    v: &Variant,
    main_class: Option<&str>,
    args: &[String],
    test: bool,
    full_override: bool,
    worker: &WorkerHandle,
) -> Result<LinkedOutput, CompileError> {
    let classpath = runtime_classpath(tc, v, test)?;
    let sjs = install::scala_js_version(tc.ws);
    let linker_classpath = tc.boot(&install::scalajs_linker_boot(sjs))?;
    let (module_kind, optimize) = effective_js_opts(v.js.as_ref(), test, full_override);
    let launch_dir = js_launch_dir(&tc.ws.root, &v.id, test, main_class, args, module_kind, optimize);
    let fp = js_fingerprint(v, &classpath, &linker_classpath, main_class, args, test, module_kind, optimize)?;
    let out_dir = fp_output_dir(&launch_dir, &fp);
    if let Some(cached) = read_cached(&out_dir, &fp) {
        return Ok(LinkedOutput { path: cached, noop: true });
    }
    invalidate_cached(&out_dir)?;
    let target = format!("{}#{}", v.id, if test { "link-test" } else { "link" });
    let params = LinkJsParams {
        target,
        linker_classpath,
        classpath,
        output_dir: out_dir.clone(),
        main_class: main_class.map(str::to_string),
        args: args.to_vec(),
        test,
        module_kind: module_kind.as_str().to_string(),
        optimize,
    };
    let res = worker.link_js(&params)?;
    match res.status {
        CompileStatus::Ok => {
            let js_file = res
                .js_file
                .ok_or_else(|| CompileError::Setup(format!("Scala.js linker returned no JS file path for {}", v.id)))?;
            write_cached(&out_dir, &fp, &js_file)?;
            Ok(LinkedOutput { path: js_file, noop: false })
        }
        _ => Err(CompileError::Setup(format!(
            "Scala.js linking failed for {}: {}",
            v.id,
            res.message.unwrap_or_else(|| "linker error".into())
        ))),
    }
}

fn link_native(
    tc: &Toolchain,
    v: &Variant,
    main_class: Option<&str>,
    test: bool,
    full_override: bool,
    worker: &WorkerHandle,
) -> Result<LinkedOutput, CompileError> {
    let (clang, clang_pp) = find_clang()?;
    let classpath = runtime_classpath(tc, v, test)?;
    let sn = install::scala_native_version(tc.ws);
    let tools_classpath = tc.boot(&install::scalanative_tools_boot(sn))?;
    let (mode, gc, lto, compile_options, linking_options) =
        effective_native_opts(v.native.as_ref(), test, full_override);
    let launch_dir =
        native_launch_dir(&tc.ws.root, &v.id, test, main_class, mode, gc, lto, &compile_options, &linking_options);
    let fp = native_fingerprint(
        v,
        &classpath,
        &tools_classpath,
        main_class,
        test,
        mode,
        gc,
        lto,
        &clang,
        &clang_pp,
        &compile_options,
        &linking_options,
    )?;
    let out_dir = fp_output_dir(&launch_dir, &fp);
    if let Some(cached) = read_cached(&out_dir, &fp) {
        return Ok(LinkedOutput { path: cached, noop: true });
    }
    invalidate_cached(&out_dir)?;
    let target = format!("{}#{}", v.id, if test { "link-test" } else { "link" });
    let base_name = if test { format!("{}-test", v.module) } else { v.module.clone() };
    let params = LinkNativeParams {
        target,
        tools_classpath,
        classpath,
        output_dir: out_dir.clone(),
        module_name: v.module.clone(),
        base_name,
        main_class: main_class.map(str::to_string),
        test,
        mode: mode.as_str().to_string(),
        gc: gc.as_str().to_string(),
        lto: lto.as_str().to_string(),
        clang,
        clang_pp,
        compile_options,
        linking_options,
    };
    let res = worker.link_native(&params)?;
    match res.status {
        CompileStatus::Ok => {
            let binary_file = res.binary_file.ok_or_else(|| {
                CompileError::Setup(format!("Scala Native linker returned no binary path for {}", v.id))
            })?;
            write_cached(&out_dir, &fp, &binary_file)?;
            Ok(LinkedOutput { path: binary_file, noop: false })
        }
        _ => Err(CompileError::Setup(format!(
            "Scala Native linking failed for {}: {}",
            v.id,
            res.message.unwrap_or_else(|| "linker error".into())
        ))),
    }
}

#[allow(clippy::too_many_arguments)]
fn js_fingerprint(
    v: &Variant,
    classpath: &[PathBuf],
    linker_classpath: &[PathBuf],
    main_class: Option<&str>,
    args: &[String],
    test: bool,
    module_kind: JsModuleKind,
    optimize: bool,
) -> Result<String, CompileError> {
    let mut h = Sha256::new();
    h.update(format!(
        "link-js-v1\n{}\ntest={test}\nmain={main_class:?}\nargs={args:?}\nkind={}\nopt={optimize}\n",
        v.id,
        module_kind.as_str()
    ));
    hash_paths(&mut h, linker_classpath)?;
    hash_paths(&mut h, classpath)?;
    Ok(fetch::hex(&h.finalize()))
}

#[allow(clippy::too_many_arguments)]
fn native_fingerprint(
    v: &Variant,
    classpath: &[PathBuf],
    tools_classpath: &[PathBuf],
    main_class: Option<&str>,
    test: bool,
    mode: NativeMode,
    gc: NativeGc,
    lto: NativeLto,
    clang: &Path,
    clang_pp: &Path,
    compile_options: &[String],
    linking_options: &[String],
) -> Result<String, CompileError> {
    let mut h = Sha256::new();
    h.update(format!(
        "link-native-v1\n{}\ntest={test}\nmain={main_class:?}\nmode={}\ngc={}\nlto={}\nclang={}\nclangpp={}\ncopts={compile_options:?}\nlopts={linking_options:?}\n",
        v.id,
        mode.as_str(),
        gc.as_str(),
        lto.as_str(),
        clang.display(),
        clang_pp.display(),
    ));
    hash_paths(&mut h, tools_classpath)?;
    hash_paths(&mut h, classpath)?;
    Ok(fetch::hex(&h.finalize()))
}

/// Hashes every file (and files inside directories) by path, length, and modification time.
fn hash_paths(h: &mut Sha256, paths: &[PathBuf]) -> Result<(), CompileError> {
    for p in paths {
        let Ok(meta) = fs::metadata(p) else {
            h.update(format!("missing {}\n", p.display()));
            continue;
        };
        if meta.is_file() {
            let mtime =
                meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
            h.update(format!("file {} {} {mtime}\n", p.display(), meta.len()));
        } else if meta.is_dir() {
            let mut entries = Vec::new();
            for e in ignore::WalkBuilder::new(p).standard_filters(false).hidden(false).build().flatten() {
                if e.path().is_file() {
                    entries.push(e.into_path());
                }
            }
            entries.sort();
            h.update(format!("dir {} ({})\n", p.display(), entries.len()));
            for f in entries {
                if let Ok(m) = fs::metadata(&f) {
                    let mtime =
                        m.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
                    h.update(format!("  {} {} {mtime}\n", f.display(), m.len()));
                }
            }
        }
    }
    Ok(())
}

fn invalidate_cached(out_dir: &Path) -> Result<(), CompileError> {
    let path = out_dir.join(".fingerprint");
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(CompileError::Setup(format!("cannot remove stale link fingerprint {}: {e}", path.display()))),
    }
}

fn read_cached(out_dir: &Path, expected_fp: &str) -> Option<PathBuf> {
    let text = fs::read_to_string(out_dir.join(".fingerprint")).ok()?;
    let (fp, path_str) = text.split_once('\n')?;
    if fp.trim() != expected_fp {
        return None;
    }
    let path = PathBuf::from(path_str.trim());
    path.is_file().then_some(path)
}

fn write_cached(out_dir: &Path, fp: &str, output: &Path) -> Result<(), CompileError> {
    fs::create_dir_all(out_dir).map_err(|e| CompileError::Setup(format!("{}: {e}", out_dir.display())))?;
    let path = out_dir.join(".fingerprint");
    fs::write(&path, format!("{fp}\n{}\n", output.display()))
        .map_err(|e| CompileError::Setup(format!("{}: {e}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_launch_dirs_are_isolated_by_launch_inputs() {
        let root = Path::new("/ws");
        let base = js_launch_dir(root, "app@js-3", false, Some("app.Main"), &[], JsModuleKind::None, false);
        let diff_args =
            js_launch_dir(root, "app@js-3", false, Some("app.Main"), &["a".into()], JsModuleKind::None, false);
        let diff_main = js_launch_dir(root, "app@js-3", false, Some("app.Other"), &[], JsModuleKind::None, false);
        let diff_mode = js_launch_dir(root, "app@js-3", false, Some("app.Main"), &[], JsModuleKind::None, true);
        let diff_kind = js_launch_dir(root, "app@js-3", false, Some("app.Main"), &[], JsModuleKind::Esmodule, false);

        assert_eq!(base.parent(), Some(link_dir(root, "app@js-3", false).as_path()));
        assert_ne!(base, diff_args);
        assert_ne!(base, diff_main);
        assert_ne!(base, diff_mode);
        assert_ne!(base, diff_kind);
    }

    #[test]
    fn native_launch_dirs_are_isolated_by_launch_inputs() {
        let root = Path::new("/ws");
        let base = native_launch_dir(
            root,
            "app@native-3",
            false,
            Some("app.Main"),
            NativeMode::Debug,
            NativeGc::Immix,
            NativeLto::None,
            &[],
            &[],
        );
        let diff_main = native_launch_dir(
            root,
            "app@native-3",
            false,
            Some("app.Other"),
            NativeMode::Debug,
            NativeGc::Immix,
            NativeLto::None,
            &[],
            &[],
        );
        let diff_mode = native_launch_dir(
            root,
            "app@native-3",
            false,
            Some("app.Main"),
            NativeMode::ReleaseFull,
            NativeGc::Immix,
            NativeLto::None,
            &[],
            &[],
        );
        assert_eq!(base.parent(), Some(link_dir(root, "app@native-3", false).as_path()));
        assert_ne!(base, diff_main);
        assert_ne!(base, diff_mode);
    }

    #[test]
    fn invalidate_cached_removes_existing_ignores_missing_and_propagates_errors() {
        let dir = tempfile::tempdir().unwrap();
        // Missing file is ok.
        invalidate_cached(dir.path()).unwrap();

        // Existing fingerprint is removed.
        let out = dir.path().join("main.js");
        fs::write(&out, "// js").unwrap();
        write_cached(dir.path(), "abc123", &out).unwrap();
        assert!(read_cached(dir.path(), "abc123").is_some());
        invalidate_cached(dir.path()).unwrap();
        assert!(read_cached(dir.path(), "abc123").is_none());

        // Directory at `.fingerprint` cannot be removed with `remove_file` -> error propagates.
        fs::create_dir(dir.path().join(".fingerprint")).unwrap();
        assert!(invalidate_cached(dir.path()).is_err());
    }

    #[test]
    fn clean_path_resolves_relative_paths_to_absolute() {
        let rel = Path::new("Cargo.toml");
        let cleaned = clean_path(rel);
        assert!(cleaned.is_absolute(), "expected absolute path, got {}", cleaned.display());
    }

    #[test]
    fn strip_windows_verbatim_handles_drive_and_unc_paths() {
        assert_eq!(strip_windows_verbatim(r"\\?\C:\llvm\bin\clang.exe").as_deref(), Some(r"C:\llvm\bin\clang.exe"));
        assert_eq!(strip_windows_verbatim(r"\\?\d:\tools\node.exe").as_deref(), Some(r"d:\tools\node.exe"));
        assert_eq!(
            strip_windows_verbatim(r"\\?\UNC\server\share\llvm\clang.exe").as_deref(),
            Some(r"\\server\share\llvm\clang.exe")
        );
        assert_eq!(
            strip_windows_verbatim(r"\\?\unc\server\share\node.exe").as_deref(),
            Some(r"\\server\share\node.exe")
        );
        assert_eq!(strip_windows_verbatim(r"\\?\C:"), None);
        assert_eq!(strip_windows_verbatim(r"\\?\UNC\"), None);
        assert_eq!(strip_windows_verbatim(r"\\?\Volume{1234}\foo"), None);
        assert_eq!(strip_windows_verbatim(r"C:\plain\path"), None);
    }

    #[test]
    fn fp_output_dir_isolates_fingerprints_and_preserves_previous_cache() {
        let dir = tempfile::tempdir().unwrap();
        let launch_dir = js_launch_dir(dir.path(), "app@js-3", false, Some("app.Main"), &[], JsModuleKind::None, false);
        let fp1 = "1111111111111111aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let fp2 = "2222222222222222bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        let out_dir_1 = fp_output_dir(&launch_dir, fp1);
        let out_dir_2 = fp_output_dir(&launch_dir, fp2);
        assert_eq!(out_dir_1.parent(), Some(launch_dir.as_path()));
        assert_eq!(out_dir_2.parent(), Some(launch_dir.as_path()));
        assert_eq!(out_dir_1, fp_output_dir(&launch_dir, fp1));
        assert_ne!(out_dir_1, out_dir_2);

        fs::create_dir_all(&out_dir_1).unwrap();
        let js1 = out_dir_1.join("main.js");
        fs::write(&js1, "// v1").unwrap();
        write_cached(&out_dir_1, fp1, &js1).unwrap();

        fs::create_dir_all(&out_dir_2).unwrap();
        let js2 = out_dir_2.join("main.js");
        fs::write(&js2, "// v2").unwrap();
        write_cached(&out_dir_2, fp2, &js2).unwrap();

        assert_eq!(read_cached(&out_dir_1, fp1), Some(js1.clone()));
        assert_eq!(read_cached(&out_dir_2, fp2), Some(js2.clone()));
        assert_eq!(fs::read_to_string(&js1).unwrap(), "// v1");
    }
}
