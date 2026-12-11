//! `scpm install`: lock stale variants with the resolver, then restore every locked artifact
//! into the coursier cache (design §5.2, §5.4, §5.5).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::time::Instant;

use serde::Serialize;

use crate::cache;
use crate::fetch::{self as net_fetch, FetchOptions, FetchReport};
use crate::graph::Graph;
use crate::lockfile::{Classpath, ClasspathEntry, LOCKFILE_VERSION, LockEntry, LockError, Lockfile, VariantLock};
use crate::machine::Machine;
use crate::platform::Platform;
use crate::repo::{self, Repo};
use crate::resolver::{EvictionInfo, ResolveRequest, ResolvedArtifact};
use crate::workspace::{Scope, Workspace};

pub(crate) mod fetch;
mod lock;
mod plan;

pub use fetch::{classpath_files, fetch_items};
pub(crate) use plan::classpath_request;
pub use plan::{
    JAVA_ONLY_SCALA, bridge_boot, compiler_scala, helper_boot_name, repl_boot, scala3_uses_repl_artifact,
    semanticdb_boot, semanticdb_enabled, semanticdb_version, test_runner_boot, worker_boot,
};

use fetch::{fetch_items_of, restore_keys};
use lock::{native_notes, record_artifacts, resolve_requests};
pub(crate) use plan::plugin_request;
use plan::{
    BootRoot, boot_inputs_hash, boot_roots, hand_declared_native_notes, helper_roots, host_native_warnings,
    inputs_hash, semanticdb_roots,
};

/// Zinc version whose binary compiler bridges are used for Scala 2 (Scala 3 ships its own).
pub const ZINC_VERSION: &str = "2.1.0";

#[derive(Debug, Clone, Default)]
pub struct InstallOptions {
    /// Fail instead of re-locking stale variants (the default when `CI=true`).
    pub frozen: bool,
    /// Re-hash cached files against the lock and re-download any that don't match.
    pub verify: bool,
    /// Whose files to restore besides the host system's (design §5.4, "Restores").
    pub restore: RestoreSystems,
    /// Use scpm's current default system set even when the lock's header recorded another
    /// (`scpm install --reset-systems`); only when `lock.systems` is unset.
    pub reset_systems: bool,
    /// Move a lock whose header came from an older default set to the current one (an explicit
    /// `scpm install`, not the install before `compile`, `test` or `run`); never when frozen.
    pub upgrade_systems: bool,
}

/// Which systems' files a restore downloads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum RestoreSystems {
    #[default]
    Host,
    /// The host's and these (`scpm install --system`).
    Also(Vec<String>),
    /// Every system of the lock, and the host's (`scpm install --all-systems`).
    All,
    /// This system's only, not the host's (`scpm classpath --system`): the host may well be
    /// outside the lock's set, as when packaging for Linux on a Mac.
    Only(String),
    /// Restore no artifact files: only ensure the lockfile is up to date (`scpm why`, which
    /// queries POMs via the resolver's `graph` method and works offline without cached JARs).
    None,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallSummary {
    /// Variants that were (re-)resolved.
    pub relocked: Vec<String>,
    /// Boot entries that were (re-)resolved.
    pub boot_relocked: Vec<String>,
    /// Variants dropped from the lock because they no longer exist.
    pub removed: Vec<String>,
    pub up_to_date: usize,
    pub lockfile_written: bool,
    pub fetch: FetchReport,
    pub warnings: Vec<String>,
    /// Information for `scpm install`'s summary, such as a host system outside the lock's
    /// system set (design §5.4). Commands that install first don't print these.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Settings of other tools (Maven `settings.xml`, …) that touch the repositories this run
    /// contacted and that scpm ignored (design §5.9).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
    pub resolve_ms: u128,
    pub fetch_ms: u128,
}

#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    #[error("{0}")]
    Unsupported(String),
    #[error("{} is out of date for: {}\n  help: run `scpm install` and commit the result", crate::lockfile::LOCK_FILE, .0.join(", "))]
    Stale(Vec<String>),
    #[error(
        "{0}\n  help: resolve the merge conflict, or re-create {lock} locally with `scpm install` (not frozen, outside CI) and commit it",
        lock = crate::lockfile::LOCK_FILE
    )]
    CorruptLock(LockError),
    #[error(transparent)]
    Lock(#[from] LockError),
    #[error(transparent)]
    Repo(#[from] repo::RepoError),
    #[error("{0}")]
    Resolve(String),
    /// The system set, the host system or a JDK's system doesn't allow the command (design §5.4).
    #[error("{0}")]
    Systems(String),
    /// Dependency resolution setup or execution failed.
    #[error(transparent)]
    Resolver(#[from] crate::resolver::ResolverError),
    #[error("{0}")]
    Fetch(net_fetch::FetchFailure),
    /// The user config is invalid (design §5.9).
    #[error("{0}")]
    MachineConfig(crate::diag::Diagnostics),
    /// Reloading the workspace or module graph under the install lock failed.
    #[error("{0}")]
    Workspace(crate::diag::Diagnostics),
    /// An error from contacting the repositories, with the notice about ignored settings of
    /// other tools that may be why (design §5.9).
    #[error("{error}\n  note: {notice}")]
    WithNotice { error: Box<InstallError>, notice: String },
}

/// The workspace's repositories with the machine settings applied (design §5.9).
pub fn repositories(ws: &Workspace) -> Result<(Vec<Repo>, &'static Machine), InstallError> {
    let machine = crate::machine::current().map_err(InstallError::MachineConfig)?;
    let repos = repo::repositories(&ws.repositories())?;
    Ok((machine.apply(repos), machine))
}

/// The four locked classpaths of a variant (design §5.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, clap::ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum ClasspathKind {
    Compile,
    Runtime,
    TestCompile,
    TestRuntime,
}

impl ClasspathKind {
    pub const ALL: [ClasspathKind; 4] =
        [ClasspathKind::Compile, ClasspathKind::Runtime, ClasspathKind::TestCompile, ClasspathKind::TestRuntime];

    /// Own dependency scopes included in this classpath.
    pub(crate) fn own_scopes(self) -> &'static [Scope] {
        match self {
            ClasspathKind::Compile => &[Scope::Compile, Scope::Provided],
            ClasspathKind::Runtime => &[Scope::Compile, Scope::Runtime],
            ClasspathKind::TestCompile => &[Scope::Compile, Scope::Provided, Scope::Test],
            ClasspathKind::TestRuntime => &[Scope::Compile, Scope::Runtime, Scope::Provided, Scope::Test],
        }
    }

    /// Scopes an upstream module contributes (never its provided or test dependencies).
    pub(crate) fn upstream_scopes(self) -> &'static [Scope] {
        match self {
            ClasspathKind::Compile | ClasspathKind::TestCompile => &[Scope::Compile],
            ClasspathKind::Runtime | ClasspathKind::TestRuntime => &[Scope::Compile, Scope::Runtime],
        }
    }

    pub fn classpath(self, lock: &VariantLock) -> &Classpath {
        match self {
            ClasspathKind::Compile => &lock.compile_classpath,
            ClasspathKind::Runtime => &lock.runtime_classpath,
            ClasspathKind::TestCompile => &lock.test_compile_classpath,
            ClasspathKind::TestRuntime => &lock.test_runtime_classpath,
        }
    }

    /// The classpath's entries, from a projected lock ([`ensure`] returns one): the host
    /// system's classpath. On a lock that isn't projected, only the entries on every system.
    pub fn entries(self, lock: &VariantLock) -> Vec<&ClasspathEntry> {
        self.classpath(lock).common()
    }

    pub fn name(self) -> &'static str {
        match self {
            ClasspathKind::Compile => "compile",
            ClasspathKind::Runtime => "runtime",
            ClasspathKind::TestCompile => "test-compile",
            ClasspathKind::TestRuntime => "test-runtime",
        }
    }
}

