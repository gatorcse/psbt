//! Project snapshots for long-lived IDE clients. One guarded install supplies
//! the workspace, dependency graph and host projection used for all answers.
pub mod debug;
mod targets;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use scpk_build::toolchain::{self, CompileError, Toolchain, compiler_options};
use scpk_fs::fs_util::sha256_hex;
use scpk_ide::ide;
use scpk_jvm::jdk;
use scpk_model::graph::Graph;
use scpk_model::lockfile::{ClasspathKind, LOCK_FILE, ProjectedLock};
use scpk_model::workspace;
use scpk_resolve::install;

use scpk_model::workspace::{Variant, Workspace};
pub use targets::{Compiler, CompilerSettings, Dependency, Environment, Queries, Target, TestSuites};

pub struct Project {
    pub(crate) ws: Workspace,
    pub(crate) graph: Graph,
    pub(crate) lock: ProjectedLock,
}

#[derive(Debug, thiserror::Error)]
pub enum ProjectError {
    #[error(transparent)]
    Config(#[from] scpk_model::diag::Diagnostics),
    #[error(transparent)]
    Install(#[from] crate::InstallError),
    #[error(transparent)]
    Toolchain(Box<CompileError>),
    #[error("unknown target '{0}'")]
    UnknownTarget(String),
}

impl From<CompileError> for ProjectError {
    fn from(error: CompileError) -> Self {
        Self::Toolchain(Box::new(error))
    }
}

pub struct Import {
    pub project: Project,
    /// Lock revision observed under the install guard, even if another writer has since replaced it.
    pub lock_stamp: Option<(SystemTime, u64)>,
}

/// Import for a live IDE. Avoid overwriting IntelliJ's active BSP import.
pub fn import(start: &Path, warn: &dyn Fn(String)) -> Result<Import, ProjectError> {
    let ws = workspace::load(start)?;
    // On failure only the initial warnings are available. On success report
    // just the warnings belonging to the snapshot returned under the guard.
    let initial_warnings = ws.warnings.clone();
    let graph = Graph::build(&ws).map_err(|e| {
        initial_warnings.iter().for_each(|w| warn(w.clone()));
        ProjectError::Config(e)
    })?;
    let install::InstalledWorkspace { workspace: ws, graph, installed } = toolchain::ensure_current(ws, graph)
        .map_err(|e| {
            initial_warnings.into_iter().for_each(warn);
            crate::InstallError::from(e)
        })?;
    let install::Installed { lock, summary, lock_stamp: lock_seen, .. } = installed;
    ws.warnings.iter().for_each(|w| warn(w.clone()));
    summary.warnings.iter().for_each(|w| warn(w.clone()));
    if !scpk_fs::fs_util::in_ci() {
        ide::refresh_during_bsp_import(&ws, &lock).warnings.into_iter().for_each(warn);
    }
    Ok(Import { project: Project { ws, graph, lock }, lock_stamp: lock_seen })
}

pub struct Description<'a> {
    pub java_home: Option<PathBuf>,
    pub java_version: Option<String>,
    pub targets: Vec<TargetInfo<'a>>,
    /// Directory existence as seen during target discovery, for race-free reload checks.
    pub observed: HashMap<PathBuf, bool>,
}

pub struct TargetInfo<'a> {
    pub variant: &'a str,
    pub test: bool,
    pub name: String,
    pub module_dir: &'a str,
    pub primary: bool,
    pub application: bool,
    pub dependencies: Vec<(String, bool)>,
    pub scala: Option<Scala<'a>>,
    /// Includes settings and lock details that can change without changing the target list.
    pub fingerprint: String,
}

pub struct Scala<'a> {
    pub version: &'a str,
    pub binary: &'a str,
    pub jars: Vec<PathBuf>,
}

impl Project {
    /// Rewrites workspace-internal paths from canonical `ws.root` to `display_root`, leaving
    /// external paths (e.g. Coursier cache jars) unchanged.
    pub fn display_path(&self, display_root: &Path, path: &Path) -> PathBuf {
        if display_root != self.ws.root
            && let Ok(rel) = path.strip_prefix(&self.ws.root)
        {
            return if rel.as_os_str().is_empty() { display_root.to_path_buf() } else { display_root.join(rel) };
        }
        path.to_path_buf()
    }

    pub fn describe(&self) -> Result<Description<'_>, ProjectError> {
        let tc = Toolchain::new(&self.ws, &self.lock)?;
        let java_home = jdk::java_home();
        let java_version = java_home.as_deref().and_then(jdk::java_version_of_home);
        let mut targets = Vec::new();
        let mut observed = HashMap::new();
        for m in &self.ws.modules {
            for v in &m.variants {
                let vlock = self.lock.variant(&v.id).map(|l| serde_json::to_string(&l).unwrap_or_default());
                let variant = serde_json::to_string(v).unwrap_or_default();
                for test in [false, true] {
                    if test && !has_test_target(&self.ws, v, &mut observed) {
                        continue;
                    }
                    let mut dependencies = Vec::new();
                    if test {
                        dependencies.push((v.id.clone(), false));
                    }
                    let kind = if test { ClasspathKind::TestCompile } else { ClasspathKind::Compile };
                    dependencies.extend(
                        install::upstream_targets(&self.graph, &v.id, kind).into_iter().map(|u| (u.variant, u.test)),
                    );
                    let scala = v.scala.as_ref().map(|s| Scala {
                        version: &s.full,
                        binary: &s.binary,
                        jars: tc.boot(&format!("scala-compiler@{}", s.full)).unwrap_or_default(),
                    });
                    // Workspace-level settings (e.g. SemanticDB) affect options separately.
                    let options = compiler_options(&tc, v, test)
                        .map(|o| format!("{:?} {:?}", o.scalac, o.javac))
                        .unwrap_or_default();
                    let fingerprint = sha256_hex(format!("{variant}\n{vlock:?}\n{options}").as_bytes());
                    targets.push(TargetInfo {
                        variant: &v.id,
                        test,
                        name: if test { format!("{}:test", v.id) } else { v.id.clone() },
                        module_dir: &m.dir,
                        primary: m.primary_variant().id == v.id,
                        application: v.main_class.is_some(),
                        dependencies,
                        scala,
                        fingerprint,
                    });
                }
            }
        }
        Ok(Description { java_home, java_version, targets, observed })
    }

    pub fn semanticdb_enabled(&self) -> Option<bool> {
        self.ws.variants().any(|v| v.scala.is_some()).then(|| install::semanticdb_enabled(&self.ws))
    }
}

