//! Clap argument definitions for `scpk`.

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(name = "scpk", version, about = "A fast, package-manager-first workspace tool for Scala")]
pub(super) struct Cli {
    /// Run as if started in this directory.
    #[arg(short = 'C', long = "dir", global = true, value_name = "DIR")]
    pub(super) dir: Option<PathBuf>,
    /// Machine-readable JSON output (including errors).
    #[arg(long, global = true)]
    pub(super) json: bool,
    /// Don't use the shared compile daemon; run a worker for this command only (also
    /// `SCPK_NO_DAEMON=1`; always the case in CI).
    #[arg(long, global = true)]
    pub(super) no_daemon: bool,
    /// Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`,
    /// `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`.
    #[arg(short = 'F', long = "filter", global = true, value_name = "SELECTOR")]
    pub(super) filter: Vec<String>,
    #[command(subcommand)]
    pub(super) command: Command,
}

#[derive(Debug, clap::Args)]
pub(super) struct UpdateArgs {
    /// Target one version owner from `scpk deps --json` (requires --from and --to).
    #[arg(long)]
    pub(super) id: Option<String>,
    /// Expected current version of the targeted declaration.
    #[arg(long)]
    pub(super) from: Option<String>,
    /// New exact version of the targeted declaration.
    #[arg(long)]
    pub(super) to: Option<String>,
    /// Read a JSON array of {id, from, to} pins from a file relative to -C.
    #[arg(long, value_name = "FILE")]
    pub(super) batch: Option<PathBuf>,
    /// Mix automatic updates (`org::name`) and exact pins (`org::name:version`). Omit to update all.
    #[arg(value_name = "DEP")]
    pub(super) dependencies: Vec<String>,
    /// Allow breaking/major updates beyond `versionScheme` compatibility bounds.
    #[arg(long)]
    pub(super) latest: bool,
    /// Include pre-release candidate versions (`-RC`, `-M`, `-alpha`, `-beta`).
    #[arg(long)]
    pub(super) pre: bool,
    /// Fallback when the current POM omits `info.versionScheme` (default `early-semver`).
    #[arg(long, value_enum, value_name = "SCHEME")]
    pub(super) scheme: Option<VersionSchemeArg>,
    /// Edit manifests without re-locking or downloading artifacts.
    #[arg(long)]
    pub(super) no_install: bool,
    /// Show planned updates without writing any files.
    #[arg(long)]
    pub(super) dry_run: bool,
}

#[derive(Debug, clap::Args)]
pub(super) struct TestArgs {
    /// Module names or variant ids; shorthand for `-F`.
    pub(super) targets: Vec<String>,
    /// Only suites whose fully qualified name matches this glob (repeatable).
    #[arg(long = "suite", value_name = "GLOB")]
    pub(super) suites: Vec<String>,
    /// Only test cases with this name (repeatable).
    #[arg(short = 't', long = "test", value_name = "NAME")]
    pub(super) tests: Vec<String>,
    /// Maximum number of test suites to run concurrently inside each test JVM
    /// (overrides `testParallelism` in `scpk.yaml`; default 1, forced to 1 under `--debug`).
    #[arg(long = "suite-parallelism", value_name = "N", value_parser = clap::value_parser!(u32).range(1..=(i32::MAX as i64)))]
    pub(super) suite_parallelism: Option<u32>,
    /// Kill a variant's test JVM after this many seconds (0: never; default 1800, or disabled under --debug).
    #[arg(long, value_name = "SECS")]
    pub(super) timeout: Option<u64>,
    /// Extra JVM option passed to the test JVM (repeatable).
    #[arg(long = "jvm-opt", value_name = "OPT", allow_hyphen_values = true)]
    pub(super) jvm_opts: Vec<String>,
    /// Start the test JVM with a JDWP debug agent suspended on PORT (default 5005, or 0 for an ephemeral port).
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "5005", value_name = "PORT")]
    pub(super) debug: Option<u16>,
    /// Print the test runner launch command after compiling instead of running tests
    /// (`--timeout` is accepted and ignored since no test JVM is spawned).
    #[arg(long)]
    pub(super) print_command: bool,
    /// Fail if the lockfile is out of date instead of updating it (default when CI=true).
    #[arg(long)]
    pub(super) frozen: bool,
    /// Extra arguments passed through to the test framework (after `--`, e.g. `-- -o '*pattern*'`).
    #[arg(last = true, value_name = "ARG")]
    pub(super) framework_args: Vec<String>,
}