/// An upstream workspace variant classpath entry: main outputs (`test: false`) or test outputs
/// (`test: true`, reached via `workspace:test`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UpstreamTarget {
    pub variant: String,
    pub test: bool,
}

/// Expands one node's outgoing workspace edges for `kind`: `as_test == true` follows
/// `own_scopes()` and enters upstream test outputs on `target_test == true` edges;
/// `as_test == false` follows `upstream_scopes()` into main outputs only.
fn expand_upstream_edges<'a>(
    graph: &'a Graph,
    id: &'a str,
    kind: ClasspathKind,
    as_test: bool,
) -> impl Iterator<Item = (String, bool)> + 'a {
    let scopes = if as_test { kind.own_scopes() } else { kind.upstream_scopes() };
    graph.dependencies_of(id).filter(|e| scopes.contains(&e.scope)).flat_map(move |e| {
        let test_entry = (as_test && e.target_test).then(|| (e.to.clone(), true));
        test_entry.into_iter().chain(std::iter::once((e.to.clone(), false)))
    })
}

/// Upstream workspace variants on a classpath by dependency distance from `id` (direct ones
/// first), ties broken by id.
pub(super) fn upstream_by_distance(graph: &Graph, id: &str, kind: ClasspathKind) -> Vec<String> {
    let mut dist: BTreeMap<String, usize> = BTreeMap::new();
    let mut visited: BTreeSet<(String, bool)> = BTreeSet::new();
    let mut queue: std::collections::VecDeque<(String, bool, usize)> =
        expand_upstream_edges(graph, id, kind, true).map(|(to, t)| (to, t, 1)).collect();
    while let Some((next, as_test, d)) = queue.pop_front() {
        if !visited.insert((next.clone(), as_test)) {
            continue;
        }
        dist.entry(next.clone()).or_insert(d);
        queue.extend(expand_upstream_edges(graph, &next, kind, as_test).map(|(to, t)| (to, t, d + 1)));
    }
    let mut ids: Vec<(usize, String)> = dist.into_iter().map(|(id, d)| (d, id)).collect();
    ids.sort();
    ids.into_iter().map(|(_, id)| id).collect()
}

/// Upstream workspace targets (main and/or test outputs) on a classpath, in dependency order.
pub fn upstream_targets(graph: &Graph, id: &str, kind: ClasspathKind) -> Vec<UpstreamTarget> {
    let mut found = BTreeSet::new();
    let mut frontier: Vec<(String, bool)> = expand_upstream_edges(graph, id, kind, true).collect();
    while let Some((next, as_test)) = frontier.pop() {
        if found.insert((next.clone(), as_test)) {
            frontier.extend(expand_upstream_edges(graph, &next, kind, as_test));
        }
    }
    let mut out: Vec<UpstreamTarget> = graph
        .test_order
        .iter()
        .filter(|v| found.contains(&((*v).clone(), true)))
        .map(|v| UpstreamTarget { variant: v.clone(), test: true })
        .collect();
    out.extend(
        graph
            .order
            .iter()
            .filter(|v| found.contains(&((*v).clone(), false)))
            .map(|v| UpstreamTarget { variant: v.clone(), test: false }),
    );
    out
}

/// Upstream workspace variants collapsed to one entry `(variant, include_test)` per variant in
/// `graph.order`.
pub(crate) fn collapsed_upstream_variants(graph: &Graph, id: &str, kind: ClasspathKind) -> Vec<(String, bool)> {
    let mut by_variant: BTreeMap<String, bool> = BTreeMap::new();
    for u in upstream_targets(graph, id, kind) {
        by_variant.entry(u.variant).and_modify(|prev| *prev |= u.test).or_insert(u.test);
    }
    graph.order.iter().filter_map(|vid| by_variant.get(vid).map(|&test| (vid.clone(), test))).collect()
}

