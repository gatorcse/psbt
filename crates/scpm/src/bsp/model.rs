use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::compile::{self, Toolchain};
use crate::graph::Graph;
use crate::ide::{self, file_uri};
use crate::install::{self, ClasspathKind};
use crate::lock;
use crate::lockfile::{LOCK_FILE, Lockfile};
use crate::workspace::{self, Variant, Workspace};

use super::protocol::{dir_uri, internal, java_version, query_escape};
use super::{MSG_ERROR, MSG_INFO, MSG_WARNING, Rpc, Server, Stamp};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct TargetRef {
    pub(super) uri: String,
    pub(super) variant: String,
    pub(super) test: bool,
}

/// The workspace as the server last loaded it, with the build targets derived from it.
pub(super) struct Model {
    pub(super) ws: Workspace,
    pub(super) graph: Graph,
    pub(super) lock: Lockfile,
    /// Config and lock files with their modification time and size when loaded.
    pub(super) stamp: Stamp,
    /// `BuildTarget`s, in workspace order.
    pub(super) targets: Vec<Value>,
    /// Target URI → target; and (variant, test) → URI.
    pub(super) by_uri: HashMap<String, TargetRef>,
    uris: HashMap<(String, bool), String>,
    /// A digest of everything a target's answers depend on, for `buildTarget/didChange`.
    signatures: BTreeMap<String, String>,
}

impl Model {
    pub(super) fn variant(&self, r: &TargetRef) -> &Variant {
        self.ws.variant(&r.variant).expect("targets are variants")
    }

    pub(super) fn uri(&self, variant: &str, test: bool) -> Option<&String> {
        self.uris.get(&(variant.to_string(), test))
    }
}

pub(super) fn stamp(ws: &Workspace) -> Stamp {
    let mut files = config_files(ws);
    files.push(ws.root.join(LOCK_FILE));
    // A test target exists only while its test source directories do (`has_test_target`).
    files.extend(ws.variants().flat_map(|v| v.test_sources.iter().map(|d| ws.root.join(d))));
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
        .into_iter()
        .map(|f| {
            let meta = std::fs::metadata(&f).ok().map(|m| (m.modified().unwrap_or(UNIX_EPOCH), m.len()));
            (f, meta)
        })
        .collect()
}

/// The config files: the workspace file and the module files the `modules` globs match now
/// (so an added or removed module changes the list), plus those of the loaded modules.
fn config_files(ws: &Workspace) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = ws.workspace_file.iter().map(|f| ws.root.join(f)).collect();
    files.extend(workspace::module_files(ws));
    files.extend(ws.modules.iter().map(|m| ws.root.join(workspace::module_file(m))));
    files
}

/// The stamp of a model loaded starting at `started`. Any watched file or directory modified
/// since then (less a second, for coarse file timestamps) may have changed after the load
/// looked at it, and a test source directory whose existence differs from what the load saw
/// (`observed`) certainly did: those entries are marked unknown, so the next request reloads.
/// The lock is exempt: the load itself writes it.
///
/// The lock's entry is the revision the load used: its metadata as stat'ed right after
/// `install::ensure` wrote it (`lock_seen`), so a lock another process replaces later still
/// differs. Module files the `modules` globs match now but the load didn't load (a module moved
/// in during the load keeps its old mtime) are marked unknown too.
fn stamp_after_load(
    ws: &Workspace,
    started: SystemTime,
    observed: &HashMap<PathBuf, bool>,
    lock_seen: Option<(SystemTime, u64)>,
) -> Stamp {
    let lock_file = ws.root.join(LOCK_FILE);
    let loaded: std::collections::HashSet<PathBuf> =
        ws.modules.iter().map(|m| ws.root.join(workspace::module_file(m))).collect();
    let missed: std::collections::HashSet<PathBuf> =
        workspace::module_files(ws).into_iter().filter(|f| !loaded.contains(f)).collect();
    let since = started - std::time::Duration::from_secs(1);
    mark_unseen(stamp(ws), &lock_file, lock_seen, since, observed, &missed)
}

/// Marks entries as unknown when they were modified at or after `since`, when a directory's
/// existence differs from `observed` (as a directory: a file at that path counts as absent,
/// like the load's own check), or when they are in `missed`. The `lock` entry gets `lock_seen`.
pub(super) fn mark_unseen(
    stamp: Stamp,
    lock: &Path,
    lock_seen: Option<(SystemTime, u64)>,
    since: SystemTime,
    observed: &HashMap<PathBuf, bool>,
    missed: &std::collections::HashSet<PathBuf>,
) -> Stamp {
    const UNKNOWN: Option<(SystemTime, u64)> = Some((UNIX_EPOCH, u64::MAX));
    stamp
        .into_iter()
        .map(|(f, meta)| {
            if f == lock {
                return (f, lock_seen);
            }
            let changed = observed.get(&f).is_some_and(|seen| *seen != f.is_dir());
            let modified = meta.is_some_and(|(mtime, _)| mtime >= since);
            if changed || modified || missed.contains(&f) { (f, UNKNOWN) } else { (f, meta) }
        })
        .collect()
}

