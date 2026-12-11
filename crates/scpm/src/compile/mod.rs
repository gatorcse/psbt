//! `scpm compile`: schedule `#compile` and `#test-compile` tasks in dependency order, skip
//! unchanged ones without a JVM, and compile the rest on the worker (design §3.2, §6).

mod portable;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use portable::{hash_workspace_option_paths, portable_javac_options, portable_path, portable_scalac_options};

use crate::cache;
use crate::fs_util;
use crate::graph::Graph;
use crate::helpers::Helper;
use crate::install::{self, InstallError};
use crate::lockfile::ClasspathKind;
use crate::out_layout::{OutLayout, VariantOut};
use crate::report::{Diagnostic, Event, TaskStatus};
use crate::rpc::compile::{CompileParams, CompileStatus, UpstreamAnalysis};
use crate::worker::{self, WorkerError};

pub use crate::toolchain::{CompilerOptions, Toolchain, classes_dir, compiler_options};
pub use crate::worker_slot::{WorkerHandle, WorkerSlot};

#[derive(Debug, thiserror::Error)]
pub enum CompileError {
    #[error(transparent)]
    Install(#[from] InstallError),
    #[error(transparent)]
    Worker(#[from] WorkerError),
    #[error("{0}")]
    Setup(String),
}

/// Holds `.scpm/out/.lock` for the duration of a build so two scpm commands in one workspace
/// don't compile into the same directories at once.
pub fn workspace_lock(root: &Path) -> Result<File, CompileError> {
    let never = AtomicBool::new(false);
    Ok(workspace_lock_unless(root, &never)?.expect("never cancelled"))
}

/// [`workspace_lock`] that gives up (returning `None`) once `cancelled` is set.
pub fn workspace_lock_unless(root: &Path, cancelled: &AtomicBool) -> Result<Option<File>, CompileError> {
    let dir = OutLayout::root(root);
    fs::create_dir_all(&dir).map_err(|e| CompileError::Setup(format!("{}: {e}", dir.display())))?;
    let path = OutLayout::lock_file(root);
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| CompileError::Setup(format!("{}: {e}", path.display())))?;
    let mut warned = false;
    loop {
        match fs_util::try_lock(&file) {
            Ok(true) => return Ok(Some(file)),
            Ok(false) if cancelled.load(Ordering::SeqCst) => return Ok(None),
            Ok(false) => {
                if !warned {
                    eprintln!("waiting for another scpm command in this workspace to finish…");
                    warned = true;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(CompileError::Setup(format!("{}: {e}", path.display()))),
        }
    }
}

fn is_scala_library(key: &str) -> bool {
    key.starts_with("org.scala-lang:scala-library:") || key.starts_with("org.scala-lang:scala3-library_3:")
}

/// Source files under the variant's source directories, sorted. A source directory that
/// doesn't exist contributes nothing; any other error reading one fails the scan, so an
/// unreadable directory is never mistaken for an empty one.
pub fn source_files(root: &Path, dirs: &[PathBuf]) -> Result<Vec<PathBuf>, CompileError> {
    let mut files = Vec::new();
    for dir in dirs {
        let dir = root.join(dir);
        match fs::metadata(&dir) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(CompileError::Setup(format!("{}: {e}", dir.display()))),
        }
        let walker = ignore::WalkBuilder::new(&dir).standard_filters(false).hidden(true).build();
        for entry in walker {
            let entry = entry.map_err(|e| CompileError::Setup(format!("{}: {e}", dir.display())))?;
            let p = entry.path();
            if p.is_file() && p.extension().is_some_and(|e| e == "scala" || e == "java") {
                files.push(p.to_path_buf());
            }
        }
    }
    files.sort();
    files.dedup();
    Ok(files)
}

/// Removes stale build output (`dir`: a directory tree, else a file). Output that is already
/// gone is fine; any other failure is an error, so a later run can retry the cleanup.
fn remove_stale(path: &Path, dir: bool) -> Result<(), CompileError> {
    let result = if dir { fs::remove_dir_all(path) } else { fs::remove_file(path) };
    match result {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(CompileError::Setup(format!("removing stale output {}: {e}", path.display())))
        }
        _ => Ok(()),
    }
}

/// A schedulable unit: a variant's main or test sources.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Node {
    variant: String,
    test: bool,
}

impl Node {
    fn main(variant: &str) -> Node {
        Node { variant: variant.to_string(), test: false }
    }

