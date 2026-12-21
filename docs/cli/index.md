# CLI Reference

Every `scpk` command supports global flags (`-C/--dir`, `--json`, `--no-daemon`, `-F/--filter`), and command reference blocks on these pages are verified directly against `scpk --help`.

## Global usage

<!-- BEGIN:CLI:root-help -->
```text
A fast, package-manager-first workspace tool for Scala

Usage: scpk [OPTIONS] <COMMAND>

Commands:
  init        Start a single-module project (or with --workspace, a workspace with one app module), or add a module to the workspace around DIR. Never overwrites a file; needs no network
  convert     Convert a project to another layout
  import      Import an existing project from another build tool
  ls          List modules and their variants
  config      Print the resolved configuration of modules or variants
  graph       Print the module graph
  install     Lock stale variants and restore every locked artifact into the coursier cache
  compile     Compile modules (and what they depend on). Unchanged variants are skipped without a JVM
  test        Compile and run tests (forked JVM per variant; JUnit XML in .scpk/out/<id>/test-reports). Tests run with the module directory as their working directory by default (`testWorkingDir: workspace` uses the workspace root)
  ci          What CI runs: a frozen install (a missing or stale lock is an error), then compile every selected variant with its test sources and run its tests. Covers the whole workspace unless `-F` narrows it. Needs only a JDK when the lock is up to date: no `cs`. Compiles on a worker of its own, never the shared daemon, so nothing outlives the build
  run         Compile a module and run its main class with the remaining arguments. The program runs in the current directory (not the module's, and not `-C`'s), like `java` would
  console     Compile a module and start an interactive Scala REPL on its classpath. The REPL runs in the current directory (not the module's, and not `-C`'s)
  daemon      Manage the shared compile daemon
  mcp         Serve the Model Context Protocol on stdio for agents (keeps a compile worker warm)
  bsp         Serve the Build Server Protocol on stdio, for IntelliJ, Metals v1 and other BSP clients (they start it through `.bsp/scpk.json`; `scpk ide bsp` writes that file)
  why         Explain why an artifact is on the classpath (`org::name`, `org:name_3` or `name`)
  classpath   Print a variant's classpath (installs first if the lockfile is stale)
  schema      Print the JSON Schema of a configuration file
  ide         Set up IDE integration (Metals v2, BSP, or native IntelliJ `.idea/` files). A non-frozen `scpk install` keeps generated files up to date
  doctor      Check JDKs, Leyden AOT availability, caches, daemons, credentials, and workspace health
  worktree    Manage git worktrees with copy-on-write seeding of `.scpk/out/` build outputs
  add         Add dependencies to a module (and optionally a workspace catalog) and update the lockfile
  remove      Remove dependencies from module manifests and update the lockfile
  eject       Replace direct catalog references with exact module-local pins
  update      Update exact dependency versions within `versionScheme` compatibility bounds and re-lock
  deps        List dependency declarations and any current locked selections offline
  candidates  List compatible releases for every consumer of one editable dependency
  outdated    Check configured dependencies for newer compatible and latest versions
  dedupe      Collapse divergent dependency versions across workspace declarations and evicted dependencies
  help        Print this message or the help of the given subcommand(s)

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPK_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
  -V, --version            Print version
```
<!-- END:CLI:root-help -->

## Commands

<!-- BEGIN:CLI:command-table -->
| Command | Summary |
|---|---|
| [`scpk init`](/cli/init) | Start a single-module project (or with --workspace, a workspace with one app module), or add a module to the workspace around DIR. Never overwrites a file; needs no network |
| [`scpk convert`](/cli/convert) | Convert a project to another layout |
| [`scpk import`](/cli/import) | Import an existing project from another build tool |
| [`scpk ls`](/cli/ls) | List modules and their variants |
| [`scpk config`](/cli/config) | Print the resolved configuration of modules or variants |
| [`scpk graph`](/cli/graph) | Print the module graph |
| [`scpk install`](/cli/install) | Lock stale variants and restore every locked artifact into the coursier cache |
| [`scpk compile`](/cli/compile) | Compile modules (and what they depend on). Unchanged variants are skipped without a JVM |
| [`scpk test`](/cli/test) | Compile and run tests (forked JVM per variant; JUnit XML in .scpk/out/&lt;id&gt;/test-reports). Tests run with the module directory as their working directory by default (`testWorkingDir: workspace` uses the workspace root) |
| [`scpk ci`](/cli/ci) | What CI runs: a frozen install (a missing or stale lock is an error), then compile every selected variant with its test sources and run its tests. Covers the whole workspace unless `-F` narrows it. Needs only a JDK when the lock is up to date: no `cs`. Compiles on a worker of its own, never the shared daemon, so nothing outlives the build |
| [`scpk run`](/cli/run) | Compile a module and run its main class with the remaining arguments. The program runs in the current directory (not the module's, and not `-C`'s), like `java` would |
| [`scpk console`](/cli/console) | Compile a module and start an interactive Scala REPL on its classpath. The REPL runs in the current directory (not the module's, and not `-C`'s) |
| [`scpk daemon`](/cli/daemon) | Manage the shared compile daemon |
| [`scpk mcp`](/cli/mcp) | Serve the Model Context Protocol on stdio for agents (keeps a compile worker warm) |
| [`scpk bsp`](/cli/bsp) | Serve the Build Server Protocol on stdio, for IntelliJ, Metals v1 and other BSP clients (they start it through `.bsp/scpk.json`; `scpk ide bsp` writes that file) |
| [`scpk why`](/cli/why) | Explain why an artifact is on the classpath (`org::name`, `org:name_3` or `name`) |
| [`scpk classpath`](/cli/classpath) | Print a variant's classpath (installs first if the lockfile is stale) |
| [`scpk schema`](/cli/schema) | Print the JSON Schema of a configuration file |
| [`scpk ide`](/cli/ide) | Set up IDE integration (Metals v2, BSP, or native IntelliJ `.idea/` files). A non-frozen `scpk install` keeps generated files up to date |
| [`scpk doctor`](/cli/doctor) | Check JDKs, Leyden AOT availability, caches, daemons, credentials, and workspace health |
| [`scpk worktree`](/cli/worktree) | Manage git worktrees with copy-on-write seeding of `.scpk/out/` build outputs |
| [`scpk add`](/cli/add) | Add dependencies to a module (and optionally a workspace catalog) and update the lockfile |
| [`scpk remove`](/cli/remove) | Remove dependencies from module manifests and update the lockfile |
| [`scpk eject`](/cli/eject) | Replace direct catalog references with exact module-local pins |
| [`scpk update`](/cli/update) | Update exact dependency versions within `versionScheme` compatibility bounds and re-lock |
| [`scpk deps`](/cli/deps) | List dependency declarations and any current locked selections offline |
| [`scpk candidates`](/cli/candidates) | List compatible releases for every consumer of one editable dependency |
| [`scpk outdated`](/cli/outdated) | Check configured dependencies for newer compatible and latest versions |
| [`scpk dedupe`](/cli/dedupe) | Collapse divergent dependency versions across workspace declarations and evicted dependencies |
<!-- END:CLI:command-table -->

