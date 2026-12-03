//! `scpm install`: lock stale variants with coursier, then restore every locked artifact into
//! the coursier cache (design §5.2, §5.4, §5.5).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;

use serde::Serialize;

use crate::cache;
use crate::credentials::CoursierCredentials;
use crate::fetch::{self as net_fetch, FetchOptions, FetchReport};
use crate::graph::Graph;
use crate::lockfile::{
    Classpath, ClasspathEntry, LOCKFILE_VERSION, LockEntry, LockError, Lockfile, Specifier, VariantLock,
};
use crate::machine::Machine;
use crate::repo::{self, Repo};
use crate::resolver::{ResolveRequest, ResolvedArtifact};
use crate::version::VersionSpec;
use crate::workspace::{Dependency, Scope, Variant, Workspace};

mod fetch;
mod lock;
mod plan;
mod upgrade;

pub use fetch::{classpath_files, fetch_items};
pub use plan::{
    DEFAULT_SCALA_JS, DEFAULT_SCALA_NATIVE, JAVA_ONLY_SCALA, bridge_boot, compiler_scala, generator_tool_boot_name,
    generator_tool_specifier_key, helper_boot_name, jdk_major, scala_js_version, scala_native_version,
    scalajs_compiler_boot, scalajs_linker_boot, scalanative_plugin_boot, scalanative_tools_boot, semanticdb_boot,
    semanticdb_enabled, semanticdb_version, test_runner_boot, worker_boot,
};
pub(crate) use plan::{classpath_request, specifier_key};
pub(crate) use upgrade::LazySidecar;

use fetch::{fetch_items_of, restore_keys};
use lock::{native_notes, record_artifacts, resolve_with_sidecar, unmarked_note};
use plan::{
    BootRoot, add_dependency, boot_inputs_hash, boot_roots, generator_tool_root, helper_roots, host_native_warnings,
    inputs_hash, platform_boot_roots, semanticdb_roots, versioned,
};
use upgrade::{Selector, catalog_key, migrate_catalog_keys};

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
    /// Re-select matching range specifiers against repositories instead of keeping previously
    /// locked range selections (`scpm update`).
    pub reselect: Reselect,
}

/// Which range specifiers to re-select against repositories during `install` (`scpm update`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Reselect {
    #[default]
    None,
    /// Re-select range specifiers matching `variants` (all if `None`) and `coords` (all if `None`).
    Matching { variants: Option<BTreeSet<String>>, coords: Option<BTreeSet<String>> },
    /// Re-select only the exact `(variant_id, coord)` pairs listed.
    Pairs(BTreeSet<(String, String)>),
}

impl Reselect {
    fn is_active(&self) -> bool {
        !matches!(self, Reselect::None)
    }

