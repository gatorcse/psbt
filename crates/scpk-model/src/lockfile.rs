//! `scpk-lock.yaml` (design §5.4).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::workspace::Scope;

pub const LOCK_FILE: &str = "scpk-lock.yaml";
/// Default for new workspaces. Version 2 is opt-in and retained across edits.
pub const LOCKFILE_VERSION: u32 = 1;
pub const GRAPH_LOCK_VERSION: u32 = 2;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Lockfile {
    pub lockfile_version: u32,
    /// The system set (sorted): every classpath is locked for each of these (design §5.4, "Systems").
    pub systems: Vec<String>,
    /// The version of scpk's default set the header came from; absent when `lock.systems` set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_systems: Option<u32>,
    /// The built-in native mapping table this lock was written with (updated on re-lock).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_mappings: Option<u32>,
    /// The JDK major version profiles are activated for (`lock.jdk`).
    pub jdk: String,
    /// sha256 over what boot resolutions depend on (repositories, system set, JDK); when it
    /// changes every boot entry is re-resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_inputs: Option<String>,
    /// Closures needed before a JVM starts: compiler, bridge, worker, tools.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub boot: BTreeMap<String, Classpath>,
    #[serde(default)]
    pub variants: BTreeMap<String, VariantLock>,
    #[serde(default)]
    pub artifacts: BTreeMap<String, ArtifactLock>,
    /// Shared Rustier evidence. scpk-resolve owns validation and reconstruction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graphs: Option<std::sync::Arc<serde_yaml_ng::Value>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VariantLock {
    pub inputs_hash: String,
    pub compile_classpath: Classpath,
    pub runtime_classpath: Classpath,
    pub test_compile_classpath: Classpath,
    pub test_runtime_classpath: Classpath,
    #[serde(default, skip_serializing_if = "Classpath::is_empty")]
    pub compiler_plugins: Classpath,
}

impl VariantLock {
    /// The four classpaths and the compiler plugins.
    pub fn classpaths(&self) -> [&Classpath; 5] {
        [
            &self.compile_classpath,
            &self.runtime_classpath,
            &self.test_compile_classpath,
            &self.test_runtime_classpath,
            &self.compiler_plugins,
        ]
    }

    fn classpaths_mut(&mut self) -> [&mut Classpath; 5] {
        [
            &mut self.compile_classpath,
            &mut self.runtime_classpath,
            &mut self.test_compile_classpath,
            &mut self.test_runtime_classpath,
            &mut self.compiler_plugins,
        ]
    }
}

/// The four locked classpaths of a variant (design §5.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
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
    pub fn own_scopes(self) -> &'static [Scope] {
        match self {
            ClasspathKind::Compile => &[Scope::Compile, Scope::Provided],
            ClasspathKind::Runtime => &[Scope::Compile, Scope::Runtime],
            ClasspathKind::TestCompile => &[Scope::Compile, Scope::Provided, Scope::Test],
            ClasspathKind::TestRuntime => &[Scope::Compile, Scope::Runtime, Scope::Provided, Scope::Test],
        }
    }

    /// Scopes an upstream module contributes (never its provided or test dependencies).
    pub fn upstream_scopes(self) -> &'static [Scope] {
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

    /// The selected system's entries in resolver order. A raw variant must be projected first.
    pub fn entries(self, variant: ProjectedVariant<'_>) -> Vec<&ClasspathEntry> {
        self.classpath(variant.0).common()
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

impl FromStr for ClasspathKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL.into_iter().find(|k| k.name() == s).ok_or_else(|| {
            format!("unknown classpath kind `{s}` (expected compile, runtime, test-compile or test-runtime)")
        })
    }
}

/// An artifact key, or a reference to an upstream workspace variant.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum ClasspathEntry {
    Artifact(String),
    Module {
        module: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        test: bool,
    },
}

/// A classpath entry and, when it isn't on every system of the lock, the systems it is on.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LockEntry {
    pub entry: ClasspathEntry,
    /// `None`: on every system. Otherwise sorted.
    pub systems: Option<Vec<String>>,
}

