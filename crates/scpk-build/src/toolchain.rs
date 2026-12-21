//! Locked toolchain artifacts, compiler options, and runtime classpath assembly.

use std::path::{Path, PathBuf};

use scpk_fs::cache;
use scpk_jvm::helpers::Helper;
use scpk_jvm::jdk;
use scpk_jvm::worker::{self, WorkerError};
use scpk_model::graph::Graph;
use scpk_model::lockfile::{ClasspathEntry, ClasspathKind, ProjectedLock};
use scpk_model::out_layout::VariantOut;
use scpk_model::workspace::{Variant, Workspace};
use scpk_resolve::install::{self, InstallError, InstallOptions, Installed};

#[derive(Debug, thiserror::Error)]
pub enum CompileError {
    #[error(transparent)]
    Install(#[from] InstallError),
    #[error(transparent)]
    Worker(#[from] WorkerError),
    #[error("{0}")]
    Setup(String),
}

/// Default [`InstallOptions`] pre-populated with the JVM helper boot closures.
pub fn install_options() -> InstallOptions {
    InstallOptions::with_boot_specs(worker::boot_specs())
}

/// Checks the worker JDK matches the host JDK and installs an unfiltered workspace.
pub fn install_current(
    ws: Workspace,
    graph: Graph,
    opts: InstallOptions,
) -> Result<install::InstalledWorkspace, InstallError> {
    jdk::check_worker().map_err(InstallError::Systems)?;
    install::install_current(ws, graph, jdk::host(), opts)
}

/// Load an entire build model before any target selection, respecting CI's frozen policy.
pub fn ensure_current(ws: Workspace, graph: Graph) -> Result<install::InstalledWorkspace, InstallError> {
    let mut opts = install_options();
    opts.frozen = scpk_fs::fs_util::in_ci();
    install_current(ws, graph, opts)
}

/// Checks the worker JDK and runs [`install::install_tracking_lock`] with the detected host.
pub fn install_tracking_lock(
    ws: &Workspace,
    graph: &Graph,
    opts: InstallOptions,
    held: Option<&install::InstallGuard>,
) -> (Result<Installed, InstallError>, Option<scpk_model::lockfile::LockfileChange>) {
    if let Err(e) = jdk::check_worker() {
        return (Err(InstallError::Systems(e)), None);
    }
    install::install_tracking_lock(ws, graph, jdk::host(), opts, held)
}

/// Check the worker JDK and restore the host projection with JVM helper boot closures.
pub fn ensure(ws: &Workspace, graph: &Graph, frozen: bool) -> Result<Installed, InstallError> {
    ensure_with_cancel(ws, graph, frozen, None)
}

/// Like [`ensure`], but a queued server request can stop waiting for the install lock.
pub fn ensure_with_cancel(
    ws: &Workspace,
    graph: &Graph,
    frozen: bool,
    cancelled: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Installed, InstallError> {
    jdk::check_worker().map_err(InstallError::Systems)?;
    let mut opts = install_options();
    opts.frozen = frozen || scpk_fs::fs_util::in_ci();
    install::install_with_cancel(ws, graph, jdk::host(), opts, cancelled)
}

/// Checks the worker JDK and runs [`install::ensure_for`] with the detected host and JVM helper boot closures.
pub fn ensure_for(
    ws: &Workspace,
    graph: &Graph,
    frozen: bool,
    system: Option<&str>,
) -> Result<Installed, InstallError> {
    jdk::check_worker().map_err(InstallError::Systems)?;
    install::ensure_for(ws, graph, frozen, system, jdk::host(), &worker::boot_specs())
}

/// Checks the worker JDK and runs [`install::ensure_without_restore`] with the detected host and JVM helper boot closures.
pub fn ensure_without_restore(
    ws: &Workspace,
    graph: &Graph,
    frozen: bool,
    system: Option<&str>,
) -> Result<Installed, InstallError> {
    jdk::check_worker().map_err(InstallError::Systems)?;
    install::ensure_without_restore(ws, graph, frozen, system, jdk::host(), &worker::boot_specs())
}

pub struct Toolchain<'a> {
    pub ws: &'a Workspace,
    pub lock: &'a ProjectedLock,
    files: install::ArtifactPaths<'a>,
}

impl<'a> Toolchain<'a> {
    pub fn new(ws: &'a Workspace, lock: &'a ProjectedLock) -> Result<Toolchain<'a>, CompileError> {
        Self::with_cache(ws, lock, &cache::cache_dir())
    }

    pub fn with_cache(ws: &'a Workspace, lock: &'a ProjectedLock, cache: &Path) -> Result<Toolchain<'a>, CompileError> {
        let files = install::ArtifactPaths::new(ws, lock, cache)?;
        Ok(Toolchain { ws, lock, files })
    }

