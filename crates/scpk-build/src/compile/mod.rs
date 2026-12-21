//! `scpk compile`: schedule `#compile` and `#test-compile` tasks in dependency order, skip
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

use crate::generators::{self, GenKey};
use crate::output::compiled_files;
use crate::report::{Diagnostic, Event, TaskStatus};
use scpk_fs::cache;
use scpk_fs::fs_util;
use scpk_jvm::helpers::Helper;
use scpk_jvm::rpc::compile::{CompileParams, CompileStatus, UpstreamAnalysis};
use scpk_jvm::worker;
use scpk_model::graph::Graph;
use scpk_model::lockfile::ClasspathKind;
use scpk_model::out_layout::{OutLayout, VariantOut};
use scpk_resolve::install;

use crate::toolchain::{CompileError, CompilerOptions, Toolchain, compiler_options};
use crate::worker_slot::WorkerHandle;

/// Holds `.scpk/out/.lock` for the duration of a build so two scpk commands in one workspace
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
                    scpk_fs::notify_lock_wait("waiting for another scpk command in this workspace to finish…");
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
pub(crate) fn source_files(root: &Path, dirs: &[PathBuf]) -> Result<Vec<PathBuf>, CompileError> {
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

/// Unlike an explicit target clean, a compile leaves test reports to the test runner.
fn clear_compiled_outputs(out: &VariantOut, test: bool) -> Result<(), CompileError> {
    for file in compiled_files(out, test) {
        remove_stale(&file, false)?;
    }
    remove_stale(&out.classes_for(test), true)
}

fn check_schedule(deps: &BTreeMap<Node, Vec<Node>>) -> Result<(), CompileError> {
    fn visit<'a>(
        n: &'a Node,
        deps: &'a BTreeMap<Node, Vec<Node>>,
        visiting: &mut BTreeSet<&'a Node>,
        done: &mut BTreeSet<&'a Node>,
    ) -> Result<(), CompileError> {
        if done.contains(n) {
            return Ok(());
        }
        if !visiting.insert(n) {
            return Err(CompileError::Setup(format!(
                "generator dependency cycle at {}; use `perVariant: true` for shared generators",
                n.task()
            )));
        }
        for up in &deps[n] {
            visit(up, deps, visiting, done)?;
        }
        visiting.remove(n);
        done.insert(n);
        Ok(())
    }
    let mut visiting = BTreeSet::new();
    let mut done = BTreeSet::new();
    for n in deps.keys() {
        visit(n, deps, &mut visiting, &mut done)?;
    }
    Ok(())
}

/// A schedulable unit: a generator execution, or a variant's main or test compile.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Node {
    Gen(GenKey),
    Compile { variant: String, test: bool },
}

impl Node {
    fn main(variant: &str) -> Node {
        Node::Compile { variant: variant.to_string(), test: false }
    }

    fn is_test(&self) -> bool {
        matches!(self, Node::Compile { test: true, .. })
    }

    fn task(&self) -> String {
        match self {
            Node::Gen(k) => k.task(),
            Node::Compile { variant, test } => {
                format!("{variant}#{}", if *test { "test-compile" } else { "compile" })
            }
        }
    }
}

/// Everything needed to compile one node, in the worker's terms.
struct Plan {
    node: Node,
    out: VariantOut,
    params: CompileParams,
    sources_empty: bool,
    fingerprint: String,
    ws_root: PathBuf,
    resource_dirs: Vec<PathBuf>,
    classes: PathBuf,
    resources_manifest: PathBuf,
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
    Ok(format!("java {java}\nworker {worker} {}\n", worker::worker_boot()))
}