/// Upstream workspace variants on a classpath, in dependency order.
pub fn upstream_variants(graph: &Graph, id: &str, kind: ClasspathKind) -> Vec<String> {
    collapsed_upstream_variants(graph, id, kind).into_iter().map(|(v, _)| v).collect()
}

/// What a lock is resolved for: its system set and JDK (design §5.4, "Systems").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockContext {
    /// Sorted.
    pub systems: Vec<String>,
    /// The default set's version when the set is scpm's default (`lock.systems` unset).
    pub default_systems: Option<u32>,
    pub jdk: String,
}

/// The system set and JDK for a lock (design §5.4, "What decides the system set"):
/// `lock.systems` when set; else the set the previous lock's header recorded from a default set
/// (`defaultSystems`), so a newer binary's default never makes a lock stale; else (a new lock, a
/// header written from a `lock.systems` that has since been removed, or `reset_systems`)
/// scpm's current default set. A header from an older default set moves to the current one
/// when `may_upgrade` is true (an explicit `scpm install`). The note says what was chosen when
/// it isn't what the user may expect; it is worth printing only on a re-lock.
pub fn lock_context(ws: &Workspace, previous: &Lockfile, reset_systems: bool, may_upgrade: bool) -> ChosenSystems {
    use crate::system::{DEFAULT_SYSTEMS, DEFAULT_SYSTEMS_VERSION};
    let jdk = ws
        .config
        .lock
        .jdk
        .as_ref()
        .map(|v| v.0.clone())
        .or_else(|| ws.config.toolchain.jdk.as_deref().and_then(crate::version::jdk_major))
        .unwrap_or_else(|| "25".to_string());
    let current_set = || crate::system::normalized(DEFAULT_SYSTEMS.iter().copied());
    let mut note = None;
    let mut moved = false;
    let (systems, default_systems) = match &ws.config.lock.systems {
        Some(list) => (crate::system::normalized(list.iter().cloned()), None),
        None => match previous.default_systems {
            Some(version) if !reset_systems && !previous.systems.is_empty() => {
                let recorded = crate::system::normalized(previous.systems.iter().cloned());
                if may_upgrade && version < DEFAULT_SYSTEMS_VERSION {
                    note = Some(format!(
                        "moved the lock from default system set {version} ({}) to set {DEFAULT_SYSTEMS_VERSION} ({}): \
                         review and commit the lock; `lock.systems` in the workspace pins a set of your own",
                        recorded.join(", "),
                        DEFAULT_SYSTEMS.join(", ")
                    ));
                    moved = true;
                    (current_set(), Some(DEFAULT_SYSTEMS_VERSION))
                } else {
                    (recorded, Some(version))
                }
            }
            _ => (current_set(), Some(DEFAULT_SYSTEMS_VERSION)),
        },
    };
    ChosenSystems { ctx: LockContext { systems, default_systems, jdk }, note, moved }
}

/// What [`lock_context`] chose, a note to give on a re-lock, and whether it moved the lock to
/// the current default set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChosenSystems {
    pub ctx: LockContext,
    pub note: Option<String>,
    pub moved: bool,
}

pub fn ensure(ws: &Workspace, graph: &Graph, frozen: bool) -> Result<(Lockfile, InstallSummary), InstallError> {
    let opts = InstallOptions { frozen: frozen || in_ci(), restore: RestoreSystems::Host, ..Default::default() };
    let summary = install(ws, graph, opts)?;
    let lock = Lockfile::read(&ws.root)?.ok_or_else(|| InstallError::Stale(vec!["(no scpm-lock.yaml)".into()]))?;
    let (lock, _) = projection(&lock, &crate::system::host().system)?;
    Ok((lock, summary))
}

/// [`ensure`] for `system` instead of the host (`--system`): that system's files are restored
/// too, and the lock is its projection.
pub fn ensure_for(
    ws: &Workspace,
    graph: &Graph,
    frozen: bool,
    system: Option<&str>,
) -> Result<(Lockfile, InstallSummary), InstallError> {
    let restore = match system {
        Some(s) => RestoreSystems::Only(s.to_string()),
        None => RestoreSystems::Host,
    };
    let opts = InstallOptions { frozen: frozen || in_ci(), restore, ..Default::default() };
    let summary = install(ws, graph, opts)?;
    let lock = Lockfile::read(&ws.root)?.ok_or_else(|| InstallError::Stale(vec!["(no scpm-lock.yaml)".into()]))?;
    let system = system.unwrap_or(&crate::system::host().system);
    let (lock, _) = projection(&lock, system)?;
    Ok((lock, summary))
}

/// Ensures the lockfile is up to date without restoring any artifact files, returning `system`'s
/// (or the host's) projection and any note about `system` being outside the lock's set.
/// Used by `scpm why`, which only needs metadata (POMs) from the resolver's `graph` method.
pub fn ensure_without_restore(
    ws: &Workspace,
    graph: &Graph,
    frozen: bool,
    system: Option<&str>,
) -> Result<(Lockfile, InstallSummary, Option<String>), InstallError> {
    let opts = InstallOptions { frozen: frozen || in_ci(), restore: RestoreSystems::None, ..Default::default() };
    let summary = install(ws, graph, opts)?;
    let lock = Lockfile::read(&ws.root)?.ok_or_else(|| InstallError::Stale(vec!["(no scpm-lock.yaml)".into()]))?;
    let system = system.unwrap_or(&crate::system::host().system);
    let (lock, note) = projection(&lock, system)?;
    Ok((lock, summary, note))
}

/// The host system's view of a lock ([`projection`]).
pub fn host_projection(lock: &Lockfile) -> Result<(Lockfile, Option<String>), InstallError> {
    projection(lock, &crate::system::host().system)
}

