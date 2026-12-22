//! `scpk install`: lock stale variants with the resolver, then restore every locked artifact
//! into the coursier cache (design §5.2, §5.4, §5.5).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::fetch::{self as net_fetch, FetchOptions, FetchReport};
use crate::lock_graph::{self, Index};
use crate::machine::Machine;
use crate::repo::{self, Repo};
use crate::resolver::{CapturedResolution, Resolution, ResolveRequest};
use scpk_fs::cache;
use scpk_fs::fs_util;
use scpk_model::graph::Graph;
use scpk_model::lockfile::GRAPH_LOCK_VERSION;
use scpk_model::lockfile::{
    BootSpec, Classpath, ClasspathEntry, ClasspathKind, LOCKFILE_VERSION, LockEntry, LockError, Lockfile,
    LockfileChange, ProjectedLock, VariantLock,
};
use scpk_model::platform::Platform;
use scpk_model::system::Host;
use scpk_model::workspace::Workspace;

pub(crate) mod fetch;
mod guard;
mod lock;
mod plan;

pub use fetch::{ArtifactPaths, classpath_files, fetch_items};
pub use guard::{InstallGuard, rollback_lockfile};
pub use plan::classpath_request;
pub use plan::{
    bridge_boot, compiler_scala, repl_boot, scala3_uses_repl_artifact, semanticdb_boot, semanticdb_enabled,
};
pub use scpk_model::lockfile::helper_boot_name;

use fetch::{RestorePlan, fetch_items_of, restore_plan};
use lock::{native_notes, record_artifacts, resolve_requests};
pub use plan::plugin_request;
use plan::{
    boot_inputs_hash, boot_roots, hand_declared_native_notes, host_native_warnings, inputs_hash, semanticdb_roots,
};

/// Zinc version whose binary compiler bridges are used for Scala 2 (Scala 3 ships its own).
pub(crate) const ZINC_VERSION: &str = "2.1.0";

#[derive(Debug, Clone)]
pub struct InstallOptions {
    /// Require dependency graph evidence and migrate legacy locks when writes are allowed.
    pub lock_graphs: bool,
    /// Validate existing evidence even when no graph is read or rewritten (explicit install).
    pub validate_graphs: bool,
    /// Fail instead of re-locking stale variants (the default when `CI=true`).
    pub frozen: bool,
    /// Re-hash cached files against the lock and re-download any that don't match.
    pub verify: bool,
    /// Whose files to restore besides the host system's (design §5.4, "Restores").
    pub restore: RestoreSystems,
    /// Use scpk's current default system set even when the lock's header recorded another
    /// (`scpk install --reset-systems`); only when `lock.systems` is unset.
    pub reset_systems: bool,
    /// Move a lock whose header came from an older default set to the current one (an explicit
    /// `scpk install`, not the install before `compile`, `test` or `run`); never when frozen.
    pub upgrade_systems: bool,
    /// Additional boot dependency closures (such as JVM helper workers) to lock alongside the
    /// workspace's Scala compiler, bridge, REPL, and SemanticDB boot entries.
    pub boot_specs: Vec<BootSpec>,
}

impl InstallOptions {
    /// Creates install options pre-populated with the caller's additional boot closures
    /// (`boot_specs`).
    pub fn with_boot_specs(boot_specs: Vec<BootSpec>) -> Self {
        Self {
            lock_graphs: false,
            validate_graphs: false,
            frozen: false,
            verify: false,
            restore: RestoreSystems::default(),
            reset_systems: false,
            upgrade_systems: false,
            boot_specs,
        }
    }
}

#[cfg(test)]
impl Default for InstallOptions {
    fn default() -> Self {
        Self::with_boot_specs(Vec::new())
    }
}

/// Which systems' files a restore downloads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum RestoreSystems {
    #[default]
    Host,
    /// The host's and these (`scpk install --system`).
    Also(Vec<String>),
    /// Every system of the lock, and the host's (`scpk install --all-systems`).
    All,
    /// This system's only, not the host's (`scpk classpath --system`): the host may well be
    /// outside the lock's set, as when packaging for Linux on a Mac.
    Only(String),
    /// Restore no artifact files: only ensure the lockfile is up to date (`scpk why`, which
    /// queries POMs via the resolver's `graph` method and works offline without cached JARs).
    MetadataOnly(String),
}

/// The exact system view used by this install, for the caller's validated workspace
/// and graph. A concurrent writer can replace the file during restore.
#[derive(Debug)]
pub struct Installed {
    /// From the same lock snapshot as the projected classpath, for metadata-only queries.
    pub graphs: Option<crate::lock_graph::Index>,
    pub lock: ProjectedLock,
    pub summary: InstallSummary,
    /// Metadata-only callers report this in their own notices.
    pub outside_note: Option<String>,
    /// Revision for long-lived consumers such as BSP, captured before releasing the guard.
    pub lock_stamp: Option<(SystemTime, u64)>,
}

