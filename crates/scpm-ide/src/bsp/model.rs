use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::ide;
use scpm_build::toolchain::{Toolchain, compiler_options};
use scpm_fs::fs_util::sha256_hex;
use scpm_fs::lock;
use scpm_fs::uri::{dir_uri, file_uri};
use scpm_model::graph::Graph;
use scpm_model::lockfile::{ClasspathKind, LOCK_FILE, ProjectedLock};
use scpm_model::workspace::{self, Variant, Workspace};
use scpm_resolve::install;

use super::protocol::{internal, query_escape};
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
    /// Workspace root formatted as the BSP client named it (`rootUri`), preserving any
    /// symlinks when it canonicalizes to `ws.root`; otherwise `ws.root`.
    pub(super) display_root: PathBuf,
    pub(super) graph: Graph,
    pub(super) lock: ProjectedLock,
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

    /// Rewrites workspace-internal paths from canonical `ws.root` to `display_root`, leaving
    /// external paths (e.g. Coursier cache jars) unchanged.
    pub(super) fn display_path(&self, path: &Path) -> PathBuf {
        if self.display_root != self.ws.root
            && let Ok(rel) = path.strip_prefix(&self.ws.root)
        {
            return if rel.as_os_str().is_empty() { self.display_root.clone() } else { self.display_root.join(rel) };
        }
        path.to_path_buf()
    }
}

/// How long cached `workspace::module_files` and unchanged source-dir metadata are reused for
/// read-only BSP queries before re-checking the filesystem.
pub(super) const STAMP_TTL: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Freshness {
    /// Reuse cached `module_files` and unchanged `source_dirs` within [`STAMP_TTL`].
    Cached,
    /// Re-run full `workspace::module_files` discovery and `source_dirs` metadata checks now.
    Fresh,
}

#[derive(Clone)]
pub(super) struct StampCache {
    root: PathBuf,
    module_files: Vec<PathBuf>,
    source_dirs: Stamp,
    source_parents: Stamp,
    module_files_at: Instant,
    source_dirs_at: Instant,
    captured_sys: SystemTime,
}

#[cfg(test)]
impl StampCache {
    pub(super) fn backdate_for_test(
        &mut self,
        module_files_age: Duration,
        source_dirs_age: Duration,
        captured_sys: SystemTime,
    ) {
        let now = Instant::now();
        self.module_files_at = now.checked_sub(module_files_age).unwrap_or(now);
        self.source_dirs_at = now.checked_sub(source_dirs_age).unwrap_or(now);
        self.captured_sys = captured_sys;
    }
}

#[cfg(test)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct StampStats {
    pub(super) module_files_scans: u64,
    pub(super) source_dir_scans: u64,
    pub(super) load_calls: u64,
}

fn stat_meta(path: &Path) -> Option<(SystemTime, u64)> {
    std::fs::metadata(path).ok().map(|m| (m.modified().unwrap_or(UNIX_EPOCH), m.len()))
}

fn stat_all(paths: &[PathBuf]) -> Stamp {
    paths.iter().map(|f| (f.clone(), stat_meta(f))).collect()
}

/// The config and lock files: the workspace file, the module files (discovered plus loaded),
/// and `scpm-lock.yaml`.
fn manifest_and_lock_paths(ws: &Workspace, module_files: &[PathBuf]) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = ws.workspace_file.iter().map(|f| ws.root.join(f)).collect();
    files.extend(module_files.iter().cloned());
    files.extend(ws.modules.iter().map(|m| ws.root.join(workspace::module_file(m))));
    files.push(ws.root.join(LOCK_FILE));
    files.sort();
    files.dedup();
    files
}

fn source_dir_paths(ws: &Workspace) -> Vec<PathBuf> {
    // A test target exists only while its test source directories do (`has_test_target`).
    let mut files: Vec<PathBuf> = ws.variants().flat_map(|v| v.test_sources.iter().map(|d| ws.root.join(d))).collect();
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

fn source_parent_paths(ws: &Workspace, source_paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut parents: Vec<PathBuf> = source_paths
        .iter()
        .map(|p| {
            // Symlinked source directories (including dangling ones whose target doesn't exist
            // yet) must be watched directly: creating their target leaves the lexical parent
            // directory's mtime unchanged.
            if std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) || p == &ws.root {
                p.clone()
            } else {
                p.parent().map_or_else(|| p.clone(), Path::to_path_buf)
            }
        })
        .collect();
    parents.sort();
    parents.dedup();
    parents
}