/// `system`'s view of a lock (design §5.4, "Using it"): its projection. A system outside the
/// lock's set is an error only when the lock has system-specific entries; otherwise it gets the
/// entries common to every system, with a note (returned). scpm never guesses a nearby system.
pub fn projection(lock: &Lockfile, system: &str) -> Result<(Lockfile, Option<String>), InstallError> {
    if lock.systems.iter().any(|s| s == system) {
        return Ok((lock.project(system), None));
    }
    let set = lock.systems.join(", ");
    let host = if system == crate::system::host().system { "the host system " } else { "" };
    if lock.has_system_specific_entries() {
        return Err(InstallError::Systems(format!(
            "{host}{system} is not one of the lock's systems ({set}), and the lock has entries that differ by system, \
             so its classpaths for {system} are unknown\n  help: add {system} to `lock.systems` and run \
             `scpm install`"
        )));
    }
    let note = format!(
        "{host}{system} is not one of the lock's systems ({set}); no entry differs by system, so {system} uses \
         the classpaths common to all of them"
    );
    Ok((lock.project(system), Some(note)))
}

/// CI mode (implied `--frozen`) is `CI=true` (any case: AppVeyor sets `True`).
pub fn in_ci() -> bool {
    std::env::var("CI").is_ok_and(|v| v.eq_ignore_ascii_case("true"))
}

/// Reads the previous lock. A corrupt or merge-conflicted lock is re-built from scratch
/// (with a warning), except in frozen mode, where it is an error.
pub(super) fn read_previous(root: &Path, frozen: bool, warnings: &mut Vec<String>) -> Result<Lockfile, InstallError> {
    match Lockfile::read(root) {
        Ok(lock) => Ok(lock.unwrap_or_default()),
        Err(e) if e.is_corrupt() && frozen => Err(InstallError::CorruptLock(e)),
        Err(e) if e.is_corrupt() => {
            warnings.push(format!("{e}; re-locking from scratch"));
            Ok(Lockfile::default())
        }
        Err(e) => Err(e.into()),
    }
}

/// Locks stale variants (unless frozen), writes the lockfile, and restores every locked
/// artifact into the coursier cache.
pub fn install(ws: &Workspace, graph: &Graph, opts: InstallOptions) -> Result<InstallSummary, InstallError> {
    install_tracking_lock(ws, graph, opts).0
}

pub(crate) fn install_tracking_lock(
    ws: &Workspace,
    graph: &Graph,
    opts: InstallOptions,
) -> (Result<InstallSummary, InstallError>, Option<Vec<u8>>) {
    let mut moved = None;
    let mut written_lock = None;
    let res = install_moving(ws, graph, opts, &mut moved, Some(&mut written_lock)).map_err(|e| match moved {
        Some((to, from)) => with_moved_set(e, &to, &from),
        None => e,
    });
    (res, written_lock)
}

/// Restores `scpm-lock.yaml` to `prev_lock` under `.scpm/install.lock`, only if the lockfile on
/// disk still matches what our run wrote (`written_lock`), so a concurrent install's newer lock is
/// never clobbered.
pub(crate) fn rollback_lockfile(ws_root: &Path, prev_lock: Option<&[u8]>, written_lock: Option<&[u8]>) {
    let Some(expected) = written_lock else { return };
    let Ok(_guard) = acquire_install_lock(ws_root) else { return };
    let lock_path = ws_root.join(crate::lockfile::LOCK_FILE);
    if std::fs::read(&lock_path).ok().as_deref() != Some(expected) {
        return;
    }
    match prev_lock {
        Some(bytes) => {
            let _ = crate::lockfile::write_lock_bytes(ws_root, bytes);
        }
        None => {
            let _ = std::fs::remove_file(&lock_path);
        }
    }
}

/// A re-lock that moved the default set and then failed (a system that can't resolve, a
/// mapping missing for a new system) says so, and how to keep the old set; also inside a
/// notice about other tools' settings.
fn with_moved_set(e: InstallError, to: &[String], from: &[String]) -> InstallError {
    match e {
        InstallError::Resolve(msg) => InstallError::Resolve(format!(
            "{msg}\n  note: this install was moving the lock to scpm's default system set ({}); to keep \
             resolving for {} only, set `lock: {{systems: [{}]}}` in scpm-workspace.yaml (or scpm.yaml)",
            to.join(", "),
            from.join(", "),
            from.join(", ")
        )),
        InstallError::WithNotice { error, notice } => {
            InstallError::WithNotice { error: Box::new(with_moved_set(*error, to, from)), notice }
        }
        e => e,
    }
}

/// Serializes non-frozen `install` runs across processes and threads in one workspace
/// (`read -> resolve -> write`), using `.scpm/install.lock` rather than `.scpm/out/.lock` so
/// concurrent builds and installs never block or deadlock against each other.
fn acquire_install_lock(root: &Path) -> Result<std::fs::File, InstallError> {
    let dir = root.join(".scpm");
    std::fs::create_dir_all(&dir).map_err(|source| LockError::Write { path: dir.clone(), source })?;
    let path = dir.join("install.lock");
    let err = |source: std::io::Error| LockError::Write { path: path.clone(), source };
    let file =
        std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&path).map_err(err)?;
    match file.try_lock() {
        Ok(()) => return Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => {
            eprintln!("waiting for another scpm install in this workspace to finish…");
            let _ = std::io::Write::flush(&mut std::io::stderr());
        }
        Err(std::fs::TryLockError::Error(source)) => return Err(err(source).into()),
    }
    loop {
        match file.lock() {
            Ok(()) => return Ok(file),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(source) => return Err(err(source).into()),
        }
    }
}

struct InstallEnv<'a> {
    ws: &'a Workspace,
    graph: &'a Graph,
    opts: &'a InstallOptions,
    previous: &'a Lockfile,
    ctx: &'a LockContext,
    repos: &'a [Repo],
    machine: &'a Machine,
    cache: &'a Path,
}