impl LockEntry {
    pub fn plain(entry: ClasspathEntry) -> LockEntry {
        LockEntry { entry, systems: None }
    }

    /// An entry on `systems` (sorted and de-duplicated here), or on every system for `None`.
    /// Workspace modules are on every system, so only artifacts may name systems.
    pub fn new(entry: ClasspathEntry, systems: Option<Vec<String>>) -> LockEntry {
        debug_assert!(
            systems.is_none() || matches!(entry, ClasspathEntry::Artifact(_)),
            "a workspace module is on every system: {entry:?}"
        );
        LockEntry { entry, systems: systems.map(crate::system::normalized) }
    }

    pub fn applies_to(&self, system: &str) -> bool {
        self.systems.as_ref().is_none_or(|s| s.iter().any(|x| x == system))
    }
}

/// A locked classpath (design §5.4, "Lock format"): one ordered list whose entries carry
/// `systems` when they aren't on every system, or, only when the per-system orders can't be
/// merged into one, a list per system.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(from = "ClasspathRepr", into = "ClasspathRepr")]
pub enum Classpath {
    List(Vec<LockEntry>),
    BySystem(BTreeMap<String, Vec<ClasspathEntry>>),
}

impl Default for Classpath {
    fn default() -> Self {
        Classpath::List(Vec::new())
    }
}

impl Classpath {
    /// A classpath that is the same on every system.
    pub fn plain(entries: impl IntoIterator<Item = ClasspathEntry>) -> Classpath {
        Classpath::List(entries.into_iter().map(LockEntry::plain).collect())
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Classpath::List(l) => l.is_empty(),
            Classpath::BySystem(m) => m.values().all(Vec::is_empty),
        }
    }

    /// The entries on every system, in order. On a projection ([`Lockfile::project`], which is
    /// what `install::ensure` returns) that is the whole classpath.
    pub fn common(&self) -> Vec<&ClasspathEntry> {
        match self {
            Classpath::List(l) => l.iter().filter(|e| e.systems.is_none()).map(|e| &e.entry).collect(),
            Classpath::BySystem(_) => Vec::new(),
        }
    }

    /// One system's classpath: the entries without `systems` or listing it, in list order.
    pub fn project(&self, system: &str) -> Vec<ClasspathEntry> {
        match self {
            Classpath::List(l) => l.iter().filter(|e| e.applies_to(system)).map(|e| e.entry.clone()).collect(),
            Classpath::BySystem(m) => m.get(system).cloned().unwrap_or_default(),
        }
    }

    /// Whether any entry is on only some systems.
    pub fn is_system_specific(&self) -> bool {
        match self {
            Classpath::List(l) => l.iter().any(|e| e.systems.is_some()),
            Classpath::BySystem(_) => true,
        }
    }

    /// Every entry of every system.
    pub fn all_entries(&self) -> Vec<&ClasspathEntry> {
        match self {
            Classpath::List(l) => l.iter().map(|e| &e.entry).collect(),
            Classpath::BySystem(m) => m.values().flatten().collect(),
        }
    }

    /// Artifact keys of every system.
    pub fn artifact_keys(&self) -> impl Iterator<Item = &str> {
        self.all_entries().into_iter().filter_map(|e| match e {
            ClasspathEntry::Artifact(k) => Some(k.as_str()),
            ClasspathEntry::Module { .. } => None,
        })
    }
}

/// How a classpath is written: a list, or `{bySystem: {<system>: [...]}}`.
#[derive(Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
enum ClasspathRepr {
    List(Vec<EntryRepr>),
    BySystem(BySystemRepr),
}

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BySystemRepr {
    by_system: BTreeMap<String, Vec<ClasspathEntry>>,
}

/// An entry as written: a plain key, `{module}`, or `{artifact, systems}`.
#[derive(Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
enum EntryRepr {
    Artifact(String),
    Module(ModuleRepr),
    Scoped(ScopedRepr),
}

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ModuleRepr {
    module: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    test: bool,
}

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ScopedRepr {
    artifact: String,
    systems: Vec<String>,
}