fn has_test_target(ws: &Workspace, v: &Variant, observed: &mut HashMap<PathBuf, bool>) -> bool {
    let mut any = false;
    for d in &v.test_sources {
        let dir = ws.root.join(d);
        let exists = dir.is_dir();
        observed.insert(dir, exists);
        any |= exists;
    }
    any
}

/// Why a load failed: an invalid config (retried only once a file changes), or a transient
/// failure such as resolving offline (also retried every [`TRANSIENT_RETRY`]).
pub(super) struct LoadError {
    message: String,
    transient: bool,
}

/// The last failed load.
pub(super) struct LoadFailure {
    /// The config/lock stamp of the revision that failed; `None` when there was no model to
    /// stamp, or the files changed during the attempt (then the next request retries).
    stamp: Option<Stamp>,
    error: String,
    at: std::time::Instant,
    transient: bool,
}

/// How often a transient load failure (e.g. resolving while offline) is retried without a file
/// change.
const TRANSIENT_RETRY: std::time::Duration = std::time::Duration::from_secs(30);

/// Loads the workspace, installs (re-locking a stale lock, as every CLI command does) and
/// derives the build targets. Warnings go to `warn`.
fn load_model(start: &Path, warn: &dyn Fn(String)) -> Result<Model, LoadError> {
    let config = |d: crate::diag::Diagnostics| LoadError { message: d.to_string(), transient: false };
    let transient = |e: String| LoadError { message: e, transient: true };
    let started = SystemTime::now();
    let ws = workspace::load(start).map_err(config)?;
    ws.warnings.iter().for_each(|w| warn(w.clone()));
    let graph = Graph::build(&ws).map_err(config)?;
    let (lock, summary) = install::ensure(&ws, &graph, false).map_err(|e| transient(e.to_string()))?;
    // The lock revision this model is built from (`ensure` may just have written it).
    let lock_seen =
        std::fs::metadata(ws.root.join(LOCK_FILE)).ok().map(|m| (m.modified().unwrap_or(UNIX_EPOCH), m.len()));
    summary.warnings.iter().for_each(|w| warn(w.clone()));
    if !install::in_ci() {
        // Not the native IntelliJ files: rewriting them while IntelliJ imports over BSP fights it.
        let what = ide::RefreshOptions { idea: false };
        ide::refresh_with(&ws, &lock, what).warnings.into_iter().for_each(warn);
    }
    let tc = Toolchain::new(&ws, &lock).map_err(|e| transient(e.to_string()))?;
    let java_home = crate::worker::java_home();
    let jvm = json!({
        "javaHome": java_home.as_deref().map(dir_uri),
        "javaVersion": java_home.as_deref().and_then(java_version),
    });
    let (mut targets, mut by_uri, mut uris, mut signatures) =
        (Vec::new(), HashMap::new(), HashMap::new(), BTreeMap::new());
    let mut refs = Vec::new();
    // What the test target decisions saw, so the stamp can't record something else.
    let mut observed: HashMap<PathBuf, bool> = HashMap::new();
    for m in &ws.modules {
        let base = ws.root.join(&m.dir);
        for v in &m.variants {
            for test in [false, true] {
                if test && !has_test_target(&ws, v, &mut observed) {
                    continue;
                }
                let id = if test { format!("{}:test", v.id) } else { v.id.clone() };
                let uri = format!("{}?id={}", dir_uri(&base), query_escape(&id));
                uris.insert((v.id.clone(), test), uri.clone());
                by_uri.insert(uri.clone(), TargetRef { uri: uri.clone(), variant: v.id.clone(), test });
                refs.push((m, v, test, id, uri));
            }
        }
    }
    let target_id = |variant: &str, test: bool| uris.get(&(variant.to_string(), test)).map(|u| json!({"uri": u}));
    for (m, v, test, id, uri) in &refs {
        let mut deps: Vec<Value> = Vec::new();
        if *test {
            deps.extend(target_id(&v.id, false));
        }
        let kind = if *test { ClasspathKind::TestCompile } else { ClasspathKind::Compile };
        deps.extend(install::upstream_variants(&graph, &v.id, kind).iter().filter_map(|u| target_id(u, false)));
        let mut tags = vec![if *test {
            "test"
        } else if v.main_class.is_some() {
            "application"
        } else {
            "library"
        }];
        if m.primary_variant().id != v.id {
            tags.push("no-ide");
        }
        let (languages, data_kind, data) = match &v.scala {
            Some(s) => {
                let jars: Vec<String> = tc
                    .boot(&format!("scala-compiler@{}", s.full))
                    .map(|jars| jars.iter().map(|j| file_uri(j)).collect())
                    .unwrap_or_default();
                let data = json!({
                    "scalaOrganization": "org.scala-lang",
                    "scalaVersion": s.full,
                    "scalaBinaryVersion": s.binary,
                    "platform": 1,
                    "jars": jars,
                    "jvmBuildTarget": jvm,
                });
                (json!(["scala", "java"]), "scala", data)
            }
            None => (json!(["java"]), "jvm", jvm.clone()),
        };
        let target = json!({
            "id": {"uri": uri},
            "displayName": id,
            "baseDirectory": dir_uri(&ws.root.join(&m.dir)),
            "tags": tags,
            "languageIds": languages,
            "dependencies": deps,
            "capabilities": {"canCompile": true, "canTest": *test, "canRun": !*test, "canDebug": false},
            "dataKind": data_kind,
            "data": data,
        });
        let vlock = lock.variants.get(&v.id).map(|l| serde_json::to_string(l).unwrap_or_default());
        // Workspace-level settings (e.g. `ide.semanticdb`) change the options, not the variant.
        let options = compile::compiler_options(&tc, v, *test)
            .map(|o| format!("{:?} {:?}", o.scalac, o.javac))
            .unwrap_or_default();
        signatures.insert(
            uri.clone(),
            ide::sha256_hex(
                format!("{target}\n{}\n{vlock:?}\n{options}", serde_json::to_string(v).unwrap_or_default()).as_bytes(),
            ),
        );
        targets.push(target);
    }
    drop(tc);
    let stamp = stamp_after_load(&ws, started, &observed, lock_seen);
    Ok(Model { ws, graph, lock, stamp, targets, by_uri, uris, signatures })
}