pub fn has_workspace(start: &Path) -> bool {
    workspace::find_root(start).is_ok()
}

impl Project {
    pub fn root(&self) -> &Path {
        &self.ws.root
    }

    pub fn settings_file(&self) -> &'static str {
        self.ws.settings_file()
    }

    pub fn setting_file(&self, key: &str) -> &str {
        self.ws.setting_file(key)
    }

    pub fn lock_file(&self) -> PathBuf {
        self.root().join(LOCK_FILE)
    }

    pub fn loaded_module_files(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.ws.modules.iter().map(|m| self.root().join(workspace::module_file(m)))
    }

    pub fn module_files(&self) -> Vec<PathBuf> {
        workspace::module_files(&self.ws)
    }

    /// The config and lock files: the workspace file, the module files (discovered plus loaded),
    /// and `scpk-lock.yaml`.
    pub fn manifest_and_lock_paths(&self, module_files: &[PathBuf]) -> Vec<PathBuf> {
        let ws = &self.ws;
        let mut files: Vec<PathBuf> = ws.workspace_file.iter().map(|f| ws.root.join(f)).collect();
        files.extend(ws.config.include.keys().map(|file| ws.root.join(file)));
        files.extend(module_files.iter().cloned());
        files.extend(self.loaded_module_files());
        files.push(ws.root.join(LOCK_FILE));
        files.sort();
        files.dedup();
        files
    }

    pub fn source_dir_paths(&self) -> Vec<PathBuf> {
        let ws = &self.ws;
        // A test target exists only while its test source directories do (`has_test_target`).
        let mut files: Vec<PathBuf> =
            ws.variants().flat_map(|v| v.test_sources.iter().map(|d| ws.root.join(d))).collect();
        // Version- and platform-specific source directories (`src/main/scala-3`, …) are only
        // included while they exist, so watch every candidate: creating one must reload.
        for m in &ws.modules {
            for v in &m.variants {
                for suffix in workspace::source_suffixes(v.platform, v.scala.as_ref()) {
                    for scope in ["main", "test"] {
                        files.push(ws.root.join(&m.dir).join(format!("src/{scope}/scala-{suffix}")));
                    }
                }
            }
        }
        files.sort();
        files.dedup();
        files
    }

    /// Offline fixture for frontend tests. Never resolves or writes a lock.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fixture(start: &Path) -> Self {
        use scpk_model::{
            graph::Graph,
            lockfile::{Lockfile, VariantLock},
            workspace,
        };
        let ws = workspace::load(start).unwrap();
        let graph = Graph::build(&ws).unwrap();
        let mut lock = Lockfile::default();
        for v in ws.variants() {
            lock.variants.insert(v.id.clone(), VariantLock::default());
        }
        let lock = lock.project("linux-x86_64").unwrap();
        Self { ws, graph, lock }
    }
}

fn has_test_target(ws: &Workspace, v: &Variant, observed: &mut HashMap<PathBuf, bool>) -> bool {
    let mut any = v.has_test_source_generator();
    for d in &v.test_sources {
        let dir = ws.root.join(d);
        let exists = dir.is_dir();
        observed.insert(dir, exists);
        any |= exists;
    }
    any
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::OutputTarget;

    #[test]
    fn snapshot_targets_follow_test_directories_and_match_the_compile_layout() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("scpk.yaml"), "name: demo\nscala: none\n").unwrap();
        let project = Project::fixture(dir.path());
        let tests = project.root().join("src/test/java");
        let first = project.describe().unwrap();
        assert_eq!(first.targets.len(), 1);
        assert_eq!(first.observed.get(&tests), Some(&false));
        std::fs::create_dir_all(&tests).unwrap();
        let second = project.describe().unwrap();
        assert_eq!(first.observed.get(&tests), Some(&false));
        assert_eq!(second.observed.get(&tests), Some(&true));
        let [main, test] = second.targets.as_slice() else { panic!("expected main and test targets") };
        assert!(!main.test && test.test);
        assert_eq!(test.dependencies, [(main.variant.into(), false)]);
        let queries = project.queries().unwrap();
        let target = OutputTarget { variant: main.variant, test: false };
        assert!(queries.options(target, Compiler::Scala).unwrap().is_none());
        let classes = queries.options(target, Compiler::Java).unwrap().unwrap().class_directory;
        let opts = queries.options(OutputTarget { test: true, ..target }, Compiler::Java).unwrap().unwrap();
        assert_eq!(opts.classpath.first(), Some(&classes));
        assert_ne!(opts.class_directory, classes);
        assert!(!project.lock_file().exists());
    }
}