    pub fn file(&self, key: &str) -> Result<PathBuf, InstallError> {
        self.files.file(key)
    }

    pub fn boot(&self, name: &str) -> Result<Vec<PathBuf>, CompileError> {
        let keys = self.lock.boot(name).ok_or_else(|| {
            CompileError::Setup(format!("the lockfile has no `{name}` boot entry; run `scpk install`"))
        })?;
        Ok(keys
            .common()
            .into_iter()
            .filter_map(|e| match e {
                ClasspathEntry::Artifact(k) => Some(self.file(k)),
                ClasspathEntry::Module { .. } => None,
            })
            .collect::<Result<_, _>>()?)
    }

    /// Classpath files of a variant, with upstream modules as their classes directories.
    pub fn classpath(&self, id: &str, kind: ClasspathKind) -> Result<Vec<(Option<String>, PathBuf)>, CompileError> {
        Ok(self.files.classpath(id, kind)?)
    }

    /// Classpath for the compile worker process itself.
    pub fn worker_classpath(&self) -> Result<Vec<PathBuf>, CompileError> {
        let mut cp = vec![worker::helper_jar(Helper::CompileWorker)?];
        cp.extend(self.boot(&worker::worker_boot())?);
        Ok(cp)
    }
}

/// The compiler options scpk passes for a variant (shared with the IDE generators).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompilerOptions {
    /// The variant's `scalacOptions`, its release target and `-Xplugin:<jar>` per plugin.
    pub scalac: Vec<String>,
    pub javac: Vec<String>,
    /// The Java release target: `release`, else the project JDK's major version (design §6.3).
    pub release: Option<String>,
    /// Compiler plugin jars (also in `scalac` as `-Xplugin:`), not counting SemanticDB's.
    pub plugins: Vec<PathBuf>,
    /// The SemanticDB options at the end of `scalac` (`ide.semanticdb`), so IDE generators
    /// whose own compiler shouldn't write SemanticDB can leave them out.
    pub semanticdb: Vec<String>,
}

/// The scalac and javac options a variant's main (or, with `test`, test) sources compile with:
/// its own, the release target, its locked compiler plugins, and SemanticDB output into the
/// classes directory when the workspace sets `ide.semanticdb`.
pub fn compiler_options(tc: &Toolchain, v: &Variant, test: bool) -> Result<CompilerOptions, CompileError> {
    let ws = tc.ws;
    let vlock = tc.lock.variant(&v.id).ok_or_else(|| InstallError::Stale(vec![v.id.clone()]))?;
    // Relative `-Xplugin:` paths resolve against the workspace root (daemon and foreground alike).
    let mut scalac = absolute_plugins(&ws.root, &v.scalac_options);
    if v.scala.as_ref().is_some_and(|s| s.binary == "3") {
        scala3_source_root(&ws.root, &mut scalac);
    }
    let plugins: Vec<PathBuf> = vlock
        .compiler_plugins()
        .into_iter()
        .filter_map(|e| match e {
            ClasspathEntry::Artifact(k) => Some(tc.file(k)),
            ClasspathEntry::Module { .. } => None,
        })
        .collect::<Result<_, _>>()?;
    for jar in &plugins {
        scalac.push(format!("-Xplugin:{}", jar.display()));
    }
    let mut javac = v.javac_options.clone();
    let release =
        v.release.clone().or_else(|| ws.config.toolchain.jdk.as_deref().and_then(scpk_model::version::jdk_major));
    if let Some(release) = &release {
        javac.extend(["--release".to_string(), release.clone()]);
        if let Some(s) = &v.scala {
            if s.binary == "3" {
                scalac.extend(["-java-output-version".to_string(), release.clone()]);
            } else {
                scalac.push(format!("-release:{release}"));
            }
        }
    }
    let semanticdb = match &v.scala {
        Some(s) if install::semanticdb_enabled(ws) => {
            let out = VariantOut::new(&ws.root, &v.id).classes_for(test);
            semanticdb_options(tc, &s.full, &ws.root, &out)?
        }
        _ => Vec::new(),
    };
    scalac.extend(semanticdb.iter().cloned());
    Ok(CompilerOptions { scalac, javac, release, plugins, semanticdb })
}