    fn matches(&self, variant_id: &str, coord: &str) -> bool {
        match self {
            Reselect::None => false,
            Reselect::Matching { variants, coords } => {
                variants.as_ref().is_none_or(|vs| vs.contains(variant_id))
                    && coords.as_ref().is_none_or(|cs| cs.contains(coord))
            }
            Reselect::Pairs(pairs) => pairs.iter().any(|(v, c)| v == variant_id && c == coord),
        }
    }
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
    /// Starting or talking to the resolver sidecar failed (design §5.2.1).
    #[error(transparent)]
    Sidecar(#[from] crate::resolver::ResolverError),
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

/// Upstream workspace variants on a classpath by dependency distance from `id` (direct ones
/// first), ties broken by id.
pub(super) fn upstream_by_distance(graph: &Graph, id: &str, kind: ClasspathKind) -> Vec<String> {
    let mut dist: BTreeMap<String, usize> = BTreeMap::new();
    let mut queue: std::collections::VecDeque<(String, usize)> =
        graph.dependencies_of(id).filter(|e| kind.own_scopes().contains(&e.scope)).map(|e| (e.to.clone(), 1)).collect();
    while let Some((next, d)) = queue.pop_front() {
        if dist.contains_key(&next) {
            continue;
        }
        dist.insert(next.clone(), d);
        queue.extend(
            graph
                .dependencies_of(&next)
                .filter(|e| kind.upstream_scopes().contains(&e.scope))
                .map(|e| (e.to.clone(), d + 1)),
        );
    }
    let mut ids: Vec<(usize, String)> = dist.into_iter().map(|(id, d)| (d, id)).collect();
    ids.sort();
    ids.into_iter().map(|(_, id)| id).collect()
}

/// Upstream workspace variants on a classpath, in dependency order.
pub fn upstream_variants(graph: &Graph, id: &str, kind: ClasspathKind) -> Vec<String> {
    let mut found = BTreeSet::new();
    let mut frontier: Vec<String> =
        graph.dependencies_of(id).filter(|e| kind.own_scopes().contains(&e.scope)).map(|e| e.to.clone()).collect();
    while let Some(next) = frontier.pop() {
        if found.insert(next.clone()) {
            frontier.extend(
                graph
                    .dependencies_of(&next)
                    .filter(|e| kind.upstream_scopes().contains(&e.scope))
                    .map(|e| e.to.clone()),
            );
        }
    }
    graph.order.iter().filter(|v| found.contains(*v)).cloned().collect()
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
/// as [`Upgrade`] allows. The note says what was chosen when it isn't what the user may expect;
/// it is worth printing only on a re-lock.
pub fn lock_context(ws: &Workspace, previous: &Lockfile, reset_systems: bool, upgrade: Upgrade) -> ChosenSystems {
    use crate::system::{DEFAULT_SYSTEMS, DEFAULT_SYSTEMS_VERSION};
    let jdk = ws
        .config
        .lock
        .jdk
        .as_ref()
        .map(|v| v.0.clone())
        .or_else(|| ws.config.toolchain.jdk.as_deref().and_then(jdk_major))
        .unwrap_or_else(|| "25".to_string());
    let current_set = || crate::system::normalized(DEFAULT_SYSTEMS.iter().copied());
    // A lock written without `fullContext` (by an older `cs`-based scpm): the sidecar re-locks
    // all of it anyway.
    let unmarked_lock = !previous.variants.is_empty()
        && previous.variants.values().all(|v| !v.full_context)
        && !previous.boot_full_context
        && previous.native_mappings.is_none();
    let may_upgrade = match upgrade {
        Upgrade::Never => false,
        Upgrade::WithFullRelock => unmarked_lock,
        Upgrade::Explicit => true,
    };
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

/// When [`lock_context`] may move a lock from an older default system set to the current one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upgrade {
    /// A frozen install: never.
    Never,
    /// The install before `compile`, `test`, `run` and the like: only an unmarked lock,
    /// which the sidecar re-locks whole anyway, so the move costs no second re-lock.
    WithFullRelock,
    /// `scpm install` (or the MCP `install` tool).
    Explicit,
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
    ensure_for(ws, graph, frozen, None)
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
    let mut moved = None;
    install_moving(ws, graph, opts, &mut moved).map_err(|e| match moved {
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

/// Variant `inputsHash` including non-default `policy.versionConflicts` (`warn`/`off`), so
/// tightening the policy (e.g. `warn` -> `error` or `off` -> `warn`/`error`) invalidates the
/// locked entry and rechecks eviction compatibility while leaving existing default-policy locks
/// untouched.
fn variant_inputs_hash(ws: &Workspace, graph: &Graph, v: &Variant, repos: &[Repo], ctx: &LockContext) -> String {
    let base = inputs_hash(ws, graph, v, repos, ctx);
    match crate::version_scheme::ConflictPolicy::from_config(ws.config.policy.version_conflicts.as_deref()) {
        crate::version_scheme::ConflictPolicy::Error => base,
        crate::version_scheme::ConflictPolicy::Warn => {
            plan::sha256_json(&serde_json::json!([base, "versionConflicts:warn"]))
        }
        crate::version_scheme::ConflictPolicy::Off => {
            plan::sha256_json(&serde_json::json!([base, "versionConflicts:off"]))
        }
    }
}

/// [`install`]; `moved_set` gets the systems it moves the lock to, and from, when it does.
fn install_moving(
    ws: &Workspace,
    graph: &Graph,
    opts: InstallOptions,
    moved_set: &mut Option<(Vec<String>, Vec<String>)>,
) -> Result<InstallSummary, InstallError> {
    let _install_lock = (!opts.frozen).then(|| acquire_install_lock(&ws.root)).transpose()?;
    // Reload under the lock so a caller whose pre-lock snapshot predates another process's edit
    // never marks the newer entry stale and overwrites it.
    let (reloaded_ws, reloaded_graph);
    let (ws, graph) = if _install_lock.is_some() {
        reloaded_ws = crate::workspace::load(&ws.root).map_err(InstallError::Workspace)?;
        reloaded_graph = Graph::build(&reloaded_ws).map_err(InstallError::Workspace)?;
        (&reloaded_ws, &reloaded_graph)
    } else {
        (ws, graph)
    };
    let (repos, machine) = repositories(ws)?;
    let cache = cache::cache_dir();
    let mut warnings = machine.warnings.clone();
    let mut notes: Vec<String> = Vec::new();
    let mut previous = read_previous(&ws.root, opts.frozen, &mut warnings)?;
    let upgrade = if opts.frozen {
        Upgrade::Never
    } else if opts.upgrade_systems {
        Upgrade::Explicit
    } else {
        Upgrade::WithFullRelock
    };
    let ChosenSystems { ctx, note: systems_note, moved } = lock_context(ws, &previous, opts.reset_systems, upgrade);
    *moved_set = moved.then(|| (ctx.systems.clone(), previous.systems.clone()));
    migrate_catalog_keys(ws, &mut previous.catalogs, &mut warnings);

    let table = &crate::natives::BUILT_IN;
    let hashes: BTreeMap<String, String> =
        ws.variants().map(|v| (v.id.clone(), variant_inputs_hash(ws, graph, v, &repos, &ctx))).collect();
    let mut stale: Vec<String> = hashes
        .iter()
        .filter(|(id, hash)| previous.variants.get(*id).is_none_or(|l| &l.inputs_hash != *hash))
        .map(|(id, _)| id.clone())
        .collect();
    // Re-lock unmarked variants (no `fullContext`) and, with a newer mapping table than the
    // lock's, every variant holding a module whose mapping changed since (design §5.4).
    let mut boot_unmarked = false;
    if !opts.frozen {
        for (id, l) in &previous.variants {
            let mapping_changed = previous.native_mappings.is_some_and(|n| {
                n < table.version
                    && l.classpaths()
                        .iter()
                        .any(|c| c.artifact_keys().any(|k| crate::natives::touched(table, n, table.version, k)))
            });
            if hashes.contains_key(id) && !stale.contains(id) && (!l.full_context || mapping_changed) {
                stale.push(id.clone());
            }
        }
        stale.sort();
        boot_unmarked = !previous.boot.is_empty() && !previous.boot_full_context;
    }
    // `scpm update`: mark variants with matching range dependencies (and their downstreams) stale,
    // and collect catalog keys that must be re-selected instead of reused from the previous lock.
    let mut reselect_catalogs: BTreeSet<String> = BTreeSet::new();
    if !opts.frozen && opts.reselect.is_active() {
        let mut reselect_variants: BTreeSet<String> = BTreeSet::new();
        for v in ws.variants() {
            for dep in versioned(v) {
                if !matches!(dep.version, VersionSpec::Range { .. }) {
                    continue;
                }
                if opts.reselect.matches(&v.id, &dep.coord.to_string()) {
                    reselect_variants.insert(v.id.clone());
                    if let Some(key) = catalog_key(v, dep) {
                        reselect_catalogs.insert(key);
                    }
                }
            }
        }
        // Any variant sharing a re-selected catalog key also needs to re-lock.
        if !reselect_catalogs.is_empty() {
            for v in ws.variants() {
                if versioned(v).any(|d| catalog_key(v, d).is_some_and(|k| reselect_catalogs.contains(&k))) {
                    reselect_variants.insert(v.id.clone());
                }
            }
        }
        // Downstream variants whose joint classpaths include a re-selected variant also re-lock.
        for v in ws.variants() {
            let affected = reselect_variants.contains(&v.id)
                || ClasspathKind::ALL
                    .iter()
                    .any(|k| upstream_variants(graph, &v.id, *k).iter().any(|u| reselect_variants.contains(u)));
            if affected && !stale.contains(&v.id) {
                stale.push(v.id.clone());
            }
        }
        stale.sort();
    }
    if opts.frozen
        && let Some(n) = previous.native_mappings.filter(|n| *n != table.version)
    {
        notes.push(format!("the lock uses native mapping table {n}, this scpm has {}", table.version));
    }
    // Compilers for every Scala version in use (Java-only variants drive Zinc with one too),
    // plus the JVM helpers and any declarative generator tools.
    let scala_versions: BTreeSet<String> = ws.variants().map(|v| compiler_scala(ws, v)).collect();
    // `SCPM_TEST_SKIP_BOOT` is a hidden switch for tests whose fake repositories can't serve
    // compiler/helper boot entries; generator tools are always locked when declared.
    let mut boot: Vec<BootRoot> = if std::env::var_os("SCPM_TEST_SKIP_BOOT").is_some() {
        Vec::new()
    } else {
        scala_versions
            .iter()
            .flat_map(|v| boot_roots(v))
            .chain(helper_roots())
            .chain(platform_boot_roots(ws))
            .chain(semanticdb_roots(ws)?)
            .collect()
    };
    let push_boot = |boot: &mut Vec<BootRoot>, entry: BootRoot| {
        if !boot.iter().any(|b| b.name == entry.name) {
            boot.push(entry);
        }
    };
    for v in ws.variants() {
        let is_stale = stale.contains(&v.id);
        for (gen_name, generator) in &v.generators {
            let Some(tool) = &generator.tool else { continue };
            let known_ver = match &tool.dependency.version {
                VersionSpec::Exact { version } => Some(version.clone()),
                _ if !is_stale => previous
                    .variants
                    .get(&v.id)
                    .and_then(|l| l.specifiers.get(&generator_tool_specifier_key(gen_name, &tool.dependency)))
                    .and_then(|s| s.version.clone()),
                _ => None,
            };
            if let Some(ver) = known_ver {
                push_boot(
                    &mut boot,
                    BootRoot {
                        name: generator_tool_boot_name(v, &tool.dependency, &ver),
                        roots: vec![generator_tool_root(v, &tool.dependency, &ver)],
                        transitive: true,
                    },
                );
            } else if !is_stale {
                stale.push(v.id.clone());
            }
        }
    }
    stale.sort();
    stale.dedup();
    let boot_inputs = (!boot.is_empty()).then(|| boot_inputs_hash(&repos, &ctx));
    let boot_inputs_changed = previous.boot_inputs != boot_inputs;
    // An unmarked boot section is re-resolved whole, whatever `bootInputs` says.
    let missing_boot: Vec<&BootRoot> =
        boot.iter().filter(|b| boot_inputs_changed || boot_unmarked || !previous.boot.contains_key(&b.name)).collect();
    let removed: Vec<String> = previous.variants.keys().filter(|id| !hashes.contains_key(*id)).cloned().collect();

    if opts.frozen && (!stale.is_empty() || !missing_boot.is_empty() || !removed.is_empty()) {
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
        if moved && !opts.upgrade_systems { warnings.push(n) } else { notes.push(n) }
    }
    // Never downgrade the mapping table: an older scpm can't re-lock what a newer one mapped.
    if relocks && let Some(n) = previous.native_mappings.filter(|n| *n > table.version) {
        return Err(InstallError::Systems(format!(
            "{} uses native mapping table {n}, and this scpm has {}; re-locking with it would drop newer \
             mappings\n  help: upgrade scpm",
            crate::lockfile::LOCK_FILE,
            table.version
        )));
    }
    if opts.frozen {
        notes.extend(unmarked_note(&previous));
    }
    // Two repositories on one origin with different credentials are a configuration error,
    // checked here before contacting any repository.
    if relocks {
        repo::shared_credentials(&repos, &|var| std::env::var(var).ok(), &mut Vec::new())?;
    }
    // Re-hash cached helper jars before starting the resolver sidecar or writing the lockfile,
    // so `--verify` catches/repairs tampered resolver jars before they are executed.
    if opts.verify {
        let helper_report = crate::helpers::verify_cached(machine).map_err(|e| match e {
            crate::helpers::HelperError::Fetch(f) => with_notice(InstallError::Fetch(f), &repos, false),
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
    }

    let started = Instant::now();
    let mut lock = Lockfile {
        lockfile_version: LOCKFILE_VERSION,
        systems: ctx.systems.clone(),
        default_systems: ctx.default_systems,
        native_mappings: previous.native_mappings,
        jdk: ctx.jdk.clone(),
        boot_inputs,
        boot_full_context: !boot.is_empty(),
        boot: previous.boot.clone(),
        catalogs: BTreeMap::new(),
        variants: BTreeMap::new(),
        artifacts: previous.artifacts.clone(),
    };
    lock.boot.retain(|name, _| boot.iter().any(|b| &b.name == name));

    let sidecar = LazySidecar::new(machine, &repos);
    let selector = Selector {
        repos: &repos,
        cache: &cache,
        previous: &previous.catalogs,
        reselect_catalogs,
        catalogs: Mutex::new(BTreeMap::new()),
        listed: Mutex::new(HashMap::new()),
        sidecar: &sidecar,
    };
    // Ranges are never re-selected implicitly (design §5.5): seed every dependency whose spec is
    // unchanged with the version the previous lock selected, stale variants included. Only new
    // or edited specs are selected (and those explicitly re-selected by `scpm update`). Catalog
    // ranges go through the shared catalog selections.
    let mut chosen: HashMap<(String, String), String> = HashMap::new();
    for v in ws.variants() {
        let Some(prev) = previous.variants.get(&v.id) else { continue };
        for dep in versioned(v) {
            // Only plain ranges are seeded: exact versions need no selection (and an edited
            // catalog entry keeps the spec text `catalog`), and catalog ranges are shared
            // through the lock's catalog selections.
            if !matches!(dep.version, VersionSpec::Range { .. }) || catalog_key(v, dep).is_some() {
                continue;
            }
            if opts.reselect.matches(&v.id, &dep.coord.to_string()) {
                continue;
            }
            let key = specifier_key(v, dep);
            if let Some(Specifier { spec, version: Some(version) }) = prev.specifiers.get(&key)
                && spec == &dep.spec
            {
                chosen.insert((v.id.clone(), key), version.clone());
            }
        }
    }
    let mut version_of = |owner: &Variant, dep: &Dependency| -> Result<String, InstallError> {
        let key = (owner.id.clone(), specifier_key(owner, dep));
        if let Some(found) = chosen.get(&key) {
            return Ok(found.clone());
        }
        let version = selector.select(owner, dep)?;
        chosen.insert(key, version.clone());
        Ok(version)
    };

    // Build every resolution request (labelled for error messages), then run them concurrently.
    let mut requests: BTreeMap<(String, ClasspathKind), ResolveRequest> = BTreeMap::new();
    let mut specifiers: BTreeMap<String, BTreeMap<String, Specifier>> = BTreeMap::new();
    let mut plugin_requests: BTreeMap<String, ResolveRequest> = BTreeMap::new();
    let mut labels: Vec<(ResolveRequest, String)> = Vec::new();
    for id in &stale {
        let v = ws.variant(id).expect("stale ids come from the workspace");
        let mut specs = BTreeMap::new();
        for dep in versioned(v) {
            let version = version_of(v, dep)?;
            specs.entry(specifier_key(v, dep)).or_insert(Specifier { spec: dep.spec.clone(), version: Some(version) });
        }
        for wd in &v.workspace_dependencies {
            specs.insert(wd.module.clone(), Specifier { spec: "workspace:*".into(), version: None });
        }
        specifiers.insert(id.clone(), specs);

        for kind in ClasspathKind::ALL {
            let req = classpath_request(ws, graph, v, kind, &ctx.jdk, &mut version_of)?;
            labels.push((req.clone(), format!("the {} classpath of {id}", kind.name())));
            requests.insert((id.clone(), kind), req);
        }
        if !v.compiler_plugins.is_empty() {
            let mut req = ResolveRequest { jdk_version: Some(ctx.jdk.clone()), ..Default::default() };
            for p in &v.compiler_plugins {
                let version = version_of(v, p)?;
                add_dependency(&mut req, v, p, &version);
            }
            labels.push((req.clone(), format!("the compiler plugins of {id}")));
            plugin_requests.insert(id.clone(), req);
        }
    }
    // Add any ranged generator tools whose versions were just selected on stale variants.
    for id in &stale {
        let v = ws.variant(id).expect("stale ids come from the workspace");
        let Some(specs) = specifiers.get(id) else { continue };
        for (gen_name, generator) in &v.generators {
            let Some(tool) = &generator.tool else { continue };
            let key = generator_tool_specifier_key(gen_name, &tool.dependency);
            if let Some(ver) = specs.get(&key).and_then(|s| s.version.as_deref()) {
                push_boot(
                    &mut boot,
                    BootRoot {
                        name: generator_tool_boot_name(v, &tool.dependency, ver),
                        roots: vec![generator_tool_root(v, &tool.dependency, ver)],
                        transitive: true,
                    },
                );
            }
        }
    }
    let boot_inputs = (!boot.is_empty()).then(|| boot_inputs_hash(&repos, &ctx));
    let boot_inputs_changed = previous.boot_inputs != boot_inputs;
    lock.boot_inputs = boot_inputs;
    lock.boot_full_context = !boot.is_empty();
    lock.boot.retain(|name, _| boot.iter().any(|b| &b.name == name));
    let missing_boot: Vec<&BootRoot> =
        boot.iter().filter(|b| boot_inputs_changed || boot_unmarked || !previous.boot.contains_key(&b.name)).collect();
    let boot_requests: BTreeMap<String, ResolveRequest> = missing_boot
        .iter()
        .map(|b| {
            let mut req = ResolveRequest { jdk_version: Some(ctx.jdk.clone()), ..Default::default() };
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
        let s = sidecar.get()?;
        resolve_with_sidecar(s, &all, &labels, &ctx, &repos, &cache)
    }
    .map_err(|e| with_notice(e, &repos, true))?;

    record_artifacts(&mut lock, all.iter().flat_map(|req| results[*req].artifacts()), &repos)?;
    // Systems a mapped module got no native jar on (design §5.4): unmapped ones are a note, a
    // built-in mapping's missing jar a warning, a user-written mapping's an error (before the
    // lock is written).
    let mut errors: Vec<String> = Vec::new();
    for req in requests.values() {
        let found = native_notes(req, &results[req], &ctx.systems);
        for (into, items) in [(&mut notes, found.notes), (&mut warnings, found.warnings), (&mut errors, found.errors)] {
            for item in items {
                if !into.contains(&item) {
                    into.push(item);
                }
            }
        }
    }
    if !errors.is_empty() {
        return Err(InstallError::Resolve(errors.join("\n")));
    }

    // Eviction compatibility checks (`versionScheme` + `policy.versionConflicts`, design §5.5).
    // Checked across every locked system in `ctx.systems` so OS/arch-specific evictions are caught.
    let conflict_policy =
        crate::version_scheme::ConflictPolicy::from_config(ws.config.policy.version_conflicts.as_deref());
    if conflict_policy != crate::version_scheme::ConflictPolicy::Off && !requests.is_empty() && !ctx.systems.is_empty()
    {
        let resolved_files: HashMap<String, std::path::PathBuf> =
            all.iter().flat_map(|req| results[*req].artifacts()).map(|a| (a.key.clone(), a.file.clone())).collect();
        let mut graph_cache: HashMap<(&ResolveRequest, &str), crate::resolver::DependencyGraph> = HashMap::new();
        let mut conflict_msgs: Vec<String> = Vec::new();
        let s = sidecar.get()?;
        for ((variant_id, _kind), req) in &requests {
            if req.dependencies.is_empty() && req.intransitive.is_empty() {
                continue;
            }
            let overrides: std::collections::HashSet<String> = req
                .forced
                .iter()
                .filter_map(|f| {
                    let mut p = f.split(':');
                    Some(format!("{}:{}", p.next()?, p.next()?))
                })
                .collect();
            for system in &ctx.systems {
                let cache_key = (req, system.as_str());
                if let std::collections::hash_map::Entry::Vacant(e) = graph_cache.entry(cache_key) {
                    let dep_graph = s
                        .graph(req, system, &ctx.jdk, &repos, &cache)
                        .map_err(|e| with_notice(e.into(), &repos, true))?;
                    e.insert(dep_graph);
                }
                let dep_graph = &graph_cache[&cache_key];
                let conflicts = crate::version_scheme::find_conflicts(
                    variant_id,
                    req,
                    dep_graph,
                    &resolved_files,
                    &overrides,
                    &cache,
                    &repos,
                );
                for c in conflicts {
                    let formatted = crate::version_scheme::format_conflict(&c, ws.settings_file());
                    if !conflict_msgs.contains(&formatted) {
                        conflict_msgs.push(formatted);
                    }
                }
            }
        }
        if !conflict_msgs.is_empty() {
            match conflict_policy {
                crate::version_scheme::ConflictPolicy::Error => {
                    return Err(InstallError::Resolve(conflict_msgs.join("\n\n")));
                }
                crate::version_scheme::ConflictPolicy::Warn => {
                    for msg in conflict_msgs {
                        if !warnings.contains(&msg) {
                            warnings.push(msg);
                        }
                    }
                }
                crate::version_scheme::ConflictPolicy::Off => {}
            }
        }
    }
    for (name, req) in &boot_requests {
        lock.boot.insert(name.clone(), results[req].classpath(Vec::new()));
    }

    for v in ws.variants() {
        let entry = if let Some(specs) = specifiers.remove(&v.id) {
            let classpath = |kind: ClasspathKind| -> Classpath {
                results[&requests[&(v.id.clone(), kind)]].classpath(upstream_variants(graph, &v.id, kind))
            };
            VariantLock {
                full_context: true,
                specifiers: specs,
                inputs_hash: hashes[&v.id].clone(),
                compile_classpath: classpath(ClasspathKind::Compile),
                runtime_classpath: classpath(ClasspathKind::Runtime),
                test_compile_classpath: classpath(ClasspathKind::TestCompile),
                test_runtime_classpath: classpath(ClasspathKind::TestRuntime),
                compiler_plugins: plugin_requests
                    .get(&v.id)
                    .map(|r| results[r].classpath(Vec::new()))
                    .unwrap_or_default(),
            }
        } else {
            previous.variants[&v.id].clone()
        };
        lock.variants.insert(v.id.clone(), entry);
    }

    // Catalog selections: keep those still referenced by some variant.
    let mut used_catalogs = BTreeSet::new();
    for v in ws.variants() {
        for dep in versioned(v) {
            if let (Some(key), VersionSpec::Range { .. }) = (catalog_key(v, dep), &dep.version) {
                used_catalogs.insert(key);
            }
        }
    }
    lock.catalogs = previous.catalogs.clone();
    lock.catalogs.extend(selector.catalogs.into_inner().expect("catalogs"));
    lock.prune(&used_catalogs);
    let resolve_ms = started.elapsed().as_millis();

    // Restores download only the host system's files (and those of systems asked for), and
    // only once the compile worker's JDK is known to be for the host system (design §5.4).
    // Checked before the lock is written, so a refused command leaves the lock as it was.
    crate::system::check_worker().map_err(InstallError::Systems)?;
    let host = crate::system::host();
    notes.extend(host.note.clone());
    let keys = restore_keys(&lock, &host.system, &opts.restore, &mut notes)?;
    // Every install, frozen included: a mapped module on the host's classpaths without its
    // native jar (the repository had none when it was locked) is said each time, not only on
    // the run that re-locked it (design §5.4, "Mapped modules contribute a jar").
    for w in host_native_warnings(ws, graph, &lock, &host.system, table) {
        if !warnings.contains(&w) {
            warnings.push(w);
        }
    }

    // Whenever an install writes the lock at all, every variant was re-locked against this
    // scpm's mapping table (affected ones in this run), so the header becomes its version; a
    // newer header (only possible when nothing re-locked) stays (design §5.4). A re-lock always
    // raises it, even one whose result equals the lock: otherwise it would repeat.
    if !opts.frozen
        && previous.native_mappings.is_none_or(|n| n <= table.version)
        && (relocks || std::fs::read_to_string(ws.root.join(crate::lockfile::LOCK_FILE)).ok() != Some(lock.to_yaml()))
    {
        lock.native_mappings = Some(table.version);
    }
    let lockfile_written = if opts.frozen { false } else { lock.write(&ws.root)? };
    drop(_install_lock);
    sidecar.finish();

    // Re-locking contacted the repositories.
    let resolved_any = !stale.is_empty() || !missing_boot.is_empty();
    let fetch_started = Instant::now();
    let items = fetch_items_of(&lock, &keys, &repos, &CoursierCredentials::load(), &cache, opts.verify, &mut warnings)?;
    let fetch = net_fetch::fetch_all(items, FetchOptions { verify: opts.verify, proxy: machine.proxy.clone() })
        .map_err(|f| with_notice(InstallError::Fetch(f), &repos, resolved_any))?;
    let contacted = resolved_any || fetch.downloaded > 0;
    let notices: Vec<String> =
        if contacted { crate::foreign::take_notice(&repos, resolved_any).into_iter().collect() } else { Vec::new() };
    warnings.extend(fetch.warnings.iter().cloned());
    if fetch.repaired > 0 {
        warnings.push(format!(
            "{} cached artifact{} did not match the lock and {} downloaded again",
            fetch.repaired,
            if fetch.repaired == 1 { "" } else { "s" },
            if fetch.repaired == 1 { "was" } else { "were" }
        ));
    }
    Ok(InstallSummary {
        relocked: stale.clone(),
        boot_relocked: missing_boot.iter().map(|b| b.name.clone()).collect(),
        removed,
        up_to_date: hashes.len() - stale.len(),
        lockfile_written,
        fetch,
        warnings,
        notes,
        notices,
        resolve_ms,
        fetch_ms: fetch_started.elapsed().as_millis(),
    })
}

/// Adds the notice about ignored settings of other tools to an error from contacting the
/// repositories: one of them may be why it failed (design §5.9). `ran_resolver`: whether the
/// command ran the resolver sidecar.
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
    fn classpath(&self, modules: Vec<String>) -> Classpath {
        let module_entries = || modules.iter().map(|m| ClasspathEntry::Module { module: m.clone() });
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
mod tests {
    use std::path::PathBuf;

    use super::fetch::repo_for_url;
    use super::lock::NativeFindings;
    use super::plan::{JAVA_ONLY_SCALA, boot_roots, repo_inputs, semanticdb_version};
    use super::*;
    use crate::fetch::{self as net_fetch};
    use crate::lockfile::ArtifactLock;
    use crate::repo::Auth;

    #[test]
    fn upstreams_by_distance_not_global_order() {
        use crate::graph::{Edge, Graph};
        use crate::workspace::Scope;
        let e = |from: &str, to: &str| Edge { from: from.into(), to: to.into(), scope: Scope::Compile };
        // R depends on A and B; B depends on C. A is nearer than C whatever the global order.
        let graph = Graph {
            order: vec!["A".into(), "C".into(), "B".into(), "R".into()],
            edges: vec![e("R", "A"), e("R", "B"), e("B", "C")],
        };
        assert_eq!(upstream_by_distance(&graph, "R", ClasspathKind::Compile), vec!["A", "B", "C"]);
        // The old rule (reversed global order) put C before A.
        let rev: Vec<String> = upstream_variants(&graph, "R", ClasspathKind::Compile).into_iter().rev().collect();
        assert_eq!(rev, vec!["B", "C", "A"]);
    }

    fn boot_list(keys: &[&str]) -> Classpath {
        Classpath::plain(keys.iter().map(|k| ClasspathEntry::Artifact(k.to_string())))
    }

    fn header(systems: &[&str], default_systems: Option<u32>) -> Lockfile {
        Lockfile {
            lockfile_version: LOCKFILE_VERSION,
            systems: systems.iter().map(|s| s.to_string()).collect(),
            default_systems,
            jdk: "25".into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_failed_move_to_the_default_set_says_how_to_keep_the_old_one() {
        let (to, from) =
            (vec!["linux-x86_64".to_string(), "macos-aarch64".to_string()], vec!["linux-x86_64".to_string()]);
        let hint = "set `lock: {systems: [linux-x86_64]}` in scpm-workspace.yaml (or scpm.yaml)";
        let e = with_moved_set(InstallError::Resolve("boom".into()), &to, &from).to_string();
        assert!(e.starts_with("boom\n  note: this install was moving the lock") && e.contains(hint), "{e}");
        // Also inside a notice about other tools' settings.
        let wrapped =
            InstallError::WithNotice { error: Box::new(InstallError::Resolve("boom".into())), notice: "n".into() };
        let InstallError::WithNotice { error, .. } = with_moved_set(wrapped, &to, &from) else { panic!() };
        assert!(error.to_string().contains(hint));
        // Other errors are left alone.
        let e = with_moved_set(InstallError::Stale(vec!["a@jvm".into()]), &to, &from);
        assert!(matches!(e, InstallError::Stale(_)));
    }

    #[test]
    fn variant_inputs_hash_tracks_conflict_policy_without_changing_default() {
        let (_d1, ws_default, g1) = workspace(&[("a", "{}\n")]);
        let (_d2, mut ws_warn, g2) = workspace(&[("a", "{}\n")]);
        ws_warn.config.policy.version_conflicts = Some("warn".into());
        let (_d3, mut ws_off, g3) = workspace(&[("a", "{}\n")]);
        ws_off.config.policy.version_conflicts = Some("off".into());
        let ctx = LockContext { systems: vec!["linux-x86_64".into()], default_systems: None, jdk: "25".into() };
        let base = inputs_hash(&ws_default, &g1, ws_default.variant("a@jvm-3").unwrap(), &[], &ctx);
        let h_default = variant_inputs_hash(&ws_default, &g1, ws_default.variant("a@jvm-3").unwrap(), &[], &ctx);
        let h_warn = variant_inputs_hash(&ws_warn, &g2, ws_warn.variant("a@jvm-3").unwrap(), &[], &ctx);
        let h_off = variant_inputs_hash(&ws_off, &g3, ws_off.variant("a@jvm-3").unwrap(), &[], &ctx);
        assert_eq!(h_default, base, "default error policy preserves existing lock hashes");
        assert_ne!(h_warn, h_default);
        assert_ne!(h_off, h_default);
        assert_ne!(h_warn, h_off);
    }

    #[test]
    fn reselect_pairs_matches_only_exact_variant_coord_pairs() {
        let reselect = Reselect::Pairs(BTreeSet::from([
            ("a@jvm-3".into(), "com.example::foo".into()),
            ("b@jvm-3".into(), "com.example::bar".into()),
        ]));
        assert!(reselect.matches("a@jvm-3", "com.example::foo"));
        assert!(reselect.matches("b@jvm-3", "com.example::bar"));
        assert!(!reselect.matches("a@jvm-3", "com.example::bar"));
        assert!(!reselect.matches("b@jvm-3", "com.example::foo"));
        assert!(!reselect.matches("a@jvm-2.13", "com.example::foo"));
    }

    #[test]
    fn the_system_set_comes_from_config_then_the_header_then_the_default() {
        let (dir, ws, _) = workspace(&[("a", "{}\n")]);
        let ctx = |prev: &Lockfile, reset: bool, explicit: bool| {
            let chosen = lock_context(&ws, prev, reset, if explicit { Upgrade::Explicit } else { Upgrade::Never });
            (chosen.ctx, chosen.note)
        };
        let standard = crate::system::DEFAULT_SYSTEMS;
        // A new lock: the standard set (default set 2).
        let (c, note) = ctx(&Lockfile::default(), false, false);
        assert_eq!((c.default_systems, note), (Some(2), None));
        assert_eq!(c.systems, standard);
        // A header from a default set governs, even another version's (a newer binary's).
        let newer = header(&["macos-aarch64", "linux-x86_64"], Some(3));
        let (c, _) = ctx(&newer, false, true);
        assert_eq!(c.systems, ["linux-x86_64", "macos-aarch64"], "sorted");
        assert_eq!(c.default_systems, Some(3));
        // An older default set's header stays as it is, unless an explicit install upgrades it,
        // which says so.
        let old = header(&["linux-x86_64"], Some(1));
        let (c, note) = ctx(&old, false, false);
        assert_eq!((c.systems, c.default_systems, note), (vec!["linux-x86_64".to_string()], Some(1), None));
        let (c, note) = ctx(&old, false, true);
        assert_eq!(
            (&c.systems, c.default_systems),
            (&standard.iter().map(|s| s.to_string()).collect::<Vec<_>>(), Some(2))
        );
        assert!(note.unwrap().starts_with("moved the lock from default system set 1 (linux-x86_64) to set 2 ("));
        // The install before another command moves only an unmarked lock, which the sidecar
        // re-locks whole anyway; a lock already marked stays.
        let mut unmarked = old.clone();
        unmarked.variants.insert("a@jvm".into(), VariantLock::default());
        let chosen = lock_context(&ws, &unmarked, false, Upgrade::WithFullRelock);
        assert!(chosen.moved && chosen.ctx.systems == standard, "{chosen:?}");
        assert!(!lock_context(&ws, &unmarked, false, Upgrade::Never).moved);
        let mut marked = unmarked.clone();
        marked.variants.get_mut("a@jvm").unwrap().full_context = true;
        assert!(!lock_context(&ws, &marked, false, Upgrade::WithFullRelock).moved);
        // `--reset-systems`, and a header written from a since-removed `lock.systems`: the default.
        assert_eq!(ctx(&newer, true, false).0.systems, standard);
        assert_eq!(ctx(&header(&["macos-aarch64"], None), false, false).0.systems, standard);
        // `lock.systems` wins, and records no default version.
        std::fs::write(
            dir.path().join("scpm-workspace.yaml"),
            "modules: ['modules/*']\ntoolchain:\n  scala: 3.9.0\nlock:\n  systems: [macos-aarch64, linux-aarch64, macos-aarch64]\n  jdk: 21\n",
        )
        .unwrap();
        let ws = crate::workspace::load(dir.path()).unwrap();
        let ChosenSystems { ctx, note, .. } = lock_context(&ws, &newer, false, Upgrade::Explicit);
        assert_eq!(note, None);
        assert_eq!(
            ctx,
            LockContext {
                systems: vec!["linux-aarch64".into(), "macos-aarch64".into()],
                default_systems: None,
                jdk: "21".into()
            }
        );
    }

    #[test]
    fn native_classifiers_must_be_plain_names() {
        for bad in ["''", "'../x'", "'a/b'", "'a\\b'"] {
            let (dir, _, _) = workspace(&[("a", "{}\n")]);
            std::fs::write(
                dir.path().join("modules/a/scpm.yaml"),
                format!("dependencies:\n  g:x: {{version: '1', natives: {{linux-x86_64: {bad}}}}}\n"),
            )
            .unwrap();
            let err = crate::workspace::load(dir.path()).unwrap_err().to_string();
            assert!(err.contains("natives: invalid classifier"), "{bad}: {err}");
            std::fs::write(dir.path().join("modules/a/scpm.yaml"), "{}\n").unwrap();
            std::fs::write(
                dir.path().join("scpm-workspace.yaml"),
                format!(
                    "modules: ['modules/*']\ntoolchain:\n  scala: 3.9.0\nlock:\n  nativeClassifiers:\n    - {{module: 'g:x', natives: {{linux-x86_64: {bad}}}}}\n"
                ),
            )
            .unwrap();
            let err = crate::workspace::load(dir.path()).unwrap_err().to_string();
            assert!(err.contains("lock.nativeClassifiers[0].natives") && err.contains("invalid classifier"), "{err}");
        }
    }

    /// Systems a mapped module gets no native jar on are noted, whether no row maps them at the
    /// version or the repository lacked the mapped jar.
    #[test]
    fn missing_native_jars_are_noted() {
        let art = |k: &str| ResolvedArtifact { key: k.into(), file: PathBuf::from(k), url: String::new() };
        let systems: Vec<String> = ["linux-aarch64", "linux-x86_64", "macos-aarch64"].map(String::from).to_vec();
        let epoll = "io.netty:netty-transport-native-epoll";
        let req =
            ResolveRequest { natives: crate::natives::specs(&crate::natives::BUILT_IN, &[]), ..Default::default() };
        // 4.1.30: no aarch64 jar exists, and macOS has no epoll at all.
        let old = Resolution::Merged(vec![
            (art(&format!("{epoll}:4.1.30.Final")), None),
            (art(&format!("{epoll}:4.1.30.Final:linux-x86_64")), Some(vec!["linux-x86_64".into()])),
        ]);
        let found = native_notes(&req, &old, &systems);
        assert_eq!(
            found.notes,
            [format!(
                "{epoll}:4.1.30.Final gets no native jar on linux-aarch64, macos-aarch64: no native mapping covers those systems at this version"
            )]
        );
        assert!(found.warnings.is_empty() && found.errors.is_empty());
        // 4.1.115 maps linux-aarch_64, which this repository didn't serve: a built-in row's warning.
        let new = Resolution::Merged(vec![
            (art(&format!("{epoll}:4.1.115.Final")), Some(vec!["linux-aarch64".into(), "linux-x86_64".into()])),
            (art(&format!("{epoll}:4.1.115.Final:linux-x86_64")), Some(vec!["linux-x86_64".into()])),
        ]);
        let found = native_notes(&req, &new, &systems[..2]);
        assert!(found.notes.is_empty() && found.errors.is_empty(), "{found:?}");
        assert_eq!(found.warnings.len(), 1);
        assert!(
            found.warnings[0]
                .starts_with(&format!("{epoll}:4.1.115.Final gets no native jar on linux-aarch64 (`linux-aarch_64`)"))
        );
        assert!(found.warnings[0].contains("404 or 403"), "{found:?}");
        // The same for a mapping the user wrote: an error.
        let mine = BTreeMap::from([("linux-aarch64".to_string(), "linux-aarch_64".to_string())]);
        let written = ResolveRequest {
            natives: crate::natives::specs(&crate::natives::BUILT_IN, &[(epoll.into(), mine)]),
            ..Default::default()
        };
        let found = native_notes(&written, &new, &systems[..2]);
        assert_eq!(found.errors.len(), 1, "{found:?}");
        assert!(found.errors[0].contains("natives:"), "{found:?}");
        // `natives: {}` turns mapping off: nothing to say.
        let off = ResolveRequest {
            natives: crate::natives::specs(&crate::natives::BUILT_IN, &[(epoll.into(), BTreeMap::new())]),
            ..Default::default()
        };
        assert_eq!(native_notes(&off, &old, &systems), NativeFindings::default());
        assert_eq!(native_notes(&ResolveRequest::default(), &new, &systems), NativeFindings::default());
    }

    #[test]
    fn unknown_systems_are_config_errors() {
        let (dir, _, _) = workspace(&[("a", "{}\n")]);
        std::fs::write(
            dir.path().join("scpm-workspace.yaml"),
            "modules: ['modules/*']\ntoolchain:\n  scala: 3.9.0\nlock:\n  systems: [linux-amd64]\n  jdk: temurin\n",
        )
        .unwrap();
        let err = crate::workspace::load(dir.path()).unwrap_err().to_string();
        assert!(err.contains("unknown system `linux-amd64`") && err.contains("linux-x86_64"), "{err}");
        assert!(err.contains("`temurin` is not a JDK major version"), "{err}");
    }

    #[test]
    fn a_system_outside_the_set_needs_a_lock_without_system_specific_entries() {
        let mut lock = header(&["linux-aarch64", "linux-x86_64"], None);
        lock.boot.insert("b".into(), boot_list(&["g:a:1"]));
        let (view, note) = projection(&lock, "linux-x86_64").unwrap();
        assert_eq!((view.boot, note), (lock.boot.clone(), None));
        let (view, note) = projection(&lock, "windows-x86_64").unwrap();
        assert_eq!(view.boot["b"], boot_list(&["g:a:1"]), "the common projection");
        assert!(
            note.unwrap().contains("windows-x86_64 is not one of the lock's systems (linux-aarch64, linux-x86_64)")
        );
        let Some(Classpath::List(l)) = lock.boot.get_mut("b") else { unreachable!() };
        l.push(LockEntry {
            entry: ClasspathEntry::Artifact("g:n:1:linux-x86_64".into()),
            systems: Some(vec!["linux-x86_64".into()]),
        });
        let err = projection(&lock, "windows-x86_64").unwrap_err().to_string();
        assert!(err.contains("add windows-x86_64 to `lock.systems`"), "{err}");
        // A system in the set gets exactly its own entries.
        assert_eq!(projection(&lock, "linux-aarch64").unwrap().0.boot["b"], boot_list(&["g:a:1"]));
        assert_eq!(projection(&lock, "linux-x86_64").unwrap().0.boot["b"], boot_list(&["g:a:1", "g:n:1:linux-x86_64"]));
    }

    #[test]
    fn restores_download_only_the_host_systems_files() {
        let mut lock = header(&["linux-x86_64", "macos-aarch64"], None);
        let scoped = |k: &str, s: &str| LockEntry {
            entry: ClasspathEntry::Artifact(k.into()),
            systems: Some(vec![s.to_string()]),
        };
        let plain = |k: &str| LockEntry::plain(ClasspathEntry::Artifact(k.into()));
        lock.variants.insert(
            "a@jvm-3".into(),
            VariantLock {
                runtime_classpath: Classpath::List(vec![
                    plain("g:a:1"),
                    scoped("g:n:1:linux-x86_64", "linux-x86_64"),
                    scoped("g:n:1:osx", "macos-aarch64"),
                ]),
                test_runtime_classpath: Classpath::BySystem(
                    [
                        ("linux-x86_64".to_string(), vec![ClasspathEntry::Artifact("g:t:1".into())]),
                        ("macos-aarch64".to_string(), vec![ClasspathEntry::Artifact("g:t:2".into())]),
                    ]
                    .into(),
                ),
                ..Default::default()
            },
        );
        lock.boot
            .insert("b".into(), Classpath::List(vec![plain("g:c:1"), scoped("g:bn:1:linux-x86_64", "linux-x86_64")]));
        let keys = |host: &str, restore: RestoreSystems| -> Vec<String> {
            restore_keys(&lock, host, &restore, &mut Vec::new()).unwrap().into_iter().collect()
        };
        assert_eq!(keys("macos-aarch64", RestoreSystems::Host), ["g:a:1", "g:c:1", "g:n:1:osx", "g:t:2"]);
        assert_eq!(
            keys("linux-x86_64", RestoreSystems::Host),
            ["g:a:1", "g:bn:1:linux-x86_64", "g:c:1", "g:n:1:linux-x86_64", "g:t:1"]
        );
        assert_eq!(keys("macos-aarch64", RestoreSystems::All).len(), 7);
        assert_eq!(keys("macos-aarch64", RestoreSystems::Also(vec!["linux-x86_64".into()])).len(), 7);
        // A host outside the set is refused before anything is downloaded.
        let err = restore_keys(&lock, "windows-x86_64", &RestoreSystems::Host, &mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains("the lock has entries that differ by system"), "{err}");
        // Unless only another system is asked for (`classpath --system`, packaging for Linux).
        assert_eq!(
            keys("windows-x86_64", RestoreSystems::Only("linux-x86_64".into())),
            keys("linux-x86_64", RestoreSystems::Host)
        );
    }

    /// An up-to-date lock with several systems (written by the sidecar: `fullContext`) resolves
    /// nothing, so no resolver is asked and the install only restores, frozen or not.
    #[test]
    fn an_up_to_date_lock_with_several_systems_only_restores() {
        let (dir, _, _) = workspace(&[("a", "scala: none\n")]);
        std::fs::write(
            dir.path().join("scpm-workspace.yaml"),
            "modules: ['modules/*']\nlock:\n  systems: [linux-x86_64, macos-aarch64]\n",
        )
        .unwrap();
        let ws = crate::workspace::load(dir.path()).unwrap();
        let graph = Graph::build(&ws).unwrap();
        let (repos, _) = repositories(&ws).unwrap();
        let ctx = lock_context(&ws, &Lockfile::default(), false, Upgrade::Never).ctx;
        assert_eq!(ctx.systems.len(), 2);
        let mut lock = header(&["linux-x86_64", "macos-aarch64"], None);
        lock.boot_inputs = Some(boot_inputs_hash(&repos, &ctx));
        let boot: Vec<BootRoot> = boot_roots(JAVA_ONLY_SCALA).into_iter().chain(helper_roots()).collect();
        for b in &boot {
            lock.boot.insert(b.name.clone(), Classpath::default());
        }
        lock.boot_full_context = true;
        let v = ws.variant("a@jvm").unwrap();
        lock.variants.insert(
            v.id.clone(),
            VariantLock {
                inputs_hash: inputs_hash(&ws, &graph, v, &repos, &ctx),
                full_context: true,
                ..Default::default()
            },
        );
        lock.write(dir.path()).unwrap();
        let before = std::fs::read_to_string(dir.path().join(crate::lockfile::LOCK_FILE)).unwrap();
        for frozen in [true, false] {
            let summary = install(&ws, &graph, InstallOptions { frozen, ..Default::default() }).unwrap();
            assert!(summary.relocked.is_empty() && summary.boot_relocked.is_empty(), "{summary:?}");
            assert_eq!(summary.fetch.downloaded, 0);
        }
        assert_eq!(std::fs::read_to_string(dir.path().join(crate::lockfile::LOCK_FILE)).unwrap(), before);
    }

    /// A refused restore leaves the lock as it was: the checks run before it is written.
    #[test]
    fn a_refused_restore_writes_no_lock() {
        let (dir, ws2, graph) = workspace(&[("a", "scala: none\n")]);
        let (repos, _) = repositories(&ws2).unwrap();
        let ctx = lock_context(&ws2, &Lockfile::default(), false, Upgrade::Never).ctx;
        // An up-to-date lock whose header differs from what this install writes (no
        // `defaultSystems`), with a system-specific boot entry for another system.
        let mut lock = header(&["linux-x86_64"], None);
        lock.boot_inputs = Some(boot_inputs_hash(&repos, &ctx));
        for b in boot_roots(JAVA_ONLY_SCALA).into_iter().chain(helper_roots()) {
            lock.boot.insert(b.name, Classpath::default());
        }
        lock.boot.insert(
            "compiler-bridge@2.13.18+zinc-2.1.0".into(),
            Classpath::List(vec![LockEntry {
                entry: ClasspathEntry::Artifact("g:n:1".into()),
                systems: Some(vec!["linux-x86_64".into()]),
            }]),
        );
        lock.artifacts.insert("g:n:1".into(), ArtifactLock { repo: "central".into(), sha256: "0".into(), size: 1 });
        lock.boot_full_context = true;
        let v = ws2.variant("a@jvm").unwrap();
        lock.variants.insert(
            v.id.clone(),
            VariantLock {
                inputs_hash: inputs_hash(&ws2, &graph, v, &repos, &ctx),
                full_context: true,
                ..Default::default()
            },
        );
        lock.write(dir.path()).unwrap();
        let before = std::fs::read_to_string(dir.path().join(crate::lockfile::LOCK_FILE)).unwrap();
        let opts =
            InstallOptions { restore: RestoreSystems::Also(vec!["windows-aarch64".into()]), ..Default::default() };
        let err = install(&ws2, &graph, opts).unwrap_err().to_string();
        assert!(err.contains("is not one of the lock's systems"), "{err}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join(crate::lockfile::LOCK_FILE)).unwrap(),
            before,
            "not rewritten"
        );
    }

    #[test]
    fn frozen_runs_note_unmarked_variants() {
        let mut lock = header(&["linux-x86_64"], Some(1));
        lock.variants.insert("a@jvm-3".into(), VariantLock::default());
        lock.boot.insert("b".into(), boot_list(&["g:a:1"]));
        lock.variants.insert("b@jvm-3".into(), VariantLock { full_context: true, ..Default::default() });
        let note = unmarked_note(&lock).unwrap();
        assert!(
            note.starts_with("a@jvm-3 and the boot section were locked without the full resolution context"),
            "{note}"
        );
        lock.boot_full_context = true;
        let note = unmarked_note(&lock).unwrap();
        assert!(note.starts_with("a@jvm-3 was locked") && note.ends_with("re-locks it"), "{note}");
        lock.variants.get_mut("a@jvm-3").unwrap().full_context = true;
        assert_eq!(unmarked_note(&lock), None);
    }

    #[test]
    fn resolutions_become_locked_classpaths() {
        let art = |k: &str| ResolvedArtifact { key: k.into(), file: PathBuf::from(k), url: String::new() };
        let merged = Resolution::Merged(vec![
            (art("g:a:1"), None),
            (art("g:n:1:linux-x86_64"), Some(vec!["linux-x86_64".into()])),
        ]);
        let cp = merged.classpath(vec!["util@jvm-3".into()]);
        assert_eq!(cp.project("linux-x86_64").len(), 3);
        assert_eq!(cp.project("linux-aarch64").len(), 2);
        assert_eq!(cp.common().len(), 2, "the module and g:a:1");
        let by = Resolution::BySystem(
            [("linux-x86_64".to_string(), vec![art("g:a:1")]), ("macos-aarch64".to_string(), vec![])].into(),
        );
        let cp = by.classpath(vec!["util@jvm-3".into()]);
        assert_eq!(cp.project("macos-aarch64"), [ClasspathEntry::Module { module: "util@jvm-3".into() }]);
        assert_eq!(by.artifacts().len(), 1);
    }

    #[test]
    fn semanticdb_versions_are_published_ones() {
        assert_eq!(semanticdb_version("2.13.18"), Some("4.17.4"));
        assert_eq!(semanticdb_version("2.13.14"), Some("4.14.1"));
        assert_eq!(semanticdb_version("2.12.17"), Some("4.14.2"));
        assert_eq!(semanticdb_version("2.12.3"), None);
        assert_eq!(semanticdb_version("2.13.99"), None, "newer than the table");
        assert_eq!(semanticdb_version("3.9.0"), None);
    }

    #[test]
    fn jdk_majors() {
        assert_eq!(jdk_major("temurin:25.0.1").as_deref(), Some("25"));
        assert_eq!(jdk_major("21").as_deref(), Some("21"));
        assert_eq!(jdk_major("zulu:").as_deref(), None);
    }

    #[test]
    fn boot_roots_per_scala_version() {
        let s3 = boot_roots("3.9.0");
        assert_eq!(s3[0].roots[0], "org.scala-lang:scala3-compiler_3:3.9.0");
        assert_eq!(s3[1].roots[0], "org.scala-lang:scala3-sbt-bridge:3.9.0");
        assert_eq!(s3[1].name, "compiler-bridge@3.9.0");
        let s2 = boot_roots("2.13.18");
        assert_eq!(s2[1].roots[0], format!("org.scala-sbt:compiler-bridge_2.13:{ZINC_VERSION}"));
        assert_eq!(s2[1].name, format!("compiler-bridge@2.13.18+zinc-{ZINC_VERSION}"), "a Zinc upgrade re-resolves it");
    }

    #[test]
    fn boot_inputs_track_repositories_and_context() {
        let ctx = LockContext { systems: vec!["linux-x86_64".into()], default_systems: Some(1), jdk: "25".into() };
        let central = vec![Repo {
            id: "central".into(),
            url: repo::CENTRAL_URL.into(),
            credentials: None,
            allow_insecure_credentials: false,
            ..Default::default()
        }];
        let other = vec![Repo {
            id: "apache".into(),
            url: "https://repo.maven.apache.org/maven2/".into(),
            credentials: None,
            allow_insecure_credentials: false,
            ..Default::default()
        }];
        let base = boot_inputs_hash(&central, &ctx);
        assert_eq!(base, boot_inputs_hash(&central, &ctx));
        assert_ne!(base, boot_inputs_hash(&other, &ctx));
        assert_ne!(base, boot_inputs_hash(&central, &LockContext { jdk: "21".into(), ..ctx.clone() }));
        assert_eq!(
            base,
            boot_inputs_hash(&central, &LockContext { default_systems: None, ..ctx.clone() }),
            "where the set came from is not an input"
        );
        // `groups` are an input; without them the hash is what it was before they existed.
        let grouped = vec![Repo { groups: vec!["com.acme".into()], ..central[0].clone() }];
        assert_ne!(base, boot_inputs_hash(&grouped, &ctx));
        assert_eq!(
            repo_inputs(&central),
            [serde_json::json!(["central", repo::CENTRAL_URL])],
            "the shape locks without `groups` were hashed with"
        );
    }

    /// Loads a workspace of `modules/<name>/scpm.yaml` files on Scala 3.9.0.
    fn workspace(modules: &[(&str, &str)]) -> (tempfile::TempDir, Workspace, Graph) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("scpm-workspace.yaml"), "modules: ['modules/*']\ntoolchain:\n  scala: 3.9.0\n")
            .unwrap();
        for (name, manifest) in modules {
            let module = dir.path().join("modules").join(name);
            std::fs::create_dir_all(&module).unwrap();
            std::fs::write(module.join("scpm.yaml"), manifest).unwrap();
        }
        let ws = crate::workspace::load(dir.path()).unwrap();
        let graph = Graph::build(&ws).unwrap();
        (dir, ws, graph)
    }

    fn hash_of(modules: &[(&str, &str)], id: &str) -> String {
        let (_dir, ws, graph) = workspace(modules);
        let ctx = lock_context(&ws, &Lockfile::default(), false, Upgrade::Never).ctx;
        inputs_hash(&ws, &graph, ws.variant(id).unwrap(), &[], &ctx)
    }

    #[test]
    fn upstream_edge_changes_reach_downstream_hashes() {
        // a compile-depends on b and runtime-depends on c; b then gains a compile edge to c,
        // which moves c into a's compile closure without changing the union of a's closures.
        let a = "dependencies:\n  b: workspace:*\nruntimeDependencies:\n  c: workspace:*\n";
        let c = "dependencies:\n  org.typelevel::cats-core: 2.13.0\n";
        let before = hash_of(&[("a", a), ("b", "dependencies:\n  g:x: '1.0'\n"), ("c", c)], "a@jvm-3");
        let after = hash_of(&[("a", a), ("b", "dependencies:\n  g:x: '1.0'\n  c: workspace:*\n"), ("c", c)], "a@jvm-3");
        assert_ne!(before, after);
        let runtime = hash_of(
            &[("a", a), ("b", "dependencies:\n  g:x: '1.0'\nruntimeDependencies:\n  c: workspace:*\n"), ("c", c)],
            "a@jvm-3",
        );
        assert_ne!(after, runtime, "an upstream edge changing scope re-locks downstream");
    }

    #[test]
    fn the_spec_as_written_is_hashed() {
        // The same effective range, selected through the catalog instead of the variant.
        let plain = "dependencies:\n  g:x: ^1.0\n";
        let via_catalog = "dependencies:\n  g:x: catalog\n";
        let (dir, _, _) = workspace(&[("a", plain)]);
        std::fs::write(
            dir.path().join("scpm-workspace.yaml"),
            "modules: ['modules/*']\ntoolchain:\n  scala: 3.9.0\ncatalog:\n  g:x: ^1.0\n",
        )
        .unwrap();
        let hash = |manifest: &str| {
            std::fs::write(dir.path().join("modules/a/scpm.yaml"), manifest).unwrap();
            let ws = crate::workspace::load(dir.path()).unwrap();
            let graph = Graph::build(&ws).unwrap();
            inputs_hash(
                &ws,
                &graph,
                ws.variant("a@jvm-3").unwrap(),
                &[],
                &lock_context(&ws, &Lockfile::default(), false, Upgrade::Never).ctx,
            )
        };
        assert_ne!(hash(plain), hash(via_catalog));
    }

    #[test]
    fn a_repository_move_keeps_integrity_only_for_identical_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("x-1.jar");
        std::fs::write(&file, b"bytes").unwrap();
        let repos = vec![
            Repo {
                id: "a".into(),
                url: "https://a.example/".into(),
                credentials: None,
                allow_insecure_credentials: false,
                ..Default::default()
            },
            Repo {
                id: "b".into(),
                url: "https://b.example/".into(),
                credentials: None,
                allow_insecure_credentials: false,
                ..Default::default()
            },
        ];
        let resolved = |repo: &str| ResolvedArtifact {
            key: "g:x:1".into(),
            file: file.clone(),
            url: format!("https://{repo}.example/g/x/1/x-1.jar"),
        };
        let mut lock = Lockfile::default();
        record_artifacts(&mut lock, &[resolved("a")], &repos).unwrap();
        let locked = lock.artifacts["g:x:1"].clone();
        record_artifacts(&mut lock, &[resolved("b")], &repos).unwrap();
        assert_eq!(lock.artifacts["g:x:1"], ArtifactLock { repo: "b".into(), ..locked.clone() });

        std::fs::write(&file, b"other").unwrap();
        let err = record_artifacts(&mut lock, &[resolved("a")], &repos).unwrap_err().to_string();
        assert!(err.contains("serves different bytes"), "{err}");
        assert_eq!(lock.artifacts["g:x:1"].repo, "b", "the lock entry is unchanged");

        // `b` now points at another URL serving other bytes: the same id is no excuse.
        let moved = vec![Repo { url: "https://a.example/".into(), ..repos[1].clone() }];
        let resolved_from_a = ResolvedArtifact { url: "https://a.example/g/x/1/x-1.jar".into(), ..resolved("a") };
        let err = record_artifacts(&mut lock, [&resolved_from_a], &moved).unwrap_err().to_string();
        assert!(err.contains("serves different bytes") && err.contains("repository `b`"), "{err}");
        std::fs::write(&file, b"bytes").unwrap();
        record_artifacts(&mut lock, &[resolved_from_a], &moved).unwrap();
        assert_eq!(lock.artifacts["g:x:1"], ArtifactLock { repo: "b".into(), ..locked });
    }

    #[test]
    fn restores_try_the_hint_then_the_allowed_repositories() {
        let repo = |id: &str, groups: &[&str]| Repo {
            id: id.into(),
            url: format!("https://{id}.example/m/"),
            groups: groups.iter().map(|g| g.to_string()).collect(),
            ..Default::default()
        };
        let repos = vec![repo("central", &[]), repo("other", &[]), repo("acme", &["com.acme"])];
        let mut lock = Lockfile::default();
        let entry = |repo: &str| ArtifactLock { repo: repo.into(), sha256: "0".into(), size: 1 };
        lock.boot.insert("x".into(), boot_list(&["g:x:1", "com.acme:y:1", "g:z:1"]));
        lock.artifacts.insert("g:x:1".into(), entry("other"));
        lock.artifacts.insert("com.acme:y:1".into(), entry("central"));
        lock.artifacts.insert("g:z:1".into(), entry("removed"));
        let dir = tempfile::tempdir().unwrap();
        let items = fetch_items(&lock, &repos, &CoursierCredentials::default(), dir.path(), &mut Vec::new()).unwrap();
        let urls = |key: &str| -> Vec<String> {
            let item = items.iter().find(|i| i.key == key).unwrap();
            std::iter::once(item).chain(&item.fallbacks).map(|i| i.url.clone()).collect()
        };
        // The recorded repository first, then the others in declared order; never `acme`, whose
        // `groups` don't cover `g`.
        assert_eq!(urls("g:x:1"), ["https://other.example/m/g/x/1/x-1.jar", "https://central.example/m/g/x/1/x-1.jar"]);
        // An internal artifact is restored only from the repository its group belongs to, whatever
        // the hint says.
        assert_eq!(urls("com.acme:y:1"), ["https://acme.example/m/com/acme/y/1/y-1.jar"]);
        // A repository that is no longer configured is simply not asked.
        assert_eq!(urls("g:z:1"), ["https://central.example/m/g/z/1/z-1.jar", "https://other.example/m/g/z/1/z-1.jar"]);
        // Every repository restricted, none covering the group: an error.
        let err =
            fetch_items(&lock, &repos[2..], &CoursierCredentials::default(), dir.path(), &mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains("no repository serves group `g`"), "{err}");
    }

    #[test]
    fn another_repositorys_cached_copy_is_used_only_if_its_sha256_matches() {
        let repos: Vec<Repo> = ["central", "other"]
            .iter()
            .map(|id| Repo { id: id.to_string(), url: format!("https://{id}.example/"), ..Default::default() })
            .collect();
        let cache = tempfile::tempdir().unwrap();
        let good = cache.path().join("good");
        std::fs::write(&good, b"right").unwrap();
        let mut lock = Lockfile::default();
        lock.boot.insert("x".into(), boot_list(&["g:x:1"]));
        lock.artifacts.insert(
            "g:x:1".into(),
            ArtifactLock { repo: "central".into(), sha256: net_fetch::sha256_file(&good).unwrap(), size: 5 },
        );
        let other_copy = cache::cache_path(cache.path(), "https://other.example/g/x/1/x-1.jar", None).unwrap();
        std::fs::create_dir_all(other_copy.parent().unwrap()).unwrap();
        let first_url = |lock: &Lockfile| {
            fetch_items(lock, &repos, &CoursierCredentials::default(), cache.path(), &mut Vec::new()).unwrap()[0]
                .url
                .clone()
        };
        // Same size, other bytes: not used; the hint stays first (and is what a download asks).
        std::fs::write(&other_copy, b"wrong").unwrap();
        assert_eq!(first_url(&lock), "https://central.example/g/x/1/x-1.jar");
        std::fs::write(&other_copy, b"right").unwrap();
        assert_eq!(first_url(&lock), "https://other.example/g/x/1/x-1.jar");
    }

    #[test]
    fn fallback_verdict_is_cached_and_invalidated_on_change_or_verify() {
        use std::cell::Cell;
        use std::time::Duration;

        let repos: Vec<Repo> = ["central", "other"]
            .iter()
            .map(|id| Repo { id: id.to_string(), url: format!("https://{id}.example/"), ..Default::default() })
            .collect();
        let cache = tempfile::tempdir().unwrap();
        let good = cache.path().join("good");
        std::fs::write(&good, b"right").unwrap();
        let expected_sha = net_fetch::sha256_file(&good).unwrap();
        let mut lock = Lockfile::default();
        lock.boot.insert("x".into(), boot_list(&["g:x:1"]));
        lock.artifacts
            .insert("g:x:1".into(), ArtifactLock { repo: "central".into(), sha256: expected_sha.clone(), size: 5 });
        let other_copy = cache::cache_path(cache.path(), "https://other.example/g/x/1/x-1.jar", None).unwrap();
        std::fs::create_dir_all(other_copy.parent().unwrap()).unwrap();
        std::fs::write(&other_copy, b"right").unwrap();

        let keys: BTreeSet<String> = lock.referenced_artifacts().into_iter().map(str::to_string).collect();
        let creds = CoursierCredentials::default();
        let probe = |verify: bool| -> (net_fetch::FetchItem, usize) {
            let calls = Cell::new(0usize);
            let items = fetch::fetch_items_with_hasher(
                &lock,
                &keys,
                &repos,
                &creds,
                cache.path(),
                verify,
                &mut Vec::new(),
                |p| {
                    calls.set(calls.get() + 1);
                    net_fetch::sha256_file(p)
                },
            )
            .unwrap();
            (items.into_iter().next().unwrap(), calls.get())
        };

        // First restore hashes the fallback copy once and persists the verdict.
        let (item, calls) = probe(false);
        assert_eq!(item.url, "https://other.example/g/x/1/x-1.jar");
        assert_eq!(calls, 1);
        assert!(net_fetch::has_verdict(&other_copy));

        // Second restore skips hashing completely.
        let (item, calls) = probe(false);
        assert_eq!(item.url, "https://other.example/g/x/1/x-1.jar");
        assert_eq!(calls, 0);

        // Changing mtime with corrupt content invalidates the verdict, hashes once, rejects
        // promotion, marks the fallback copy for verification, and removes the stale verdict.
        let t0 = std::fs::metadata(&other_copy).unwrap().modified().unwrap();
        std::fs::write(&other_copy, b"wrong").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&other_copy)
            .unwrap()
            .set_modified(t0 + Duration::from_secs(2))
            .unwrap();
        let (item, calls) = probe(false);
        assert_eq!(item.url, "https://central.example/g/x/1/x-1.jar");
        assert_eq!(calls, 1);
        assert!(item.fallbacks[0].verify_cached);
        assert!(!net_fetch::has_verdict(&other_copy));

        // Restore valid content and verify once; changing size invalidates and clears the verdict.
        std::fs::write(&other_copy, b"right").unwrap();
        let (item, calls) = probe(false);
        assert_eq!((item.url.as_str(), calls), ("https://other.example/g/x/1/x-1.jar", 1));
        assert!(net_fetch::has_verdict(&other_copy));
        std::fs::write(&other_copy, b"tiny").unwrap();
        let (item, calls) = probe(false);
        assert_eq!((item.url.as_str(), calls), ("https://central.example/g/x/1/x-1.jar", 0));
        assert!(!net_fetch::has_verdict(&other_copy));

        // Restore valid content, seed verdict, then simulate silent corruption keeping `(len, mtime)`.
        std::fs::write(&other_copy, b"right").unwrap();
        let (_, calls) = probe(false);
        assert_eq!(calls, 1);
        let stamp_time = std::fs::metadata(&other_copy).unwrap().modified().unwrap();
        std::fs::write(&other_copy, b"wrong").unwrap();
        std::fs::OpenOptions::new().write(true).open(&other_copy).unwrap().set_modified(stamp_time).unwrap();
        // `--verify` bypasses the cached verdict, detects corruption, and clears the verdict.
        let (item, calls) = probe(true);
        assert_eq!(item.url, "https://central.example/g/x/1/x-1.jar");
        assert_eq!(calls, 1);
        assert!(item.fallbacks[0].verify_cached);
        assert!(!net_fetch::has_verdict(&other_copy));
    }

    #[test]
    fn an_internal_artifact_found_elsewhere_is_refused() {
        let repos = vec![
            Repo { id: "public".into(), url: "https://public.example/".into(), ..Default::default() },
            Repo {
                id: "acme".into(),
                url: "https://acme.example/".into(),
                groups: vec!["com.acme".into()],
                ..Default::default()
            },
        ];
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("x.jar");
        std::fs::write(&file, b"jar").unwrap();
        let from = |host: &str, key: &str, path: &str| ResolvedArtifact {
            key: key.into(),
            file: file.clone(),
            url: format!("https://{host}.example/{path}"),
        };
        let mut lock = Lockfile::default();
        // `cs` missed at acme and took com.acme:x from public: refused, not locked.
        let err = record_artifacts(&mut lock, &[from("public", "com.acme:x:1", "com/acme/x/1/x-1.jar")], &repos)
            .unwrap_err()
            .to_string();
        assert!(err.contains("com.acme:x:1 was found in repository `public`"), "{err}");
        assert!(err.contains("may only come from `acme`") && err.contains("dependency confusion"), "{err}");
        assert!(lock.artifacts.is_empty());
        // The other direction: an uncovered group served by a repository with `groups` (a combined
        // URL that also proxies Central) is refused too, not relabelled.
        let err = record_artifacts(&mut lock, &[from("acme", "org.x:y:1", "org/x/y/1/y-1.jar")], &repos)
            .unwrap_err()
            .to_string();
        assert!(err.contains("org.x:y:1 was served by repository `acme`"), "{err}");
        assert!(err.contains("may only come from the repositories without `groups` (`public`)"), "{err}");
        assert!(err.contains("internal-only repository URL") && err.contains("mirror of `central`"), "{err}");
        assert!(lock.artifacts.is_empty());

        // The same through a user config mirror: the mirror, one machine's setting, is to blame,
        // not the repository's URL in the workspace.
        let mirror = |url: &str| {
            Some(repo::Mirror { url: url.into(), matched: "acme".into(), allow_insecure_credentials: false })
        };
        let mirrored =
            vec![repos[0].clone(), Repo { mirror: mirror("https://nexus.example/group/"), ..repos[1].clone() }];
        let err = record_artifacts(&mut lock, &[from("nexus", "org.x:y:1", "group/org/x/y/1/y-1.jar")], &mirrored)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("served by repository `acme` through the user config mirror https://nexus.example/group/"),
            "{err}"
        );
        assert!(
            err.contains("point the mirror at an internal-only URL") && err.contains("don't mirror `acme`"),
            "{err}"
        );
        assert!(!err.contains("point `acme` at"), "the workspace URL is fine: {err}");
        let mirrored =
            vec![Repo { mirror: mirror("https://nexus.example/group/"), ..repos[0].clone() }, repos[1].clone()];
        let err =
            record_artifacts(&mut lock, &[from("nexus", "com.acme:x:1", "group/com/acme/x/1/x-1.jar")], &mirrored)
                .unwrap_err()
                .to_string();
        assert!(err.contains("found in repository `public` through the user config mirror"), "{err}");
        assert!(err.contains("dependency confusion") && err.contains("don't mirror `public` with it"), "{err}");
        assert!(lock.artifacts.is_empty());
    }

    #[test]
    fn groups_pick_repositories_by_longest_prefix() {
        let repo = |id: &str, groups: &[&str]| Repo {
            id: id.into(),
            url: format!("https://{id}.example/"),
            groups: groups.iter().map(|g| g.to_string()).collect(),
            ..Default::default()
        };
        let repos = vec![
            repo("central", &[]),
            repo("acme", &["com.acme"]),
            repo("internal", &["com.acme.internal"]),
            repo("mirror-of-internal", &["com.acme.internal", "org.x"]),
        ];
        let ids = |group: &str| -> Vec<String> {
            repo::allowed_repos(&repos, group).into_iter().map(|r| r.id.clone()).collect()
        };
        assert_eq!(ids("com.acme"), ["acme"]);
        assert_eq!(ids("com.acme.util"), ["acme"]);
        assert_eq!(ids("com.acme.internal.db"), ["internal", "mirror-of-internal"], "longest prefix; ties keep order");
        assert_eq!(ids("com.acmes"), ["central"], "prefixes end at a dot");
        assert_eq!(ids("org.x"), ["mirror-of-internal"]);
        assert_eq!(ids("org.typelevel"), ["central"]);
    }

    #[test]
    fn invalid_lock_keys_are_errors() {
        let mut lock = Lockfile::default();
        lock.boot.insert("x".into(), boot_list(&["g:..:1"]));
        lock.artifacts.insert("g:..:1".into(), ArtifactLock { repo: "central".into(), sha256: "0".into(), size: 1 });
        let repos = vec![Repo {
            id: "central".into(),
            url: repo::CENTRAL_URL.into(),
            credentials: None,
            allow_insecure_credentials: false,
            ..Default::default()
        }];
        let err =
            fetch_items(&lock, &repos, &CoursierCredentials::default(), Path::new("/c"), &mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains("invalid artifact key"), "{err}");
    }

    #[test]
    fn repo_matching_prefers_longest_prefix() {
        let repos = vec![
            Repo {
                id: "a".into(),
                url: "https://h/".into(),
                credentials: None,
                allow_insecure_credentials: false,
                ..Default::default()
            },
            Repo {
                id: "b".into(),
                url: "https://h/maven/".into(),
                credentials: None,
                allow_insecure_credentials: false,
                ..Default::default()
            },
        ];
        assert_eq!(repo_for_url(&repos, "https://h/maven/x.jar").unwrap().id, "b");
        assert_eq!(repo_for_url(&repos, "https://h/other/x.jar").unwrap().id, "a");
        assert!(repo_for_url(&repos, "https://elsewhere/x.jar").is_none());
    }

    #[test]
    fn mirror_urls_map_back_to_repository_ids() {
        let mirror =
            |url: &str| Some(repo::Mirror { url: url.into(), matched: "*".into(), allow_insecure_credentials: false });
        let repos = vec![
            Repo {
                id: "central".into(),
                url: "https://c/".into(),
                mirror: mirror("https://m/all/"),
                ..Default::default()
            },
            Repo {
                id: "acme".into(),
                url: "https://a/".into(),
                mirror: mirror("https://m/all/"),
                ..Default::default()
            },
            Repo {
                id: "own".into(),
                url: "https://o/".into(),
                mirror: mirror("https://m/all/own/"),
                ..Default::default()
            },
        ];
        assert_eq!(repo_for_url(&repos, "https://m/all/g/a/1/a-1.jar").unwrap().id, "central", "the first sharer");
        assert_eq!(repo_for_url(&repos, "https://m/all/own/g/a/1/a-1.jar").unwrap().id, "own");
        assert!(repo_for_url(&repos, "https://c/g/a/1/a-1.jar").is_none(), "not downloaded from the mirror");

        // The lock records the repository id, and the fetcher downloads from the mirror.
        let mut lock = Lockfile::default();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a-1.jar");
        std::fs::write(&file, b"jar").unwrap();
        let resolved = ResolvedArtifact { key: "g:a:1".into(), file, url: "https://m/all/own/g/a/1/a-1.jar".into() };
        record_artifacts(&mut lock, [&resolved], &repos).unwrap();
        assert_eq!(lock.artifacts["g:a:1"].repo, "own");
        lock.boot.insert("b".into(), boot_list(&["g:a:1"]));
        let items =
            fetch_items(&lock, &repos, &CoursierCredentials::default(), Path::new("/c"), &mut Vec::new()).unwrap();
        assert_eq!(items[0].url, "https://m/all/own/g/a/1/a-1.jar");
        assert_eq!(items[0].dest, Path::new("/c/https/m/all/own/g/a/1/a-1.jar"));
    }

    #[test]
    fn the_fetcher_sends_an_origins_credentials() {
        let token = repo::RepoCredentials::Bearer { token: repo::Secret::Literal("t0k".into()) };
        let repos = vec![
            Repo {
                id: "acme".into(),
                url: "https://acme.example/libs/".into(),
                credentials: Some(token),
                ..Default::default()
            },
            Repo {
                id: "central".into(),
                url: repo::CENTRAL_URL.into(),
                mirror: Some(repo::Mirror {
                    url: "https://acme.example:443/remote/".into(),
                    matched: "*".into(),
                    allow_insecure_credentials: false,
                }),
                ..Default::default()
            },
        ];
        let mut lock = Lockfile::default();
        lock.artifacts.insert("g:a:1".into(), ArtifactLock { repo: "central".into(), sha256: "0".into(), size: 1 });
        lock.boot.insert("b".into(), boot_list(&["g:a:1"]));
        let items =
            fetch_items(&lock, &repos, &CoursierCredentials::default(), Path::new("/c"), &mut Vec::new()).unwrap();
        assert_eq!(items[0].auth, Ok(Some(Auth::Bearer("t0k".into()))));
        assert!(
            items[0].dest.starts_with("/c/https/token%40acme.example%3A443/remote/"),
            "{}",
            items[0].dest.display()
        );
    }

    #[test]
    fn a_notice_keeps_the_error_it_is_added_to() {
        let failure = net_fetch::FetchFailure {
            errors: vec![net_fetch::FetchError::Proxy("HTTPS_PROXY: bad".into())],
            attempted: BTreeMap::new(),
        };
        let e = InstallError::WithNotice {
            error: Box::new(InstallError::Fetch(failure)),
            notice: "settings.xml: …".into(),
        };
        assert_eq!(e.to_string(), "HTTPS_PROXY: bad\n  note: settings.xml: …");
        let InstallError::WithNotice { error, .. } = e else { unreachable!() };
        assert!(matches!(*error, InstallError::Fetch(ref f) if f.errors.len() == 1));
    }

    #[test]
    fn relocking_through_a_shared_mirror_keeps_existing_repository_ids() {
        let mirror =
            Some(repo::Mirror { url: "https://m/all/".into(), matched: "*".into(), allow_insecure_credentials: false });
        let repos = vec![
            Repo { id: "central".into(), url: "https://c/".into(), mirror: mirror.clone(), ..Default::default() },
            Repo { id: "acme".into(), url: "https://a/".into(), mirror, ..Default::default() },
        ];
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("x-1.jar");
        std::fs::write(&file, b"jar").unwrap();
        let (size, sha256) = (3, net_fetch::sha256_file(&file).unwrap());
        // Locked without the mirror: `g:x:1` exists only in acme.
        let mut lock = Lockfile::default();
        lock.artifacts.insert("g:x:1".into(), ArtifactLock { repo: "acme".into(), sha256: sha256.clone(), size });
        lock.artifacts.insert("g:y:1".into(), ArtifactLock { repo: "central".into(), sha256: sha256.clone(), size });
        let via_mirror = |key: &str, path: &str| ResolvedArtifact {
            key: key.into(),
            file: file.clone(),
            url: format!("https://m/all/{path}"),
        };
        let resolved = [via_mirror("g:x:1", "g/x/1/x-1.jar"), via_mirror("g:y:1", "g/y/1/y-1.jar")];
        record_artifacts(&mut lock, &resolved, &repos).unwrap();
        assert_eq!(lock.artifacts["g:x:1"].repo, "acme", "a restore without the mirror still finds it");
        assert_eq!(lock.artifacts["g:y:1"].repo, "central");
        // A new artifact gets the first sharer: the id is a hint, and a restore without the
        // mirror that misses there asks the others (no lookup, no error).
        record_artifacts(&mut lock, &[via_mirror("g:z:1", "g/z/1/z-1.jar")], &repos).unwrap();
        assert_eq!(lock.artifacts["g:z:1"], ArtifactLock { repo: "central".into(), sha256: sha256.clone(), size });
        // `groups` decide among the sharers of one mirror.
        let grouped = vec![repos[0].clone(), Repo { groups: vec!["com.acme".into()], ..repos[1].clone() }];
        record_artifacts(&mut lock, &[via_mirror("com.acme:w:1", "com/acme/w/1/w-1.jar")], &grouped).unwrap();
        assert_eq!(lock.artifacts["com.acme:w:1"].repo, "acme");
        record_artifacts(&mut lock, &[via_mirror("g:v:1", "g/v/1/v-1.jar")], &grouped).unwrap();
        assert_eq!(lock.artifacts["g:v:1"].repo, "central");
        let only_acme = vec![Repo { groups: vec!["com.acme".into()], ..repos[1].clone() }];
        let err = record_artifacts(&mut lock, &[via_mirror("g:u:1", "g/u/1/u-1.jar")], &only_acme).unwrap_err();
        assert!(err.to_string().contains("no repository serves group `g`"), "{err}");
        // An id that no longer shares the mirror is re-derived.
        let unshared = vec![repos[0].clone(), Repo { mirror: None, ..repos[1].clone() }];
        record_artifacts(&mut lock, &[via_mirror("g:x:1", "g/x/1/x-1.jar")], &unshared).unwrap();
        assert_eq!(lock.artifacts["g:x:1"].repo, "central");
    }

    /// A v1 lock converts with every hash kept (design §5.4): these are the values Phase 1's
    /// code computed for this workspace with its default resolution context.
    #[test]
    fn single_system_hashes_equal_version_1s() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("scpm-workspace.yaml"),
            "modules: ['modules/*']\ntoolchain:\n  scala: 3.9.0\n  jdk: temurin:21\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("modules/a")).unwrap();
        std::fs::write(
            dir.path().join("modules/a/scpm.yaml"),
            "dependencies:\n  org.typelevel::cats-core: 2.13.0\n  g:x: ^1.0\n",
        )
        .unwrap();
        let ws = crate::workspace::load(dir.path()).unwrap();
        let graph = Graph::build(&ws).unwrap();
        let repos = vec![Repo { id: "central".into(), url: repo::CENTRAL_URL.into(), ..Default::default() }];
        // Default set 1: a single system hashes as v1's context did.
        let ctx = LockContext { systems: vec!["linux-x86_64".into()], default_systems: Some(1), jdk: "21".into() };
        assert_eq!((ctx.systems.as_slice(), ctx.jdk.as_str()), (&["linux-x86_64".to_string()][..], "21"));
        assert_eq!(
            inputs_hash(&ws, &graph, ws.variant("a@jvm-3").unwrap(), &repos, &ctx),
            "sha256:aac1e06bcd0f976d7ff803e015880b4b3de8765f9da6c27ca246e81394c1ecd3"
        );
        assert_eq!(
            boot_inputs_hash(&repos, &ctx),
            "sha256:af971f6bd121ad25ba9a2705973f9a3719646fa531bacbeff61581ea668b953d"
        );
        // Another system set is another context.
        let two = LockContext { systems: vec!["linux-x86_64".into(), "macos-aarch64".into()], ..ctx.clone() };
        assert_ne!(boot_inputs_hash(&repos, &two), boot_inputs_hash(&repos, &ctx));
    }

    #[test]
    fn install_lock_serializes_same_process_threads() {
        let dir = tempfile::tempdir().unwrap();
        let guard = acquire_install_lock(dir.path()).unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
        let root = dir.path().to_path_buf();
        let handle = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let _g = acquire_install_lock(&root).unwrap();
            acquired_tx.send(()).unwrap();
        });
        started_rx.recv().unwrap();
        assert!(
            acquired_rx.recv_timeout(std::time::Duration::from_millis(100)).is_err(),
            "second thread must wait while first thread holds the install lock"
        );
        drop(guard);
        acquired_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn frozen_install_does_not_take_or_block_on_install_lock() {
        let (dir, ws, graph) = workspace(&[("a", "scala: none\n")]);
        let (repos, _) = repositories(&ws).unwrap();
        let ctx = lock_context(&ws, &Lockfile::default(), false, Upgrade::Never).ctx;
        let sys: Vec<&str> = ctx.systems.iter().map(String::as_str).collect();
        let mut lock = header(&sys, ctx.default_systems);
        lock.boot_inputs = Some(boot_inputs_hash(&repos, &ctx));
        for b in boot_roots(JAVA_ONLY_SCALA).into_iter().chain(helper_roots()) {
            lock.boot.insert(b.name, Classpath::default());
        }
        lock.boot_full_context = true;
        let v = ws.variant("a@jvm").unwrap();
        lock.variants.insert(
            v.id.clone(),
            VariantLock {
                inputs_hash: inputs_hash(&ws, &graph, v, &repos, &ctx),
                full_context: true,
                ..Default::default()
            },
        );
        lock.write(dir.path()).unwrap();

        // A frozen install without an existing `.scpm` dir must not create `.scpm/install.lock`.
        install(&ws, &graph, InstallOptions { frozen: true, ..Default::default() }).unwrap();
        assert!(!dir.path().join(".scpm/install.lock").exists());

        // Even while a non-frozen install holds `.scpm/install.lock`, `--frozen` does not block.
        let _guard = acquire_install_lock(dir.path()).unwrap();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let res = install(&ws, &graph, InstallOptions { frozen: true, ..Default::default() });
            done_tx.send(res).unwrap();
        });
        done_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap().unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn non_frozen_install_reloads_workspace_under_lock_and_keeps_concurrent_edits() {
        let (dir, ws_old, graph_old) = workspace(&[("a", "scala: none\n"), ("b", "scala: none\n")]);
        let (repos, _) = repositories(&ws_old).unwrap();
        let ctx = lock_context(&ws_old, &Lockfile::default(), false, Upgrade::Never).ctx;
        let sys: Vec<&str> = ctx.systems.iter().map(String::as_str).collect();
        let mut lock = header(&sys, ctx.default_systems);
        lock.native_mappings = Some(crate::natives::BUILT_IN.version);
        lock.boot_inputs = Some(boot_inputs_hash(&repos, &ctx));
        for b in boot_roots(JAVA_ONLY_SCALA).into_iter().chain(helper_roots()) {
            lock.boot.insert(b.name, Classpath::default());
        }
        lock.boot_full_context = true;
        for id in ["a@jvm", "b@jvm"] {
            let v = ws_old.variant(id).unwrap();
            lock.variants.insert(
                id.into(),
                VariantLock {
                    inputs_hash: inputs_hash(&ws_old, &graph_old, v, &repos, &ctx),
                    full_context: true,
                    ..Default::default()
                },
            );
        }
        lock.write(dir.path()).unwrap();

        // Install A loaded `(ws_old, graph_old)` before a manifest edit, then waited for `.scpm/install.lock`.
        let guard = acquire_install_lock(dir.path()).unwrap();
        std::fs::write(dir.path().join("modules/b/scpm.yaml"), "scala: none\ndependencies:\n  a: workspace:*\n")
            .unwrap();
        let ws_new = crate::workspace::load(dir.path()).unwrap();
        let graph_new = Graph::build(&ws_new).unwrap();
        let b_new = ws_new.variant("b@jvm").unwrap();
        let new_hash = inputs_hash(&ws_new, &graph_new, b_new, &repos, &ctx);
        lock.variants.insert(
            "b@jvm".into(),
            VariantLock {
                specifiers: [("a".into(), Specifier { spec: "workspace:*".into(), version: None })].into(),
                inputs_hash: new_hash.clone(),
                full_context: true,
                compile_classpath: Classpath::plain([ClasspathEntry::Module { module: "a@jvm".into() }]),
                runtime_classpath: Classpath::plain([ClasspathEntry::Module { module: "a@jvm".into() }]),
                test_compile_classpath: Classpath::plain([ClasspathEntry::Module { module: "a@jvm".into() }]),
                test_runtime_classpath: Classpath::plain([ClasspathEntry::Module { module: "a@jvm".into() }]),
                ..Default::default()
            },
        );
        lock.write(dir.path()).unwrap();

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            let res = install(&ws_old, &graph_old, InstallOptions { frozen: false, ..Default::default() });
            done_tx.send(res).unwrap();
        });
        started_rx.recv().unwrap();
        assert!(
            done_rx.recv_timeout(std::time::Duration::from_millis(100)).is_err(),
            "stale-snapshot install must wait on the install lock"
        );
        drop(guard);

        let summary = done_rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap().unwrap();
        handle.join().unwrap();
        assert!(summary.relocked.is_empty(), "reloaded workspace already matches the lock: {summary:?}");
        let final_lock = Lockfile::read(dir.path()).unwrap().unwrap();
        assert_eq!(final_lock.variants["b@jvm"].inputs_hash, new_hash);
        assert!(final_lock.variants["b@jvm"].specifiers.contains_key("a"));
    }
}