impl Server {
    /// The current model, reloaded first if a config file or the lock changed since it was
    /// loaded (then `buildTarget/didChange` tells the client).
    pub(super) fn model(&self) -> Rpc<Arc<Model>> {
        let _guard = lock(&self.load_lock);
        let current = lock(&self.model).clone();
        if let Some(m) = &current {
            let now = stamp(&m.ws);
            // Unchanged, or changed into a config that already failed to load: keep the model.
            let suppressed = lock(&self.failed)
                .as_ref()
                .is_some_and(|f| f.stamp.as_ref() == Some(&now) && (!f.transient || f.at.elapsed() < TRANSIENT_RETRY));
            if now == m.stamp || suppressed {
                return Ok(m.clone());
            }
        }
        self.load(current, false)
    }

    /// Loads the workspace. On failure the last good model (if any) stays in use, and the
    /// client is told once per distinct error with `build/showMessage`.
    fn load(&self, previous: Option<Arc<Model>>, explicit: bool) -> Rpc<Arc<Model>> {
        let start = lock(&self.start).clone();
        let before = previous.as_ref().map(|m| stamp(&m.ws));
        let model = match load_model(&start, &|w| self.log_message(MSG_WARNING, w, None)) {
            Ok(m) => Arc::new(m),
            Err(LoadError { message: e, transient }) => {
                // The revision that failed: if the files changed during the attempt, the new
                // revision stays eligible for the next request.
                let after = previous.as_ref().map(|m| stamp(&m.ws));
                let stamp = before.filter(|b| Some(b) == after.as_ref());
                let mut failed = lock(&self.failed);
                if explicit || failed.as_ref().is_none_or(|f| f.error != e) {
                    let kept = if previous.is_some() { " (still serving the last good configuration)" } else { "" };
                    let message = format!("scpm: cannot load the workspace{kept}:\n{e}");
                    eprintln!("scpm bsp: {message}");
                    self.notify("build/showMessage", json!({"type": MSG_ERROR, "message": message}));
                }
                *failed = Some(LoadFailure { stamp, error: e.clone(), at: std::time::Instant::now(), transient });
                return match previous {
                    Some(m) if !explicit => Ok(m),
                    _ => Err(internal(e)),
                };
            }
        };
        if lock(&self.failed).take().is_some() {
            self.log_message(MSG_INFO, "the workspace loads again".into(), None);
        }
        *lock(&self.model) = Some(model.clone());
        self.semanticdb_hint(&model);
        if let Some(old) = previous {
            let mut changes = Vec::new();
            for (uri, sig) in &model.signatures {
                match old.signatures.get(uri) {
                    None => changes.push(json!({"target": {"uri": uri}, "kind": 1})),
                    Some(s) if s != sig => changes.push(json!({"target": {"uri": uri}, "kind": 2})),
                    _ => {}
                }
            }
            for uri in old.signatures.keys().filter(|u| !model.signatures.contains_key(*u)) {
                changes.push(json!({"target": {"uri": uri}, "kind": 3}));
            }
            if !changes.is_empty() {
                self.notify("buildTarget/didChange", json!({"changes": changes}));
            }
        }
        Ok(model)
    }

    /// Reloads unconditionally. Builds keep the model they started with, so this doesn't wait
    /// for a running build.
    pub(super) fn reload(&self, flag: &Arc<AtomicBool>) -> Rpc<Value> {
        let _load = lock(&self.load_lock);
        if flag.load(Ordering::SeqCst) {
            return Ok(Value::Null);
        }
        let previous = lock(&self.model).clone();
        self.load(previous, true)?;
        lock(&self.test_classes).clear();
        Ok(Value::Null)
    }
}
