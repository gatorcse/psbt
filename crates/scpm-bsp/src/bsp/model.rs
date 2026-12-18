use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use super::protocol::{internal, query_escape};
use super::{MSG_ERROR, MSG_INFO, MSG_WARNING, Rpc, Server, Stamp};
use scpm_api::project::{self, Project, ProjectError, Variant};
use scpm_fs::fs_util::sha256_hex;
use scpm_fs::lock;
use scpm_fs::uri::{dir_uri, file_uri};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct TargetRef {
    pub(super) uri: String,
    pub(super) variant: String,
    pub(super) test: bool,
}

/// The workspace as the server last loaded it, with the build targets derived from it.
pub(super) struct Model {
    pub(super) project: Project,
    /// Workspace root formatted as the BSP client named it (`rootUri`), preserving any
    /// symlinks when it canonicalizes to `ws.root`; otherwise `ws.root`.
    pub(super) display_root: PathBuf,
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

impl std::ops::Deref for Model {
    type Target = Project;
    fn deref(&self) -> &Project {
        &self.project
    }
}

impl Model {
    pub(super) fn target(&self, r: &TargetRef) -> project::Target<'_> {
        self.project.target(&r.variant, r.test).expect("targets are variants")
    }

    pub(super) fn variant(&self, r: &TargetRef) -> &Variant {
        self.ws.variant(&r.variant).expect("targets are variants")
    }

    pub(super) fn uri(&self, variant: &str, test: bool) -> Option<&String> {
        self.uris.get(&(variant.to_string(), test))
    }

    pub(super) fn display_path(&self, path: &Path) -> PathBuf {
        self.project.display_path(&self.display_root, path)
    }
}