#[derive(Debug, Serialize, schemars::JsonSchema)]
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
    /// Information for `scpk install`'s summary, such as a host system outside the lock's
    /// system set (design §5.4). Commands that install first don't print these.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Settings of other tools (Maven `settings.xml`, …) that touch the repositories this run
    /// contacted and that scpk ignored (design §5.9).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
    pub resolve_ms: u128,
    pub fetch_ms: u128,
}

#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    #[error("was stopped (request cancelled)")]
    Cancelled,
    #[error("{0}")]
    Unsupported(String),
    #[error("{} is out of date for: {}\n  help: run `scpk install` and commit the result", scpk_model::lockfile::LOCK_FILE, .0.join(", "))]
    Stale(Vec<String>),
    #[error(
        "{0}\n  help: resolve the merge conflict, or re-create {lock} locally with `scpk install` (not frozen, outside CI) and commit it",
        lock = scpk_model::lockfile::LOCK_FILE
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
    MachineConfig(scpk_model::diag::Diagnostics),
    /// Reloading the workspace or module graph under the install lock failed.
    #[error("{0}")]
    Workspace(scpk_model::diag::Diagnostics),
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
pub fn collapsed_upstream_variants(graph: &Graph, id: &str, kind: ClasspathKind) -> Vec<(String, bool)> {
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
    /// The default set's version when the set is scpk's default (`lock.systems` unset).
    pub default_systems: Option<u32>,
    pub jdk: String,
}