    fn task(&self) -> String {
        format!("{}#{}", self.variant, if self.test { "test-compile" } else { "compile" })
    }
}

/// Everything needed to compile one node, in the worker's terms.
struct Plan {
    node: Node,
    out: VariantOut,
    params: CompileParams,
    sources_empty: bool,
    fingerprint: String,
    classes: PathBuf,
    analysis: PathBuf,
    fingerprint_file: PathBuf,
}

/// Identity of the tools that produce the output (JDK, worker build), so switching either
/// recompiles. Found without starting a JVM, so a no-op build stays JVM-free (design §3.2).
/// A pinned worker jar is its sha256, so downloading the same jar again (a fresh CI runner, a
/// cleared cache) changes nothing; a local jar is its path, size and modification time.
fn tool_identity() -> Result<String, CompileError> {
    let java = worker::java_identity()?;
    let jars = worker::helper_jars(Helper::CompileWorker)?;
    let worker = match (&jars.pinned, jars.paths.first()) {
        (Some(pins), _) => format!("sha256 {}", pins.join(" ")),
        (None, Some(jar)) => {
            let meta = fs::metadata(jar).map_err(|e| CompileError::Setup(format!("{}: {e}", jar.display())))?;
            let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
            format!("{} {} {mtime}", jar.display(), meta.len())
        }
        (None, None) => return Err(CompileError::Setup("no jar for the compile worker".into())),
    };
    Ok(format!("java {java}\nworker {worker} {}\n", install::worker_boot()))
}

/// `upstream`: fingerprints of the main nodes this node depends on.
fn plan(tc: &Toolchain, node: &Node, upstream: &[String], tools: &str) -> Result<Plan, CompileError> {
    let ws = tc.ws;
    let v = ws.variant(&node.variant).expect("scheduled nodes are variants");
    let scala = install::compiler_scala(ws, v);
    let (src_dirs, kind) =
        if node.test { (&v.test_sources, ClasspathKind::TestCompile) } else { (&v.sources, ClasspathKind::Compile) };
    let out = VariantOut::new(&ws.root, &v.id);
    let classes = out.classes_for(node.test);
    let sources = source_files(&ws.root, src_dirs)?;
    let mut classpath: Vec<(Option<String>, PathBuf)> = tc.classpath(&v.id, kind)?;
    if node.test {
        classpath.insert(0, (None, out.classes()));
    }

    let CompilerOptions { scalac: scalac_options, javac: javac_options, .. } = compiler_options(tc, v, node.test)?;

    // The fingerprint covers everything that can change the output; equal fingerprints let us
    // skip the worker entirely. Paths inside the workspace are normalized relative to `ws.root`
    // and sources are hashed by content sha256 so a CoW-seeded worktree at a different path with
    // fresh git checkout mtimes gets a fast no-op hit without starting a JVM.
    let mut h = Sha256::new();
    // The variant's own compiler bridge (its boot name carries the Zinc version for Scala 2).
    h.update(format!("v3\n{}\n{scala}\n{}\n{tools}", node.task(), install::bridge_boot(&scala)));
    for f in &sources {
        let len = fs::metadata(f).map_err(|e| CompileError::Setup(format!("{}: {e}", f.display())))?.len();
        let digest = fs_util::sha256_file(f).map_err(|e| CompileError::Setup(format!("{}: {e}", f.display())))?;
        let rel = portable_path(&ws.root, f);
        h.update(format!("src {rel} {len} {digest}\n"));
    }
    for (key, path) in &classpath {
        h.update(format!("cp {}\n", key.clone().unwrap_or_else(|| portable_path(&ws.root, path))));
    }
    for up in upstream {
        h.update(format!("up {up}\n"));
    }
    let hashed_scalac = portable_scalac_options(&ws.root, &scalac_options);
    let hashed_javac = portable_javac_options(&ws.root, &javac_options);
    h.update(format!("scalac {hashed_scalac:?}\njavac {hashed_javac:?}\n"));
    hash_workspace_option_paths(&mut h, &ws.root, &scalac_options, &javac_options)?;
    let fingerprint = fs_util::hex(&h.finalize());

    // The Scala library goes to the worker separately (after hashing, so a library change
    // still changes the fingerprint).
    let library: Vec<PathBuf> = if v.scala.is_some() {
        classpath.iter().filter(|(k, _)| k.as_deref().is_some_and(is_scala_library)).map(|(_, p)| p.clone()).collect()
    } else {
        Vec::new()
    };
    classpath.retain(|(k, _)| !k.as_deref().is_some_and(is_scala_library));
    let analysis = out.analysis_for(node.test);
    let cache = cache::cache_dir();
    // Upstream modules' analyses let Zinc see their API changes (like sbt's inter-project
    // lookup) instead of treating their classes directories as opaque libraries.
    let upstream_analyses: Vec<UpstreamAnalysis> = classpath
        .iter()
        .filter(|(key, _)| key.is_none())
        .filter_map(|(_, dir)| {
            let up_out = VariantOut::from_dir(dir.parent()?);
            let analysis = up_out.analysis_for(VariantOut::is_test_classes_dir(dir));
            Some(UpstreamAnalysis { classes_dir: dir.clone(), analysis_file: analysis })
        })
        .collect();
    let params = CompileParams {
        target: node.task(),
        scala_version: scala.clone(),
        scala_compiler_classpath: tc.boot(&format!("scala-compiler@{scala}"))?,
        scala_library_classpath: library,
        compiler_bridge: tc.boot(&install::bridge_boot(&scala))?.first().cloned().unwrap_or_default(),
        sources: sources.clone(),
        classpath: classpath.into_iter().map(|(_, p)| p).collect(),
        classes_dir: classes.clone(),
        analysis_file: analysis.clone(),
        scalac_options,
        javac_options,
        java_home: None,
        root_paths: BTreeMap::from([("WS".into(), ws.root.clone()), ("CACHE".into(), cache)]),
        upstream_analyses,
    };
    let fingerprint_file = out.fingerprint_for(node.test);
    Ok(Plan {
        node: node.clone(),
        out,
        params,
        sources_empty: sources.is_empty(),
        fingerprint,
        classes,
        analysis,
        fingerprint_file,
    })
}