/// How long cached `Project::module_files` and unchanged source-dir metadata are reused for
/// read-only BSP queries before re-checking the filesystem.
pub(super) const STAMP_TTL: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Freshness {
    /// Reuse cached `module_files` and unchanged `source_dirs` within [`STAMP_TTL`].
    Cached,
    /// Re-run full `Project::module_files` discovery and `source_dirs` metadata checks now.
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

fn source_parent_paths(ws: &Project, source_paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut parents: Vec<PathBuf> = source_paths
        .iter()
        .map(|p| {
            // Symlinked source directories (including dangling ones whose target doesn't exist
            // yet) must be watched directly: creating their target leaves the lexical parent
            // directory's mtime unchanged.
            if std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink()) || p == ws.root() {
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
    ws: &Project,
    started: SystemTime,
    observed: &HashMap<PathBuf, bool>,
    lock_seen: Option<(SystemTime, u64)>,
) -> (Stamp, StampCache) {
    let lock_file = ws.lock_file();
    let loaded: std::collections::HashSet<PathBuf> = ws.loaded_module_files().collect();
    let discovered = ws.module_files();
    let missed: std::collections::HashSet<PathBuf> =
        discovered.iter().filter(|f| !loaded.contains(*f)).cloned().collect();
    let since = started - Duration::from_secs(1);
    let captured_sys = SystemTime::now();
    let now_instant = Instant::now();
    let manifests = stat_all(&ws.manifest_and_lock_paths(&discovered));
    let src_paths = ws.source_dir_paths();
    let parent_paths = source_parent_paths(ws, &src_paths);
    let source_dirs = stat_all(&src_paths);
    let source_parents = stat_all(&parent_paths);
    let raw = assemble_stamp(manifests, source_dirs.clone());
    let cache = StampCache {
        root: ws.root().to_path_buf(),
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
) -> Result<(Model, StampCache), ProjectError> {
    let started = SystemTime::now();
    let project::Import { project, lock_stamp } = project::import(start, warn)?;
    render_model(project, client_root, started, lock_stamp)
}

fn render_model(
    project: Project,
    client_root: Option<&Path>,
    started: SystemTime,
    lock_seen: Option<(SystemTime, u64)>,
) -> Result<(Model, StampCache), ProjectError> {
    let display_root = resolve_display_root(project.root(), client_root);
    let info = project.describe()?;
    let jvm = json!({
        "javaHome": info.java_home.as_deref().map(dir_uri),
        "javaVersion": info.java_version,
    });
    let (mut targets, mut by_uri, mut uris, mut signatures) =
        (Vec::new(), HashMap::new(), HashMap::new(), BTreeMap::new());
    for t in &info.targets {
        let uri = format!("{}?id={}", dir_uri(&display_root.join(t.module_dir)), query_escape(&t.name));
        uris.insert((t.variant.to_owned(), t.test), uri.clone());
        by_uri.insert(uri.clone(), TargetRef { uri, variant: t.variant.to_owned(), test: t.test });
    }
    for t in info.targets {
        let uri = &uris[&(t.variant.to_owned(), t.test)];
        let deps: Vec<_> = t.dependencies.iter().filter_map(|key| uris.get(key).map(|u| json!({"uri":u}))).collect();
        let mut tags = vec![if t.test {
            "test"
        } else if t.application {
            "application"
        } else {
            "library"
        }];
        if !t.primary {
            tags.push("no-ide");
        }
        let (languages, data_kind, data) = match t.scala {
            Some(s) => {
                let jars: Vec<String> = s.jars.iter().map(|j| file_uri(j)).collect();
                let data = json!({
                    "scalaOrganization": "org.scala-lang",
                    "scalaVersion": s.version,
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
            "displayName": t.name,
            "baseDirectory": dir_uri(&display_root.join(t.module_dir)),
            "tags": tags,
            "languageIds": languages,
            "dependencies": deps,
            "capabilities": {"canCompile": true, "canTest": t.test, "canRun": !t.test, "canDebug": true},
            "dataKind": data_kind,
            "data": data,
        });
        signatures.insert(uri.clone(), sha256_hex(format!("{target}\n{}", t.fingerprint).as_bytes()));
        targets.push(target);
    }
    let (stamp, cache) = stamp_after_load(&project, started, &info.observed, lock_seen);
    Ok((Model { project, display_root, stamp, targets, by_uri, uris, signatures }, cache))
}

impl Server {
    /// Computes the workspace stamp, reusing cached `module_files` and unchanged source-dir
    /// metadata within [`STAMP_TTL`] when `freshness` is [`Freshness::Cached`]. Known
    /// manifest/lock files and source parent directories are always checked directly.
    pub(super) fn current_stamp(&self, ws: &Project, freshness: Freshness) -> Stamp {
        let now_instant = Instant::now();
        let mut cache_guard = lock(&self.stamp_cache);
        let cache = cache_guard.as_ref().filter(|c| c.root == ws.root());

        let (module_files, module_files_at) = match (freshness, cache) {
            (Freshness::Cached, Some(c)) if now_instant.saturating_duration_since(c.module_files_at) < STAMP_TTL => {
                (c.module_files.clone(), c.module_files_at)
            }
            _ => {
                #[cfg(test)]
                {
                    lock(&self.stamp_stats).module_files_scans += 1;
                }
                (ws.module_files(), now_instant)
            }
        };

        let manifests = stat_all(&ws.manifest_and_lock_paths(&module_files));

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
            let paths = ws.source_dir_paths();
            let parents = source_parent_paths(ws, &paths);
            (stat_all(&paths), stat_all(&parents), now_instant, captured)
        };

        *cache_guard = Some(StampCache {
            root: ws.root().to_path_buf(),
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
            let now = self.current_stamp(&m.project, freshness);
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
        let before = previous.as_ref().map(|m| self.current_stamp(&m.project, Freshness::Fresh));
        let (model, cache) =
            match load_model(&start, client_root.as_deref(), &|w| self.log_message(MSG_WARNING, w, None)) {
                Ok((m, cache)) => (Arc::new(m), cache),
                Err(error) => {
                    let transient = !matches!(error, ProjectError::Config(_));
                    let e = error.to_string();
                    // The revision that failed: if the files changed during the attempt, the new
                    // revision stays eligible for the next request.
                    let after = previous.as_ref().map(|m| self.current_stamp(&m.project, Freshness::Fresh));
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
    let project = Project::fixture(start);
    let lock_seen = stat_meta(&project.lock_file());
    render_model(project, None, started, lock_seen).unwrap()
}
