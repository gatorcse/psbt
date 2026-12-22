# Current Status & Roadmap

`scpk` is an **early work in progress**. Core JVM workflows (milestones M1–M9) have landed on `main`, while the remaining `v0.1.0` consolidation and Phase 2–5 work is tracked in [GitHub Milestones & Issues on `gatorcse/scpk`](https://github.com/gatorcse/scpk/milestones).

Instead of silently ignoring unimplemented config keys, `scpk` validates them against the schema and fails fast with a clear message telling you why they are gated.

## What works today

### Workspaces & Configuration
- Single-module `scpk.yaml` and multi-module `scpk-workspace.yaml` + `modules/*/scpk.yaml`
- `scpk init` (single-module, `--workspace`, or add module inside existing workspace), `scpk convert workspace`, and `scpk import sbt` (importing sbt 1.x/2.x multi-module builds, cross-Scala variants, dependencies/scopes, `scalacOptions`, compiler plugins, and plugin mappings)
- Presets (`extends:` with depth-first merging and cycle detection) and `variants:` overlays
- YAML `!replace` tag to override/reset merged lists or maps
- Default `catalog:` and named `catalogs:`, workspace and module `boms:`, and exact `overrides:`
- `workspace:*` inter-module dependencies
- Four dependency scopes: `dependencies`, `providedDependencies`, `runtimeDependencies`, `testDependencies`, plus `compilerPlugins`
- Declarative per-module code and resource generators (`generators:`) supporting both external `run:` commands and locked Maven/Coursier `tool:` JARs (pinned in `scpk-lock.yaml` `boot:`, JDK 25+ Leyden AOT cached), Rust SHA-256 input fingerprinting, optional `cache: false` / `.d` & JSON depfiles, `.scpk/gen/` staging/pruning, and automatic source/resource registration in Metals, IntelliJ, and BSP
- JSON Schema generation via `scpk schema <workspace|module|single-module|user-config>`

### Dependency Locking & Restore
- Pure-Rust dependency resolution (`rustier`, Coursier-compatible semantics) with no JVM needed to resolve or restore dependencies
- Universal `scpk-lock.yaml` (v1 by default, v2 with `scpk install --lock-graphs`) covering 5 default systems (`linux-aarch64`, `linux-x86_64`, `macos-aarch64`, `macos-x86_64`, `windows-x86_64`)
- Built-in native classifier mappings (Netty epoll/kqueue/io_uring, LWJGL 3.3+) with hints when hand-declared classifiers are covered, plus per-dependency `natives:` and `lock.nativeClassifiers` overrides
- Exclusive repository `exclusiveGroups:` and non-exclusive `alsoServes:` routing
- Pure-Rust HTTP/2 lock restore into the shared Coursier cache (interoperable `.part` + file locks, with cached fallback SHA-256 verdicts), needing no JVM or `cs`
- Machine-local user config (`credentials`, `mirrors`, `proxy`) and `scpk config explain` (including reporting ignored `~/.m2/settings.xml`, Coursier mirrors, and Scala CLI configs)
- `scpk why` (`--offline` with v2 locks, eviction display, and chain/step truncation reporting) and `scpk classpath` (with `--system` cross-system inspection)
- [Minimum release age](/configuration/workspace#minimum-release-age) for updates and new lock resolutions, including expiring exact-version exemptions.
- Dependency maintenance ([`scpk deps`](/cli/deps), `scpk add`, `scpk remove`, `scpk update`, `scpk outdated`, `scpk dedupe`) with offline inventory, [targeted batch updates](/cli/update#targeted-updates), comment-preserving, rollback-safe YAML edits, POM `info.versionScheme` eviction checks (`policy.versionConflicts`), Renovate JSONata preset, and lock fix-up GitHub Action
- In-process `rustier` resolver shared across `scpk bsp` and `scpk mcp` sessions with shared HTTP host throttling

### Compilation, Testing & Runtime
- JVM builds for **Scala 3**, **Scala 2.13**, **Scala 2.12** (in workspace configs), and **Java-only** (`scala: none`)
- Cross-building across multiple Scala versions on the JVM
- `toolchain.jdk` enforcement: warns locally and fails under `--frozen` / `scpk ci` (with GitHub annotations) when the active JDK major version does not match
- Rust SHA-256 input fingerprinting (skips unchanged variants with zero JVM launches)
- Incremental compilation via Zinc `2.1.0` (`compile-worker`)
- Forked plain-Java test runner auto-detecting MUnit, ScalaTest, Weaver, ZIO Test, uTest, Specs2, ScalaCheck, and JUnit 4 (`junit-interface`)
- `scpk test` filters (`--suite`, `-t/--test`), per-variant timeouts, and JUnit XML output
- `scpk run` and `scpk console` (interactive Scala 3/2 REPL) inheriting the caller's actual CWD, `--jvm-opt` / `--debug[=PORT]` on `run`, `test`, and `console`, and `scpk ci` (frozen install + compile + test, foreground worker only, with GitHub annotations for run-level errors)

### Performance, Reporting & Tooling
- Shared Unix compile daemon (`scpk daemon ls|top|stop|logs`) with 1-hour idle shutdown and ZGC heap cap
- Worktrees (`scpk worktree add|prune`): Copy-on-write seeding of `.scpk/out/` and portable Zinc analysis (`#45`)
- JDK 25+ Project Leyden AOT caching for `compile-worker`
- Persisted `(path, size, mtime)` SHA-256 verdict caching for pinned helper JARs (`--verify` and metadata mismatches still re-hash in full)
- `scpk doctor` read-only environment & workspace health diagnostics (`--json` supported)
- Structured `.scpk/runs/*.ndjson` run logs, `--json` output mode, and automatic GitHub Actions annotations + step summaries
- IDE integration: `scpk ide metals-v2` (`.metals/mbt.json` with discovered `mainClasses`/`testClasses` and opt-in `--write-importer`), `scpk run --print-command` / `scpk test --print-command` (launch command specs for editors & tooling), `scpk ide idea` (native `.idea/` with per-module `javacOptions` & bytecode target), `scpk ide bsp` / `scpk bsp` (BSP `2.1.0` with cached workspace stamp, `ide.semanticdb`, and `debugSession/start` via `scala-debug-adapter`)
- MCP server (`scpk mcp`) with 13 read/build/dependency-write tools and 2 workspace/run resources

---

## Roadmap & open gaps

### Initial Release (`v0.1.0`)
- **First release & distribution**: Ship `v0.1.0` binaries (`#55`), sign/notarize macOS binaries (`#59`), and validate `scpk ci` on a real 10–30 module OSS project (`#56`).

### Toolchain & Platform Parity
- **`mise` / Aqua registry packaging**: Publish `scpk` in the `mise` / Aqua registry once `v0.1.0` is released (`#42`, `#55`).

### Windows Support
- **Windows parity**: Named-pipe shared daemon transport and Windows CI/release artifacts (`#40`). Today Windows runs cold foreground workers.

### Phase 2 — Daily Driver
- **Scala.js & Scala Native**: `platforms: [js, native]` are currently rejected at load time (`#46`). (`generators:` `#51`, `scpk add|remove|update|outdated|dedupe` `#44`, `scpk console` `#47`, `scpk worktree` `#45`, and `scpk import sbt` `#48` have landed.)
- **IDE session verification (`#49`)**: Real interactive GUI verification in IntelliJ IDEA (BSP import and `.idea/`), Metals v1 over BSP, and Metals v2 editor sessions (plus Metals `--watch` in `#93`).

### Phase 3 — Remote Compile Cache & Supply Chain
- **Portable Zinc compile cache & CI extras**: Local and remote content-addressed compile cache (Turborepo / Bazel / GHA cache backends), duration-balanced test sharding, GitHub Checks API reporter and SARIF (`#52`).
- **Dependency automation** includes planned Actions for [dependency submission](https://github.com/gatorcse/scpk/issues/246) and [grouped update PRs](https://github.com/gatorcse/scpk/issues/247). [Native Dependabot support](https://github.com/gatorcse/scpk/issues/248) requires separate upstream approval.
- Supply-chain audit and self-bootstrap remain planned in #53. `policy.securityBypass` and the workspace `scpk:` pin are rejected at load time.

### Phase 4 — Release Management
- **`scpk change`, `scpk version`, `scpk publish`**: MiMa / tasty-mima compatibility checks, workspace version propagation, keyless Sigstore signing on by default (plus PGP where Central requires it), and per-group signature verification policies (`#54`). (`versioning:` is currently rejected at load time; `publish:` and `versionScheme:` are stored but not yet acted on.)

### Phase 5 — Ecosystem & Future
- Optional **Web UI** for watching shared daemons, worktrees, and build diagnostics (`#29`).

---

## Intentionally delegated outside `scpk`

Following the **"Cargo for Scala" paired with `mise`** model, these areas are deliberately left to `mise` and standalone tools rather than built into `scpk`:

- **JDK & `scpk` installation**: Delegated to `mise` (`#39`, `#42`)—`toolchain.jdk` will enforce the version, not download JDKs.
- **Repo-wide shell tasks & CI orchestration (`tasks:`, `pipelines:`, `pipelineBase:`, `scpk pipeline`)**: Delegated to `mise` (`#51`, `#52`); legacy keys point users to `mise` / `generators:`.
- **Formatting & linting (`scalafmt`, `scalafix`)**: Delegated to `mise` and standalone tools consuming `scpk`'s SemanticDB and `--json` metadata (`#47`).
- **Bespoke `setup-scpk` GitHub Action**: Replaced by `jdx/mise-action` + `actions/cache` once `scpk` lands in the `mise` / Aqua registry (`#42`).

For the full historical design notes and milestone log, see [`internal-docs/design.md`](https://github.com/gatorcse/scpk/blob/main/internal-docs/design.md) and [`internal-docs/roadmap.md`](https://github.com/gatorcse/scpk/blob/main/internal-docs/roadmap.md) in the repository.