struct InstallMessages {
    notes: Vec<String>,
    warnings: Vec<String>,
}

struct StalePlan {
    hashes: BTreeMap<String, String>,
    stale: Vec<String>,
    boot_names: BTreeSet<String>,
    boot_inputs: Option<String>,
    missing_boot: Vec<BootRoot>,
    removed: Vec<String>,
    relocks: bool,
}

struct RestoreOutcome {
    lockfile_written: bool,
    fetch: FetchReport,
    notices: Vec<String>,
    fetch_ms: u128,
}

fn push_unique(dst: &mut Vec<String>, item: String) {
    if !dst.contains(&item) {
        dst.push(item);
    }
}

fn reject_unsupported_platforms(ws: &Workspace) -> Result<(), InstallError> {
    let unsupported: Vec<&str> = ws.variants().filter(|v| v.platform != Platform::Jvm).map(|v| v.id.as_str()).collect();
    if !unsupported.is_empty() {
        return Err(InstallError::Unsupported(format!(
            "locking Scala.js/Native variants is not supported yet (planned for Phase 2): {}",
            unsupported.join(", ")
        )));
    }
    Ok(())
}

/// Computes variant and boot staleness, checks frozen-mode/downgrade/credential preconditions,
/// and surfaces system-set notes.
fn find_stale(
    env: &InstallEnv<'_>,
    systems_note: Option<String>,
    moved: bool,
    msgs: &mut InstallMessages,
) -> Result<StalePlan, InstallError> {
    let table = &crate::natives::BUILT_IN;
    let hashes: BTreeMap<String, String> =
        env.ws.variants().map(|v| (v.id.clone(), inputs_hash(env.ws, env.graph, v, env.repos, env.ctx))).collect();
    let mut stale: Vec<String> = hashes
        .iter()
        .filter(|(id, hash)| env.previous.variants.get(*id).is_none_or(|l| &l.inputs_hash != *hash))
        .map(|(id, _)| id.clone())
        .collect();
    // With a newer mapping table than the lock's, re-lock every variant holding a module whose
    // mapping changed since (design §5.4).
    if !env.opts.frozen {
        for (id, l) in &env.previous.variants {
            let mapping_changed = env.previous.native_mappings.is_some_and(|n| {
                n < table.version
                    && l.classpaths()
                        .iter()
                        .any(|c| c.artifact_keys().any(|k| crate::natives::touched(table, n, table.version, k)))
            });
            if hashes.contains_key(id) && !stale.contains(id) && mapping_changed {
                stale.push(id.clone());
            }
        }
        stale.sort();
    }
    if env.opts.frozen
        && let Some(n) = env.previous.native_mappings.filter(|n| *n != table.version)
    {
        msgs.notes.push(format!("the lock uses native mapping table {n}, this scpm has {}", table.version));
    }

    // Compilers for every Scala version in use (Java-only variants drive Zinc with one too),
    // plus the JVM helpers.
    let scala_versions: BTreeSet<String> = env.ws.variants().map(|v| compiler_scala(env.ws, v)).collect();
    // `SCPM_TEST_SKIP_BOOT` is a hidden switch for tests whose fake repositories can't serve
    // these; commands that need a boot entry then say it is missing.
    let boot: Vec<BootRoot> = if std::env::var_os("SCPM_TEST_SKIP_BOOT").is_some() {
        Vec::new()
    } else {
        scala_versions
            .iter()
            .flat_map(|v| boot_roots(v))
            .chain(helper_roots())
            .chain(semanticdb_roots(env.ws)?)
            .collect()
    };
    let boot_inputs = (!boot.is_empty()).then(|| boot_inputs_hash(env.repos, env.ctx));
    let boot_inputs_changed = env.previous.boot_inputs != boot_inputs;
    let boot_names: BTreeSet<String> = boot.iter().map(|b| b.name.clone()).collect();
    let missing_boot: Vec<BootRoot> =
        boot.into_iter().filter(|b| boot_inputs_changed || !env.previous.boot.contains_key(&b.name)).collect();
    let removed: Vec<String> = env.previous.variants.keys().filter(|id| !hashes.contains_key(*id)).cloned().collect();

    if env.opts.frozen && (!stale.is_empty() || !missing_boot.is_empty() || !removed.is_empty()) {
        let mut what = stale.clone();
        what.extend(missing_boot.iter().map(|b| match b.name.split_once('@') {
            Some(("worker", _)) => "the compile worker's dependencies (they change with scpm versions)".to_string(),
            Some(("test-runner", _)) => "the test runner's dependencies (they change with scpm versions)".to_string(),
            _ => b.name.clone(),
        }));
        what.extend(removed.iter().map(|id| format!("{id} (removed)")));
        return Err(InstallError::Stale(what));
    }
    let relocks = !stale.is_empty() || !missing_boot.is_empty();
    if relocks && let Some(n) = systems_note {
        // The install before another command prints no notes, and a moved set is worth seeing.
        if moved && !env.opts.upgrade_systems { msgs.warnings.push(n) } else { msgs.notes.push(n) }
    }
    // Never downgrade the mapping table: an older scpm can't re-lock what a newer one mapped.
    if relocks && let Some(n) = env.previous.native_mappings.filter(|n| *n > table.version) {
        return Err(InstallError::Systems(format!(
            "{} uses native mapping table {n}, and this scpm has {}; re-locking with it would drop newer \
             mappings\n  help: upgrade scpm",
            crate::lockfile::LOCK_FILE,
            table.version
        )));
    }
    // Two repositories on one origin with different credentials are a configuration error,
    // checked here before contacting any repository.
    if relocks {
        repo::shared_credentials(env.repos, &|var| std::env::var(var).ok(), &mut Vec::new())?;
    }

    Ok(StalePlan { hashes, stale, boot_names, boot_inputs, missing_boot, removed, relocks })
}