fn assemble_stamp(mut manifests: Stamp, source_dirs: Stamp) -> Stamp {
    manifests.extend(source_dirs);
    manifests.sort_by(|a, b| a.0.cmp(&b.0));
    manifests.dedup_by(|a, b| a.0 == b.0);
    manifests
}

/// The stamp of a model loaded starting at `started`, together with a warm [`StampCache`].
/// Any watched file or directory modified since then (less a second, for coarse file timestamps)
/// may have changed after the load looked at it, and a test source directory whose existence
/// differs from what the load saw (`observed`) certainly did: those entries are marked unknown,
/// so the next request reloads. The lock is exempt: the load itself writes it.
///
/// The lock's entry is the revision the load used: its metadata captured before
/// the installer released its guard (`lock_seen`), so a lock another process replaces later still
/// differs. Module files the `modules` globs match now but the load didn't load (a module moved
/// in during the load keeps its old mtime) are marked unknown too.
fn stamp_after_load(
    ws: &Workspace,
    started: SystemTime,
    observed: &HashMap<PathBuf, bool>,
    lock_seen: Option<(SystemTime, u64)>,
) -> (Stamp, StampCache) {
    let lock_file = ws.root.join(LOCK_FILE);
    let loaded: std::collections::HashSet<PathBuf> =
        ws.modules.iter().map(|m| ws.root.join(workspace::module_file(m))).collect();
    let discovered = workspace::module_files(ws);
    let missed: std::collections::HashSet<PathBuf> =
        discovered.iter().filter(|f| !loaded.contains(*f)).cloned().collect();
    let since = started - Duration::from_secs(1);
    let captured_sys = SystemTime::now();
    let now_instant = Instant::now();
    let manifests = stat_all(&manifest_and_lock_paths(ws, &discovered));
    let src_paths = source_dir_paths(ws);
    let parent_paths = source_parent_paths(ws, &src_paths);
    let source_dirs = stat_all(&src_paths);
    let source_parents = stat_all(&parent_paths);
    let raw = assemble_stamp(manifests, source_dirs.clone());
    let cache = StampCache {
        root: ws.root.clone(),
        module_files: discovered,
        source_dirs,
        source_parents,
        module_files_at: now_instant,
        source_dirs_at: now_instant,
        captured_sys,
    };
    (mark_unseen(raw, &lock_file, lock_seen, since, observed, &missed), cache)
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

fn resolve_display_root(ws_root: &Path, client_root: Option<&Path>) -> PathBuf {
    if let Some(cr) = client_root
        && cr.canonicalize().is_ok_and(|canon| canon == ws_root)
    {
        return cr.to_path_buf();
    }
    ws_root.to_path_buf()
}

/// Loads the workspace, installs (re-locking a stale lock, as every CLI command does) and
/// derives the build targets. Warnings go to `warn`.
fn load_model(
    start: &Path,
    client_root: Option<&Path>,
    warn: &dyn Fn(String),
) -> Result<(Model, StampCache), LoadError> {
    let config = |d: scpm_model::diag::Diagnostics| LoadError { message: d.to_string(), transient: false };
    let transient = |e: String| LoadError { message: e, transient: true };
    let started = SystemTime::now();
    let ws = workspace::load(start).map_err(config)?;
    // On failure only the initial warnings are available. On success report
    // just the warnings belonging to the snapshot returned under the guard.
    let initial_warnings = ws.warnings.clone();
    let graph = Graph::build(&ws).map_err(|e| {
        initial_warnings.iter().for_each(|w| warn(w.clone()));
        config(e)
    })?;
    let install::InstalledWorkspace { workspace: ws, graph, installed } =
        scpm_build::toolchain::ensure_current(ws, graph).map_err(|e| {
            initial_warnings.into_iter().for_each(warn);
            transient(e.to_string())
        })?;
    let install::Installed { lock, summary, lock_stamp: lock_seen, .. } = installed;
    let display_root = resolve_display_root(&ws.root, client_root);
    ws.warnings.iter().for_each(|w| warn(w.clone()));
    summary.warnings.iter().for_each(|w| warn(w.clone()));
    if !scpm_fs::fs_util::in_ci() {
        // Not the native IntelliJ files: rewriting them while IntelliJ imports over BSP fights it.
        let what = ide::RefreshOptions { idea: false };
        ide::refresh_with(&ws, &lock, what).warnings.into_iter().for_each(warn);
    }
    let tc = Toolchain::new(&ws, &lock).map_err(|e| transient(e.to_string()))?;
    let java_home = scpm_jvm::jdk::java_home();
    let jvm = json!({
        "javaHome": java_home.as_deref().map(dir_uri),
        "javaVersion": java_home.as_deref().and_then(scpm_jvm::jdk::java_version_of_home),
    });
    let (mut targets, mut by_uri, mut uris, mut signatures) =
        (Vec::new(), HashMap::new(), HashMap::new(), BTreeMap::new());
    let mut refs = Vec::new();
    // What the test target decisions saw, so the stamp can't record something else.
    let mut observed: HashMap<PathBuf, bool> = HashMap::new();
    for m in &ws.modules {
        let base = display_root.join(&m.dir);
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
        deps.extend(
            install::upstream_targets(&graph, &v.id, kind).iter().filter_map(|u| target_id(&u.variant, u.test)),
        );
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
            "baseDirectory": dir_uri(&display_root.join(&m.dir)),
            "tags": tags,
            "languageIds": languages,
            "dependencies": deps,
            "capabilities": {"canCompile": true, "canTest": *test, "canRun": !*test, "canDebug": true},
            "dataKind": data_kind,
            "data": data,
        });
        let vlock = lock.variant(&v.id).map(|l| serde_json::to_string(&l).unwrap_or_default());
        // Workspace-level settings (e.g. `ide.semanticdb`) change the options, not the variant.
        let options =
            compiler_options(&tc, v, *test).map(|o| format!("{:?} {:?}", o.scalac, o.javac)).unwrap_or_default();
        signatures.insert(
            uri.clone(),
            sha256_hex(
                format!("{target}\n{}\n{vlock:?}\n{options}", serde_json::to_string(v).unwrap_or_default()).as_bytes(),
            ),
        );
        targets.push(target);
    }
    drop(tc);
    let (stamp, cache) = stamp_after_load(&ws, started, &observed, lock_seen);
    Ok((Model { ws, display_root, graph, lock, stamp, targets, by_uri, uris, signatures }, cache))
}