/// `upstream`: fingerprints of the main nodes this node depends on.
fn plan(tc: &Toolchain, node: &Node, upstream: &[String], tools: &str) -> Result<Plan, CompileError> {
    let ws = tc.ws;
    let Node::Compile { variant, .. } = node else { unreachable!("generator passed to compile plan") };
    let v = ws.variant(variant).expect("scheduled nodes are variants");
    let scala = install::compiler_scala(ws, v);
    let (src_dirs, kind) = if node.is_test() {
        (v.all_test_sources(), ClasspathKind::TestCompile)
    } else {
        (v.all_sources(), ClasspathKind::Compile)
    };
    let out = VariantOut::new(&ws.root, &v.id);
    let classes = out.classes_for(node.is_test());
    let sources = source_files(&ws.root, &src_dirs)?;
    let mut classpath: Vec<(Option<String>, PathBuf)> = tc.classpath(&v.id, kind)?;
    if node.is_test() {
        classpath.insert(0, (None, out.classes()));
    }

    let CompilerOptions { scalac: scalac_options, javac: javac_options, .. } = compiler_options(tc, v, node.is_test())?;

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
        analysis_file: out.analysis_for(node.is_test()),
        scalac_options,
        javac_options,
        java_home: None,
        root_paths: BTreeMap::from([
            ("WS".into(), fs_util::without_verbatim_prefix(ws.root.clone())),
            ("CACHE".into(), cache),
        ]),
        upstream_analyses,
    };
    let fingerprint_file = out.fingerprint_for(node.is_test());
    let resource_dirs = if node.is_test() { v.all_test_resources() } else { v.all_resources() };
    let resources_manifest = out.resources_manifest_for(node.is_test());
    Ok(Plan {
        node: node.clone(),
        out,
        params,
        sources_empty: sources.is_empty(),
        fingerprint,
        ws_root: ws.root.clone(),
        resource_dirs,
        classes,
        resources_manifest,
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
    let variant_gens = |id: &str, test: bool| -> Vec<Node> {
        let Some(v) = tc.ws.variant(id) else { return Vec::new() };
        v.generators.iter().filter(|g| g.is_test() == test).map(|g| Node::Gen(GenKey::for_variant(v, g))).collect()
    };
    let deps_of = |node: &Node| -> Result<Vec<Node>, CompileError> {
        let mut deps = Vec::new();
        match node {
            Node::Compile { variant, test } => {
                if *test {
                    deps.push(Node::main(variant));
                }
                let kind = if *test { ClasspathKind::TestCompile } else { ClasspathKind::Compile };
                deps.extend(
                    install::upstream_targets(graph, variant, kind)
                        .into_iter()
                        .map(|u| Node::Compile { variant: u.variant, test: u.test }),
                );
                deps.extend(variant_gens(variant, *test));
            }
            Node::Gen(key) => {
                let (_, variants, g) = generators::resolve_target(tc.ws, key)?;
                let test = g.is_test();
                let kind = if test { ClasspathKind::TestCompile } else { ClasspathKind::Compile };
                let classes = g.uses_compile_classpath();
                // Wait for every input used in the fingerprint, including shared generators'
                // upstream outputs in other variants. Schema-only producers need no compiler.
                for v in variants {
                    if test && classes {
                        deps.push(Node::main(&v.id));
                    }
                    for u in install::upstream_targets(graph, &v.id, kind) {
                        if classes {
                            deps.push(Node::Compile { variant: u.variant, test: u.test });
                        } else {
                            deps.extend(variant_gens(&u.variant, false));
                        }
                    }
                }
                deps.sort();
                deps.dedup();
            }
        }
        Ok(deps)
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
                    .map(|u| Node::Compile { variant: u.variant, test: u.test }),
            );
        }
    }
    if with_tests {
        for t in targets {
            let Some(v) = tc.ws.variant(t) else { continue };
            frontier.extend(variant_gens(t, true));
            if v.has_test_source_generator() || !source_files(&tc.ws.root, &v.test_sources)?.is_empty() {
                frontier.push(Node::Compile { variant: t.clone(), test: true });
            } else {
                // No test sources (any more): drop output left by deleted tests rather than
                // scheduling a test node, which would also build test-only upstream modules.
                clear_compiled_outputs(&VariantOut::new(&tc.ws.root, &v.id), true)?;
            }
        }
    }
    while let Some(node) = frontier.pop() {
        if deps.contains_key(&node) {
            continue;
        }
        let d = deps_of(&node)?;
        frontier.extend(d.iter().cloned());
        deps.insert(node, d);
    }
    // Sharing a generator across variants can introduce a cycle even when the
    // individual variant graphs are acyclic. Never leave all workers waiting.
    if deps.keys().any(|n| matches!(n, Node::Gen(_))) {
        check_schedule(&deps)?;
    }
    // Queue in dependency order: main nodes by `graph.order`, then test nodes by `graph.test_order`.
    let main_pos: HashMap<&str, usize> = graph.order.iter().enumerate().map(|(i, id)| (id.as_str(), i)).collect();
    let test_pos: HashMap<&str, usize> = graph.test_order.iter().enumerate().map(|(i, id)| (id.as_str(), i)).collect();
    let mut order: Vec<Node> = deps.keys().cloned().collect();
    order.sort_by_key(|n| match n {
        Node::Gen(_) => (0, 0),
        Node::Compile { variant, test } => {
            let pos = if *test { &test_pos } else { &main_pos };
            (if *test { 2 } else { 1 }, pos.get(variant.as_str()).copied().unwrap_or(usize::MAX))
        }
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
                        let mut q = scpk_fs::lock(&queue);
                        loop {
                            if q.is_empty() {
                                return;
                            }
                            let d = scpk_fs::lock(&done);
                            if let Some(pos) = q.iter().rposition(|n| deps[n].iter().all(|u| d.contains_key(u))) {
                                break q.remove(pos);
                            }
                            drop(q);
                            drop(changed.wait(d).unwrap_or_else(std::sync::PoisonError::into_inner));
                            q = scpk_fs::lock(&queue);
                        }
                    };
                    let upstream: Option<Vec<String>> = {
                        let d = scpk_fs::lock(&done);
                        if deps[&node].iter().any(|u| d[u].is_none()) {
                            None
                        } else {
                            Some(
                                deps[&node]
                                    .iter()
                                    .filter(|u| matches!(u, Node::Compile { .. }))
                                    .filter_map(|u| d[u].clone())
                                    .collect(),
                            )
                        }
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
                        Some(ups) => match &node {
                            Node::Gen(key) => {
                                let ok = generators::run_generator(
                                    tc,
                                    graph,
                                    key,
                                    &worker.reporter,
                                    Some(worker.cancellation()),
                                )?;
                                Ok(ok.then(|| "gen".to_string()))
                            }
                            Node::Compile { .. } => plan(tc, &node, ups, &tools).and_then(|p| compile_plan(&p, worker)),
                        },
                    }));
                    let result = match outcome {
                        Ok(Ok(fp)) => fp,
                        Ok(Err(e)) => {
                            scpk_fs::lock(&first_error).get_or_insert(e);
                            None
                        }
                        Err(_) => {
                            scpk_fs::lock(&first_error).get_or_insert(CompileError::Setup(format!(
                                "internal error while building {}",
                                node.task()
                            )));
                            None
                        }
                    };
                    scpk_fs::lock(&done).insert(node, result);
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

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct SyncedResource {
    len: u64,
    mtime_nanos: u128,
}