/// Re-hashes cached helper jars before using or writing the lockfile so `--verify` catches and
/// repairs tampered embedded jars.
fn verify_cached_helpers(warnings: &mut Vec<String>) -> Result<(), InstallError> {
    let helper_report = crate::helpers::verify_cached().map_err(|e| match e {
        crate::helpers::HelperError::Setup(s) => InstallError::Resolve(s),
    })?;
    if helper_report.repaired > 0 {
        warnings.push(format!(
            "{} cached helper jar{} did not match the built-in list and {} downloaded again",
            helper_report.repaired,
            if helper_report.repaired == 1 { "" } else { "s" },
            if helper_report.repaired == 1 { "was" } else { "were" }
        ));
    }
    Ok(())
}

/// Checks `versionScheme` eviction conflicts on variant resolutions (not internal boot closures).
fn check_version_conflicts(
    ws: &Workspace,
    requests: &BTreeMap<(String, ClasspathKind), ResolveRequest>,
    plugin_requests: &BTreeMap<String, ResolveRequest>,
    results: &HashMap<&ResolveRequest, (Resolution, Vec<EvictionInfo>)>,
    warnings: &mut Vec<String>,
) -> Result<(), InstallError> {
    let conflict_policy = ws.config.policy.version_conflicts.unwrap_or_default();
    if conflict_policy == crate::config::VersionConflictPolicy::Off {
        return Ok(());
    }
    let mut conflicts = Vec::new();
    let mut seen_conflicts = BTreeSet::new();
    let variant_reqs = requests
        .iter()
        .map(|((id, kind), req)| (format!("{id} ({})", kind.name()), req))
        .chain(plugin_requests.iter().map(|(id, req)| (format!("{id} (compilerPlugins)"), req)));
    for (label, req) in variant_reqs {
        for ev in &results[req].1 {
            if ev.forced || ev.compatible {
                continue;
            }
            let scheme = ev.version_scheme.as_deref().unwrap_or("unknown");
            let from = ev.from.as_deref().unwrap_or("direct dependency");
            let msg = format!(
                "{label}: `{}` eviction violates `info.versionScheme: {scheme}` ({from} requested `{}`, selected `{}`)",
                ev.module, ev.requested, ev.selected
            );
            if seen_conflicts.insert(msg.clone()) {
                conflicts.push((ev.module.clone(), ev.selected.clone(), msg));
            }
        }
    }
    if conflicts.is_empty() {
        return Ok(());
    }
    match conflict_policy {
        crate::config::VersionConflictPolicy::Error => {
            let lines: Vec<String> = conflicts.iter().map(|(_, _, m)| m.clone()).collect();
            let (sample_mod, sample_ver, _) = &conflicts[0];
            Err(InstallError::Resolve(format!(
                "versionScheme conflicts detected:\n  {}\n  help: add `{sample_mod}: {sample_ver}` to `overrides:` in {}, update the conflicting dependency, or set `policy.versionConflicts: warn`",
                lines.join("\n  "),
                ws.settings_file()
            )))
        }
        crate::config::VersionConflictPolicy::Warn => {
            for (_, _, m) in conflicts {
                push_unique(warnings, m);
            }
            Ok(())
        }
        crate::config::VersionConflictPolicy::Off => Ok(()),
    }
}

/// Collects native-jar notes, warnings, and errors from resolved requests (before writing the lock).
fn collect_native_findings(
    ws: &Workspace,
    stale: &[String],
    requests: &BTreeMap<(String, ClasspathKind), ResolveRequest>,
    results: &HashMap<&ResolveRequest, (Resolution, Vec<EvictionInfo>)>,
    systems: &[String],
    msgs: &mut InstallMessages,
) -> Result<(), InstallError> {
    let mut errors: Vec<String> = Vec::new();
    for req in requests.values() {
        let found = native_notes(req, &results[req].0, systems);
        for item in found.notes {
            push_unique(&mut msgs.notes, item);
        }
        for item in found.warnings {
            push_unique(&mut msgs.warnings, item);
        }
        for item in found.errors {
            push_unique(&mut errors, item);
        }
    }
    if !errors.is_empty() {
        return Err(InstallError::Resolve(errors.join("\n")));
    }
    for note in hand_declared_native_notes(ws, stale, &crate::natives::BUILT_IN) {
        push_unique(&mut msgs.notes, note);
    }
    Ok(())
}

