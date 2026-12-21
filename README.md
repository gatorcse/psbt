> **Not ready for use.** scpm is an early work in progress. Please do not use it for anything yet.

# scpm

A fast, package-manager-first workspace tool for Scala. It is shaped like pnpm and aube,
uses Coursier-compatible in-process resolution (`rustier`) underneath, and is built for CI and agents.

Status: early implementation in progress (M1–M6 and M8–M9 landed on `main`; see below).

- [docs/](docs/) contains the user-facing VitePress documentation site (`aube run docs:dev` inside `docs/`).
- [internal-docs/design.md](internal-docs/design.md) covers the architecture, the config model, dependencies and lockfile, the daemon question, worktrees, reporting, and answers to the open questions.
- [internal-docs/roadmap.md](internal-docs/roadmap.md) lays out phased delivery, each phase with an exit criterion.

## Status of the implementation

Milestones land as a stack of PRs; see [internal-docs/roadmap.md](internal-docs/roadmap.md).

- **M1:** the Rust CLI, config model and module graph:
  `scpm ls`, `scpm config`, `scpm graph`, `scpm schema`, and `-F` filters.
  `scpm init [DIR]` starts a single-module project (one `scpm.yaml`, sources in `src/main/scala`
  and `src/test/scala`; Scala 3.9.0, munit), or with `--workspace` a workspace with one app
  module in `modules/`; inside a workspace it adds a library module at DIR. It never overwrites
  a file and needs no network. A single-module project's `scpm.yaml` may hold workspace
  settings too (catalog, repositories, toolchain, lock, …), and `scpm convert workspace` turns
  it into a workspace when it needs more modules, keeping its lock.
- **M2:** dependencies: `scpm install [--frozen]` locks every variant into
  `scpm-lock.yaml` using Coursier-compatible semantics (joint resolution, ranges, catalog selections, BOMs,
  exclusions, compiler boot closures) and restores locked jars into the coursier cache with
  the Rust fetcher; `scpm why`, `scpm classpath`. Resolution runs in-process via
  `rustier` without starting a JVM, locking every standard system at once: `linux-aarch64`,
  `linux-x86_64`, `macos-aarch64`, `macos-x86_64` and `windows-x86_64` (`lock.systems` narrows
  the set, or extends it, e.g. with `windows-aarch64`). `scpm why [--system S]` explains any
  system's classpath from the resolved dependency graph, and the IDE commands and BSP fetch
  sources jars in-process, so nothing needs the coursier CLI; `tests/integration/install.rs`
  verifies Coursier cache interoperability against `cs`.
- **M3:** `scpm compile [--tests]`: variants compile in dependency order on the Zinc
  worker (`worker/`), unchanged variants are skipped by a Rust fingerprint without
  starting a JVM, and every run writes `.scpm/runs/*.ndjson`. Output is text, GitHub
  Actions annotations plus a step summary (automatic under `GITHUB_ACTIONS`), or `--json`.
  A release binary embeds `scpm`'s own 2 helper JARs (`compile-worker`, `test-runner`); a
  build from a checkout uses the checkout's own, so build them first: `cd worker && sbt package`
  (or `./scripts/ensure-helpers.sh`), or set `SCPM_WORKER_JAR` and `SCPM_TEST_RUNNER_JAR`
  (needed to compile and test a project).
- **M4:** `scpm test [targets] [--suite GLOB] [-t NAME]` runs each variant's tests in a forked
  JVM (sbt test-interface: munit, ScalaTest, weaver, ZIO Test, utest, specs2, JUnit), with
  a timeout, JUnit XML in `.scpm/out/<id>/test-reports/`, failures as GitHub annotations
  and in `--json`. `scpm run <module> [--main X] -- args` runs a main class and passes its
  exit code through. `scpm ci [-F …] [--timeout S]` is what CI runs: a frozen install (a
  missing or stale lock is an error naming the stale variants, even outside CI), then it
  compiles every selected variant with its test sources and runs the tests, as one run with
  one summary (text, GitHub or `--json`) and JUnit XML. It covers the whole workspace
  unless `-F` narrows it, and leaves IDE files alone. With an up-to-date lock it needs only
  a JDK: it never runs the resolver.