impl Server {
    /// Computes the workspace stamp, reusing cached `module_files` and unchanged source-dir
    /// metadata within [`STAMP_TTL`] when `freshness` is [`Freshness::Cached`]. Known
    /// manifest/lock files and source parent directories are always checked directly.
    pub(super) fn current_stamp(&self, ws: &Workspace, freshness: Freshness) -> Stamp {
        let now_instant = Instant::now();
        let mut cache_guard = lock(&self.stamp_cache);
        let cache = cache_guard.as_ref().filter(|c| c.root == ws.root);

        let (module_files, module_files_at) = match (freshness, cache) {
            (Freshness::Cached, Some(c)) if now_instant.saturating_duration_since(c.module_files_at) < STAMP_TTL => {
                (c.module_files.clone(), c.module_files_at)
            }
            _ => {
                #[cfg(test)]
                {
                    lock(&self.stamp_stats).module_files_scans += 1;
                }
                (workspace::module_files(ws), now_instant)
            }
        };

        let manifests = stat_all(&manifest_and_lock_paths(ws, &module_files));

        let can_reuse_sources = freshness == Freshness::Cached
            && cache.is_some_and(|c| {
                if now_instant.saturating_duration_since(c.source_dirs_at) >= STAMP_TTL {
                    return false;
                }
                let since = c.captured_sys.checked_sub(Duration::from_secs(1)).unwrap_or(UNIX_EPOCH);
                c.source_parents.iter().all(|(p, prev)| {
                    let cur = stat_meta(p);
                    cur == *prev && !cur.is_some_and(|(mtime, _)| mtime >= since)
                })
            });

        let (source_dirs, source_parents, source_dirs_at, captured_sys) = if can_reuse_sources {
            let c = cache.expect("checked");
            (c.source_dirs.clone(), c.source_parents.clone(), c.source_dirs_at, c.captured_sys)
        } else {
            #[cfg(test)]
            {
                lock(&self.stamp_stats).source_dir_scans += 1;
            }
            let captured = SystemTime::now();
            let paths = source_dir_paths(ws);
            let parents = source_parent_paths(ws, &paths);
            (stat_all(&paths), stat_all(&parents), now_instant, captured)
        };

        *cache_guard = Some(StampCache {
            root: ws.root.clone(),
            module_files,
            source_dirs: source_dirs.clone(),
            source_parents,
            module_files_at,
            source_dirs_at,
            captured_sys,
        });

        assemble_stamp(manifests, source_dirs)
    }

