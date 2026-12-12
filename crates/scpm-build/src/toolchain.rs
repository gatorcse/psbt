//! Locked toolchain artifacts, compiler options, and runtime classpath assembly.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use scpm_fs::cache;
use scpm_jvm::helpers::Helper;
use scpm_jvm::jdk;
use scpm_jvm::worker::{self, WorkerError};
use scpm_model::graph::Graph;
use scpm_model::lockfile::{ClasspathEntry, ClasspathKind, Lockfile};
use scpm_model::out_layout::VariantOut;
use scpm_model::workspace::{Variant, Workspace};
use scpm_resolve::install::{self, InstallError, InstallOptions, InstallSummary};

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

/// Checks the worker JDK matches the host JDK and runs [`install::install`] with the detected host.
pub fn install(ws: &Workspace, graph: &Graph, opts: InstallOptions) -> Result<InstallSummary, InstallError> {
    jdk::check_worker().map_err(InstallError::Systems)?;
    install::install(ws, graph, jdk::host(), opts)
}

/// Checks the worker JDK and runs [`install::install_tracking_lock`] with the detected host.
pub fn install_tracking_lock(
    ws: &Workspace,
    graph: &Graph,
    opts: InstallOptions,
) -> (Result<InstallSummary, InstallError>, Option<Vec<u8>>) {
    if let Err(e) = jdk::check_worker() {
        return (Err(InstallError::Systems(e)), None);
    }
    install::install_tracking_lock(ws, graph, jdk::host(), opts)
}

/// Checks the worker JDK and runs [`install::ensure`] with the detected host and JVM helper boot closures.
pub fn ensure(ws: &Workspace, graph: &Graph, frozen: bool) -> Result<(Lockfile, InstallSummary), InstallError> {
    jdk::check_worker().map_err(InstallError::Systems)?;
    install::ensure(ws, graph, frozen, jdk::host(), &worker::boot_specs())
}

/// Checks the worker JDK and runs [`install::ensure_for`] with the detected host and JVM helper boot closures.
pub fn ensure_for(
    ws: &Workspace,
    graph: &Graph,
    frozen: bool,
    system: Option<&str>,
) -> Result<(Lockfile, InstallSummary), InstallError> {
    jdk::check_worker().map_err(InstallError::Systems)?;
    install::ensure_for(ws, graph, frozen, system, jdk::host(), &worker::boot_specs())
}

/// Checks the worker JDK and runs [`install::ensure_without_restore`] with the detected host and JVM helper boot closures.
pub fn ensure_without_restore(
    ws: &Workspace,
    graph: &Graph,
    frozen: bool,
    system: Option<&str>,
) -> Result<(Lockfile, InstallSummary, Option<String>), InstallError> {
    jdk::check_worker().map_err(InstallError::Systems)?;
    install::ensure_without_restore(ws, graph, frozen, system, jdk::host(), &worker::boot_specs())
}

/// [`install::host_projection`] for the detected host JDK system.
pub fn host_projection(lock: &Lockfile) -> Result<(Lockfile, Option<String>), InstallError> {
    install::host_projection(lock, &jdk::host().system)
}

/// Compatibility wrapper for [`VariantOut::classes`] (`.scpm/out/<id>/classes`).
pub fn classes_dir(root: &Path, id: &str) -> PathBuf {
    VariantOut::new(root, id).classes()
}

/// Compatibility wrapper for [`VariantOut::test_classes`] (`.scpm/out/<id>/test-classes`).
pub fn test_classes_dir(root: &Path, id: &str) -> PathBuf {
    VariantOut::new(root, id).test_classes()
}

pub struct Toolchain<'a> {
    pub ws: &'a Workspace,
    pub lock: &'a Lockfile,
    files: HashMap<String, PathBuf>,
}

impl<'a> Toolchain<'a> {
    pub fn new(ws: &'a Workspace, lock: &'a Lockfile) -> Result<Toolchain<'a>, CompileError> {
        Self::with_cache(ws, lock, &cache::cache_dir())
    }

    pub fn with_cache(ws: &'a Workspace, lock: &'a Lockfile, cache: &Path) -> Result<Toolchain<'a>, CompileError> {
        // The same repositories, mirrors and credentials as the install that just ran (design
        // §5.9); its warnings were printed there, so they aren't repeated here.
        let (repos, _) = install::repositories(ws)?;
        let files =
            install::fetch_items(lock, &repos, cache, &mut Vec::new())?.into_iter().map(|i| (i.key, i.dest)).collect();
        Ok(Toolchain { ws, lock, files })
    }

    pub fn file(&self, key: &str) -> PathBuf {
        self.files[key].clone()
    }

    pub fn boot(&self, name: &str) -> Result<Vec<PathBuf>, CompileError> {
        let keys = self.lock.boot.get(name).ok_or_else(|| {
            CompileError::Setup(format!("the lockfile has no `{name}` boot entry; run `scpm install`"))
        })?;
        Ok(keys
            .common()
            .into_iter()
            .filter_map(|e| match e {
                ClasspathEntry::Artifact(k) => Some(self.file(k)),
                ClasspathEntry::Module { .. } => None,
            })
            .collect())
    }

    /// Classpath files of a variant, with upstream modules as their classes directories.
    pub fn classpath(&self, id: &str, kind: ClasspathKind) -> Result<Vec<(Option<String>, PathBuf)>, CompileError> {
        let vlock = self.lock.variants.get(id).ok_or_else(|| InstallError::Stale(vec![id.to_string()]))?;
        Ok(kind
            .entries(vlock)
            .into_iter()
            .map(|e| match e {
                ClasspathEntry::Module { module, test } => {
                    (None, VariantOut::new(&self.ws.root, module).classes_for(*test))
                }
                ClasspathEntry::Artifact(key) => (Some(key.clone()), self.file(key)),
            })
            .collect())
    }

    /// Classpath for the compile worker process itself.
    pub fn worker_classpath(&self) -> Result<Vec<PathBuf>, CompileError> {
        let mut cp = vec![worker::helper_jar(Helper::CompileWorker)?];
        cp.extend(self.boot(&worker::worker_boot())?);
        Ok(cp)
    }
}