/// Scala 3 embeds source paths in TASTy and its Zinc API. Its default root is the compiler's
/// working directory, which differs between the daemon and one-shot workers. Keep the two-token
/// form for portable fingerprints, Zinc analysis and BSP path rewriting.
fn scala3_source_root(root: &Path, options: &mut Vec<String>) {
    let mut found = false;
    let mut i = 0;
    while i < options.len() {
        if let Some(path) = options[i].strip_prefix("-sourceroot:") {
            let path = path.to_owned();
            options[i] = "-sourceroot".into();
            options.insert(i + 1, path);
        }
        if options[i] == "-sourceroot" {
            found = true;
            i += 1;
            if let Some(path) = options.get_mut(i) {
                let absolute = scpk_fs::fs_util::without_verbatim_prefix(root.join(path.as_str()));
                *path = absolute.display().to_string();
            }
        }
        i += 1;
    }
    if !found {
        options.extend(["-sourceroot".into(), worker::java_path(root)]);
    }
}

/// SemanticDB output goes to `<out>/META-INF/semanticdb/`. Scala 3 already has a source root.
fn semanticdb_options(tc: &Toolchain, scala: &str, root: &Path, out: &Path) -> Result<Vec<String>, CompileError> {
    let (root, out) = (root.display().to_string(), out.display().to_string());
    if scpk_model::coord::scala_binary_version(scala) == "3" {
        return Ok(vec!["-Xsemanticdb".into(), "-semanticdb-target".into(), out]);
    }
    let boot = install::semanticdb_boot(scala)
        .ok_or_else(|| CompileError::Setup(format!("no SemanticDB plugin is published for Scala {scala}")))?;
    let plugin = tc.boot(&boot)?;
    let jar = plugin.first().ok_or_else(|| CompileError::Setup(format!("no SemanticDB plugin for Scala {scala}")))?;
    Ok(vec![
        format!("-Xplugin:{}", jar.display()),
        "-Yrangepos".into(),
        format!("-P:semanticdb:sourceroot:{root}"),
        format!("-P:semanticdb:targetroot:{out}"),
        "-P:semanticdb:failures:warning".into(),
    ])
}

/// `-Xplugin:` paths relative to the workspace root, made absolute: the compiler would
/// resolve them against its own working directory, which is the daemon's (or wherever scpk
/// was started), not the workspace.
fn absolute_plugins(root: &Path, options: &[String]) -> Vec<String> {
    options
        .iter()
        .map(|o| match o.strip_prefix("-Xplugin:") {
            // Comma-separated plugins, each a classpath (entries joined by the platform's
            // path separator).
            Some(plugins) => {
                let plugins: Vec<String> = plugins
                    .split(',')
                    .map(|cp| {
                        if cp.is_empty() {
                            return String::new();
                        }
                        let entries = std::env::split_paths(cp).map(|e| root.join(e));
                        std::env::join_paths(entries)
                            .map_or_else(|_| cp.to_string(), |j| j.to_string_lossy().into_owned())
                    })
                    .collect();
                format!("-Xplugin:{}", plugins.join(","))
            }
            None => o.clone(),
        })
        .collect()
}

/// Existing resource directories under `root`, in declared order.
pub(crate) fn existing_resource_dirs(root: &Path, dirs: &[PathBuf]) -> Vec<PathBuf> {
    dirs.iter().map(|r| root.join(r)).filter(|p| p.is_dir()).collect()
}

/// Appends one locked [`ClasspathEntry`] (classes dir + existing upstream resources when not yet
/// synced into `classes`, or artifact path) to `cp` and records its required-to-exist path index
/// in `required`.
pub(crate) fn push_classpath_entry(
    tc: &Toolchain,
    entry: &ClasspathEntry,
    cp: &mut Vec<PathBuf>,
    required: &mut Vec<usize>,
) -> Result<(), InstallError> {
    required.push(cp.len());
    match entry {
        ClasspathEntry::Module { module, test } => {
            let out = VariantOut::new(&tc.ws.root, module);
            cp.push(out.classes_for(*test));
            if !out.resources_manifest_for(*test).is_file()
                && let Some(up) = tc.ws.variant(module)
            {
                let res = if *test { up.all_test_resources() } else { up.all_resources() };
                cp.extend(existing_resource_dirs(&tc.ws.root, &res));
            }
        }
        ClasspathEntry::Artifact(key) => cp.push(tc.file(key)?),
    }
    Ok(())
}