    /// The current model for read-only BSP queries, using the short-TTL stamp cache.
    pub(super) fn model(&self) -> Rpc<Arc<Model>> {
        self.model_with(Freshness::Cached)
    }

    /// The current model after a fresh full workspace discovery and source-dir check (used by
    /// `workspace/buildTargets` and build commands).
    pub(super) fn model_fresh(&self) -> Rpc<Arc<Model>> {
        self.model_with(Freshness::Fresh)
    }

    fn model_with(&self, freshness: Freshness) -> Rpc<Arc<Model>> {
        let _guard = lock(&self.load_lock);
        let current = lock(&self.model).clone();
        if let Some(m) = &current {
            let now = self.current_stamp(&m.ws, freshness);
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
        #[cfg(test)]
        {
            lock(&self.stamp_stats).load_calls += 1;
        }
        let start = lock(&self.start).clone();
        let client_root = lock(&self.client_root).clone();
        let before = previous.as_ref().map(|m| self.current_stamp(&m.ws, Freshness::Fresh));
        let (model, cache) =
            match load_model(&start, client_root.as_deref(), &|w| self.log_message(MSG_WARNING, w, None)) {
                Ok((m, cache)) => (Arc::new(m), cache),
                Err(LoadError { message: e, transient }) => {
                    // The revision that failed: if the files changed during the attempt, the new
                    // revision stays eligible for the next request.
                    let after = previous.as_ref().map(|m| self.current_stamp(&m.ws, Freshness::Fresh));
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
        #[cfg(test)]
        {
            let mut stats = lock(&self.stamp_stats);
            stats.module_files_scans += 1;
            stats.source_dir_scans += 1;
        }
        if lock(&self.failed).take().is_some() {
            self.log_message(MSG_INFO, "the workspace loads again".into(), None);
        }
        *lock(&self.stamp_cache) = Some(cache);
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
        Ok(Value::Null)
    }
}

#[cfg(test)]
pub(super) fn test_model(start: &Path) -> (Model, StampCache) {
    // Pretend the load happened after the test tempdir's initial mtimes settled (> 1s old)
    // so `stamp_after_load` records exact mtimes instead of marking newly created dirs unknown.
    let started = SystemTime::now() + Duration::from_secs(5);
    let ws = workspace::load(start).unwrap();
    let graph = Graph::build(&ws).unwrap();
    let mut lock = scpm_model::lockfile::Lockfile::default();
    let mut targets = Vec::new();
    let mut by_uri = HashMap::new();
    let mut uris = HashMap::new();
    let mut observed = HashMap::new();
    for m in &ws.modules {
        let base = ws.root.join(&m.dir);
        for v in &m.variants {
            lock.variants.insert(v.id.clone(), scpm_model::lockfile::VariantLock::default());
            for test in [false, true] {
                if test && !has_test_target(&ws, v, &mut observed) {
                    continue;
                }
                let id = if test { format!("{}:test", v.id) } else { v.id.clone() };
                let uri = format!("{}?id={}", dir_uri(&base), query_escape(&id));
                uris.insert((v.id.clone(), test), uri.clone());
                by_uri.insert(uri.clone(), TargetRef { uri: uri.clone(), variant: v.id.clone(), test });
                targets.push(json!({"id": {"uri": uri}, "displayName": id}));
            }
        }
    }
    let lock = lock.project("linux-x86_64").unwrap();
    let lock_seen = stat_meta(&ws.root.join(LOCK_FILE));
    let (stamp, cache) = stamp_after_load(&ws, started, &observed, lock_seen);
    let display_root = ws.root.clone();
    (Model { ws, display_root, graph, lock, stamp, targets, by_uri, uris, signatures: BTreeMap::new() }, cache)
}