/// What to build for a set of targets.
#[derive(Debug, Clone, Copy, Default)]
pub struct Scope {
    /// Also compile the targets' test sources.
    pub tests: bool,
    /// Also compile modules that are only on the runtime classpath (for `run` and `test`).
    pub runtime: bool,
}

/// Compiles `targets` (and what they depend on) in dependency order. Returns whether
/// everything compiled.
pub fn compile(
    tc: &Toolchain,
    graph: &Graph,
    targets: &BTreeSet<String>,
    scope: Scope,
    worker: &WorkerHandle,
) -> Result<bool, CompileError> {
    let with_tests = scope.tests;
    // Main nodes depend on their compile-scope upstream; test nodes depend on their own main
    // node, on main nodes of their test-compile upstream, and (when `workspace:test` is used) on
    // test nodes of those upstream modules. Plain `workspace:*` test edges only point from test to
    // main, while `workspace:test` edges are acyclically ordered in `graph.test_order`.
    let deps_of = |node: &Node| -> Vec<Node> {
        let upstream_nodes = |kind| -> Vec<Node> {
            install::upstream_targets(graph, &node.variant, kind)
                .into_iter()
                .map(|u| Node { variant: u.variant, test: u.test })
                .collect()
        };
        if node.test {
            let mut d = vec![Node::main(&node.variant)];
            d.extend(upstream_nodes(ClasspathKind::TestCompile));
            d
        } else {
            upstream_nodes(ClasspathKind::Compile)
        }
    };
    let mut deps: BTreeMap<Node, Vec<Node>> = BTreeMap::new();
    let mut frontier: Vec<Node> = targets.iter().map(|t| Node::main(t)).collect();
    if scope.runtime {
        // Runtime-only workspace dependencies must exist before a JVM is forked, even though
        // nothing compiles against them.
        let kind = if with_tests { ClasspathKind::TestRuntime } else { ClasspathKind::Runtime };
        for t in targets {
            frontier.extend(
                install::upstream_targets(graph, t, kind)
                    .into_iter()
                    .map(|u| Node { variant: u.variant, test: u.test }),
            );
        }
    }
    if with_tests {
        for t in targets {
            let Some(v) = tc.ws.variant(t) else { continue };
            if source_files(&tc.ws.root, &v.test_sources)?.is_empty() {
                // No test sources (any more): drop output left by deleted tests rather than
                // scheduling a test node, which would also build test-only upstream modules.
                // The fingerprint goes first so a partial cleanup is never mistaken for a
                // finished build.
                let out = VariantOut::new(&tc.ws.root, &v.id);
                remove_stale(&out.test_fingerprint(), false)?;
                remove_stale(&out.test_analysis(), false)?;
                remove_stale(&out.test_classes(), true)?;
            } else {
                frontier.push(Node { variant: t.clone(), test: true });
            }
        }
    }
    while let Some(node) = frontier.pop() {
        if deps.contains_key(&node) {
            continue;
        }
        let d = deps_of(&node);
        frontier.extend(d.iter().cloned());
        deps.insert(node, d);
    }
    // Queue in dependency order: main nodes by `graph.order`, then test nodes by `graph.test_order`.
    let main_pos: HashMap<&str, usize> = graph.order.iter().enumerate().map(|(i, id)| (id.as_str(), i)).collect();
    let test_pos: HashMap<&str, usize> = graph.test_order.iter().enumerate().map(|(i, id)| (id.as_str(), i)).collect();
    let mut order: Vec<Node> = deps.keys().cloned().collect();
    order.sort_by_key(|n| {
        let pos = if n.test { &test_pos } else { &main_pos };
        (n.test, pos.get(n.variant.as_str()).copied().unwrap_or(usize::MAX))
    });
    let tools = tool_identity()?;

    // Scheduler state: finished fingerprints (None = failed or skipped).
    let done: Mutex<BTreeMap<Node, Option<String>>> = Mutex::new(BTreeMap::new());
    let changed = Condvar::new();
    let parallelism = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).clamp(1, 8);
    let queue: Mutex<Vec<Node>> = Mutex::new(order.into_iter().rev().collect());
    let first_error: Mutex<Option<CompileError>> = Mutex::new(None);

    std::thread::scope(|s| {
        for _ in 0..parallelism {
            s.spawn(|| {
                loop {
                    // Take a queued node whose dependencies have all finished.
                    let node = {
                        let mut q = crate::lock(&queue);
                        loop {
                            if q.is_empty() {
                                return;
                            }
                            let d = crate::lock(&done);
                            if let Some(pos) = q.iter().rposition(|n| deps[n].iter().all(|u| d.contains_key(u))) {
                                break q.remove(pos);
                            }
                            drop(q);
                            drop(changed.wait(d).unwrap_or_else(std::sync::PoisonError::into_inner));
                            q = crate::lock(&queue);
                        }
                    };
                    let upstream: Option<Vec<String>> = {
                        let d = crate::lock(&done);
                        deps[&node].iter().map(|u| d[u].clone()).collect()
                    };
                    // A panic must not leave the other threads waiting forever.
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match &upstream {
                        None => {
                            worker.reporter.emit(Event::TaskEnd {
                                task: node.task(),
                                status: TaskStatus::Skipped,
                                duration_ms: 0,
                                message: None,
                                compiled_sources: None,
                            });
                            Ok(None)
                        }
                        Some(ups) => plan(tc, &node, ups, &tools).and_then(|p| compile_plan(&p, worker)),
                    }));
                    let result = match outcome {
                        Ok(Ok(fp)) => fp,
                        Ok(Err(e)) => {
                            crate::lock(&first_error).get_or_insert(e);
                            None
                        }
                        Err(_) => {
                            crate::lock(&first_error).get_or_insert(CompileError::Setup(format!(
                                "internal error while building {}",
                                node.task()
                            )));
                            None
                        }
                    };
                    crate::lock(&done).insert(node, result);
                    changed.notify_all();
                }
            });
        }
    });
    if let Some(e) = first_error.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner) {
        return Err(e);
    }
    Ok(done.into_inner().expect("done").values().all(Option::is_some))
}