/// Resolves stale variant/boot requests, validates conflicts and native mappings, and builds the
/// updated [`Lockfile`] in memory.
fn resolve_and_build_lock(
    env: &InstallEnv<'_>,
    plan: &StalePlan,
    msgs: &mut InstallMessages,
) -> Result<(Lockfile, u128), InstallError> {
    let started = Instant::now();
    let mut lock = Lockfile {
        lockfile_version: LOCKFILE_VERSION,
        systems: env.ctx.systems.clone(),
        default_systems: env.ctx.default_systems,
        native_mappings: env.previous.native_mappings,
        jdk: env.ctx.jdk.clone(),
        boot_inputs: plan.boot_inputs.clone(),
        boot: env.previous.boot.clone(),
        variants: BTreeMap::new(),
        artifacts: env.previous.artifacts.clone(),
    };
    lock.boot.retain(|name, _| plan.boot_names.contains(name));

    // Build every resolution request (labelled for error messages), then run them concurrently.
    let mut requests: BTreeMap<(String, ClasspathKind), ResolveRequest> = BTreeMap::new();
    let mut plugin_requests: BTreeMap<String, ResolveRequest> = BTreeMap::new();
    let mut labels: Vec<(ResolveRequest, String)> = Vec::new();
    for id in &plan.stale {
        let v = env.ws.variant(id).expect("stale ids come from the workspace");
        for kind in ClasspathKind::ALL {
            let req = classpath_request(env.ws, env.graph, v, kind, &env.ctx.jdk);
            labels.push((req.clone(), format!("the {} classpath of {id}", kind.name())));
            requests.insert((id.clone(), kind), req);
        }
        if !v.compiler_plugins.is_empty() {
            let req = plugin_request(env.ws, v, &env.ctx.jdk);
            labels.push((req.clone(), format!("the compiler plugins of {id}")));
            plugin_requests.insert(id.clone(), req);
        }
    }
    let boot_requests: BTreeMap<String, ResolveRequest> = plan
        .missing_boot
        .iter()
        .map(|b| {
            let mut req = ResolveRequest { jdk_version: Some(env.ctx.jdk.clone()), ..Default::default() };
            if b.transitive {
                req.dependencies.extend(b.roots.iter().cloned())
            } else {
                req.intransitive.extend(b.roots.iter().cloned())
            }
            labels.push((req.clone(), format!("boot entry {}", b.name)));
            (b.name.clone(), req)
        })
        .collect();

    let all: Vec<&ResolveRequest> =
        requests.values().chain(plugin_requests.values()).chain(boot_requests.values()).collect();
    let results = if all.is_empty() {
        Ok(HashMap::new())
    } else {
        resolve_requests(env.machine, &all, &labels, env.ctx, env.repos, env.cache)
    }
    .map_err(|e| with_notice(e, env.repos, true))?;

    record_artifacts(&mut lock, all.iter().flat_map(|req| results[*req].0.artifacts()), env.repos)?;
    check_version_conflicts(env.ws, &requests, &plugin_requests, &results, &mut msgs.warnings)?;
    // Systems a mapped module got no native jar on (design §5.4): unmapped ones are a note, a
    // built-in mapping's missing jar a warning, a user-written mapping's an error (before the
    // lock is written).
    collect_native_findings(env.ws, &plan.stale, &requests, &results, &env.ctx.systems, msgs)?;

    for (name, req) in &boot_requests {
        lock.boot.insert(name.clone(), results[req].0.classpath(Vec::new()));
    }
    for v in env.ws.variants() {
        let entry = if plan.stale.contains(&v.id) {
            let classpath = |kind: ClasspathKind| -> Classpath {
                results[&requests[&(v.id.clone(), kind)]].0.classpath(upstream_targets(env.graph, &v.id, kind))
            };
            VariantLock {
                inputs_hash: plan.hashes[&v.id].clone(),
                compile_classpath: classpath(ClasspathKind::Compile),
                runtime_classpath: classpath(ClasspathKind::Runtime),
                test_compile_classpath: classpath(ClasspathKind::TestCompile),
                test_runtime_classpath: classpath(ClasspathKind::TestRuntime),
                compiler_plugins: plugin_requests
                    .get(&v.id)
                    .map(|r| results[r].0.classpath(Vec::new()))
                    .unwrap_or_default(),
            }
        } else {
            env.previous.variants[&v.id].clone()
        };
        lock.variants.insert(v.id.clone(), entry);
    }

    lock.prune();
    Ok((lock, started.elapsed().as_millis()))
}

/// Runs pre-write host/restore checks, writes the lockfile under the install lock, releases the
/// lock, and downloads any missing artifacts.
fn write_and_restore(
    env: &InstallEnv<'_>,
    plan: &StalePlan,
    mut lock: Lockfile,
    install_lock: Option<std::fs::File>,
    written_lock: Option<&mut Option<Vec<u8>>>,
    msgs: &mut InstallMessages,
) -> Result<RestoreOutcome, InstallError> {
    // Restores download only the host system's files (and those of systems asked for), and
    // only once the compile worker's JDK is known to be for the host system (design §5.4).
    // Checked before the lock is written, so a refused command leaves the lock as it was.
    crate::system::check_worker().map_err(InstallError::Systems)?;
    let host = crate::system::host();
    msgs.notes.extend(host.note.clone());
    let keys = restore_keys(&lock, &host.system, &env.opts.restore, &mut msgs.notes)?;
    let table = &crate::natives::BUILT_IN;
    // Every install, frozen included: a mapped module on the host's classpaths without its
    // native jar (the repository had none when it was locked) is said each time, not only on
    // the run that re-locked it (design §5.4, "Mapped modules contribute a jar").
    for w in host_native_warnings(env.ws, env.graph, &lock, &host.system, table) {
        push_unique(&mut msgs.warnings, w);
    }

    // Whenever an install writes the lock at all, every variant was re-locked against this
    // scpm's mapping table (affected ones in this run), so the header becomes its version; a
    // newer header (only possible when nothing re-locked) stays (design §5.4). A re-lock always
    // raises it, even one whose result equals the lock: otherwise it would repeat.
    if !env.opts.frozen
        && env.previous.native_mappings.is_none_or(|n| n <= table.version)
        && (plan.relocks
            || std::fs::read_to_string(env.ws.root.join(crate::lockfile::LOCK_FILE)).ok() != Some(lock.to_yaml()))
    {
        lock.native_mappings = Some(table.version);
    }
    let lockfile_written = if env.opts.frozen { false } else { lock.write(&env.ws.root)? };
    if lockfile_written && let Some(slot) = written_lock {
        *slot = std::fs::read(env.ws.root.join(crate::lockfile::LOCK_FILE)).ok();
    }
    drop(install_lock);

    // Re-locking contacted the repositories.
    let resolved_any = plan.relocks;
    let fetch_started = Instant::now();
    let fetch = if matches!(env.opts.restore, RestoreSystems::None) {
        FetchReport::default()
    } else {
        let items = fetch_items_of(&lock, &keys, env.repos, env.cache, env.opts.verify, &mut msgs.warnings)?;
        net_fetch::fetch_all(items, FetchOptions { verify: env.opts.verify, proxy: env.machine.proxy.clone() })
            .map_err(|f| with_notice(InstallError::Fetch(f), env.repos, resolved_any))?
    };
    let contacted = resolved_any || fetch.downloaded > 0;
    let notices: Vec<String> =
        if contacted { crate::foreign::take_notice(env.repos, resolved_any).into_iter().collect() } else { Vec::new() };
    msgs.warnings.extend(fetch.warnings.iter().cloned());
    if fetch.repaired > 0 {
        msgs.warnings.push(format!(
            "{} cached artifact{} did not match the lock and {} downloaded again",
            fetch.repaired,
            if fetch.repaired == 1 { "" } else { "s" },
            if fetch.repaired == 1 { "was" } else { "were" }
        ));
    }

    Ok(RestoreOutcome { lockfile_written, fetch, notices, fetch_ms: fetch_started.elapsed().as_millis() })
}