fn modified_nanos(meta: &fs::Metadata) -> u128 {
    meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos())
}

/// Syncs `resource_dirs` into `classes_dir`, keeping `manifest_path` as the list of synced
/// relative paths and `(len, mtime_nanos)` stamps so incremental updates copy changed files and
/// remove deleted ones without hashing unchanged resources or disturbing `.class`/`.tasty` outputs.
/// Earlier dirs in `resource_dirs` take precedence on path collisions (matching JVM classpath order).
fn sync_resources(
    ws_root: &Path,
    resource_dirs: &[PathBuf],
    classes_dir: &Path,
    manifest_path: &Path,
) -> Result<(), CompileError> {
    let scpk_dir = ws_root.join(OutLayout::SCPK_DIR);
    let mut desired: BTreeMap<String, PathBuf> = BTreeMap::new();
    for dir in resource_dirs {
        let abs_dir = ws_root.join(dir);
        match fs::metadata(&abs_dir) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(CompileError::Setup(format!("{}: {e}", abs_dir.display()))),
        }
        let scpk_dir_ref = scpk_dir.clone();
        let classes_dir_ref = classes_dir.to_path_buf();
        let walker = ignore::WalkBuilder::new(&abs_dir)
            .standard_filters(false)
            .hidden(false)
            .filter_entry(move |e| {
                let p = e.path();
                p != scpk_dir_ref && p != classes_dir_ref && e.file_name() != ".git"
            })
            .build();
        for entry in walker {
            let entry = entry.map_err(|e| CompileError::Setup(format!("{}: {e}", abs_dir.display())))?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Ok(rel) = path.strip_prefix(&abs_dir) else { continue };
            let key = scpk_model::diag::slash_path(rel);
            if !key.is_empty() {
                desired.entry(key).or_insert_with(|| path.to_path_buf());
            }
        }
    }

    let prev: BTreeMap<String, SyncedResource> =
        fs::read(manifest_path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();

    let stale: Vec<&String> = prev.keys().filter(|k| !desired.contains_key(*k)).collect();
    let mut next: BTreeMap<String, SyncedResource> = BTreeMap::new();
    let mut to_copy: Vec<(&String, &PathBuf, PathBuf)> = Vec::new();
    for (rel_key, src) in &desired {
        let src_meta = fs::metadata(src).map_err(|e| CompileError::Setup(format!("{}: {e}", src.display())))?;
        let stamp = SyncedResource { len: src_meta.len(), mtime_nanos: modified_nanos(&src_meta) };
        let dst = classes_dir.join(rel_key);
        // Never overwrite compiled bytecode/TASTy products that were not created by resource sync.
        if (rel_key.ends_with(".class") || rel_key.ends_with(".tasty"))
            && !prev.contains_key(rel_key)
            && fs::symlink_metadata(&dst).is_ok()
        {
            continue;
        }
        // Never delete an existing directory (e.g. a compiled package directory) to place a resource file.
        if let Ok(meta) = fs::symlink_metadata(&dst)
            && meta.is_dir()
        {
            return Err(CompileError::Setup(format!(
                "resource `{rel_key}` ({}) collides with existing output directory `{}`",
                src.display(),
                dst.display()
            )));
        }
        // Also fail cleanly before mutating outputs if an ancestor under `classes_dir` is a non-directory.
        let mut ancestor = dst.parent();
        while let Some(dir) = ancestor {
            if dir == classes_dir {
                break;
            }
            if let Ok(meta) = fs::symlink_metadata(dir)
                && !meta.is_dir()
            {
                return Err(CompileError::Setup(format!(
                    "resource `{rel_key}` ({}) collides with existing output file `{}`",
                    src.display(),
                    dir.display()
                )));
            }
            ancestor = dir.parent();
        }
        let unchanged = prev.get(rel_key).is_some_and(|old| old == &stamp)
            && dst.is_file()
            && fs::metadata(&dst).ok().is_some_and(|d| d.len() == stamp.len);
        if !unchanged {
            to_copy.push((rel_key, src, dst));
        }
        next.insert(rel_key.clone(), stamp);
    }

    let manifest_up_to_date =
        if next.is_empty() { !manifest_path.exists() } else { next == prev && manifest_path.is_file() };
    if stale.is_empty() && to_copy.is_empty() && manifest_up_to_date {
        return Ok(());
    }

    // Invalidate the manifest before mutating `classes_dir` so an interrupted or failed sync
    // never leaves a stale manifest hiding live resource directories on the runtime classpath.
    remove_stale(manifest_path, false)?;

    for old_rel in stale {
        let dst = classes_dir.join(old_rel);
        match fs::remove_file(&dst) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                return Err(CompileError::Setup(format!("removing stale resource {}: {e}", dst.display())));
            }
            _ => {}
        }
        let mut parent = dst.parent();
        while let Some(dir) = parent {
            if dir == classes_dir {
                break;
            }
            if fs::remove_dir(dir).is_err() {
                break;
            }
            parent = dir.parent();
        }
    }

    if !to_copy.is_empty() {
        fs::create_dir_all(classes_dir).map_err(|e| CompileError::Setup(format!("{}: {e}", classes_dir.display())))?;
        for (_, src, dst) in to_copy {
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).map_err(|e| CompileError::Setup(format!("{}: {e}", parent.display())))?;
            }
            if let Ok(meta) = fs::symlink_metadata(&dst) {
                if meta.is_dir() {
                    return Err(CompileError::Setup(format!(
                        "resource `{}` collides with existing output directory `{}`",
                        src.display(),
                        dst.display()
                    )));
                }
                fs::remove_file(&dst)
                    .map_err(|e| CompileError::Setup(format!("replacing resource {}: {e}", dst.display())))?;
            }
            fs::copy(src, &dst).map_err(|e| {
                CompileError::Setup(format!("copying resource {} to {}: {e}", src.display(), dst.display()))
            })?;
        }
    }

    if !next.is_empty() {
        let bytes = serde_json::to_vec(&next).map_err(|e| CompileError::Setup(e.to_string()))?;
        scpk_fs::fs_util::atomic_write(manifest_path, &bytes)
            .map_err(|e| CompileError::Setup(format!("writing {}: {e}", manifest_path.display())))?;
    }
    Ok(())
}