#[derive(Debug, clap::Args)]
pub(super) struct RunArgs {
    /// Variant id or a module with a single variant; may be left out when there is only one
    /// module.
    pub(super) target: Option<String>,
    /// Main class (default: the module's `mainClass`).
    #[arg(long)]
    pub(super) main: Option<String>,
    /// Extra JVM option passed to the JVM (repeatable).
    #[arg(long = "jvm-opt", value_name = "OPT", allow_hyphen_values = true)]
    pub(super) jvm_opts: Vec<String>,
    /// Start the JVM with a JDWP debug agent suspended on PORT (default 5005, or 0 for an ephemeral port).
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "5005", value_name = "PORT")]
    pub(super) debug: Option<u16>,
    /// Print the launch command after compiling instead of running it.
    #[arg(long)]
    pub(super) print_command: bool,
    #[arg(long)]
    pub(super) frozen: bool,
    /// Arguments for the program (after `--`).
    #[arg(last = true)]
    pub(super) args: Vec<String>,
}

#[derive(Debug, clap::Args)]
pub(super) struct ConsoleArgs {
    /// Variant id or a module with a single variant; may be left out when there is only one
    /// module.
    pub(super) target: Option<String>,
    /// Include test classes, test resources, and test dependencies on the REPL classpath.
    #[arg(long)]
    pub(super) tests: bool,
    /// Extra JVM option passed to the REPL JVM (repeatable).
    #[arg(long = "jvm-opt", value_name = "OPT", allow_hyphen_values = true)]
    pub(super) jvm_opts: Vec<String>,
    /// Start the REPL JVM with a JDWP debug agent suspended on PORT (default 5005, or 0 for an ephemeral port).
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "5005", value_name = "PORT")]
    pub(super) debug: Option<u16>,
    #[arg(long)]
    pub(super) frozen: bool,
    /// Extra arguments passed to the Scala REPL (after `--`).
    #[arg(last = true)]
    pub(super) args: Vec<String>,
}

#[derive(Debug, clap::Args)]
pub(super) struct EjectArgs {
    /// Catalog-backed coordinates as declared, optionally followed by @VERSION.
    #[arg(required = true, value_name = "DEP")]
    pub(super) dependencies: Vec<String>,
    /// Target `dependencies` when a coordinate occurs in multiple scopes.
    #[arg(long, conflicts_with_all = ["test", "provided", "runtime", "plugin"])]
    pub(super) compile: bool,
    #[command(flatten)]
    pub(super) scope: ScopeArgs,
    /// Validate and edit manifests without re-locking or downloading artifacts.
    #[arg(long)]
    pub(super) no_install: bool,
    /// Show the transfer of ownership without writing any files.
    #[arg(long)]
    pub(super) dry_run: bool,
}