impl From<ClasspathRepr> for Classpath {
    fn from(r: ClasspathRepr) -> Self {
        match r {
            ClasspathRepr::List(l) => Classpath::List(
                l.into_iter()
                    .map(|e| match e {
                        EntryRepr::Artifact(k) => LockEntry::plain(ClasspathEntry::Artifact(k)),
                        EntryRepr::Module(m) => {
                            LockEntry::plain(ClasspathEntry::Module { module: m.module, test: m.test })
                        }
                        EntryRepr::Scoped(s) => LockEntry::new(ClasspathEntry::Artifact(s.artifact), Some(s.systems)),
                    })
                    .collect(),
            ),
            ClasspathRepr::BySystem(b) => Classpath::BySystem(b.by_system),
        }
    }
}

impl From<Classpath> for ClasspathRepr {
    fn from(c: Classpath) -> Self {
        match c {
            Classpath::List(l) => ClasspathRepr::List(
                l.into_iter()
                    .map(|e| match (e.entry, e.systems) {
                        (ClasspathEntry::Artifact(k), None) => EntryRepr::Artifact(k),
                        (ClasspathEntry::Artifact(k), Some(systems)) => {
                            EntryRepr::Scoped(ScopedRepr { artifact: k, systems })
                        }
                        // Workspace modules are on every system (`LockEntry::new` checks).
                        (ClasspathEntry::Module { module, test }, systems) => {
                            debug_assert!(systems.is_none(), "module {module} with systems");
                            EntryRepr::Module(ModuleRepr { module, test })
                        }
                    })
                    .collect(),
            ),
            Classpath::BySystem(by_system) => ClasspathRepr::BySystem(BySystemRepr { by_system }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactLock {
    /// Repository id from the workspace config (never a mirror).
    pub repo: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum LockError {
    #[error("cannot read {LOCK_FILE}: {0}")]
    Io(#[from] std::io::Error),
    #[error("{LOCK_FILE} is invalid: {0}")]
    Parse(String),
    #[error("{LOCK_FILE} contains merge conflict markers (line {0})")]
    Conflict(usize),
    #[error(
        "{LOCK_FILE} has lockfileVersion {0}; this scpk understands versions {LOCKFILE_VERSION} and {GRAPH_LOCK_VERSION}"
    )]
    Version(u32),
    // Don't let recovery of corrupt v1 files downgrade graph locks or future formats.
    #[error("{LOCK_FILE} has invalid dependency graphs: {0}")]
    Graphs(String),
    #[error("cannot write {}: {source}", .path.display())]
    Write { path: std::path::PathBuf, source: std::io::Error },
}

impl LockError {
    /// A lock that can't be used as it is, but can be rebuilt by re-locking from scratch.
    pub fn is_corrupt(&self) -> bool {
        matches!(self, LockError::Parse(_) | LockError::Conflict(_))
    }
}

/// Exact bytes on either side of a successful write. A missing previous file is distinct
/// from an empty file. This is only held in memory for rollback.
pub struct LockfileChange {
    pub previous: Option<Vec<u8>>,
    pub written: Vec<u8>,
}

impl Lockfile {
    /// Reads the lockfile at `root`, or `None` if there is none.
    pub fn read(root: &Path) -> Result<Option<Lockfile>, LockError> {
        let path = root.join(LOCK_FILE);
        let text = match fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        Lockfile::parse(&text).map(Some)
    }

    pub fn parse(text: &str) -> Result<Lockfile, LockError> {
        let conflict = text.lines().position(|l| {
            l.starts_with("<<<<<<< ") || l == "=======" || l.starts_with(">>>>>>> ") || l.starts_with("||||||| ")
        });
        // The version first, leniently: a newer format may add fields this version's strict
        // schema rejects, and such a lock must not be mistaken for a corrupt (rebuildable) one.
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Header {
            lockfile_version: Option<u32>,
        }
        let version = match serde_yaml_ng::from_str::<Header>(text) {
            Ok(Header { lockfile_version: Some(version) }) => version,
            // A syntax error or conflict later in a generated lock can prevent
            // even a lenient header parse. Preserve the newest declared format.
            _ => text
                .lines()
                .filter(|line| line.starts_with("lockfileVersion:"))
                .filter_map(|line| serde_yaml_ng::from_str::<Header>(line).ok()?.lockfile_version)
                .max()
                .unwrap_or(LOCKFILE_VERSION),
        };
        if let Some(line) = conflict {
            let err = LockError::Conflict(line + 1);
            return Err(match version {
                LOCKFILE_VERSION => err,
                GRAPH_LOCK_VERSION => LockError::Graphs(err.to_string()),
                other => LockError::Version(other),
            });
        }
        let parse_err = |e: serde_yaml_ng::Error| LockError::Parse(e.to_string());
        match version {
            LOCKFILE_VERSION | GRAPH_LOCK_VERSION => {
                let lock: Lockfile = serde_yaml_ng::from_str(text).map_err(|e| {
                    if version == GRAPH_LOCK_VERSION { LockError::Graphs(e.to_string()) } else { parse_err(e) }
                })?;
                if lock.lockfile_version != version {
                    return Err(LockError::Version(lock.lockfile_version));
                }
                match (version, lock.graphs.as_deref()) {
                    (LOCKFILE_VERSION, None) => {}
                    (GRAPH_LOCK_VERSION, Some(serde_yaml_ng::Value::Mapping(_))) => {}
                    _ => return Err(LockError::Graphs("expected a graphs mapping only in lockfileVersion 2".into())),
                }
                Ok(lock)
            }
            other => Err(LockError::Version(other)),
        }
    }

    pub fn to_yaml(&self) -> String {
        let body = serde_yaml_ng::to_string(self).expect("lockfile serializes");
        format!("# Generated by scpk. Do not edit by hand; run `scpk install`.\n{body}")
    }

    /// Writes the lockfile if its content changed. Returns whether it was written.
    pub fn write(&self, root: &Path) -> Result<bool, LockError> {
        Ok(self.write_tracking(root)?.is_some())
    }

    /// Keep the bytes compared and written here so callers never have to infer the
    /// result from a second read that might already reflect somebody else's save.
    pub fn write_tracking(&self, root: &Path) -> Result<Option<LockfileChange>, LockError> {
        let written = self.to_yaml().into_bytes();
        let previous = match fs::read(root.join(LOCK_FILE)) {
            Ok(old) if old == written => return Ok(None),
            Ok(old) => Some(old),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        write_lock_bytes(root, &written)?;
        Ok(Some(LockfileChange { previous, written }))
    }

    fn classpaths(&self) -> impl Iterator<Item = &Classpath> {
        self.boot.values().chain(self.variants.values().flat_map(|v| v.classpaths()))
    }

    /// Every artifact key referenced by a variant or the boot section, on any system.
    pub fn referenced_artifacts(&self) -> BTreeSet<&str> {
        self.classpaths().flat_map(Classpath::artifact_keys).collect()
    }

    /// Whether any classpath or boot entry is on only some systems.
    pub fn has_system_specific_entries(&self) -> bool {
        self.classpaths().any(Classpath::is_system_specific)
    }

    /// The lock as `system` sees it: every classpath and boot entry is that system's projection,
    /// with no conditions left. Outside the set only a common-only lock is safe to use.
    pub fn project(&self, system: &str) -> Option<ProjectedLock> {
        if !self.systems.iter().any(|s| s == system) && self.has_system_specific_entries() {
            return None;
        }
        let mut lock = self.clone();
        // Only the universal lock can carry evidence for other systems.
        lock.graphs = None;
        let project = |c: &mut Classpath| *c = Classpath::plain(c.project(system));
        lock.boot.values_mut().for_each(project);
        for v in lock.variants.values_mut() {
            v.classpaths_mut().into_iter().for_each(project);
        }
        Some(ProjectedLock { system: system.to_owned(), lock })
    }

    /// Drops artifacts that nothing references any more.
    pub fn prune(&mut self) {
        let used: BTreeSet<String> = self.referenced_artifacts().into_iter().map(str::to_string).collect();
        self.artifacts.retain(|k, _| used.contains(k));
    }
}

/// Read-only classpaths for a single, checked system. Unlike the universal lock this
/// cannot be written to disk, changed after projection, or projected a second time.
#[derive(Debug, Clone)]
pub struct ProjectedLock {
    system: String,
    lock: Lockfile,
}

impl ProjectedLock {
    pub fn system(&self) -> &str {
        &self.system
    }

    pub fn jdk(&self) -> &str {
        &self.lock.jdk
    }

    pub fn variant(&self, id: &str) -> Option<ProjectedVariant<'_>> {
        self.lock.variants.get(id).map(ProjectedVariant)
    }

    pub fn boot(&self, name: &str) -> Option<&Classpath> {
        self.lock.boot.get(name)
    }

    pub fn referenced_artifacts(&self) -> BTreeSet<&str> {
        self.lock.referenced_artifacts()
    }

    pub fn artifact(&self, key: &str) -> Option<&ArtifactLock> {
        self.lock.artifacts.get(key)
    }
}

/// A variant from a checked projection, also used in BSP target signatures.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(transparent)]
pub struct ProjectedVariant<'a>(&'a VariantLock);

impl<'a> ProjectedVariant<'a> {
    pub fn compiler_plugins(self) -> Vec<&'a ClasspathEntry> {
        self.0.compiler_plugins.common()
    }
}

/// Specification for a boot dependency closure locked under [`Lockfile::boot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootSpec {
    pub name: String,
    pub roots: Vec<String>,
    pub transitive: bool,
    /// Human-readable description shown in `--frozen` stale-lock errors (defaults to `name`).
    pub frozen_label: Option<String>,
}

/// Boot entry name for a JVM helper: keyed by a hash of its dependency list, so changing the
/// list (a new scpk version) re-locks it.
pub fn helper_boot_name(helper: &str, deps: &str) -> String {
    format!("{helper}@{}", &scpk_fs::fs_util::sha256_hex(deps.as_bytes())[..12])
}

/// Atomically writes `bytes` to `scpk-lock.yaml` in `root` via a same-directory temporary file.
pub fn write_lock_bytes(root: &Path, bytes: &[u8]) -> Result<(), LockError> {
    let path = root.join(LOCK_FILE);
    scpk_fs::fs_util::atomic_write_with(
        &path,
        bytes,
        scpk_fs::fs_util::AtomicWriteOptions { sync: true, ..Default::default() },
    )
    .map_err(|source| LockError::Write { path, source })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> Lockfile {
        Lockfile {
            lockfile_version: LOCKFILE_VERSION,
            systems: vec!["linux-x86_64".into()],
            jdk: "25".into(),
            ..Default::default()
        }
    }

    #[test]
    fn round_trips_through_yaml() {
        let mut lock = header();
        lock.variants.insert(
            "core@jvm-3".into(),
            VariantLock {
                inputs_hash: "sha256:abc".into(),
                compile_classpath: Classpath::plain([
                    ClasspathEntry::Module { module: "util@jvm-3".into(), test: false },
                    ClasspathEntry::Artifact("org.typelevel:cats-core_3:2.13.0".into()),
                ]),
                test_compile_classpath: Classpath::plain([
                    ClasspathEntry::Module { module: "util@jvm-3".into(), test: true },
                    ClasspathEntry::Module { module: "util@jvm-3".into(), test: false },
                ]),
                ..Default::default()
            },
        );
        lock.artifacts.insert(
            "org.typelevel:cats-core_3:2.13.0".into(),
            ArtifactLock { repo: "central".into(), sha256: "00".into(), size: 1 },
        );
        let yaml = lock.to_yaml();
        assert!(yaml.contains("- module: util@jvm-3\n"), "{yaml}");
        assert!(yaml.contains("test: true"), "{yaml}");
        assert!(!yaml.contains("compilerPlugins"), "{yaml}");
        let back = Lockfile::parse(&yaml).unwrap();
        assert_eq!(back, lock);
        assert_eq!(
            back.referenced_artifacts().into_iter().collect::<Vec<_>>(),
            vec!["org.typelevel:cats-core_3:2.13.0"]
        );
    }

    /// The lock format of design §5.4: plain strings for entries on every system, `{artifact,
    /// systems}` for the others, and `bySystem` replacing a whole classpath.
    #[test]
    fn system_specific_entries_and_projections() {
        let yaml = "lockfileVersion: 1
systems: [linux-aarch64, linux-x86_64, macos-aarch64]
nativeMappings: 1
jdk: '25'
boot:
  b: [g:common:1, {artifact: 'g:n:1:linux-x86_64', systems: [linux-x86_64]}]
variants:
  server@jvm-3:
    inputsHash: sha256:x
    compileClasspath:
      - module: util@jvm-3
      - g:common:1
      - {artifact: 'g:n:1:linux-aarch_64', systems: [linux-aarch64]}
      - {artifact: 'g:n:1:linux-x86_64', systems: [linux-x86_64]}
    runtimeClasspath:
      bySystem:
        linux-aarch64: [g:a:1, g:b:1]
        linux-x86_64: [g:b:1, g:a:1]
        macos-aarch64: [g:a:1]
    testCompileClasspath: []
    testRuntimeClasspath: []
";
        let lock = Lockfile::parse(yaml).unwrap();
        assert!(lock.has_system_specific_entries());
        let v = &lock.variants["server@jvm-3"];
        let keys = |l: Vec<ClasspathEntry>| -> Vec<String> {
            l.into_iter()
                .map(|e| match e {
                    ClasspathEntry::Artifact(k) => k,
                    ClasspathEntry::Module { module, test: true } => format!("module:{module}:test"),
                    ClasspathEntry::Module { module, test: false } => format!("module:{module}"),
                })
                .collect()
        };
        assert_eq!(
            keys(v.compile_classpath.project("linux-x86_64")),
            ["module:util@jvm-3", "g:common:1", "g:n:1:linux-x86_64"]
        );
        assert_eq!(keys(v.compile_classpath.project("macos-aarch64")), ["module:util@jvm-3", "g:common:1"]);
        assert_eq!(keys(v.runtime_classpath.project("linux-x86_64")), ["g:b:1", "g:a:1"]);
        assert_eq!(keys(v.runtime_classpath.project("windows-x86_64")), Vec::<String>::new());
        let projected = lock.project("linux-aarch64").unwrap();
        assert_eq!(projected.system(), "linux-aarch64");
        assert!(!projected.lock.has_system_specific_entries());
        assert!(lock.project("windows-x86_64").is_none());
        assert_eq!(
            projected.referenced_artifacts().into_iter().collect::<Vec<_>>(),
            ["g:a:1", "g:b:1", "g:common:1", "g:n:1:linux-aarch_64"]
        );
        // Written back exactly as read.
        let again = Lockfile::parse(&lock.to_yaml()).unwrap();
        assert_eq!(again, lock);
        assert!(lock.to_yaml().contains("bySystem:"));
    }

    #[test]
    fn entry_systems_are_normalized() {
        let cp: Classpath =
            serde_yaml_ng::from_str("[{artifact: 'g:a:1', systems: [macos-aarch64, linux-x86_64, macos-aarch64]}]")
                .unwrap();
        let Classpath::List(l) = &cp else { unreachable!() };
        assert_eq!(l[0].systems.as_deref(), Some(&["linux-x86_64".to_string(), "macos-aarch64".to_string()][..]));
        let built = LockEntry::new(ClasspathEntry::Artifact("g:a:1".into()), Some(vec!["b".into(), "a".into()]));
        assert_eq!(built.systems, Some(vec!["a".to_string(), "b".to_string()]));
    }

    #[test]
    #[should_panic(expected = "a workspace module is on every system")]
    #[cfg(debug_assertions)]
    fn modules_carry_no_systems() {
        LockEntry::new(
            ClasspathEntry::Module { module: "a@jvm".into(), test: false },
            Some(vec!["linux-x86_64".into()]),
        );
    }

    #[test]
    fn conflicts_and_garbage_are_corrupt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(LOCK_FILE);
        fs::write(&path, "lockfileVersion: 1\n<<<<<<< HEAD\nvariants: {}\n=======\nvariants: {}\n>>>>>>> main\n")
            .unwrap();
        let err = Lockfile::read(dir.path()).unwrap_err();
        assert!(matches!(err, LockError::Conflict(2)) && err.is_corrupt(), "{err}");
        fs::write(&path, "lockfileVersion: [").unwrap();
        assert!(Lockfile::read(dir.path()).unwrap_err().is_corrupt());
        fs::write(&path, "lockfileVersion: 99\nsystems: [linux-x86_64]\njdk: '25'\n").unwrap();
        assert!(!Lockfile::read(dir.path()).unwrap_err().is_corrupt());
        // A newer format with fields this version doesn't know is a version error, not corruption.
        fs::write(&path, "lockfileVersion: 3\nsystems: [linux-x86_64]\njdk: '25'\nnewField: {}\n").unwrap();
        let err = Lockfile::read(dir.path()).unwrap_err();
        assert!(matches!(err, LockError::Version(3)) && !err.is_corrupt(), "{err}");
        // An unknown field in a v1 lock is still corruption.
        fs::write(&path, "lockfileVersion: 1\nsystems: [linux-x86_64]\njdk: '25'\nnewField: {}\n").unwrap();
        assert!(Lockfile::read(dir.path()).unwrap_err().is_corrupt());
    }