## Exit codes

| Code | Meaning |
|---|---|
| `0` | Success (including a closed stdout pipe such as `scpk ls \| head`) |
| `1` | Command ran and failed (compile/test failure, resolution/download failure, stale or corrupt lockfile, output I/O error, or `scpk bsp` exiting without `build/shutdown`) |
| `2` | Invalid configuration (YAML/schema/validation diagnostics, credential clash) or invalid CLI usage (bad filter, unknown system, ambiguous target) |
| `1..=255` | Passed through from the child JVM process in `scpk run` and `scpk console` |

## Versioned JSON contracts

Use the release tag matching your scpk executable. In the [development schema directory](https://github.com/gatorcse/scpk/tree/main/schema/api), switch from `main` to that tag before copying files from `schema/api`. Each response contract has its own `schemaVersion`, currently `1`.

| Document | Schema under `schema/api` |
| --- | --- |
| [Dependency inventory](/cli/deps), including `--locked` | `deps/v1.json` |
| [Owner candidates](/cli/candidates) | `candidates/v1.json` |
| [Available upgrades](/cli/outdated) | `outdated/v1.json` |
| [Update preview or result](/cli/update) | `update/v1.json` |
| Input to `update --batch` | `update-batch/v1.json` |
| Standalone error after argument parsing | `error/v1.json` |

Select a response schema using the command, `ok` and `schemaVersion`. Ignore additional output fields. Reject unknown versions and unfamiliar values of closed enums such as resolution status, version scheme and error kind. Consumer scope and scheme source strings may expand. Leave unfamiliar scopes unclassified and skip automatic edits when compatibility evidence is missing or unfamiliar. Build summaries and MCP responses have separate formats.

The batch schema version lives in its path. Send a nonempty array of strict `{id, from, to}` objects. Older scpk versions may reject new optional input fields. Omit those fields until you know the selected executable supports them. A schema validates structure. Only scpk can verify ownership, exact pins and current workspace state.

Before writing, validate the inventory and outdated results, then run the exact [guarded batch](/cli/update#targeted-updates) with `--dry-run --json`. Require a supported response with `dryRun: true` and the expected changes. Apply the same batch using the same executable. For a full update verify the changed lock with `deps --locked --json`. Older binaries may omit version fields. Check the exit code even if the response is unsupported, and stop before writing if support is unknown.

An incompatible change requires a new contract version. From scpk 1.0 onward, changing the default contract incompatibly requires a major scpk release.

## `--json` error envelope

With `--json`, normal commands write one JSON document to stdout. This includes `scpk run --print-command`, `scpk test --print-command` and `scpk ide bsp`.

- `scpk run` and `scpk console` give stdout to the launched JVM. Pre-launch errors use JSON, except that normal runs and console sessions report compilation failures on stderr.
- `scpk mcp` and `scpk bsp` reserve stdout for their protocols.
- Help, version and argument parsing output occur before command dispatch and follow the CLI parser's format.

When a command fails outside an individual task, read `error.kind` and `error.message`. Configuration errors also include `error.diagnostics`, with the file, key, position and help when available.

| `error.kind` | Exit | Example |
| --- | --- | --- |
| `config` | `2` | A manifest contains an invalid value |
| `usage` | `2` | A filter matches no variants |
| `command` | `1` | A frozen install finds a stale lockfile |

A build summary retains its command, duration, tasks, diagnostics and test results when available. Check `ok` first. A compiler error or failing test can set `ok` to `false` with no `error` field. Inspect the failed tasks, `diagnostics` and `tests.failures` in that case. The `errors` count covers compiler diagnostics and can be zero when setup fails.

### Migrating from string errors

**Breaking change.** Older `compile`, `test` and `ci` summaries and MCP tool results could return a string. A test summary previously contained a field like this one.

```json
{"ok": false, "error": "no tests matched --suite / --test"}
```

The same summary now includes a structured error.

```json
{"ok": false, "error": {"kind": "command", "message": "no tests matched --suite / --test"}}
```

Read `error.message` wherever you displayed the old string. To support older versions too, check for a string first and fall back to `error.diagnostics` for older configuration errors that lack a message.