/// [`install`]; `moved_set` gets the systems it moves the lock to, and from, when it does.
fn install_moving(
    ws: &Workspace,
    graph: &Graph,
    opts: InstallOptions,
    moved_set: &mut Option<(Vec<String>, Vec<String>)>,
    written_lock: Option<&mut Option<Vec<u8>>>,
) -> Result<InstallSummary, InstallError> {
    let install_lock = (!opts.frozen).then(|| acquire_install_lock(&ws.root)).transpose()?;
    // Reload under the lock so a caller whose pre-lock snapshot predates another process's edit
    // never marks the newer entry stale and overwrites it.
    let (reloaded_ws, reloaded_graph);
    let (ws, graph) = if install_lock.is_some() {
        reloaded_ws = crate::workspace::load(&ws.root).map_err(InstallError::Workspace)?;
        reloaded_graph = Graph::build(&reloaded_ws).map_err(InstallError::Workspace)?;
        (&reloaded_ws, &reloaded_graph)
    } else {
        (ws, graph)
    };
    reject_unsupported_platforms(ws)?;

    let (repos, machine) = repositories(ws)?;
    let cache = cache::cache_dir();
    let mut msgs = InstallMessages { notes: Vec::new(), warnings: machine.warnings.clone() };
    let previous = read_previous(&ws.root, opts.frozen, &mut msgs.warnings)?;
    let ChosenSystems { ctx, note: systems_note, moved } =
        lock_context(ws, &previous, opts.reset_systems, !opts.frozen && opts.upgrade_systems);
    *moved_set = moved.then(|| (ctx.systems.clone(), previous.systems.clone()));

    let env =
        InstallEnv { ws, graph, opts: &opts, previous: &previous, ctx: &ctx, repos: &repos, machine, cache: &cache };
    let plan = find_stale(&env, systems_note, moved, &mut msgs)?;
    if opts.verify {
        verify_cached_helpers(&mut msgs.warnings)?;
    }

    let (lock, resolve_ms) = resolve_and_build_lock(&env, &plan, &mut msgs)?;
    let RestoreOutcome { lockfile_written, fetch, notices, fetch_ms } =
        write_and_restore(&env, &plan, lock, install_lock, written_lock, &mut msgs)?;

    let up_to_date = plan.hashes.len() - plan.stale.len();
    Ok(InstallSummary {
        relocked: plan.stale,
        boot_relocked: plan.missing_boot.into_iter().map(|b| b.name).collect(),
        removed: plan.removed,
        up_to_date,
        lockfile_written,
        fetch,
        warnings: msgs.warnings,
        notes: msgs.notes,
        notices,
        resolve_ms,
        fetch_ms,
    })
}

/// Adds the notice about ignored settings of other tools to an error from contacting the
/// repositories: one of them may be why it failed (design §5.9). `ran_resolver`: whether the
/// command ran dependency resolution.
pub(super) fn with_notice(e: InstallError, repos: &[Repo], ran_resolver: bool) -> InstallError {
    // A configuration error was found before any repository was contacted.
    if matches!(e, InstallError::Repo(repo::RepoError::CredentialClash(_))) {
        return e;
    }
    match crate::foreign::take_notice(repos, ran_resolver) {
        Some(notice) => InstallError::WithNotice { error: Box::new(e), notice },
        None => e,
    }
}

/// One request's result for every system of the lock (design §5.2.1): a single merged list
/// whose entries name the systems they are on when not on every one, or, when the per-system
/// orders can't be merged, a list per system.
#[derive(Debug, Clone, PartialEq)]
pub enum Resolution {
    Merged(Vec<(ResolvedArtifact, Option<Vec<String>>)>),
    BySystem(BTreeMap<String, Vec<ResolvedArtifact>>),
}

impl Resolution {
    /// Every resolved file, on any system.
    pub(crate) fn artifacts(&self) -> Vec<&ResolvedArtifact> {
        match self {
            Resolution::Merged(list) => list.iter().map(|(a, _)| a).collect(),
            Resolution::BySystem(m) => m.values().flatten().collect(),
        }
    }

    /// The locked classpath: `modules` (upstream workspace variants, on every system) first.
    fn classpath(&self, modules: Vec<UpstreamTarget>) -> Classpath {
        let module_entries =
            || modules.iter().map(|m| ClasspathEntry::Module { module: m.variant.clone(), test: m.test });
        match self {
            Resolution::Merged(list) => {
                Classpath::List(
                    module_entries()
                        .map(LockEntry::plain)
                        .chain(list.iter().map(|(a, systems)| {
                            LockEntry::new(ClasspathEntry::Artifact(a.key.clone()), systems.clone())
                        }))
                        .collect(),
                )
            }
            Resolution::BySystem(m) => Classpath::BySystem(
                m.iter()
                    .map(|(system, list)| {
                        let entries =
                            module_entries().chain(list.iter().map(|a| ClasspathEntry::Artifact(a.key.clone())));
                        (system.clone(), entries.collect())
                    })
                    .collect(),
            ),
        }
    }
}

#[cfg(test)]
mod tests;