    #[test]
    fn writes_are_atomic_and_report_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let lock = header();
        assert!(lock.write(dir.path()).unwrap());
        assert!(!lock.write(dir.path()).unwrap(), "unchanged content is not rewritten");
        let names: Vec<_> = fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, [LOCK_FILE], "no temporary files are left behind");
        let missing = dir.path().join("missing");
        let err = lock.write(&missing).unwrap_err().to_string();
        assert!(err.starts_with("cannot write") && err.contains("missing"), "{err}");
    }

    #[test]
    fn classpath_kind_parses_and_selects_scopes_and_classpaths() {
        for kind in ClasspathKind::ALL {
            assert_eq!(kind.name().parse::<ClasspathKind>().unwrap(), kind);
        }
        assert!("bogus".parse::<ClasspathKind>().is_err());
        assert!("Compile".parse::<ClasspathKind>().is_err());

        assert_eq!(ClasspathKind::Compile.own_scopes(), &[Scope::Compile, Scope::Provided]);
        assert_eq!(ClasspathKind::Runtime.own_scopes(), &[Scope::Compile, Scope::Runtime]);
        assert_eq!(ClasspathKind::TestCompile.own_scopes(), &[Scope::Compile, Scope::Provided, Scope::Test]);
        assert_eq!(
            ClasspathKind::TestRuntime.own_scopes(),
            &[Scope::Compile, Scope::Runtime, Scope::Provided, Scope::Test]
        );
        assert_eq!(ClasspathKind::Compile.upstream_scopes(), &[Scope::Compile]);
        assert_eq!(ClasspathKind::TestCompile.upstream_scopes(), &[Scope::Compile]);
        assert_eq!(ClasspathKind::Runtime.upstream_scopes(), &[Scope::Compile, Scope::Runtime]);
        assert_eq!(ClasspathKind::TestRuntime.upstream_scopes(), &[Scope::Compile, Scope::Runtime]);

        let entry = |name: &str| ClasspathEntry::Artifact(name.into());
        let vlock = VariantLock {
            inputs_hash: "sha256:x".into(),
            compile_classpath: Classpath::plain([entry("c")]),
            runtime_classpath: Classpath::plain([entry("r")]),
            test_compile_classpath: Classpath::plain([entry("tc")]),
            test_runtime_classpath: Classpath::plain([entry("tr")]),
            ..Default::default()
        };
        let vlock = ProjectedVariant(&vlock);
        assert_eq!(ClasspathKind::Compile.entries(vlock), vec![&entry("c")]);
        assert_eq!(ClasspathKind::Runtime.entries(vlock), vec![&entry("r")]);
        assert_eq!(ClasspathKind::TestCompile.entries(vlock), vec![&entry("tc")]);
        assert_eq!(ClasspathKind::TestRuntime.entries(vlock), vec![&entry("tr")]);
    }
}