- **M5:** `scpm mcp` serves the Model Context Protocol on stdio. Its [tools](docs/ide/mcp.md#tools)
  cover builds, tests, diagnostics and dependency management, including `add_dependency`,
  `remove_dependency`, `eject`, `update` and `outdated`. Its resources are `scpm://workspace` and `scpm://run/latest`. Results are compact: a
  green compile lists no tasks, and lists are capped with `more` counts. One compile
  worker stays warm across calls.
- **M6:** a shared compile daemon. Outside CI, compiles go to one warm worker JVM per
  (scpm build, JDK, worker build, JVM options), shared by every workspace and worktree over
  a Unix socket private to the user. It starts on demand and exits after an hour idle
  (`SCPM_DAEMON_IDLE_SECS`); its heap is capped at 4 GB with ZGC returning idle memory
  (`SCPM_DAEMON_HEAP`). Use `scpm daemon ls|stop [--force]|logs [--tail N]` to manage it,
  and `--no-daemon` or `SCPM_NO_DAEMON=1` to opt out. If it can't start or doesn't answer,
  commands fall back to a worker of their own. It is always off in CI, and the MCP server
  uses it too (retrying a minute after a failure).
- **M8:** IDE support, part 1.
  - `scpm ide metals-v2 [--output FILE] [--no-sources | --refresh-sources]` writes `.metals/mbt.json` for Metals v2.
  - `scpm ide idea [--force]` writes native IntelliJ project files into `.idea/`: one module per scpm module (`ide: {primary: <selector>}` picks the variant of a cross-built module), libraries, Scala SDKs and the project JDK. IntelliJ compiles into `.scpm/idea-out/`. Existing IntelliJ files scpm didn't generate are left alone unless you pass `--force`.
  - Classpaths come from the lock. Sources jars are fetched on demand by the `scpm ide …` commands and are never locked.
  - A non-frozen `scpm install`, and the install step before `compile`, `test` and `run`, refresh the IDE files scpm still owns, or that are enabled with `ide: {metals: true, idea: true}`. Enabled files are still subject to the ownership checks: an `mbt.json` written by a Metals importer script and IntelliJ files scpm didn't generate are left alone. Refreshes use only cached sources jars and write only when the content changed.
- **M9:** `scpm bsp`, a narrow Build Server Protocol 2.1 server for IntelliJ, Metals v1 and other BSP clients.
  - Run `scpm ide bsp` once in the workspace. It writes `.bsp/scpm.json`, which starts scpm by the path you invoked it through (a shim stays a shim). Then import the directory as a BSP project. The file is replaced only if scpm wrote it (`--force` overrides that). A non-frozen install repairs it only when the recorded binary is gone.
  - For Metals v1, set `ide: {semanticdb: true}` in `scpm-workspace.yaml`. It enables SemanticDB for `scpm compile` and `scpm bsp` alike, which Metals needs for references, rename and code lenses.
  - IntelliJ: don't mix a BSP import with `scpm ide idea` files. In a workspace without a root module, mark `.scpm/` as excluded once.
  - Targets: one per variant (`core@jvm-3`) plus one for its tests (`core@jvm-3:test`). Variants of a cross-built module other than its `ide.primary` one are tagged `no-ide`.
  - Compile, test and run go through the same code as `scpm compile`, `scpm test` and `scpm run`, on the shared daemon. Diagnostics, task progress and test results are reported back to the client, and cancellation is supported.
  - The run and test environments (`jvmRunEnvironment`, `jvmTestEnvironment`) let IntelliJ and Metals start their own runners.
  - The supported methods and the deviations from the spec are listed in [design §10.3](internal-docs/design.md#103-bsp-scope).

## Install a release

There are no releases yet. Each release will attach a `scpm` binary for Linux (x86_64 and
arm64, static) and macOS (arm64 and Intel), with `SHA256SUMS` and build provenance
attestations:

```bash
curl -fsSLO https://github.com/gatorcse/scpm/releases/download/vX.Y.Z/scpm-vX.Y.Z-x86_64-unknown-linux-musl.tar.gz
gh attestation verify scpm-vX.Y.Z-x86_64-unknown-linux-musl.tar.gz --repo gatorcse/scpm
mkdir -p ~/.local/bin
tar -xzf scpm-vX.Y.Z-x86_64-unknown-linux-musl.tar.gz scpm && mv scpm ~/.local/bin/
```

A release binary embeds its own 2 JVM helper JARs (`compile-worker` and `test-runner`) directly in
the binary (materialized into `<cache>/scpm/helpers/<sha256>.jar` on first use), and dependency
resolution runs in-process via `rustier`. Compiling and testing need only a JDK (17 or newer, found
through a JDK home: `SCPM_JAVA_HOME`, `JAVA_HOME`, or a `java` on `PATH` inside one).
[internal-docs/releasing.md](internal-docs/releasing.md) describes how a release is made.

## Try it from a checkout

A development build finds its JVM helpers (compile worker and test runner) in the checkout's
`worker/` build output, so build both:

```bash
mise install
cargo build --release
(cd worker && sbt package)
export PATH="$PWD/target/release:$PATH"   # or symlink target/release/scpm onto your PATH
```

Then start a project and run it:

```bash
scpm init hello && cd hello
scpm run -- you          # resolves, compiles and runs it
scpm test
scpm convert workspace   # when it needs more modules: hello moves to modules/hello
scpm init modules/core --scala 3.9.0   # a library module; depend on it with `core: workspace:*`
```

The lock covers the standard systems (`linux-aarch64`, `linux-x86_64`, `macos-aarch64`,
`macos-x86_64` and `windows-x86_64`) unless `lock: {systems: [linux-x86_64, macos-aarch64]}` in
`scpm-workspace.yaml` (or `scpm.yaml`) names a set of its own; Windows on arm64 has to be added
there (`windows-aarch64`). A lock made before that default (one system) moves to it at the next
non-frozen `scpm install`, which says so. The installs before `compile`, `test` and `run` leave
it alone, unless the lock was written without `fullContext`, which re-locks whole anyway.

## Development

Use mise 2026.12.13 or newer. `mise.toml` declares the development tools and
`mise.lock` records the versions used locally and in CI. Run Cargo through mise
to use the project's Rust toolchain and Mr Boxington build cache.

```bash
mise status
mise install
mise exec -- scripts/ensure-helpers.sh
mise run test
mise exec -- cargo run -- -C crates/scpm/tests/fixtures/basic ls
```

After changing tool versions, run `mise lock` and include the updated lockfile
with the change. Use `mise lock --bump` to refresh versions within the existing
constraints. Check the result with `mise lock --check`.

JSON Schemas for the config files live in `schema/`. Regenerate them after changing
`crates/scpm-model/src/config.rs`:

```bash
cargo run -q -- schema workspace > schema/workspace.json
cargo run -q -- schema module > schema/module.json
cargo run -q -- schema single-module > schema/single-module.json
```

## License

scpm is licensed under either of

- the Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE)), or
- the MIT license ([LICENSE-MIT](LICENSE-MIT)),

at your option. Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in scpm by you, as defined in the Apache-2.0 license, shall be dual licensed as
above, without any additional terms or conditions.