/// Compiles one node; returns its fingerprint, or `None` if it didn't compile.
fn compile_plan(plan: &Plan, worker: &WorkerHandle) -> Result<Option<String>, CompileError> {
    let task = plan.node.task();
    let end = |status: TaskStatus, duration_ms: u64, message: Option<String>, compiled_sources: Option<u64>| {
        worker.reporter.emit(Event::TaskEnd { task: task.clone(), status, duration_ms, message, compiled_sources });
    };
    if fs::read_to_string(&plan.fingerprint_file).is_ok_and(|old| old == plan.fingerprint) && plan.classes.is_dir() {
        end(TaskStatus::UpToDate, 0, None, Some(0));
        return Ok(Some(plan.fingerprint.clone()));
    }
    let diagnostics_file = plan.out.diagnostics_for(plan.node.test);
    let test_classes_cache = plan.node.test.then(|| plan.out.test_classes_cache());
    if plan.sources_empty {
        // Nothing to compile: make sure no output from deleted sources lingers.
        remove_stale(&plan.fingerprint_file, false)?;
        remove_stale(&plan.analysis, false)?;
        remove_stale(&plan.classes, true)?;
        remove_stale(&diagnostics_file, false)?;
        if let Some(tc_cache) = &test_classes_cache {
            remove_stale(tc_cache, false)?;
        }
        fs::create_dir_all(&plan.classes).map_err(|e| CompileError::Setup(e.to_string()))?;
        let _ = fs::write(&plan.fingerprint_file, &plan.fingerprint);
        end(TaskStatus::Ok, 0, Some("no sources".into()), Some(0));
        return Ok(Some(plan.fingerprint.clone()));
    }
    if let Some(tc_cache) = &test_classes_cache {
        let _ = fs::remove_file(tc_cache);
    }
    worker.reporter.emit(Event::TaskStart { task: task.clone() });
    let started = Instant::now();
    let response = worker.compile(&plan.params);
    let elapsed = started.elapsed().as_millis() as u64;
    let result = match response {
        Ok(r) => r,
        Err(e) => {
            let _ = fs::remove_file(&plan.fingerprint_file);
            end(TaskStatus::Crashed, elapsed, Some(e.to_string()), None);
            return Ok(None);
        }
    };
    let status = match result.status {
        CompileStatus::Ok => TaskStatus::Ok,
        CompileStatus::Failed => TaskStatus::Failed,
        CompileStatus::Cancelled => TaskStatus::Cancelled,
        CompileStatus::Crashed => TaskStatus::Crashed,
    };
    if status == TaskStatus::Ok {
        let _ = fs::write(&plan.fingerprint_file, &plan.fingerprint);
    } else {
        let _ = fs::remove_file(&plan.fingerprint_file);
    }
    // The task's current diagnostics (warnings stay valid while it is up to date); the MCP
    // `diagnostics` tool reads these.
    // Without the ANSI rendering (agents read these), written atomically.
    let diagnostics: Vec<Diagnostic> =
        worker.reporter.diagnostics_for(&task).into_iter().map(|d| Diagnostic { rendered: None, ..d }).collect();
    let _ = crate::fs_util::atomic_write(&diagnostics_file, &serde_json::to_vec(&diagnostics).unwrap_or_default());
    let compiled_sources = (status == TaskStatus::Ok).then_some(result.compiled_sources);
    end(status, elapsed, result.message, compiled_sources);
    Ok((status == TaskStatus::Ok).then(|| plan.fingerprint.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_files_skips_absent_roots_and_reports_unreadable_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("src/a")).unwrap();
        fs::write(root.join("src/a/A.scala"), "object A").unwrap();
        fs::write(root.join("src/a/notes.txt"), "").unwrap();
        fs::create_dir_all(root.join("empty")).unwrap();

        let dirs = [PathBuf::from("src"), PathBuf::from("missing"), PathBuf::from("empty")];
        assert_eq!(source_files(root, &dirs).unwrap(), vec![root.join("src/a/A.scala")]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = root.join("src/a");
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
            // Root (and some sandboxes) can read the directory anyway; only check when it's
            // actually unreadable.
            let unreadable = fs::read_dir(&locked).is_err();
            let result = source_files(root, &dirs);
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
            if unreadable {
                assert!(result.is_err(), "unreadable source directory scanned as {result:?}");
            }
        }
    }

    #[test]
    fn remove_stale_ignores_only_missing_output() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("classes");
        fs::create_dir_all(dir.join("p")).unwrap();
        fs::write(dir.join("p/A.class"), "").unwrap();
        let file = tmp.path().join("fingerprint");
        fs::write(&file, "x").unwrap();

        remove_stale(&dir, true).unwrap();
        remove_stale(&file, false).unwrap();
        assert!(!dir.exists() && !file.exists());
        remove_stale(&dir, true).unwrap();
        remove_stale(&file, false).unwrap();
        // A directory where a file is expected is a real failure, not "already gone".
        fs::create_dir_all(&file).unwrap();
        assert!(remove_stale(&file, false).is_err());
    }
}