/// Checks that every required classpath entry index in `cp` exists on disk.
pub(crate) fn verify_required_paths(cp: &[PathBuf], required: &[usize]) -> Result<(), CompileError> {
    if let Some(missing) = required.iter().map(|&i| &cp[i]).find(|p| !p.exists()) {
        return Err(CompileError::Setup(format!(
            "{} is missing; run `scpk install` / `scpk compile`",
            missing.display()
        )));
    }
    Ok(())
}

/// The runtime classpath of a variant as files: its own outputs and resources, upstream
/// modules' outputs and resources, then locked jars. Missing outputs or jars are errors
/// (missing resource directories are just skipped).
pub fn runtime_classpath(tc: &Toolchain, v: &Variant, test: bool) -> Result<Vec<PathBuf>, CompileError> {
    let (cp, required) = runtime_entries(tc, v, test)?;
    verify_required_paths(&cp, &required)?;
    Ok(cp)
}

/// [`runtime_classpath`] without checking that outputs exist yet (for IDEs, which ask before
/// building).
pub fn runtime_classpath_unchecked(tc: &Toolchain, v: &Variant, test: bool) -> Result<Vec<PathBuf>, CompileError> {
    Ok(runtime_entries(tc, v, test)?.0)
}

/// The runtime classpath, and the indices of the entries that must exist.
fn runtime_entries(tc: &Toolchain, v: &Variant, test: bool) -> Result<(Vec<PathBuf>, Vec<usize>), CompileError> {
    let ws = tc.ws;
    let kind = if test { ClasspathKind::TestRuntime } else { ClasspathKind::Runtime };
    let mut required = Vec::new();
    let mut cp = Vec::new();
    let out = VariantOut::new(&ws.root, &v.id);
    if test {
        required.push(cp.len());
        cp.push(out.test_classes());
        if !out.test_resources_manifest().is_file() {
            cp.extend(existing_resource_dirs(&ws.root, &v.all_test_resources()));
        }
    }
    required.push(cp.len());
    cp.push(out.classes());
    if !out.resources_manifest().is_file() {
        cp.extend(existing_resource_dirs(&ws.root, &v.all_resources()));
    }
    let vlock = tc.lock.variant(&v.id).ok_or_else(|| InstallError::Stale(vec![v.id.clone()]))?;
    for entry in kind.entries(vlock) {
        push_classpath_entry(tc, entry, &mut cp, &mut required)?;
    }
    Ok((cp, required))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scala3_source_root_defaults_to_workspace_and_respects_explicit_paths() {
        let root = std::env::current_dir().unwrap().canonicalize().unwrap();
        let plain = scpk_fs::fs_util::without_verbatim_prefix(root.clone());
        let mut options = vec!["-deprecation".to_string()];
        scala3_source_root(&root, &mut options);
        assert_eq!(options, ["-deprecation", "-sourceroot", plain.to_str().unwrap()]);

        let custom = plain.join("module sources");
        for mut options in [
            vec!["-sourceroot:module sources".into()],
            vec!["-sourceroot".into(), "module sources".into()],
            vec!["-sourceroot".into(), custom.display().to_string()],
        ] {
            options.push("-feature".into());
            scala3_source_root(&root, &mut options);
            assert_eq!(options, ["-sourceroot", custom.to_str().unwrap(), "-feature"]);
        }
    }

    #[test]
    fn relative_plugin_paths_resolve_against_the_workspace() {
        let root = Path::new("/ws");
        let opts = ["-Xplugin:tools/a.jar,/abs/b.jar".to_string(), "-deprecation".to_string()];
        assert_eq!(absolute_plugins(root, &opts), ["-Xplugin:/ws/tools/a.jar,/abs/b.jar", "-deprecation"]);
        // One plugin whose classpath has two entries.
        let sep = scpk_jvm::jdk::CLASSPATH_SEP;
        let opts = [format!("-Xplugin:tools/p.jar{sep}tools/support.jar,c.jar")];
        assert_eq!(
            absolute_plugins(root, &opts),
            [format!("-Xplugin:/ws/tools/p.jar{sep}/ws/tools/support.jar,/ws/c.jar")]
        );
    }
}