#[derive(Debug, Subcommand)]
pub(super) enum Command {
    /// Start a single-module project (or with --workspace, a workspace with one app module), or
    /// add a module to the workspace around DIR. Never overwrites a file; needs no network.
    Init {
        /// The directory to initialize (created if missing). Inside a workspace, it becomes a
        /// new library module, and the workspace's `modules:` must match it.
        // Not `dir`: that id is the global `-C/--dir`, and clap would fill both.
        #[arg(default_value = ".", value_name = "DIR")]
        path: PathBuf,
        /// The module's name: default `app` in a new workspace, else the directory's name.
        #[arg(long)]
        name: Option<String>,
        /// A full Scala version, e.g. `2.13.18`: the new project's or workspace's (default
        /// `3.9.0`), or the new module's own.
        #[arg(long, value_name = "VERSION")]
        scala: Option<String>,
        /// Start a workspace (`scpk-workspace.yaml` and the module in `modules/<name>`) instead
        /// of a single-module project.
        #[arg(long)]
        workspace: bool,
    },
    /// Convert a project to another layout.
    Convert {
        #[command(subcommand)]
        to: ConvertTarget,
    },
    /// Import an existing project from another build tool.
    Import {
        #[command(subcommand)]
        from: ImportSource,
    },
    /// List modules and their variants.
    Ls,
    /// Print the resolved configuration of modules or variants.
    #[command(args_conflicts_with_subcommands = true)]
    Config {
        #[command(subcommand)]
        action: Option<ConfigCommand>,
        /// Module names or variant ids; shorthand for `-F`.
        targets: Vec<String>,
    },
    /// Print the module graph.
    Graph {
        #[arg(long, value_enum, default_value_t = GraphFormat::Text)]
        format: GraphFormat,
    },
    /// Lock stale variants and restore every locked artifact into the coursier cache.
    Install {
        /// Create or migrate to a v2 lock with dependency graphs for offline explanations.
        #[arg(long)]
        lock_graphs: bool,
        /// Fail if the lockfile is out of date instead of updating it (default when CI=true).
        #[arg(long)]
        frozen: bool,
        /// Re-hash cached artifacts against the lock and re-download any that don't match.
        #[arg(long)]
        verify: bool,
        /// Also restore these systems' files (e.g. `linux-x86_64`), besides the host system's.
        #[arg(long = "system", value_name = "SYSTEM", value_delimiter = ',', conflicts_with = "all_systems")]
        systems: Vec<String>,
        /// Restore every system's files, not just the host system's.
        #[arg(long)]
        all_systems: bool,
        /// Lock for scpk's current default system set, replacing the one the lock's header
        /// recorded (only when `lock.systems` is unset).
        #[arg(long)]
        reset_systems: bool,
    },
    /// Compile modules (and what they depend on). Unchanged variants are skipped without a JVM.
    Compile {
        /// Module names or variant ids; shorthand for `-F`.
        targets: Vec<String>,
        /// Also compile test sources.
        #[arg(long)]
        tests: bool,
        #[arg(long)]
        frozen: bool,
    },
    /// Compile and run tests (forked JVM per variant; JUnit XML in .scpk/out/<id>/test-reports).
    /// Tests run with the module directory as their working directory by default (`testWorkingDir: workspace` uses the workspace root).
    Test(TestArgs),
    /// What CI runs: a frozen install (a missing or stale lock is an error), then compile every
    /// selected variant with its test sources and run its tests. Covers the whole workspace
    /// unless `-F` narrows it. Needs only a JDK when the lock is up to date: no `cs`. Compiles on
    /// a worker of its own, never the shared daemon, so nothing outlives the build.
    Ci {
        /// Kill a variant's test JVM after this many seconds (0: never).
        #[arg(long, default_value_t = scpk_api::build::DEFAULT_TEST_TIMEOUT_SECS)]
        timeout: u64,
    },
    /// Compile a module and run its main class with the remaining arguments. The program runs
    /// in the current directory (not the module's, and not `-C`'s), like `java` would.
    Run(RunArgs),
    /// Compile a module and start an interactive Scala REPL on its classpath. The REPL runs
    /// in the current directory (not the module's, and not `-C`'s).
    Console(ConsoleArgs),
    /// Manage the shared compile daemon.
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// Serve the Model Context Protocol on stdio for agents (keeps a compile worker warm).
    Mcp,
    /// Serve the Build Server Protocol on stdio, for IntelliJ, Metals v1 and other BSP clients
    /// (they start it through `.bsp/scpk.json`; `scpk ide bsp` writes that file).
    Bsp,
    /// Explain why an artifact is on the classpath (`org::name`, `org:name_3` or `name`).
    Why {
        artifact: String,
        /// Require current locked graphs. Never resolve, download or update the lock.
        #[arg(long)]
        offline: bool,
        /// Explain this system's classpath instead of the host system's.
        #[arg(long, value_name = "SYSTEM")]
        system: Option<String>,
    },
    /// Print a variant's classpath (installs first if the lockfile is stale).
    Classpath {
        /// Variant id, e.g. `core@jvm-3`, or a module with a single variant.
        target: String,
        #[arg(long, value_enum, default_value_t = ClasspathKindArg::Compile)]
        kind: ClasspathKindArg,
        #[arg(long)]
        frozen: bool,
        /// Print this system's classpath (e.g. `linux-x86_64`) instead of the host system's;
        /// its files are restored too.
        #[arg(long, value_name = "SYSTEM")]
        system: Option<String>,
    },
    /// Print the JSON Schema of a configuration file.
    Schema {
        #[arg(value_enum)]
        file: SchemaFile,
    },
    /// Set up IDE integration (Metals v2, BSP, or native IntelliJ `.idea/` files). A non-frozen
    /// `scpk install` keeps generated files up to date.
    Ide {
        #[command(subcommand)]
        target: IdeTarget,
    },
    /// Check JDKs, Leyden AOT availability, caches, daemons, credentials, and workspace health.
    Doctor,
    /// Manage git worktrees with copy-on-write seeding of `.scpk/out/` build outputs.
    Worktree {
        #[command(subcommand)]
        action: WorktreeAction,
    },
    /// Add dependencies to a module (and optionally a workspace catalog) and update the lockfile.
    Add {
        /// Dependencies (`org::name:version`, `org::name`, `org::name:catalog`, `org::name@bom`, or workspace module name).
        #[arg(required = true, value_name = "DEP")]
        dependencies: Vec<String>,
        #[command(flatten)]
        scope: ScopeArgs,
        /// Add the exact version to a workspace catalog (`--catalog` for default, `--catalog=NAME` for named) and reference it.
        #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "default", value_name = "NAME")]
        catalog: Option<String>,
        /// Target a `variants.<selector>` block instead of the module's top-level scope.
        #[arg(long, value_name = "SELECTOR")]
        variant: Option<String>,
        /// Edit manifests and validate config without re-locking or downloading artifacts.
        #[arg(long)]
        no_install: bool,
        /// Show planned manifest edits without writing any files.
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove dependencies from module manifests and update the lockfile.
    Remove {
        /// Coordinates (`org::name`, `org:name`) or workspace module names to remove.
        #[arg(required = true, value_name = "DEP")]
        dependencies: Vec<String>,
        #[command(flatten)]
        scope: ScopeArgs,
        /// Remove only from `variants.<selector>`.
        #[arg(long, value_name = "SELECTOR")]
        variant: Option<String>,
        /// Also remove workspace catalog entries no longer referenced by any module or preset.
        #[arg(long)]
        prune_catalog: bool,
        /// Edit manifests and validate config without re-locking or downloading artifacts.
        #[arg(long)]
        no_install: bool,
        /// Show planned manifest edits without writing any files.
        #[arg(long)]
        dry_run: bool,
    },
    /// Replace direct catalog references with exact module-local pins.
    Eject(EjectArgs),
    /// Update exact dependency versions within `versionScheme` compatibility bounds and re-lock.
    Update(UpdateArgs),
    /// List dependency declarations and any current locked selections offline.
    Deps {
        /// Require a current scpk-lock.yaml without resolving or downloading.
        #[arg(long)]
        locked: bool,
    },
    /// List compatible releases for every consumer of one editable dependency.
    Candidates {
        /// Opaque declaration ID from `scpk deps --json`.
        id: String,
        /// Include pre-release candidate versions.
        #[arg(long)]
        pre: bool,
        /// Query version-specific POM Last-Modified dates even without a workspace age policy.
        #[arg(long)]
        release_dates: bool,
        /// Stop after this many eligible releases.
        #[arg(long)]
        limit: Option<std::num::NonZeroUsize>,
    },
    /// Check configured dependencies for newer compatible and latest versions.
    Outdated {
        /// Specific coordinates to check; default: all dependencies in selected modules.
        #[arg(value_name = "DEP")]
        dependencies: Vec<String>,
        /// Include pre-release candidate versions.
        #[arg(long)]
        pre: bool,
        /// Fallback when the current POM omits `info.versionScheme` (default `early-semver`).
        #[arg(long, value_enum, value_name = "SCHEME")]
        scheme: Option<VersionSchemeArg>,
    },
    /// Collapse divergent dependency versions across workspace declarations and evicted dependencies.
    Dedupe {
        /// Specific coordinates to deduplicate; default: all.
        #[arg(value_name = "DEP")]
        dependencies: Vec<String>,
        /// Unify even across versions that violate `versionScheme` compatibility.
        #[arg(long)]
        force: bool,
        /// Report divergent versions without modifying files (exits 1 if duplicates exist).
        #[arg(long)]
        check: bool,
        /// Fallback when the current POM omits `info.versionScheme` (default `early-semver`).
        #[arg(long, value_enum, value_name = "SCHEME")]
        scheme: Option<VersionSchemeArg>,
        /// Edit manifests without re-locking or downloading artifacts.
        #[arg(long)]
        no_install: bool,
        /// Show planned changes without writing any files.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Clone, Copy, Default, clap::Args)]
#[group(multiple = false)]
pub(super) struct ScopeArgs {
    /// Target `testDependencies`.
    #[arg(long)]
    pub(super) test: bool,
    /// Target `providedDependencies`.
    #[arg(long)]
    pub(super) provided: bool,
    /// Target `runtimeDependencies`.
    #[arg(long)]
    pub(super) runtime: bool,
    /// Target `compilerPlugins`.
    #[arg(long)]
    pub(super) plugin: bool,
}

impl ScopeArgs {
    pub(super) fn into_scope(self) -> Option<scpk_api::deps::DepScope> {
        use scpk_api::deps::DepScope;
        if self.test {
            Some(DepScope::Test)
        } else if self.provided {
            Some(DepScope::Provided)
        } else if self.runtime {
            Some(DepScope::Runtime)
        } else if self.plugin {
            Some(DepScope::Plugin)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(super) enum VersionSchemeArg {
    EarlySemver,
    SemverSpec,
    Pvp,
    Strict,
    Always,
}

impl From<VersionSchemeArg> for scpk_api::deps::VersionScheme {
    fn from(v: VersionSchemeArg) -> Self {
        match v {
            VersionSchemeArg::EarlySemver => Self::EarlySemver,
            VersionSchemeArg::SemverSpec => Self::SemverSpec,
            VersionSchemeArg::Pvp => Self::Pvp,
            VersionSchemeArg::Strict => Self::Strict,
            VersionSchemeArg::Always => Self::Always,
        }
    }
}

#[derive(Debug, Subcommand)]
pub(super) enum WorktreeAction {
    /// Create a git worktree and copy-on-write seed `.scpk/out/` from the nearest sibling worktree.
    Add {
        /// Path where the new worktree will be created.
        path: PathBuf,
        /// Existing branch or commit to check out.
        branch: Option<String>,
        /// Create a new branch at the starting point.
        #[arg(short = 'b', value_name = "NEW_BRANCH", conflicts_with_all = ["force_branch", "detach"])]
        new_branch: Option<String>,
        /// Create or reset a branch at the starting point.
        #[arg(short = 'B', value_name = "BRANCH", conflicts_with_all = ["new_branch", "detach"])]
        force_branch: Option<String>,
        /// Detach HEAD in the new worktree.
        #[arg(long, conflicts_with_all = ["new_branch", "force_branch"])]
        detach: bool,
        /// Do not seed `.scpk/out/` from an existing worktree.
        #[arg(long)]
        no_seed: bool,
        /// Seed `.scpk/out/` from this worktree instead of auto-selecting the nearest one.
        #[arg(long, value_name = "WORKTREE", conflicts_with = "no_seed")]
        from: Option<PathBuf>,
    },
    /// Prune stale git worktrees, scpk worktree metadata, and stale daemon workspace entries.
    Prune {
        /// Report what would be pruned without removing anything.
        #[arg(short = 'n', long)]
        dry_run: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum ConvertTarget {
    /// Turn a single-module project into a workspace: the module moves to `modules/<name>`
    /// (its scpk.yaml and source directories) and the workspace settings move into a new
    /// scpk-workspace.yaml, comments included. The lock stays valid.
    Workspace {
        /// Where the module goes, relative to the root (default `modules/<name>`).
        #[arg(long, value_name = "DIR")]
        module_dir: Option<String>,
    },
    /// Extract shared test helpers from a module into a dedicated `<module>-testkit` module,
    /// replacing `workspace:test` dependencies with standard `workspace:*` dependencies.
    Testkit {
        /// Module to extract shared test helpers from.
        module: String,
        /// Name for the new testkit module (default: `<module>-testkit`).
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
        /// Directory for the new module, relative to the workspace root (default: sibling `<name>`).
        #[arg(long, value_name = "DIR")]
        module_dir: Option<String>,
        /// Specific test source/resource files or directories to move (repeatable).
        #[arg(long = "file", alias = "files", value_name = "PATH", conflicts_with = "all")]
        files: Vec<String>,
        /// Move every test source and test resource file into the new testkit module.
        #[arg(long)]
        all: bool,
        /// Show planned changes without creating, moving, or rewriting any files.
        #[arg(long)]
        dry_run: bool,
        /// Edit manifests and move files without running `scpk install`.
        #[arg(long)]
        no_install: bool,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum ImportSource {
    /// Import an sbt project into `scpk-workspace.yaml` and per-module `scpk.yaml` files.
    Sbt {
        /// Overwrite existing `scpk-workspace.yaml` and `scpk.yaml` files.
        #[arg(long)]
        force: bool,
        /// Show what would be generated and any warnings without writing files.
        #[arg(long)]
        dry_run: bool,
        /// Inline every dependency version instead of creating a workspace `catalog:`.
        #[arg(long)]
        no_catalog: bool,
        /// Path to the `sbt` executable (default: `sbt` from PATH).
        #[arg(long, value_name = "PATH")]
        sbt: Option<PathBuf>,
        /// Import from a pre-exported JSON build description instead of running sbt.
        #[arg(long, value_name = "FILE", conflicts_with = "sbt")]
        from_export: Option<PathBuf>,
        /// Also save the raw sbt build export JSON to this file.
        #[arg(long, value_name = "FILE")]
        write_export: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub(super) enum IdeTarget {
    /// Write `.metals/mbt.json`, the build description Metals v2 reads.
    MetalsV2 {
        /// Write the file here instead (e.g. `"$MBT_OUTPUT_FILE"` in a Metals `*.mbt.sh`
        /// importer script).
        #[arg(long, value_name = "FILE")]
        output: Option<PathBuf>,
        /// Also generate an executable `scpk.mbt.sh` Metals v2 importer script at the workspace root.
        #[arg(long, conflicts_with = "output")]
        write_importer: bool,
        /// With --write-importer: replace an existing `scpk.mbt.sh` that scpk didn't generate.
        #[arg(long, requires = "write_importer")]
        force: bool,
        #[command(flatten)]
        sources: SourcesArgs,
        #[arg(long)]
        frozen: bool,
    },
    /// Write `.bsp/scpk.json` (pointing at this scpk binary), so Metals v1, IntelliJ BSP, and
    /// other BSP clients find `scpk`. A non-frozen `scpk install` keeps it up to date afterwards.
    Bsp {
        /// Replace a `.bsp/scpk.json` that scpk didn't write.
        #[arg(long)]
        force: bool,
    },
    /// Write native IntelliJ project files in `.idea/`: one module per scpk module (its
    /// `ide.primary` variant), libraries, Scala SDKs and the project JDK.
    Idea(IdeaArgs),
}

#[derive(Debug, Clone, Copy, clap::Args)]
pub(super) struct SourcesArgs {
    /// Don't download missing sources jars; use only those already in the coursier cache.
    #[arg(long)]
    no_sources: bool,
    /// Ask again for sources jars of modules recorded as publishing none.
    #[arg(long, conflicts_with = "no_sources")]
    refresh_sources: bool,
}

impl SourcesArgs {
    pub(super) fn options(self) -> scpk_api::ide::SourcesOptions {
        scpk_api::ide::SourcesOptions { fetch: !self.no_sources, refresh: self.refresh_sources }
    }
}

#[derive(Debug, Clone, clap::Args)]
pub(super) struct IdeaArgs {
    #[command(flatten)]
    pub(super) sources: SourcesArgs,
    /// Also replace IntelliJ files that scpk didn't generate (by default they are left alone).
    #[arg(long)]
    pub(super) force: bool,
    #[arg(long)]
    pub(super) frozen: bool,
}

#[derive(Debug, Subcommand)]
pub(super) enum ConfigCommand {
    /// Show delegated workspace files and keys, the source of each repository's credentials,
    /// mirror and proxy, and which settings of other tools are ignored.
    Explain,
}

#[derive(Debug, Subcommand)]
pub(super) enum DaemonAction {
    /// List running daemons.
    Ls,
    /// Stop every running daemon (waiting up to 30 s for active compiles).
    Stop {
        /// Cancel active compiles instead of waiting for them.
        #[arg(long)]
        force: bool,
    },
    /// Print the log of the most recently active daemon.
    Logs {
        /// Only the last N lines.
        #[arg(long, value_name = "N")]
        tail: Option<usize>,
    },
    /// Monitor running daemons (snapshot when piped or `--once`).
    Top {
        /// Refresh interval in seconds for the interactive view.
        #[arg(long, default_value_t = 1.0, value_name = "SECS")]
        interval: f64,
        /// Print one snapshot and exit.
        #[arg(long)]
        once: bool,
    },
    /// Run a daemon in the foreground (started automatically by other commands).
    #[command(hide = true)]
    Serve {
        #[arg(long)]
        key: String,
        /// A worker classpath entry (repeated).
        #[arg(long = "cp")]
        classpath: Vec<PathBuf>,
        /// A worker JVM option (repeated), e.g. `--jvm-opt=-Xmx4g`.
        #[arg(long = "jvm-opt", allow_hyphen_values = true)]
        jvm_options: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(super) enum GraphFormat {
    Text,
    Json,
    Dot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum ClasspathKindArg {
    Compile,
    Runtime,
    TestCompile,
    TestRuntime,
}

impl From<ClasspathKindArg> for scpk_api::query::ClasspathKind {
    fn from(k: ClasspathKindArg) -> Self {
        match k {
            ClasspathKindArg::Compile => Self::Compile,
            ClasspathKindArg::Runtime => Self::Runtime,
            ClasspathKindArg::TestCompile => Self::TestCompile,
            ClasspathKindArg::TestRuntime => Self::TestRuntime,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(super) enum SchemaFile {
    Workspace,
    Module,
    /// A single-module project's `scpk.yaml`: module and workspace keys.
    SingleModule,
    /// The user config with machine-local settings (design §5.9).
    UserConfig,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_command_parses_targets_suite_parallelism_and_framework_args() {
        let cli = Cli::try_parse_from(["scpk", "test", "app", "--", "-o", "*foo*"]).unwrap();
        match cli.command {
            Command::Test(TestArgs { targets, framework_args, .. }) => {
                assert_eq!(targets, vec!["app"]);
                assert_eq!(framework_args, vec!["-o", "*foo*"]);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["scpk", "test", "--", "-o", "*foo*"]).unwrap();
        match cli.command {
            Command::Test(TestArgs { targets, framework_args, .. }) => {
                assert!(targets.is_empty());
                assert_eq!(framework_args, vec!["-o", "*foo*"]);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["scpk", "test", "app", "util"]).unwrap();
        match cli.command {
            Command::Test(TestArgs { targets, framework_args, .. }) => {
                assert_eq!(targets, vec!["app", "util"]);
                assert!(framework_args.is_empty());
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["scpk", "test", "--suite-parallelism", "4"]).unwrap();
        match cli.command {
            Command::Test(TestArgs { suite_parallelism, .. }) => assert_eq!(suite_parallelism, Some(4)),
            other => panic!("unexpected command: {other:?}"),
        }

        assert!(Cli::try_parse_from(["scpk", "test", "--suite-parallelism", "0"]).is_err());
        assert!(Cli::try_parse_from(["scpk", "test", "--suite-parallelism", "2147483648"]).is_err());
    }
}