/// The system set and JDK for a lock (design §5.4, "What decides the system set"):
/// `lock.systems` when set; else the set the previous lock's header recorded from a default set
/// (`defaultSystems`), so a newer binary's default never makes a lock stale; else (a new lock, a
/// header written from a `lock.systems` that has since been removed, or `reset_systems`)
/// scpk's current default set. A header from an older default set moves to the current one
/// when `may_upgrade` is true (an explicit `scpk install`). The note says what was chosen when
/// it isn't what the user may expect; it is worth printing only on a re-lock.
pub fn lock_context(ws: &Workspace, previous: &Lockfile, reset_systems: bool, may_upgrade: bool) -> ChosenSystems {
    use scpk_model::system::{DEFAULT_SYSTEMS, DEFAULT_SYSTEMS_VERSION};
    let jdk = ws
        .config
        .lock
        .jdk
        .as_ref()
        .map(|v| v.0.clone())
        .or_else(|| ws.config.toolchain.jdk.as_deref().and_then(scpk_model::version::jdk_major))
        .unwrap_or_else(|| "25".to_string());
    let current_set = || scpk_model::system::normalized(DEFAULT_SYSTEMS.iter().copied());
    let mut note = None;
    let mut moved = false;
    let (systems, default_systems) = match &ws.config.lock.systems {
        Some(list) => (scpk_model::system::normalized(list.iter().cloned()), None),
        None => match previous.default_systems {
            Some(version) if !reset_systems && !previous.systems.is_empty() => {
                let recorded = scpk_model::system::normalized(previous.systems.iter().cloned());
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

pub fn ensure(
    ws: &Workspace,
    graph: &Graph,
    frozen: bool,
    host: &Host,
    boot_specs: &[BootSpec],
) -> Result<Installed, InstallError> {
    ensure_for(ws, graph, frozen, None, host, boot_specs)
}

/// [`ensure`] for `system` instead of the host (`--system`): that system's files are restored
/// too, and the lock is its projection.
pub fn ensure_for(
    ws: &Workspace,
    graph: &Graph,
    frozen: bool,
    system: Option<&str>,
    host: &Host,
    boot_specs: &[BootSpec],
) -> Result<Installed, InstallError> {
    let restore = match system {
        Some(s) => RestoreSystems::Only(s.to_string()),
        None => RestoreSystems::Host,
    };
    let opts = InstallOptions {
        frozen: frozen || fs_util::in_ci(),
        restore,
        ..InstallOptions::with_boot_specs(boot_specs.to_vec())
    };
    install(ws, graph, host, opts)
}

/// Ensures the lockfile is up to date without restoring any artifact files, returning `system`'s
/// (or the host's) projection and any note about `system` being outside the lock's set.
/// Used by `scpk why`, which only needs metadata (POMs) from the resolver's `graph` method.
pub fn ensure_without_restore(
    ws: &Workspace,
    graph: &Graph,
    frozen: bool,
    system: Option<&str>,
    host: &Host,
    boot_specs: &[BootSpec],
) -> Result<Installed, InstallError> {
    let opts = InstallOptions {
        frozen: frozen || fs_util::in_ci(),
        restore: RestoreSystems::MetadataOnly(system.unwrap_or(&host.system).to_owned()),
        ..InstallOptions::with_boot_specs(boot_specs.to_vec())
    };
    install(ws, graph, host, opts)
}

/// The host system's view of a lock ([`projection`]).
pub fn host_projection(lock: &Lockfile, host: &str) -> Result<(ProjectedLock, Option<String>), InstallError> {
    projection_with_host(lock, host, Some(host))
}

/// `system`'s view of a lock (design §5.4, "Using it"): its projection. A system outside the
/// lock's set is an error only when the lock has system-specific entries; otherwise it gets the
/// entries common to every system, with a note (returned). scpk never guesses a nearby system.
pub fn projection(lock: &Lockfile, system: &str) -> Result<(ProjectedLock, Option<String>), InstallError> {
    projection_with_host(lock, system, None)
}

pub(super) fn projection_with_host(
    lock: &Lockfile,
    system: &str,
    host_system: Option<&str>,
) -> Result<(ProjectedLock, Option<String>), InstallError> {
    let set = lock.systems.join(", ");
    let host = if host_system == Some(system) { "the host system " } else { "" };
    let Some(view) = lock.project(system) else {
        return Err(InstallError::Systems(format!(
            "{host}{system} is not one of the lock's systems ({set}), and the lock has entries that differ by system, \
             so its classpaths for {system} are unknown\n  help: add {system} to `lock.systems` and run \
             `scpk install`"
        )));
    };
    if lock.systems.iter().any(|s| s == system) {
        return Ok((view, None));
    }
    let note = format!(
        "{host}{system} is not one of the lock's systems ({set}); no entry differs by system, so {system} uses \
         the classpaths common to all of them"
    );
    Ok((view, Some(note)))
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
pub fn install(ws: &Workspace, graph: &Graph, host: &Host, opts: InstallOptions) -> Result<Installed, InstallError> {
    install_with_cancel(ws, graph, host, opts, None)
}

/// A server can stop waiting for the writer lock. Once acquired, the install runs to completion.
pub fn install_with_cancel(
    ws: &Workspace,
    graph: &Graph,
    host: &Host,
    opts: InstallOptions,
    cancelled: Option<&AtomicBool>,
) -> Result<Installed, InstallError> {
    let guard = validate_snapshot(ws, graph, opts.frozen, None, cancelled)?;
    install_prepared(ws, graph, host, opts, guard, None)
}

/// An unfiltered caller can use the latest workspace, including edits committed or
/// rolled back while it waited. Return all three pieces together so it can discard
/// any earlier derived state.
#[derive(Debug)]
pub struct InstalledWorkspace {
    pub workspace: Workspace,
    pub graph: Graph,
    pub installed: Installed,
}

fn load_under_guard(
    root: &Path,
    cancelled: Option<&AtomicBool>,
) -> Result<(InstallGuard, Workspace, Graph), InstallError> {
    let guard = InstallGuard::acquire(root, cancelled)?;
    let workspace = scpk_model::workspace::load(root).map_err(InstallError::Workspace)?;
    if workspace.root != root {
        return Err(InstallError::Workspace(
            scpk_model::diag::Diagnostic::new("workspace root changed while waiting for the install lock")
                .with_help("retry the command in the updated workspace")
                .into(),
        ));
    }
    let graph = Graph::build(&workspace).map_err(InstallError::Workspace)?;
    Ok((guard, workspace, graph))
}

/// Install the whole workspace without any preselected targets.
pub fn install_current(
    workspace: Workspace,
    graph: Graph,
    host: &Host,
    opts: InstallOptions,
) -> Result<InstalledWorkspace, InstallError> {
    if opts.frozen {
        let installed = install(&workspace, &graph, host, opts)?;
        return Ok(InstalledWorkspace { workspace, graph, installed });
    }
    let (guard, workspace, graph) = load_under_guard(&workspace.root, None)?;
    let installed = install_prepared(&workspace, &graph, host, opts, Some(guard), None)?;
    Ok(InstalledWorkspace { workspace, graph, installed })
}

/// A dependency transaction lends its guard through restore and retains it for rollback.
/// Standalone installs acquire their own guard and release it before downloads.
pub fn install_tracking_lock(
    ws: &Workspace,
    graph: &Graph,
    host: &Host,
    opts: InstallOptions,
    held: Option<&InstallGuard>,
) -> (Result<Installed, InstallError>, Option<LockfileChange>) {
    let mut change = None;
    let res = validate_snapshot(ws, graph, opts.frozen, held, None)
        .and_then(|guard| install_prepared(ws, graph, host, opts, guard, Some(&mut change)));
    (res, change)
}

/// A caller that already selected variants must keep its original workspace and graph.
/// Compare expanded inputs too. A source directory appearing during the wait can change
/// what gets compiled, even if dependency hashes and selected variant IDs still match.
fn validate_snapshot(
    ws: &Workspace,
    graph: &Graph,
    frozen: bool,
    held: Option<&InstallGuard>,
    cancelled: Option<&AtomicBool>,
) -> Result<Option<InstallGuard>, InstallError> {
    if held.is_some_and(|guard| guard.root != ws.root) {
        return Err(InstallError::Unsupported("workspace root changed during dependency edit".into()));
    }
    // Dependency edits reload under their borrowed guard. Frozen installs never wait or write.
    if frozen || held.is_some() {
        if &Graph::build(ws).map_err(InstallError::Workspace)? != graph {
            return Err(InstallError::Workspace(
                scpk_model::diag::Diagnostic::new("workspace and dependency graph do not match").into(),
            ));
        }
        return Ok(None);
    }
    let (guard, current, current_graph) = load_under_guard(&ws.root, cancelled)?;
    if &current != ws || &current_graph != graph {
        return Err(InstallError::Workspace(
            scpk_model::diag::Diagnostic::new("workspace changed while waiting for the install lock")
                .with_help("retry the command to select targets from the updated workspace")
                .into(),
        ));
    }
    Ok(Some(guard))
}

fn install_prepared(
    ws: &Workspace,
    graph: &Graph,
    host: &Host,
    opts: InstallOptions,
    guard: Option<InstallGuard>,
    change: Option<&mut Option<LockfileChange>>,
) -> Result<Installed, InstallError> {
    let mut moved = None;
    install_moving(ws, graph, host, opts, guard, &mut moved, change).map_err(|e| match moved {
        Some((to, from)) => with_moved_set(e, &to, &from),
        None => e,
    })
}

/// A re-lock that moved the default set and then failed (a system that can't resolve, a
/// mapping missing for a new system) says so, and how to keep the old set; also inside a
/// notice about other tools' settings.
fn with_moved_set(e: InstallError, to: &[String], from: &[String]) -> InstallError {
    match e {
        InstallError::Resolve(msg) => InstallError::Resolve(format!(
            "{msg}\n  note: this install was moving the lock to scpk's default system set ({}); to keep \
             resolving for {} only, set `lock: {{systems: [{}]}}` in scpk-workspace.yaml (or scpk.yaml)",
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

struct InstallEnv<'a> {
    ws: &'a Workspace,
    graph: &'a Graph,
    host: &'a Host,
    opts: &'a InstallOptions,
    previous: &'a Lockfile,
    previous_stamp: Option<(SystemTime, u64)>,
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
    missing_boot: BTreeMap<String, ResolveRequest>,
    removed: Vec<String>,
    relocks: bool,
}

fn lock_stamp(ws: &Workspace) -> Option<(SystemTime, u64)> {
    std::fs::metadata(ws.root.join(scpk_model::lockfile::LOCK_FILE))
        .ok()
        .map(|m| (m.modified().unwrap_or(UNIX_EPOCH), m.len()))
}

struct RestoreOutcome {
    projection: ProjectedLock,
    outside_note: Option<String>,
    lock_stamp: Option<(SystemTime, u64)>,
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

/// Check application and plugin classpaths without restoring artifacts or consulting
/// machine credentials. Compiler and helper boot closures are outside this inventory.
/// Like a frozen install, honor the recorded native mappings until an explicit re-lock.
pub fn variant_inputs_current(ws: &Workspace, graph: &Graph, lock: &Lockfile) -> Result<bool, InstallError> {
    let ctx = lock_context(ws, lock, false, false).ctx;
    let repos = repo::repositories(&ws.repositories())?;
    Ok(ctx.systems == lock.systems
        && ctx.jdk == lock.jdk
        && ws.variants().count() == lock.variants.len()
        && ws.variants().all(|v| {
            lock.variants.get(&v.id).is_some_and(|l| {
                l.inputs_hash == inputs_hash(ws, graph, v, &repos, &ctx)
                    && l.classpaths().iter().all(|cp| {
                        if let Classpath::BySystem(entries) = cp
                            && !entries.keys().eq(lock.systems.iter())
                        {
                            return false;
                        }
                        cp.artifact_keys().all(|key| lock.artifacts.contains_key(key))
                    })
            })
        }))
}

/// Collect compiler, helper and tool requests before filtering fresh entries.
pub fn boot_requests(
    ws: &Workspace,
    helpers: &[BootSpec],
) -> Result<(Vec<BootSpec>, BTreeMap<String, ResolveRequest>), InstallError> {
    // Compilers for every Scala version in use (Java-only variants drive Zinc with one too),
    // plus any caller-provided helper boot closures.
    let scala_versions: BTreeSet<String> = ws.variants().map(|v| compiler_scala(ws, v)).collect();
    // `SCPK_TEST_SKIP_BOOT` is a hidden switch for tests whose fake repositories can't serve
    // these; commands that need a boot entry then say it is missing.
    let boot: Vec<BootSpec> = if std::env::var_os("SCPK_TEST_SKIP_BOOT").is_some() {
        Vec::new()
    } else {
        scala_versions
            .iter()
            .flat_map(|v| boot_roots(v))
            .chain(helpers.iter().cloned())
            .chain(semanticdb_roots(ws)?)
            .collect()
    };
    Ok((boot, plan::tool_roots(ws)))
}

/// Computes variant and boot staleness, checks frozen-mode/downgrade/credential preconditions,
/// and surfaces system-set notes.
fn find_stale(
    env: &InstallEnv<'_>,
    systems_note: Option<String>,
    moved: bool,
    msgs: &mut InstallMessages,
) -> Result<StalePlan, InstallError> {
    let table = &scpk_model::natives::BUILT_IN;
    let hashes: BTreeMap<String, String> =
        env.ws.variants().map(|v| (v.id.clone(), inputs_hash(env.ws, env.graph, v, env.repos, env.ctx))).collect();
    let migrate = env.opts.lock_graphs && env.previous.graphs.is_none();
    if migrate && env.opts.frozen {
        return Err(InstallError::Systems("scpk-lock.yaml needs dependency graphs. Run `scpk install --lock-graphs` outside frozen mode and commit the lock".into()));
    }
    let mut stale: Vec<String> = hashes
        .iter()
        .filter(|(id, hash)| migrate || env.previous.variants.get(*id).is_none_or(|l| &l.inputs_hash != *hash))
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
                        .any(|c| c.artifact_keys().any(|k| scpk_model::natives::touched(table, n, table.version, k)))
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
        msgs.notes.push(format!("the lock uses native mapping table {n}, this scpk has {}", table.version));
    }

    let (boot, mut missing_boot) = boot_requests(env.ws, &env.opts.boot_specs)?;
    let boot_inputs = (!boot.is_empty() || !missing_boot.is_empty()).then(|| {
        let base = boot_inputs_hash(env.repos, env.ctx);
        let policy = &env.ws.config.policy;
        match &policy.minimum_release_age {
            None => base,
            Some(minimum) => plan::sha256_json(&serde_json::json!([base, minimum, policy.minimum_release_age_exclude])),
        }
    });
    let boot_inputs_changed = env.previous.boot_inputs != boot_inputs;
    let boot_names = boot.iter().map(|b| b.name.clone()).chain(missing_boot.keys().cloned()).collect();
    let needs_boot = |name: &str| migrate || boot_inputs_changed || !env.previous.boot.contains_key(name);
    missing_boot.retain(|name, _| needs_boot(name));
    let mut missing_labels: Vec<_> = missing_boot.keys().cloned().collect();
    for spec in boot.into_iter().filter(|spec| needs_boot(&spec.name)) {
        missing_labels.push(spec.frozen_label.unwrap_or_else(|| spec.name.clone()));
        missing_boot.insert(spec.name, ResolveRequest::helpers(&spec.roots, spec.transitive)?);
    }
    let removed: Vec<String> = env.previous.variants.keys().filter(|id| !hashes.contains_key(*id)).cloned().collect();

    if env.opts.frozen && (!stale.is_empty() || !missing_boot.is_empty() || !removed.is_empty()) {
        let mut what = stale.clone();
        what.extend(missing_labels);
        what.extend(removed.iter().map(|id| format!("{id} (removed)")));
        return Err(InstallError::Stale(what));
    }
    let relocks = !stale.is_empty() || !missing_boot.is_empty();
    if relocks && let Some(n) = systems_note {
        // The install before another command prints no notes, and a moved set is worth seeing.
        if moved && !env.opts.upgrade_systems { msgs.warnings.push(n) } else { msgs.notes.push(n) }
    }
    // Never downgrade the mapping table: an older scpk can't re-lock what a newer one mapped.
    if relocks && let Some(n) = env.previous.native_mappings.filter(|n| *n > table.version) {
        return Err(InstallError::Systems(format!(
            "{} uses native mapping table {n}, and this scpk has {}; re-locking with it would drop newer \
             mappings\n  help: upgrade scpk",
            scpk_model::lockfile::LOCK_FILE,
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

/// Checks `versionScheme` eviction conflicts on variant resolutions (not internal boot closures).
fn check_version_conflicts(
    ws: &Workspace,
    requests: &BTreeMap<(String, ClasspathKind), ResolveRequest>,
    plugin_requests: &BTreeMap<String, ResolveRequest>,
    results: &HashMap<&ResolveRequest, CapturedResolution>,
    warnings: &mut Vec<String>,
) -> Result<(), InstallError> {
    let conflict_policy = ws.config.policy.version_conflicts.unwrap_or_default();
    if conflict_policy == scpk_model::config::VersionConflictPolicy::Off {
        return Ok(());
    }
    let mut conflicts = Vec::new();
    let mut seen_conflicts = BTreeSet::new();
    let variant_reqs = requests
        .iter()
        .map(|((id, kind), req)| (format!("{id} ({})", kind.name()), req))
        .chain(plugin_requests.iter().map(|(id, req)| (format!("{id} (compilerPlugins)"), req)));
    for (label, req) in variant_reqs {
        for ev in &results[req].evictions {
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
        scpk_model::config::VersionConflictPolicy::Error => {
            let lines: Vec<String> = conflicts.iter().map(|(_, _, m)| m.clone()).collect();
            let (sample_mod, sample_ver, _) = &conflicts[0];
            Err(InstallError::Resolve(format!(
                "versionScheme conflicts detected:\n  {}\n  help: add `{sample_mod}: {sample_ver}` to `overrides:` in {}, update the conflicting dependency, or set `policy.versionConflicts: warn`",
                lines.join("\n  "),
                ws.setting_file("overrides")
            )))
        }
        scpk_model::config::VersionConflictPolicy::Warn => {
            for (_, _, m) in conflicts {
                push_unique(warnings, m);
            }
            Ok(())
        }
        scpk_model::config::VersionConflictPolicy::Off => Ok(()),
    }
}

/// Collects native-jar notes, warnings, and errors from resolved requests (before writing the lock).
fn collect_native_findings(
    ws: &Workspace,
    stale: &[String],
    requests: &BTreeMap<(String, ClasspathKind), ResolveRequest>,
    results: &HashMap<&ResolveRequest, CapturedResolution>,
    systems: &[String],
    msgs: &mut InstallMessages,
) -> Result<(), InstallError> {
    let mut errors: Vec<String> = Vec::new();
    for req in requests.values() {
        let found = native_notes(req, &results[req].resolution, systems);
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
    for note in hand_declared_native_notes(ws, stale, &scpk_model::natives::BUILT_IN) {
        push_unique(&mut msgs.notes, note);
    }
    Ok(())
}

/// Resolves stale variant/boot requests, validates conflicts and native mappings, and builds the
/// updated [`Lockfile`] in memory.
fn resolve_and_build_lock(
    index: &mut Option<Index>,
    env: &InstallEnv<'_>,
    plan: &StalePlan,
    msgs: &mut InstallMessages,
) -> Result<(Lockfile, u128), InstallError> {
    let started = Instant::now();
    let capture = env.opts.lock_graphs || env.previous.graphs.is_some();
    let mut lock = Lockfile {
        lockfile_version: if capture { GRAPH_LOCK_VERSION } else { LOCKFILE_VERSION },
        graphs: None,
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
    let mut boot_requests = plan.missing_boot.clone();
    for (name, req) in &mut boot_requests {
        req.jdk_version = Some(env.ctx.jdk.clone());
        labels.push((req.clone(), format!("boot entry {name}")));
    }

    let all: Vec<&ResolveRequest> =
        requests.values().chain(plugin_requests.values()).chain(boot_requests.values()).collect();
    let results = if all.is_empty() {
        Ok(HashMap::new())
    } else {
        resolve_requests(
            crate::resolver::ResolverContext::new(env.machine, env.repos, env.cache),
            &all,
            &labels,
            env.ctx,
            capture,
            scpk_model::release_age::ReleaseAge::parse(&env.ws.config.policy)
                .map_err(|d| InstallError::Workspace(d.into()))?,
        )
    }
    .map_err(|e| with_notice(e, env.repos, true))?;

    record_artifacts(&mut lock, all.iter().flat_map(|req| results[*req].resolution.artifacts()), env.repos)?;
    check_version_conflicts(env.ws, &requests, &plugin_requests, &results, &mut msgs.warnings)?;
    // Systems a mapped module got no native jar on (design §5.4): unmapped ones are a note, a
    // built-in mapping's missing jar a warning, a user-written mapping's an error (before the
    // lock is written).
    collect_native_findings(env.ws, &plan.stale, &requests, &results, &env.ctx.systems, msgs)?;

    for (name, req) in &boot_requests {
        lock.boot.insert(name.clone(), resolution_classpath(&results[req].resolution, Vec::new()));
    }
    for v in env.ws.variants() {
        let entry = if plan.stale.contains(&v.id) {
            let classpath = |kind: ClasspathKind| -> Classpath {
                resolution_classpath(
                    &results[&requests[&(v.id.clone(), kind)]].resolution,
                    upstream_targets(env.graph, &v.id, kind),
                )
            };
            VariantLock {
                inputs_hash: plan.hashes[&v.id].clone(),
                compile_classpath: classpath(ClasspathKind::Compile),
                runtime_classpath: classpath(ClasspathKind::Runtime),
                test_compile_classpath: classpath(ClasspathKind::TestCompile),
                test_runtime_classpath: classpath(ClasspathKind::TestRuntime),
                compiler_plugins: plugin_requests
                    .get(&v.id)
                    .map(|r| resolution_classpath(&results[r].resolution, Vec::new()))
                    .unwrap_or_default(),
            }
        } else {
            env.previous.variants[&v.id].clone()
        };
        lock.variants.insert(v.id.clone(), entry);
    }

    lock.prune();
    if capture
        && !plan.relocks
        && let Some(old) = &env.previous.graphs
    {
        lock.graphs = Some(old.clone());
        if lock == *env.previous {
            return Ok((lock, started.elapsed().as_millis()));
        }
        lock.graphs = None;
    }
    let table = &scpk_model::natives::BUILT_IN;
    // Whenever an install writes the lock at all, every variant was re-locked against this
    // scpk's mapping table (affected ones in this run), so the header becomes its version; a
    // newer header (only possible when nothing re-locked) stays (design §5.4). A re-lock always
    // raises it, even one whose result equals the lock: otherwise it would repeat.
    if !env.opts.frozen
        && env.previous.native_mappings.is_none_or(|n| n <= table.version)
        && (plan.relocks
            || std::fs::read_to_string(env.ws.root.join(scpk_model::lockfile::LOCK_FILE)).ok() != Some(lock.to_yaml()))
    {
        lock.native_mappings = Some(table.version);
    }
    if capture {
        // Repack *all* surviving contexts together. A change of shared defaults
        // must not change what an unchanged variant or boot entry sees.
        let mut retained = Vec::new();
        for (id, v) in &lock.variants {
            if !plan.stale.contains(id) {
                retained.extend(ClasspathKind::ALL.map(|kind| lock_graph::classpath(id, kind)));
                if !v.compiler_plugins.is_empty() {
                    retained.push(lock_graph::plugins(id));
                }
            }
        }
        retained.extend(
            lock.boot.keys().filter(|name| !boot_requests.contains_key(*name)).map(|name| lock_graph::boot(name)),
        );
        // A removal or a changed header can force repacking without resolving
        // any requests. Validate the previous evidence before reusing it.
        if index.is_none() {
            *index = Index::read(env.previous)?;
        }
        let mut captures = match index.as_ref() {
            Some(previous) => previous.retain(retained.into_iter())?,
            None => lock_graph::Captures::new(),
        };
        let changed = requests
            .iter()
            .map(|((id, kind), r)| (lock_graph::classpath(id, *kind), r))
            .chain(
                plugin_requests
                    .iter()
                    .filter(|(id, _)| !lock.variants[*id].compiler_plugins.is_empty())
                    .map(|(id, r)| (lock_graph::plugins(id), r)),
            )
            .chain(boot_requests.iter().map(|(name, r)| (lock_graph::boot(name), r)));
        for (name, req) in changed {
            captures.insert(name, results[req].evidence.clone());
        }
        let yaml = lock_graph::encode_for_lock(&captures, &lock).map_err(LockError::from)?;
        let value: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(&yaml).map_err(|e| LockError::Graphs(e.to_string()))?;
        lock.graphs = Some(value.into());
        *index = Index::read(&lock)?;
    }
    Ok((lock, started.elapsed().as_millis()))
}

/// Runs pre-write checks and writes the lockfile. Release only a standalone install's
/// guard before downloads. An editing caller still owns its guard in case restore fails.
fn write_and_restore(
    env: &InstallEnv<'_>,
    plan: &StalePlan,
    lock: Lockfile,
    install_lock: Option<InstallGuard>,
    written_lock: Option<&mut Option<LockfileChange>>,
    msgs: &mut InstallMessages,
) -> Result<RestoreOutcome, InstallError> {
    // Restores download only the host system's files (and those of systems asked for).
    msgs.notes.extend(env.host.note.clone());
    let RestorePlan { lock: projection, keys, outside_note } =
        restore_plan(&lock, &env.host.system, &env.opts.restore, &mut msgs.notes)?;
    let table = &scpk_model::natives::BUILT_IN;
    // Every install, frozen included: a mapped module on the host's classpaths without its
    // native jar (the repository had none when it was locked) is said each time, not only on
    // the run that re-locked it (design §5.4, "Mapped modules contribute a jar").
    for w in host_native_warnings(env.ws, env.graph, &lock, &env.host.system, table) {
        push_unique(&mut msgs.warnings, w);
    }

    // A no-op v2 build only consumes classpaths. Keep the original evidence
    // bytes untouched without parsing or reserializing the graph records.
    let lockfile_written = if env.opts.frozen || (lock.graphs.is_some() && lock == *env.previous) {
        false
    } else if let Some(slot) = written_lock {
        *slot = lock.write_tracking(&env.ws.root)?;
        slot.is_some()
    } else {
        lock.write(&env.ws.root)?
    };
    let lock_stamp = if env.opts.frozen { env.previous_stamp } else { lock_stamp(env.ws) };
    drop(install_lock);

    // Re-locking contacted the repositories.
    let resolved_any = plan.relocks;
    let fetch_started = Instant::now();
    let fetch = if matches!(env.opts.restore, RestoreSystems::MetadataOnly(_)) {
        FetchReport::default()
    } else if crate::resolver::replay::supported(env.machine, env.repos, &keys) {
        crate::resolver::replay::restore(
            &keys,
            |key| lock.artifacts.get(key),
            env.machine,
            env.repos,
            env.cache,
            if env.opts.verify {
                crate::resolver::replay::Mode::Verify
            } else {
                crate::resolver::replay::Mode::Install
            },
        )
        .map_err(|e| with_notice(e, env.repos, resolved_any))?
    } else {
        let items = fetch_items_of(
            |k| lock.artifacts.get(k),
            &keys,
            env.repos,
            env.cache,
            env.opts.verify,
            &mut msgs.warnings,
        )?;
        net_fetch::fetch_all(items, FetchOptions { verify: env.opts.verify, proxy: env.machine.proxy.clone() })
            .map_err(|f| with_notice(InstallError::Fetch(f), env.repos, resolved_any))?
    };
    let contacted = resolved_any || fetch.downloaded > 0;
    let notices: Vec<String> =
        if contacted { crate::foreign::notice_for(env.repos, resolved_any).into_iter().collect() } else { Vec::new() };
    msgs.warnings.extend(fetch.warnings.iter().cloned());
    if fetch.repaired > 0 {
        msgs.warnings.push(format!(
            "{} cached artifact{} did not match the lock and {} downloaded again",
            fetch.repaired,
            if fetch.repaired == 1 { "" } else { "s" },
            if fetch.repaired == 1 { "was" } else { "were" }
        ));
    }

    Ok(RestoreOutcome {
        projection,
        outside_note,
        lock_stamp,
        lockfile_written,
        fetch,
        notices,
        fetch_ms: fetch_started.elapsed().as_millis(),
    })
}

/// [`install`]; `moved_set` gets the systems it moves the lock to, and from, when it does.
fn install_moving(
    ws: &Workspace,
    graph: &Graph,
    host: &Host,
    opts: InstallOptions,
    install_lock: Option<InstallGuard>,
    moved_set: &mut Option<(Vec<String>, Vec<String>)>,
    written_lock: Option<&mut Option<LockfileChange>>,
) -> Result<Installed, InstallError> {
    reject_unsupported_platforms(ws)?;

    let (repos, machine) = repositories(ws)?;
    let cache = cache::cache_dir();
    let mut msgs = InstallMessages { notes: Vec::new(), warnings: machine.warnings.clone() };
    let previous_stamp = opts.frozen.then(|| lock_stamp(ws)).flatten();
    let previous = read_previous(&ws.root, opts.frozen, &mut msgs.warnings)?;
    let ChosenSystems { ctx, note: systems_note, moved } =
        lock_context(ws, &previous, opts.reset_systems, !opts.frozen && opts.upgrade_systems);
    *moved_set = moved.then(|| (ctx.systems.clone(), previous.systems.clone()));

    let env = InstallEnv {
        ws,
        graph,
        host,
        opts: &opts,
        previous: &previous,
        previous_stamp,
        ctx: &ctx,
        repos: &repos,
        machine,
        cache: &cache,
    };
    let plan = find_stale(&env, systems_note, moved, &mut msgs)?;

    // Implicit installs on the build path need no explanations. Materialize
    // the index for graph queries, explicit checks and incremental writes only.
    let read_graphs = plan.relocks
        || opts.lock_graphs
        || opts.validate_graphs
        || matches!(opts.restore, RestoreSystems::MetadataOnly(_));
    let mut graphs = if read_graphs { Index::read(&previous)? } else { None };
    let (lock, resolve_ms) = resolve_and_build_lock(&mut graphs, &env, &plan, &mut msgs)?;
    // A system outside the lock can use common classpaths, but only a live
    // query can explain them there. Never borrow another system's graph.
    if !matches!(&opts.restore, RestoreSystems::MetadataOnly(system) if lock.systems.contains(system)) {
        graphs = None;
    }
    let RestoreOutcome { projection, outside_note, lock_stamp, lockfile_written, fetch, notices, fetch_ms } =
        write_and_restore(&env, &plan, lock, install_lock, written_lock, &mut msgs)?;

    let up_to_date = plan.hashes.len() - plan.stale.len();
    let summary = InstallSummary {
        relocked: plan.stale,
        boot_relocked: plan.missing_boot.into_keys().collect(),
        removed: plan.removed,
        up_to_date,
        lockfile_written,
        fetch,
        warnings: msgs.warnings,
        notes: msgs.notes,
        notices,
        resolve_ms,
        fetch_ms,
    };
    Ok(Installed { graphs, lock: projection, summary, outside_note, lock_stamp })
}

/// Adds the notice about ignored settings of other tools to an error from contacting the
/// repositories: one of them may be why it failed (design §5.9). `ran_resolver`: whether the
/// command ran dependency resolution.
pub fn with_notice(e: InstallError, repos: &[Repo], ran_resolver: bool) -> InstallError {
    // A configuration error was found before any repository was contacted.
    if matches!(e, InstallError::Repo(repo::RepoError::CredentialClash(_))) {
        return e;
    }
    match crate::foreign::notice_for(repos, ran_resolver) {
        Some(notice) => InstallError::WithNotice { error: Box::new(e), notice },
        None => e,
    }
}

/// The locked classpath: `modules` (upstream workspace variants, on every system) first.
pub(crate) fn resolution_classpath(res: &Resolution, modules: Vec<UpstreamTarget>) -> Classpath {
    let module_entries = || modules.iter().map(|m| ClasspathEntry::Module { module: m.variant.clone(), test: m.test });
    match res {
        Resolution::Merged(list) => Classpath::List(
            module_entries()
                .map(LockEntry::plain)
                .chain(
                    list.iter()
                        .map(|(a, systems)| LockEntry::new(ClasspathEntry::Artifact(a.key.clone()), systems.clone())),
                )
                .collect(),
        ),
        Resolution::BySystem(m) => Classpath::BySystem(
            m.iter()
                .map(|(system, list)| {
                    let entries = module_entries().chain(list.iter().map(|a| ClasspathEntry::Artifact(a.key.clone())));
                    (system.clone(), entries.collect())
                })
                .collect(),
        ),
    }
}

#[cfg(test)]
mod tests;
