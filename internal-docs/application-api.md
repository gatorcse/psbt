# Application API

A Rust client can depend on [scpm-api](../crates/scpm-api/src/lib.rs) by path.
The crate is internal and unpublished. Its requests use Rust types. A client
does not have to construct CLI arguments, issue JSON-RPC calls or manage a lock.

## Calling an operation

Pass a starting directory and the operation's options. For example, call
`install`, then `deps::update`, then `build::execute` with `Operation::Test`.
The [client integration test](../crates/scpm/tests/integration/compile/preparation.rs)
exercises this sequence and checks that the process stays quiet.

- Explicit installation owns verification, system selection and the JDK check.
  It refreshes managed IDE files only when the install is unfrozen. CI implies
  frozen mode. Build preparation uses implicit installation. Dependency
  edits own validation, writes, installation and rollback. A frontend must
  never follow an edit with its own refresh or rollback.
- Use `Execution::default()` for a quiet standalone build. A long-lived client
  can reuse a `BuildServer` with `Execution::shared` and provide cancellation
  and progress callbacks. Each operation loads a fresh workspace. CI uses a
  standalone execution.
- Inspect both the outer result and the completed build outcome. An operation
  can fail before a run starts, or finish a run with failed tasks or a command
  error. CI includes frozen install failures in its run. `Report::warnings()`
  preserves preparation warnings even without a successful install.
- `launch::prepare` returns a command after releasing build resources. The
  caller controls stdio and decides whether to print, spawn or replace its
  process. Rendering a completed report or emitting GitHub annotations is
  explicit. CLI JSON and MCP envelopes stay in their adapters.

## CLI and MCP inventory

Names in the last column are relative to `scpm_api`. A dash indicates that
the frontend has no such operation.

| CLI | MCP tool or resource | Operation |
| --- | --- | --- |
| `init`, `import sbt`, `schema` | — | `workspace::{init, import_sbt, schema}` |
| `convert workspace`, `convert testkit` | — | `deps::{convert_workspace, convert_testkit}` |
| `install` | `install` | `install` |
| `add`, `remove` | `add_dependency`, `remove_dependency` | `deps::{add, remove}` |
| `eject` | `eject` | `deps::eject` |
| `update`, `outdated` | `update`, `outdated` | `deps::{update, outdated}` |
| `dedupe` | — | `deps::dedupe` |
| `ls` | `ls`, `scpm://workspace` | `query::list` |
| `config`, `graph`, `why` | `config`, `graph`, `why` | `query::{config, graph, why}` |
| `config explain` | — | `query::explain` |
| `classpath` | `classpath` | `query::classpath` with managed IDE refresh for CLI and skipped refresh for MCP |
| — | `diagnostics`, `scpm://run/latest` | `diagnostics`, `query::latest_run` |
| `compile`, `test` | `compile`, `test` | `build::execute` |
| `ci`, `test --print-command` | — | `build::execute`, `build::preview_test` |
| `run`, `console` including previews | — | `launch::prepare` |
| `ide metals-v2`, `ide bsp`, `ide idea` | — | `ide::{metals, setup_bsp, idea}` |
| `doctor`, `worktree add`, `worktree prune` | — | `doctor::run`, `worktree::{add, prune}` |
| `daemon ls`, `stop`, `logs`, `top`, internal `serve` | — | `daemon::{list, stop, logs, collect_snapshot, serve}` |
| `bsp`, `mcp` | — | `build::server_helper_notices` then start the selected transport |

The CLI parses Clap arguments, renders results, handles terminal input for
`daemon top`, and maps exit codes. MCP runs inside the CLI crate. Initialization,
ping, capability and schema descriptions, resource listing, routing, request
IDs, progress notifications and cancellation messages belong to the transport.

## BSP inventory

BSP owns client URIs, display paths, model freshness checks, request IDs,
protocol lifecycle, notifications and debug connections. Import keeps native
IntelliJ files untouched. The API owns the coherent project snapshot, target
data, toolchain, output validity and worker lifetime.

| BSP requests | Operation |
| --- | --- |
| `workspace/reload`, `workspace/buildTargets` | `project::import`, `Project::describe` |
| `buildTarget/sources`, `resources`, `outputPaths`, `inverseSources`, `scalaMainClasses` | `Project::target` and `Target` accessors |
| `buildTarget/scalacOptions`, `javacOptions`, `dependencySources`, `dependencyModules` | `Project::queries` and `Queries::{options, dependency_sources, dependencies}` |
| `buildTarget/jvmRunEnvironment`, `jvmTestEnvironment`, `scalaTestClasses` | `Queries::{environment, test_suites}` |
| `buildTarget/compile`, `test`, `run` | `execution::Request::execute` with a typed operation |
| `buildTarget/cleanCache` | `execution::Request::clean` |
| `debugSession/start` | `project::debug::{plan, spec, Tools}` and compilation through the executor |

For serialized operations, join the executor queue, check cancellation and
refresh the model before using target IDs. Resolve queued targets against the
current project. An explicit empty list of test runs skips that target and
preserves old reports. One default run requests all suites. The build engine
owns cached diagnostics and output cleanup. The model calculates paths.
Engine code imports `Toolchain` from `scpm_build::toolchain` and worker handles
from `scpm_build::worker_slot`.

## Enforced dependencies

[The architecture test](../crates/scpm-api/tests/architecture.rs) reads Cargo
metadata offline as part of the regular test suite. It checks normal
dependencies by package name, including optional, renamed and target-specific
dependencies. Tests may use engine crates as dev-dependencies for fixtures.
Cargo rejects cycles in the resolved graph.

- `scpm` may depend on `scpm-api`, `scpm-bsp` and `scpm-fs` within the workspace.
  `scpm-bsp` may depend on `scpm-api` and `scpm-fs`.
- The direct `scpm-fs` exception covers poisoned mutex recovery, protocol
  stdout, JSON-RPC error envelopes, URI conversion and hashing for change
  detection. It has no workspace dependencies.
- The API calls the domain crates. Domain crates cannot import frontends or
  the API. Only `scpm-resolve` calls Rustier. Only the CLI uses Clap.

When adding a frontend operation, update the inventory and exercise the
library directly. Check the adapter's rendering, warnings, cancellation and
filesystem effects against that operation.