/// Compiles one node; returns its fingerprint, or `None` if it didn't compile.
fn compile_plan(plan: &Plan, worker: &WorkerHandle) -> Result<Option<String>, CompileError> {
    let task = plan.node.task();
    let end = |status: TaskStatus, duration_ms: u64, message: Option<String>, compiled_sources: Option<u64>| {
        worker.reporter.emit(Event::TaskEnd { task: task.clone(), status, duration_ms, message, compiled_sources });
    };
    if fs::read_to_string(&plan.fingerprint_file).is_ok_and(|old| old == plan.fingerprint) && plan.classes.is_dir() {
        sync_resources(&plan.ws_root, &plan.resource_dirs, &plan.classes, &plan.resources_manifest)?;
        end(TaskStatus::UpToDate, 0, None, Some(0));
        return Ok(Some(plan.fingerprint.clone()));
    }
    if plan.sources_empty {
        // Nothing to compile: make sure no output from deleted sources lingers.
        clear_compiled_outputs(&plan.out, plan.node.is_test())?;
        fs::create_dir_all(&plan.classes).map_err(|e| CompileError::Setup(e.to_string()))?;
        sync_resources(&plan.ws_root, &plan.resource_dirs, &plan.classes, &plan.resources_manifest)?;
        let _ = fs::write(&plan.fingerprint_file, &plan.fingerprint);
        end(TaskStatus::Ok, 0, Some("no sources".into()), Some(0));
        return Ok(Some(plan.fingerprint.clone()));
    }
    if plan.node.is_test() {
        let _ = fs::remove_file(plan.out.test_classes_cache());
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
        sync_resources(&plan.ws_root, &plan.resource_dirs, &plan.classes, &plan.resources_manifest)?;
        let _ = fs::write(&plan.fingerprint_file, &plan.fingerprint);
    } else {
        let _ = fs::remove_file(&plan.fingerprint_file);
    }
    // The task's current diagnostics (warnings stay valid while it is up to date); the MCP
    // `diagnostics` tool reads these.
    // Without the ANSI rendering (agents read these), written atomically.
    let diagnostics: Vec<Diagnostic> =
        worker.reporter.diagnostics_for(&task).into_iter().map(|d| Diagnostic { rendered: None, ..d }).collect();
    let diagnostics_file = plan.out.diagnostics_for(plan.node.is_test());
    let _ = scpk_fs::fs_util::atomic_write(&diagnostics_file, &serde_json::to_vec(&diagnostics).unwrap_or_default());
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

    #[test]
    fn sync_resources_merges_updates_and_prunes_without_touching_classes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let r1 = root.join("res1");
        let r2 = root.join("res2");
        fs::create_dir_all(r1.join("sub")).unwrap();
        fs::create_dir_all(&r2).unwrap();
        fs::write(r1.join("shared.txt"), "from-r1").unwrap();
        fs::write(r1.join("sub/only1.txt"), "one").unwrap();
        fs::write(r2.join("shared.txt"), "from-r2").unwrap();
        fs::write(r2.join("only2.txt"), "two").unwrap();

        let classes = root.join(".scpk/out/v/test-classes");
        fs::create_dir_all(classes.join("pkg")).unwrap();
        fs::write(classes.join("pkg/Suite.class"), b"bytecode").unwrap();
        let manifest = root.join(".scpk/out/v/test-resources.manifest");
        let dirs = vec![PathBuf::from("res1"), PathBuf::from("res2"), PathBuf::from("missing")];

        sync_resources(root, &dirs, &classes, &manifest).unwrap();
        assert_eq!(fs::read_to_string(classes.join("shared.txt")).unwrap(), "from-r1");
        assert_eq!(fs::read_to_string(classes.join("sub/only1.txt")).unwrap(), "one");
        assert_eq!(fs::read_to_string(classes.join("only2.txt")).unwrap(), "two");
        assert_eq!(fs::read(classes.join("pkg/Suite.class")).unwrap(), b"bytecode");

        // Update one file and delete another; compiled .class stays intact and empty dirs prune.
        fs::write(r2.join("only2.txt"), "two-updated").unwrap();
        fs::remove_file(r1.join("sub/only1.txt")).unwrap();
        sync_resources(root, &dirs, &classes, &manifest).unwrap();
        assert_eq!(fs::read_to_string(classes.join("only2.txt")).unwrap(), "two-updated");
        assert!(!classes.join("sub/only1.txt").exists());
        assert!(!classes.join("sub").exists());
        assert_eq!(fs::read(classes.join("pkg/Suite.class")).unwrap(), b"bytecode");

        // `resources: ['.']` skips `.scpk` and `.git` and does not overwrite existing `.class` files.
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".git/HEAD"), "ref: refs/heads/main").unwrap();
        fs::create_dir_all(root.join("pkg")).unwrap();
        fs::write(root.join("pkg/Suite.class"), b"clobber").unwrap();
        sync_resources(root, &[PathBuf::from(".")], &classes, &manifest).unwrap();
        assert!(!classes.join(".scpk").exists());
        assert!(!classes.join(".git").exists());
        assert_eq!(fs::read(classes.join("pkg/Suite.class")).unwrap(), b"bytecode");
    }

    #[test]
    fn sync_resources_preserves_existing_package_dirs_and_invalidates_manifest_on_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let res = root.join("res");
        fs::create_dir_all(&res).unwrap();
        fs::write(res.join("ok.txt"), "ok").unwrap();

        let classes = root.join(".scpk/out/v/classes");
        fs::create_dir_all(classes.join("pkg")).unwrap();
        fs::write(classes.join("pkg/Foo.class"), b"bytecode").unwrap();
        let manifest = root.join(".scpk/out/v/resources.manifest");
        let dirs = vec![PathBuf::from("res")];

        sync_resources(root, &dirs, &classes, &manifest).unwrap();
        assert!(manifest.is_file());

        // Adding a resource file `pkg` collides with compiled package dir `classes/pkg`:
        // must fail cleanly without deleting `classes/pkg/Foo.class`.
        fs::write(res.join("pkg"), "collides").unwrap();
        let err = sync_resources(root, &dirs, &classes, &manifest).unwrap_err();
        assert!(err.to_string().contains("collides with existing output directory"), "{err}");
        assert_eq!(fs::read(classes.join("pkg/Foo.class")).unwrap(), b"bytecode");
        assert!(manifest.is_file(), "pre-flight collision leaves prior valid manifest intact");

        // When a mutation actually starts and fails mid-copy (e.g. destination copy fails),
        // the prior manifest must be invalidated before mutating outputs.
        fs::remove_file(res.join("pkg")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if unsafe { libc::geteuid() } != 0 {
                // Make `classes/sub` non-writable so creating `classes/sub/fail.txt` fails after
                // manifest invalidation.
                let sub = classes.join("sub");
                fs::create_dir_all(&sub).unwrap();
                fs::set_permissions(&sub, fs::Permissions::from_mode(0o555)).unwrap();
                fs::create_dir_all(res.join("sub")).unwrap();
                fs::write(res.join("sub/fail.txt"), "data").unwrap();
                let res_err = sync_resources(root, &dirs, &classes, &manifest);
                fs::set_permissions(&sub, fs::Permissions::from_mode(0o755)).unwrap();
                assert!(res_err.is_err());
                assert!(!manifest.exists(), "manifest must be invalidated before mutating classes_dir");
            }
        }
    }
}