/// The compiler options scpm passes for a variant (shared with the IDE generators).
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
    let vlock = tc.lock.variants.get(&v.id).ok_or_else(|| InstallError::Stale(vec![v.id.clone()]))?;
    // Relative `-Xplugin:` paths resolve against the workspace root (daemon and foreground alike).
    let mut scalac = absolute_plugins(&ws.root, &v.scalac_options);
    let plugins: Vec<PathBuf> = vlock
        .compiler_plugins
        .common()
        .into_iter()
        .filter_map(|e| match e {
            ClasspathEntry::Artifact(k) => Some(tc.file(k)),
            ClasspathEntry::Module { .. } => None,
        })
        .collect();
    for jar in &plugins {
        scalac.push(format!("-Xplugin:{}", jar.display()));
    }
    let mut javac = v.javac_options.clone();
    let release =
        v.release.clone().or_else(|| ws.config.toolchain.jdk.as_deref().and_then(scpm_model::version::jdk_major));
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

/// SemanticDB output for one Scala version: files go to `<out>/META-INF/semanticdb/`, named by
/// their path relative to the workspace root (the layout Metals reads; the target root is set
/// explicitly because the compiler runs in the daemon's directory).
fn semanticdb_options(tc: &Toolchain, scala: &str, root: &Path, out: &Path) -> Result<Vec<String>, CompileError> {
    let (root, out) = (root.display().to_string(), out.display().to_string());
    if scpm_model::coord::scala_binary_version(scala) == "3" {
        return Ok(vec!["-Xsemanticdb".into(), "-sourceroot".into(), root, "-semanticdb-target".into(), out]);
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
/// resolve them against its own working directory, which is the daemon's (or wherever scpm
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
) {
    required.push(cp.len());
    match entry {
        ClasspathEntry::Module { module, test } => {
            let out = VariantOut::new(&tc.ws.root, module);
            cp.push(out.classes_for(*test));
            if !out.resources_manifest_for(*test).is_file()
                && let Some(up) = tc.ws.variant(module)
            {
                let res = if *test { &up.test_resources } else { &up.resources };
                cp.extend(existing_resource_dirs(&tc.ws.root, res));
            }
        }
        ClasspathEntry::Artifact(key) => cp.push(tc.file(key)),
    }
}

/// Checks that every required classpath entry index in `cp` exists on disk.
pub(crate) fn verify_required_paths(cp: &[PathBuf], required: &[usize]) -> Result<(), CompileError> {
    if let Some(missing) = required.iter().map(|&i| &cp[i]).find(|p| !p.exists()) {
        return Err(CompileError::Setup(format!(
            "{} is missing; run `scpm install` / `scpm compile`",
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
            cp.extend(existing_resource_dirs(&ws.root, &v.test_resources));
        }
    }
    required.push(cp.len());
    cp.push(out.classes());
    if !out.resources_manifest().is_file() {
        cp.extend(existing_resource_dirs(&ws.root, &v.resources));
    }
    let vlock = tc.lock.variants.get(&v.id).ok_or_else(|| InstallError::Stale(vec![v.id.clone()]))?;
    for entry in kind.entries(vlock) {
        push_classpath_entry(tc, entry, &mut cp, &mut required);
    }
    Ok((cp, required))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_plugin_paths_resolve_against_the_workspace() {
        let root = Path::new("/ws");
        let opts = ["-Xplugin:tools/a.jar,/abs/b.jar".to_string(), "-deprecation".to_string()];
        assert_eq!(absolute_plugins(root, &opts), ["-Xplugin:/ws/tools/a.jar,/abs/b.jar", "-deprecation"]);
        // One plugin whose classpath has two entries.
        let sep = scpm_jvm::jdk::CLASSPATH_SEP;
        let opts = [format!("-Xplugin:tools/p.jar{sep}tools/support.jar,c.jar")];
        assert_eq!(
            absolute_plugins(root, &opts),
            [format!("-Xplugin:/ws/tools/p.jar{sep}/ws/tools/support.jar,/ws/c.jar")]
        );
    }
}
