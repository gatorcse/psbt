# scpk — design exploration

> Status: **exploration / RFC**. Written 2026-11-24. The CLI is named `scpk` (Scala package).
>
> **Scope update (2026-12-01):** Post-M1, `scpk` sharpens its positioning to **"`cargo` for Scala," paired with `mise` as the outer toolchain manager and repo-wide task runner**. Rather than rebuilding general `tasks:`/`scpk pipeline` orchestration, JDK provisioning, or `scalafmt`/`scalafix` runners inside `scpk`, those repo-wide workflows belong in `mise`, while `scpk`'s scope covers the Scala workspace graph, universal lockfile, shared Zinc compilation daemon (with JDK 25 Leyden AOT), forked tests, IDE/agent bridges, and `--json` metadata (implemented), plus declarative per-module `generators:` (planned for Phase 2) and publishing/MiMa (planned for Phase 4). The rest of this document preserves the original 2026-11-24 RFC; sections and examples describing `tasks:` / `pipelines:` / `scpk pipeline` (including `tasks.generate` and `generatedSources`), `boot.jdk` provisioning, or built-in `scalafmt`/`scalafix` runners are superseded by [internal-docs/roadmap.md](roadmap.md) (where `scpk ci` remains the Scala CI entry point, `mise` owns tool/JDK provisioning, and planned Phase 2 `generators:` replaces `tasks.generate` and `generatedSources`).
>
> Research inputs: pnpm 11/12 and aube docs, coursier 2.1.27 source and docs, bleep
> 1.0.0-M16, Metals v2.0.0-RC1, sbt 2.1, Mill 1.x, Zinc 2.1, JDK 25 Leyden JEPs, plus local
> measurements (marked *measured*). Claims we could not verify are marked **[unverified]**.

---

## 0. TL;DR — recommended decisions

| Question | Recommendation |
|---|---|
| Positioning | A **package-manager-first** workspace tool (pnpm/aube shaped) that also compiles, rather than a build tool that also resolves. bleep already ships much of the "fast build tool" half — see [§2](#2-landscape-and-what-bleep-already-did). |
| Config layout | **Split**: root `scpk-workspace.yaml` (members, catalogs, policy, versioning) + one `scpk.yaml` per module (its deps, build settings, and planned `generators:`). Sharing via named **presets**. `scpk graph` / `scpk config --resolved` give back the single explicit view. |
| Config format | YAML with a published JSON Schema; unknown keys are errors with did-you-mean (pnpm 12 behaviour). |
| CLI language | **Rust.** It owns everything that does not need a JVM: config, graph, hashing, no-op detection, lockfile fetch, cache restore, reporting. |
| Compiler side | A **Scala JVM worker** (“`scpkd`”) that embeds **Zinc 2.1** directly — *not* Bloop. Narrow protocol: compile/test/run requests in, structured events out. All scheduling stays in Rust. |
| Daemon? | **Yes locally** (one shared per-user daemon per `(scpk version, worker JDK)`, idle-timeout, serves every workspace and worktree). **In CI, the same worker runs in the foreground for the life of the job** with a JDK 25 AOT cache. Zinc cannot be made fast enough cold: JIT warmup is 3.4–5× (*measured*). |
| Dependencies | **In-process pure-Rust resolution via [`rustier`](https://github.com/gatorcse/rustier)** (Coursier-compatible semantics) with universal locking across standard OS/arch systems (§5.4). Replaced the earlier `cs` CLI (`#37`) and JVM `worker/resolver` sidecar (§5.2.1). |
| Lockfile | **Yes**, our own (`scpk-lock.yaml`), because nothing in the Scala ecosystem has one. Restoring from the lock needs no resolver, only intransitive downloads with sha256 verification, so the Rust CLI does it itself from Phase 1, writing a coursier-compatible cache layout. |
| Semver ranges | **Exact versions only** in manifests, catalogs, and BOMs (ranges are rejected at load time). `scpk config` preserves a `source` provenance chain (`inline`, `catalog`) with each step's `declared` string; bounded compatible upgrades belong in future `scpk outdated`/`update` commands. |
| Agents | **`scpk mcp`** is a first-class front-end from Phase 1. It is a thin layer over `--json` and the event stream, owns a foreground worker in Phase 1 and uses the shared daemon from Phase 2, and is token-frugal by default (§9.3). |
| Reporting | Everything is an **event stream** (NDJSON). Reporters (tty, GitHub, JUnit, JSON, SARIF, MCP) are consumers. The plugin API is mostly “subscribe to events / contribute facts”. |
| IDE | Write **`.metals/mbt.json`** for Metals v2's fast path (Scala 2.12, 2.13 and 3; full speed needs Scala 3.3.8+ or 3.8.4+). Serve a **narrow, well-implemented BSP**. For IntelliJ, add `scpk ide idea` (generated `.idea` XML) early and a native ExternalSystem plugin in Phase 5, so we're not stuck with IntelliJ's weaker BSP experience (§10). |
| Worktrees | Shared daemon + shared coursier cache + **copy-on-write seeding** of build outputs and portable Zinc analysis from a sibling worktree or the remote cache: `scpk worktree add` gives a warm incremental build. |

---

## 1. Goals and non-goals

**Priorities (from the brief):** speed, reportability, DX, in that order of tie-breaking.

Concretely:

1. **Cold CI start is effectively free.** A no-op or cache-hit `scpk pipeline` in a fresh GitHub Actions runner never boots a JVM. Target: < 300 ms of tool overhead on a warm runner cache for a 50-module workspace.
2. **Every result is structured.** Diagnostics, test results, dependency facts and timings are data first and text second. GitHub annotations, step summaries, JSON for agents and SARIF are all just renderings of that data.
3. **Config is data, not code.** No compiling the build to learn what the build is. Any tool (Renovate, an agent, `jq`, an IDE) can read and edit it.
4. **Familiar to anyone who has used pnpm**: workspaces, `workspace:` protocol, catalogs, filters, `tasks` / `pipeline`, `change` / `version` / lanes.
5. **Ecosystem-compatible**: same coursier cache, same Maven repositories, publishes normal POMs, consumable by sbt/Mill/Gradle users.

**Non-goals:**

- sbt's arbitrary task/setting graph with scopes (axes) and in-process plugins.
- Being a general polyglot build system (Bazel/Pants). JVM languages first: Scala 2.13/3 and Java, Kotlin maybe later.
- Our own dependency resolution algorithm.
- A plugin ecosystem that runs inside the build process.

---

## 2. Landscape, and what bleep already did

The research surprised us: **bleep has moved a long way since Bloop.** As of 1.0.0-M16 (Nov 2026, still milestone, essentially one maintainer):

- GraalVM-native CLI. It **replaced Bloop** with its own Zinc daemon, `bleep-bsp`, one per (bleep version × JVM) shared by every workspace. The maintainer's PR [#496](https://github.com/oyvindberg/bleep/pull/496) claims ~12 ms to connect and ~200 ms for a no-op compile of 34 projects.
- Portable Zinc analysis (path markers in the style of sbt 2's `MappedVirtualFile`). On a 78-project build, clean → pull → compile went from 22 minutes to 16 seconds.
- `--invalidated=origin/main` change detection plus an S3 remote cache.
- GitHub `::error`/`::warning` annotations, `$GITHUB_STEP_SUMMARY`, JUnit XML, `-o json`, and an **MCP server**.
- A single `bleep.yaml` with templates, `extends`, and a `cross:` matrix; sbt/Maven import.
- Their documented pain: users accumulate stale multi-GB daemons, which led to `bleep server ls/top`, an idle timeout and a heap governor.

Other relevant prior art:

- **sbt 2.x**: `sbtn` native client by default, hermetic task cache, Bazel-compatible remote cache.
- **Mill 1.x**: native launcher, daemon by default, and declarative `build.mill.yaml` since 1.1.
- **scala-cli**: Bloop by default.
- **Metals v2** (RC1, Oct 2026): builds its own index and needs build tools mostly for *metadata* (`mbt.json`).

**What scpk does that bleep doesn't** (the reason to exist rather than contribute):

| | bleep | scpk |
|---|---|---|
| Mental model | Build tool | Package manager + workspace orchestrator (pnpm) that compiles |
| Config | One root file + templates | Workspace file + per-module manifests (pnpm) |
| Lockfile | None found **[unverified]**; user-level resolve cache | Committed `scpk-lock.yaml` with sha256, toolchain pinned too |
| Catalogs, `workspace:` protocol | Not like pnpm | First-class |
| CI fast path | Native CLI → JVM daemon | **No JVM at all** on no-op/cache-hit paths (lockfile restore, remote cache, annotations all in Rust) |
| Remote cache | Explicit `pull`/`push` | Transparent inside `scpk pipeline` |
| Release management | — | changes / version / lanes / ledger, MiMa-checked bumps |
| Task graph | Fixed built-ins + scripts | pnpm-style `tasks:` with `^dep` edges, inputs/outputs caching |
| CLI language | GraalVM (lost Intel-mac binaries with GraalVM 25) | Rust (cross-compiles everywhere) |

**Open strategic question:** bleep is open source (licence **[unverified — check before reuse]**). Its `bleep-bsp` Zinc-daemon work, portable analysis, and sbt importer are directly reusable ideas, and possibly code. It is worth one conversation with its maintainer before writing a compile server from scratch.

---

## 3. Architecture

See [Application API](application-api.md) for the current crate boundaries, frontend operations and dependency checks.

```mermaid
flowchart TB
    subgraph clients["Clients"]
        direction LR
        user["Developer / CI"]
        agent["AI agent"]
        ide["IDE: IntelliJ, Metals"]
    end

    subgraph cli["scpk: Rust, one static binary, no JVM"]
        direction TB
        front["Front-ends: CLI, MCP server, BSP"]
        core["Config + module graph<br/>Task scheduler<br/>Hashing and no-op detection"]
        deps["Lockfile + in-process rustier resolver<br/>Locked-artifact fetcher"]
        out["Event log (NDJSON)<br/>Reporters<br/>Remote cache client"]
        front --> core
        core --> deps
        core --> out
    end

    subgraph jvm["Out-of-process helpers"]
        direction LR
        scpkd["scpkd: Scala on the worker JDK (25+)<br/>Zinc 2.1, scalafmt, scalafix, JS/Native linkers<br/>Shared daemon locally, foreground in CI"]
        testjvm["Forked test/run JVM<br/>project JDK, sbt test-interface"]
    end

    subgraph disk["Shared on-disk state"]
        direction LR
        cscache[("Coursier cache<br/>shared with sbt, Mill, scala-cli")]
        outdir[("Per-worktree .scpk/out<br/>classes + portable Zinc analysis")]
        taskcache[("Task cache<br/>local + remote")]
    end

    clients --> front
    core -- "JSON lines: stdio (Phase 1), unix socket (daemon)" --> scpkd
    core -- "spawn" --> testjvm
    scpkd -- "events stream back" --> out
    testjvm -- "events stream back" --> out
    deps --> cscache
    scpkd --> outdir
    out <--> taskcache
```

Only the Rust box runs on every command. Everything in "Out-of-process helpers" starts only when the work needs it (§3.2).

### 3.1 Division of labour

**Rust CLI (`scpk`) does everything that does not need a JVM:**

- parse and validate config, expand presets and catalogs, build the module graph
- resolve Maven/Scala dependencies in-process via `rustier` (when the lockfile is missing or stale) and query dependency graphs/versions (`why`, `outdated`, `update`, sources)
- read the lockfile; fetch locked artifacts directly (HTTP + sha256) into the coursier cache layout
- fingerprint inputs (git blob OIDs where possible, as bleep and Metals v2 do) and decide no-ops
- schedule tasks; restore and push the remote cache; run shell tasks
- render every report; serve BSP and MCP front-ends

**JVM worker (`scpkd`) is deliberately dumb.** The request is "compile this module with this classpath, these sources and these options, analysis file here, mapping roots here". The worker streams diagnostics and progress events back, then returns the analysis and products. It has no notion of a workspace graph. The wire format is [internal-docs/worker-protocol.md](worker-protocol.md) (JSON lines); the CLI normalises worker events into the §9.1 event schema (workspace-relative paths, `edit` shape, categories). Rust can therefore:

- swap the worker implementation (embedded Zinc today; a Leyden or CRaC snapshot tomorrow);
- run several workers;
- and keep the worker reusable by other tools.

This is the Pants/Bazel shape: a native orchestrator with persistent JVM workers, which is proven at scale.

**Resolver.** In-process pure-Rust [`rustier`](https://github.com/gatorcse/rustier) with Coursier-compatible semantics (see [§5](#5-dependencies-and-coursier)). A frozen install skips resolution. For direct anonymous HTTP(S) repositories, scpk supplies Rustier's replay API with the selected lock entries, byte lengths, SHA-256 digests and repository hints. Each replay checks current group routing. New downloads must verify before publication. A size mismatch on a complete response terminates the transfer immediately. Cache-only lookup reconstructs classpaths without downloading, including from a new BSP process.

The existing scpk fetcher handles the entire projection if a repository needs credentials or a mirror, a proxy is configured, a repository URL is outside replay’s supported HTTP(S) roots, or a v1 key names a snapshot (including a timestamped snapshot). Choose the implementation before starting a transfer. A failed transfer never switches implementations. Both paths leave lock parsing, system selection, workspace outputs and rollback in scpk.

### 3.2 Hot paths, and which ones touch the JVM

| Command | JVM? | Notes |
|---|---|---|
| `scpk install` / `scpk ci` with up-to-date lock | No | Rust fetches missing jars by URL + sha256. No POMs, no resolution rounds (§5.2). The JDK is the one found on the machine (`SCPK_JAVA`, `SCPK_JAVA_HOME`, `JAVA_HOME`, `PATH`); no `cs java-home`. |
| `scpk install` with stale lock | No | In-process pure-Rust resolution via `rustier` (no JVM required). |
| `scpk compile` no-op | No | Fingerprint check in Rust; bleep's ctime-manifest trick (5 s → 5 ms per project). |
| `scpk pipeline` all cache hits | No | Restore outputs + replay logs/annotations from the remote cache. |
| `scpk compile` with changes | Yes | Daemon locally; foreground worker in CI. |
| `scpk test` | Yes | Forked JVM per test run (needed for isolation anyway). |
| `scpk graph`, `scpk why`, `scpk outdated`, `scpk deps --json` (§5.8) | No | Pure Rust (locked graphs or in-process `rustier` queries). |

---

## 4. Configuration model

### 4.1 Single root config vs per-module manifests

| | Single root (sbt, bleep, Mill YAML) | Split (pnpm, Cargo, aube) |
|---|---|---|
| “Show me the whole build” | One file | Needs a command (`scpk graph`, `scpk config --resolved`) |
| Locality / ownership | Everything in one hot file: merge conflicts, CODEOWNERS can't be scoped | Deps sit next to code; CODEOWNERS per module; less churn on a shared file |
| Agents | Must edit a large shared file | Edit the module they are working in |
| Moving or copying a module | Edit two places | Move a directory |
| Startup cost | 1 parse | N parses — irrelevant in Rust (~hundreds of small YAML files in low ms), and cacheable by mtime |
| Shared settings | Templates in the same file | Needs an explicit sharing mechanism (below) |
| Familiarity for our target users | sbt/bleep users | pnpm/Cargo users |

**Recommendation: split, pnpm style.**

- **Root `scpk-workspace.yaml`** owns workspace-wide concerns:
  - members (globs)
  - catalogs, dependency bundles, overrides
  - repositories and credentials references
  - toolchain defaults
  - presets
  - task definitions and pipelines
  - versioning and supply-chain policy
- **Each module's `scpk.yaml`** owns only its identity, its sources, its dependencies (including other workspace modules), its compiler and run settings, and its own task overrides.

The explicitness concern ("A depends on B, here are all my projects") is kept two ways:

1. **Inter-module edges are still declared explicitly** in the dependent's manifest, as pnpm does with `workspace:`.
2. Members are an explicit glob list in the root (or a literal list if you prefer). `scpk graph` prints the resolved whole.

**Delegated workspace declarations (#197).** The root `include` map assigns complete keys or named entries to local files. Each declaration has a single owner. Files are independently parsed and validated before expansion. Ownership paths are workspace-relative and appear in `config explain`. The same reads feed transaction snapshots, proposed edits and BSP invalidation. Lock identity depends on effective inputs, independent of file ownership. See [the include reference](../docs/configuration/workspace.md#include) for constraints and examples.

**Named settings (#198).** The workspace loader validates the settings graph once and resolves each explicit `use` selection per variant. It checks for collisions with local and preset declarations before copying complete values. Source chains in `settingSources` record each selection and the definition, including delegated files. Equivalent inline and shared values produce the same lock inputs. See [module selections](../docs/configuration/module.md#use).

**Single-module projects.** A lone `scpk.yaml` with no workspace file is a valid single-module project, just as a lone `package.json` is, with sources in `src/main/scala` and `src/test/scala` as sbt lays out a single project. Its `scpk.yaml` holds the workspace settings too:

- Every workspace key except `modules` may appear in it (`catalog`, `catalogs`, `repositories`, `toolchain`, `lock`, `overrides`, `presets`, `policy`, …). `modules:` there is an error whose help points at `scpk convert workspace`.
- Keys both files have (`organization`, `boms`, `tasks`, `$schema`) are read as the module's. For one module that means the same as the workspace's.
- `ide` takes both kinds of keys: `metals`, `idea` and `semanticdb` are the workspace's, `primary` the module's.
- Errors keep their line numbers. The file is split by top-level key into two texts with the other half's lines blanked, and each half is parsed as its own file kind. When a split by lines doesn't parse back to the same values (an anchor used across keys, flow style), the halves are re-serialized instead, and errors lose their line numbers but still name the key.

`scpk schema single-module` prints its JSON Schema (`schema/single-module.json`). In a workspace, a workspace key in a module file stays an error, now with help naming `scpk-workspace.yaml`.

`scpk init [DIR]` writes the starting point:

- **Outside a workspace**, it writes a single-module project: `scpk.yaml` with `scala`, `mainClass` and munit, a `Main` and a munit suite under `src/`, and `.scpk/` in `.gitignore`. The module is named after the directory. A directory name that isn't a valid module name (`MyApp`) is lowercased, its other characters become `-`, and the result is written as `name:`.
- **With `--workspace`**, it writes `scpk-workspace.yaml` (Scala and munit in the default catalog, `modules: [modules/*]`) and one app module `modules/app` instead.
- **Inside a workspace**, it adds a library module at DIR, which `modules:` must already match (it does not edit the globs).
- **Inside a single-module project**, it refuses and points at `scpk convert workspace`.

It never overwrites a file, and it loads the result back before returning, removing what it wrote if that fails. It resolves nothing; the first `install`, `compile` or `run` does. `scpk run` needs no module when there is only one.

`scpk convert workspace [--module-dir DIR]` turns a single-module project into a workspace, run from anywhere inside it:

- The module moves to `modules/<name>` (or DIR): its `scpk.yaml`, `src/`, and the first directory of every other source or resource directory its variants use. Everything else stays at the root: the lock, `.scpk/`, `.git`, `.gitignore`, IDE directories, READMEs.
- The workspace keys move into a new `scpk-workspace.yaml` with `modules: ['modules/*']`, block by block with their comments. Comments above a key travel with it. An `ide` with keys of both kinds is split by value.
- The module keeps its name: `name:` is written when the new directory's name differs. So variant ids, `.scpk/out/` and the lock's entries stay the same, and the lock stays fresh, since `inputsHash` holds no paths.
- It refuses, changing nothing, when:
  - the project doesn't load;
  - the target exists or is outside the project;
  - a source directory is the root itself, or one of the root's own entries;
  - the file can't be split by lines.
- The result is loaded back and must have the same module and variant ids, or every change is taken back.
- Tests then run with the module's directory as their working directory.

The reverse (a one-module workspace back to a single file) is not implemented.

### 4.2 Sketch: workspace file

```yaml
# scpk-workspace.yaml
$schema: https://raw.githubusercontent.com/gatorcse/scpk/main/schema/workspace.json
scpk: 0.4.2                       # Phase 3: pinned tool version; older/newer binaries re-exec this one

modules:
  - modules/*
  - apps/*
  - '!**/fixtures/**'

organization: com.acme           # default groupId for publishing

toolchain:
  jdk: temurin:25                # project JDK: release target, runs tests and `run` (§6.3); workspace-only
  scala: catalog                 # default Scala version for modules (key `scala` in the default catalog)

repositories:
  - central
  - id: acme
    url: https://acme.jfrog.io/artifactory/maven
    credentials: env:ARTIFACTORY_TOKEN     # bearer token; or { user: env:U, password: env:P } (§5.7)
    # allowInsecureCredentials: true       # only for an http:// repository that must get credentials (§5.7)
    exclusiveGroups: [com.acme]            # com.acme* comes only from here, and nothing else does (§5.4)

lock:
  # systems: [linux-x86_64, macos-aarch64]   # unset: scpk's default set (the standard five from M2); writing a set out
  #                                          # opts out of default tracking and the M2 upgrade (§5.4 "Systems")
  jdk: 25                        # the default: the project JDK's major version

ide: { metals: true }            # regenerate .metals/mbt.json on every `scpk install` (also `idea: true`); §10

catalog:                         # default catalog → referenced as `catalog`
  scala: 3.9.0                   # the key is the field's natural key: `scala` here, the coordinate for deps
  org.typelevel::cats-core: 2.13.0
  org.typelevel::cats-effect: 3.6.0
  org.scalameta::munit: 1.2.1
  com.fasterxml.jackson:jackson-bom: 2.20.1       # BOMs are catalog entries too (see `boms`)

catalogs:
  scala213:
    scala: 2.13.18
    org.typelevel::cats-core: 2.12.0
  spark:
    org.apache.spark::spark-sql: 3.5.1
  aws:
    software.amazon.awssdk:bom: 2.31.0

boms:                            # applied to every module (Maven BOM import semantics via coursier)
  com.fasterxml.jackson:jackson-bom: catalog      # coord → version: exact, `catalog`, or `catalog:<name>`
  software.amazon.awssdk:bom: catalog:aws         #   `catalog` or `catalog:<name>` (looked up by the
  io.netty:netty-bom: 4.1.115.Final               #   BOM's coordinate); the lock pins the version

overrides:                       # forced versions, workspace-wide (coursier --force-version)
  com.google.guava:guava: 33.4.0-jre

presets:                         # named, mergeable fragments; modules opt in with `extends:`
  library:
    scalacOptions: [-deprecation, -feature, -Werror]
    publish: true
    versionScheme: early-semver
  cross-213-3:
    scala: [catalog, catalog:scala213]    # a list = cross-build over these Scala versions

tasks:                           # pnpm-style task defaults, inherited by every module
  compile: { dependsOn: ['^compile'] }   # built-in tasks need no `run:`
  test:    { dependsOn: [compile], outputs: [] }
  lint:    { outputs: [] }
  fmt:check: { outputs: [] }
  lint:strict:                   # custom task reusing a built-in with arguments
    run: builtin:scalafix --check --config .scalafix-strict.conf
    outputs: []

pipelines:
  default: [fmt:check, compile, lint, test]
  release: [compile, test, mima]

pipelineBase: origin/main

policy:
  minimumReleaseAge: 1d          # see §5.6
  versionConflicts: error        # sbt-style eviction errors using info.versionScheme

versioning:
  changes: .changes
  fixed: [[core, core-testkit]]
  lanes: { api-next: rc }
```

### 4.3 Sketch: module manifest

```yaml
# modules/core/scpk.yaml
name: core                       # artifactId = core_3 on publish (core_sjs1_3 for Scala.js)
extends: [library, cross-213-3]
platforms: [jvm, js]             # variants = platforms × scala versions → core@jvm-3, core@js-2.13, …

dependencies:
  org.typelevel::cats-core: catalog
  io.circe::circe-core: 0.14.10              # exact version; see §5.5
  util: workspace:*                          # another module in this workspace
  com.acme:auth-client: 3.2.1                # plain Java artifact (single colon)

providedDependencies:
  org.apache.spark::spark-sql: catalog:spark

testDependencies:
  org.scalameta::munit: catalog

boms:                            # added to the workspace's; same coordinate → the module's wins
  com.acme:platform-bom: 2026.11.0 # (workspace BOMs aren't in the merge chain: `!replace` can't drop them)

javacOptions: [-parameters]
ide: { primary: jvm-3 }          # the variant `scpk ide idea` makes the IntelliJ module (default: the first); §10.2
generatedSources: [src_managed]  # Phase 3: dirs under ${outDir} that tasks write; compiled with the sources

variants:                        # per-variant overrides, keyed by variant selector, only when needed
  '2.13':                        # matches every variant on Scala 2.13 (also: 'js', 'jvm-3', …)
    scalacOptions: [-Xsource:3]
    compilerPlugins:             # coord → spec; added as -Xplugin
      org.typelevel:::kind-projector: 0.13.3

tasks:
  generate:                      # module-local task; codegen before compile
    run: scpk run codegen -- --out ${outDir}/src_managed
    outputs: ['${outDir}/src_managed/**']
  compile: { dependsOn: ['^compile', generate] }
```

```yaml
# modules/codegen/scpk.yaml
name: codegen
scala: none                      # Java-only: no Scala suffix, no scala-library; one variant, codegen@jvm
release: 17                      # Java release target; default: the project JDK's major version
mainClass: com.acme.codegen.Main
jvmOptions: [-Xmx1g]             # forked `run` / `test` JVMs
env: { CODEGEN_STRICT: 'true' }

dependencies:
  com.squareup:javapoet: 1.13.0
```

Notes:

- **Dependency syntax** keeps the Scala convention (`::` cross-version, `:::` full version, `:` plain Java). Keys are coordinates and values are version specs, so Renovate and agents can edit a single line. Bare names (`util:`) refer to workspace modules.
- **Scopes**: `dependencies`, `providedDependencies` (compile-only), `runtimeDependencies`, `testDependencies`. Four is deliberately small; no Ivy configurations.
- **Catalog references** look up the field's natural key: for a dependency, its coordinate (`catalog` → default catalog, `catalog:spark` → the `spark` catalog). The default catalog is written as a bare `catalog` (also accepted: `catalog:default`, or a quoted `'catalog:'`) because a trailing `:` is not valid in a YAML value (pnpm can use `catalog:` only because package.json is JSON). For `scala`, the natural key is `scala`. Catalog entries must be exact versions (§5.5). A variant that needs a different version uses a `variants` override:
  ```yaml
  variants:
    '2.13':
      dependencies:
        org.typelevel::cats-core: catalog:scala213   # looks up org.typelevel::cats-core in catalogs.scala213
  ```
- **Source layout** is sbt/Maven's by default: `src/main/scala`, `src/main/java`, `src/main/resources`, `src/test/scala`, `src/test/java`, `src/test/resources`. Version- and platform-specific directories (`src/main/scala-2`, `scala-3`, `scala-2.13`, `scala-jvm`, `scala-js`, `scala-native`, and their `src/test/…` twins) are added automatically for the variants they match. `sources`, `resources`, `testSources` and `testResources` (lists of directories relative to the module) replace the defaults. They may point anywhere inside the workspace (a shared `../shared` directory is a common sbt layout); absolute paths and paths that leave the workspace root are errors.
- **`${outDir}`** is `.scpk/out/<variant-id>/`. `generatedSources` lists directories relative to it; tasks write them and they join the compile sources. Because tasks arrive in Phase 3, so does `generatedSources`; until then both are "not supported yet". In the sketches above, `tasks`, `pipelines`, `pipelineBase`, `generatedSources`, `policy` and `versioning` are later-phase keys.
- **`scala: none`** marks a Java-only module: no suffix, no scala-library, variant id `<name>@jvm`.
- **`compilerPlugins`** maps a coordinate to a spec, like dependencies. `:::` coordinates are resolved full-cross (`_<full Scala version>`). Every plugin jar is passed as `-Xplugin:<jar>`, Scala 3 plugins included.
- **Java and run settings:** `javacOptions`; `release`, the Java release target (default: the project JDK's major, §6.3); `mainClass`; `jvmOptions` and `env` for forked `run` and `test` JVMs.
- **Exclusions and classifiers** use an expanded object form when needed:
  ```yaml
  dependencies:
    org.foo:bar:
      version: 1.2.3
      exclude: [org.slf4j:*]
      classifier: linux-x86_64
  ```

### 4.4 Sharing from parent to child

pnpm has almost no inheritance; it relies on catalogs and root-level settings. We need slightly more because of scalac options and cross builds. Four mechanisms, in priority order:

1. **Catalogs.** Versions, defined once and referenced everywhere. Named catalogs replace sbt's `val catsVersion = …` idiom.
2. **Root `tasks:`.** Defaults inherited by every module and overridable per module (pnpm 12 semantics: an unconfigured task defaults to `dependsOn: ['^self']`, where `^self` means the same task in each upstream module).
3. **Presets + `extends:`.** Named fragments merged into the module in order, by the rules below. A `!replace` YAML tag on a value (`scalacOptions: !replace [-deprecation]`) replaces instead of merging. This is bleep's templates idea, but the presets live in the root and are referenced from leaves.
4. **Config dependencies** (later). Presets and catalogs published as a Maven artifact (`com.acme:scpk-presets:1.4.0`) and pinned in the lockfile's boot section, so an org can share them across repos. This mirrors pnpm's `configDependencies`.

Directory-based implicit inheritance (child configs silently picking up parent-directory config) is **not** supported: everything a module gets is visible from its own file plus `extends:`. `scpk config core --resolved [--json]` prints the fully expanded result, and `scpk config core --explain scalacOptions` shows where each value came from (as `aube config explain` does).

#### Effective variant config (normative)

**Order.** A variant's effective config is built by merging, later over earlier:

1. toolchain defaults (`toolchain:` in the workspace);
2. presets, in `extends` order. A preset may itself have `extends`; expansion is depth-first, each preset's own `extends` applied before the preset, and a preset already applied is skipped. A cycle is an error;
3. the module file;
4. each `variants` entry whose selector matches the variant, in file order (later wins). Entries contributed by presets come first; an entry repeated under the same selector merges into the first.

**Merge rules.**

| Value | Rule |
|---|---|
| Map | Merge by key, recursively. |
| Scalar | Later replaces earlier. |
| List | Append, **without** deduplication. |
| Set-like list: `extends` | Append, deduplicated (first occurrence kept). |
| `scala`, `platforms` | Always **replace** (`platforms` is also deduplicated). They define the matrix, so a module's `scala:` overrides a preset's list rather than growing it. |
| Any value tagged `!replace` | Replaces. |

**Where keys may appear.**

- A preset may contain any module key except `name`.
- A `variants` entry may contain any module key except `name`, `extends`, `platforms`, `scala`, `variants` and `ide`.
- `toolchain.jdk` is workspace-only in v1. A module sets its Java target with `release`.

**Variant ids** are `<module>@<platform>-<scala binary>` (`core@jvm-3`, `core@js-2.13`), or `<module>@jvm` for a Java-only module. A module's `scala` list may therefore hold at most one version per binary version; `[3.8.4, 3.9.0]` is an error.

**Selectors** (keys of `variants`, and the part after `@` in filters) have the form `<platform>`, `<scala>` or `<platform>-<scala>`, where `<platform>` is `jvm`, `js` or `native`, and `<scala>` is a Scala binary version (`3`, `2.13`) or a full version (`3.9.0`, `3.8.0-RC1`, which may itself contain `-`). A variant matches if every given part matches; a selector that matches no variant is an error. In filters, `-F core` matches every variant of `core`, and globs work (`-F 'core@jvm-*'`).

### 4.5 Cross-building

This is Scala-specific and has no pnpm analogue. A module's variants are `platforms × scala versions`, optionally pruned with an `exclude` list. A variant id looks like `core@jvm-3` or `core@js-2.13`; a Java-only module (`scala: none`) has one variant, `codegen@jvm` (id and selector grammar in §4.4).

- `workspace:` edges match variants by platform and Scala binary version, failing with a clear error when no match exists. An edge to a Java-only module matches any JVM variant.
- The lockfile has an entry per variant, resolved jointly with its upstream workspace modules (§5.4).
- Filters understand variants: `scpk test -F core@jvm-*`; `-F core` selects every variant of `core`.

### 4.6 Format choice

**YAML** with a published JSON Schema. Reasons:

- pnpm, aube and bleep use it, so our audience already knows it;
- editors give completion from the `$schema`;
- Renovate understands YAML.

TOML is the main alternative (Cargo, Mill YAML aside) and is arguably safer: there's no Norway problem, so `no` and `3.10` stay strings. We would mitigate YAML's pitfalls by treating every version field as a string in the schema and rejecting unquoted floats.

Unknown keys are **errors** with did-you-mean suggestions, matching pnpm 12's `ERR_PNPM_UNRECOGNIZED_WORKSPACE_SETTINGS`.

**The v1 schema is defined up front** and accepted from Phase 1. A key for a feature that isn't implemented yet is an error — "`<key>` is not supported yet (planned for Phase N)" — whenever it would change behaviour (`platforms: [jvm]` is fine in Phase 1; `platforms: [jvm, js]` is not). It is never silently ignored.

---

## 5. Dependencies and coursier

**Dependency bundles.** A workspace `bundles` entry defines a map of external coordinates to version declarations. A list of coordinates abbreviates default catalog references. A `bundles` sequence inside a module or variant dependency map selects each member in that scope. A scalar sibling dependency named `bundles` retains its ordinary meaning. Expansion tracks each list occurrence across preset and variant merges, with the member's version owned by the bundle, its referenced catalog or its applicable BOM. Requests from multiple sources remain separate until reconciliation. Only the effective requests contribute to the lock inputs. See [dependency bundles](../docs/guide/dependencies.md#dependency-bundles).

### 5.1 What coursier gives us (and what it doesn't)

Coursier 2.1.27 is a compatibility reference. scpk runs `rustier` in process (§5.2). These observations describe Coursier itself.

- Maven and Ivy resolution with ~10 years of edge cases handled: parent POMs, properties, `dependencyManagement`, profile activation, relocations.
- **BOMs**: `--bom`, `Dependency.addBom`.
- Forced versions with patterns; exclusions; classifiers and types.
- Scala `::` and `:::` coordinates with platform suffixes for JS and Native.
- Reconciliation strategies and strict rules.
- Maven ranges and Ivy dynamic versions.
- Gradle Module Metadata (experimental).
- Offline mode; mirrors including `settings.xml`; credentials; proxies.
- Parallel downloads with retry/backoff and 429 handling.
- The shared cache used by sbt, Mill, scala-cli and bleep.
- JVM management (`cs java`, JVM index v2 with checksums).

**Coursier does not give us:**

| Missing | Notes |
|---|---|
| A lockfile | [coursier#1487](https://github.com/coursier/coursier/issues/1487) is still open; neither sbt, Mill, scala-cli nor bleep has one. |
| SHA-256 in its report | The report has no checksums or repository IDs. |
| A non-JVM API | No C ABI, no RPC. |
| npm-style ranges and semver conflict policy | Coursier reads `info.versionScheme` but doesn't enforce it. |
| “outdated / update” UX | |
| Publishing | `coursier/publish` is archived; it now lives on as `scala/scala-publish`. |
| Version-range unions | Only the last interval is kept. |

### 5.2 Using coursier from Rust

> Historical decision table below: `scpk` initially shipped Phase 1 using `cs` and then the JVM `worker/resolver` sidecar (§5.2.1), before superseding both with in-process pure-Rust [`rustier`](https://github.com/gatorcse/rustier) resolution (PR #127).

| Option | Verdict |
|---|---|
| Spawn native `cs` and parse `fetch -j` JSON | **Phase 1.** Zero build cost. `cs fetch` gives the graph as JSON; `cs resolve` is text only; versions come via `cs complete-dep org:name:` (text). There are hidden but real flags: `--bom`, `-V`, `--intransitive`, `--reconciliation`, `--strict`, `--rule`, `--checksum`, `-m offline`. The limitation is that errors are only stderr text. |
| Own resolver sidecar: a small Scala 3 app on the coursier API (`worker/resolver`), JSON lines over stdio | **Interim (retired in PR #127).** Structured errors, the repository and file of every artifact, `groups` enforced inside resolution, the whole resolution context (OS, arch, JDK) for every system of a universal lock, version listing and the dependency graph. Design and measurements: §5.2.1. |
| Host the resolver inside `scpkd` | Rejected. Dependency resolution would depend on a running JVM. |
| JNI or GraalVM `--shared` C library | Possible but adds little over a sidecar process. Skip. |
| Reimplement in Rust | **Initially rejected, later realized via [`rustier`](https://github.com/gatorcse/rustier).** Originally skipped because reimplementing profiles, BOM import cycles, relocations, Gradle variant matching, and coursier's latest-wins semantics inside `scpk` risked divergence and months of work; `gatorcse/rustier` later filled this gap as a standalone Coursier-compatible Rust crate, replacing `worker/resolver` in PR #127. |

**Current implementation.** [scpk-resolve](../crates/scpk-resolve/src/resolver/mod.rs) calls `rustier` in process. The planner supplies ordered typed roots with cross-version names, classifiers, types, exclusions and transitivity. Requests include the applicable BOMs and overrides. Compile and test-runtime classpaths reconcile independently. The resolver shares a runtime and host throttle, with repository, cache and machine settings supplied explicitly. Resolution requires neither `cs` nor a JVM.

#### Who downloads what, and why

| Operation | Work performed |
|---|---|
| Stale inputs, non-frozen install | Rustier resolves the affected requests using Maven metadata and downloads artifacts for the locked systems. scpk records the resulting classpaths, sizes and SHA-256 digests. |
| Current lock, including frozen install | scpk selects the requested systems and restores missing files from the lock without resolving POMs. A stale or missing lock fails a frozen install. |
| Version queries, `why` and missing IDE sources | scpk uses the corresponding in-process resolver APIs. A version query has its own refresh policy. |

[Verified replay](../crates/scpk-resolve/src/resolver/replay.rs) handles eligible direct anonymous HTTP(S) restores. scpk supplies the locked sizes, digests and repository hints and checks current routing. If the projection needs credentials, mirrors, proxies, snapshots or unsupported roots, scpk uses its [Rust fetcher](../crates/scpk-resolve/src/fetch.rs) for that projection. New downloads must verify before publication. The repository hint never overrides group routing or the digest.

Both paths share the Coursier cache layout (§5.3). The [cache interoperability test](../crates/scpk/tests/integration/install.rs) runs `cs` and scpk concurrently against an empty cache. The Coursier executable is a test dependency for cache interoperability. Running scpk itself does not require it.

#### 5.2.1 The resolver sidecar

**Retired in #127.** The current resolver is the Rust library described in §5.2. No resolver classpath, JVM, helper list or resolver selection environment variable is needed.

**Current packaging.** [`sbt embedHelpers`](../worker/build.sbt) copies exactly two plain JARs, `scpk-compile-worker.jar` and `scpk-test-runner.jar`. The [release workflow](../.github/workflows/release.yml) sets `SCPK_EMBED_HELPERS_DIR` when building the Rust binary. At runtime [helper lookup](../crates/scpk-jvm/src/helpers.rs) materializes the embedded bytes atomically at `<cache>/scpk/helpers/<sha256>.jar` without a download. Development builds can use the checkout outputs or the `SCPK_WORKER_JAR` and `SCPK_TEST_RUNNER_JAR` overrides. See [releasing](releasing.md) for the build procedure.

**Decision history.** The original `cs` subprocess could not independently control OS and architecture profile activation per target system. The interim Scala sidecar added structured requests, repository routing and multi-system resolution. It also introduced JVM startup costs, a third embedded JAR and a pinned bootstrap list. In-process Rustier retained those resolution capabilities and removed the resolver process. The [archived sidecar design and measurements](https://github.com/gatorcse/scpk/blob/9e53ef26129c0f359295ac5b9fcfdaf7c64624b8/internal-docs/design.md#L566-L816) describe that retired implementation.

### 5.3 Cache sharing

Use the user's existing coursier cache (`COURSIER_CACHE` or the platform default), so downloads are shared with sbt, Mill, scala-cli and bleep, and worktrees cost nothing extra.

In CI, the `setup-scpk` action caches it, keyed by the lockfile hash and the runner's host system (a frozen restore fetches only that system's files, §5.4).

### 5.4 Lockfile: `scpk-lock.yaml`

Design goals, taking lessons from pnpm 12's experimental v13 lockfile format: few merge conflicts, one entry per artifact, sorted, stable.

```yaml
lockfileVersion: 1
systems: [linux-aarch64, linux-x86_64, macos-aarch64, macos-x86_64, windows-x86_64]   # see "Systems" (also defaultSystems and nativeMappings)
jdk: 25
bootInputs: sha256:…             # repositories + systems + jdk + active age policy

boot:                            # everything needed before a JVM starts; lists reference `artifacts`
  jdk:                           # planned format (not written by Phase 1): project JDK per system, a JVM index id
    linux-x86_64:  { id: temurin:25.0.1 }
    macos-aarch64: { id: temurin:25.0.1 }
  scala-compiler@3.9.0: [org.scala-lang:scala3-compiler_3:3.9.0, org.scala-lang:scala3-library_3:3.9.0, …]
  compiler-bridge@3.9.0: [org.scala-lang:scala3-sbt-bridge:3.9.0]
  compiler-bridge@2.13.18+zinc-2.1.0: [org.scala-sbt:compiler-bridge_2.13:2.1.0]   # Scala 2 bridges come from Zinc
  worker: [dev.scpk:scpk-worker_3:0.4.2, …]
  test-runner: [dev.scpk:scpk-test-runner_3:0.4.2, org.scala-sbt:test-interface:1.0, …]
  tools:                         # planned format (not written by Phase 1)
    scalafmt@3.10.1: [org.scalameta:scalafmt-cli_2.13:3.10.1, …]
    scalafix@0.14.4: [ch.epfl.scala:scalafix-cli_2.13.18:0.14.4, …]

variants:                        # keyed by variant id, even for single-variant modules
  core@jvm-3:
    inputsHash: sha256:…
    compileClasspath:            # ordered
      - { module: util@jvm-3 }
      - org.typelevel:cats-core_3:2.13.0
      - io.circe:circe-core_3:0.14.10
      - …
    runtimeClasspath: [ … ]
    testCompileClasspath: [ … ]
    testRuntimeClasspath: [ … ]

artifacts:                       # group:artifact:version[:classifier][@type]; one entry per file
  org.typelevel:cats-core_3:2.13.0:
    repo: central                # repository id from config, never a mirror: a hint for restores
    sha256: …
    size: 6012345
  io.netty:netty-transport-native-epoll:4.1.115.Final:linux-x86_64: { … }
```

#### Variants

Each variant locks four ordered classpaths:

| List | Contents |
|---|---|
| `compileClasspath` | `dependencies` + `providedDependencies` |
| `runtimeClasspath` | `dependencies` + `runtimeDependencies` |
| `testCompileClasspath` | `compileClasspath` + `testDependencies` |
| `testRuntimeClasspath` | `runtimeClasspath` + `providedDependencies` + `testDependencies` |

- **Workspace modules** (`workspace:*`) appear as references (`{ module: util@jvm-3 }`), not artifacts: every upstream variant in the transitive closure, in dependency order, before the external artifacts, which follow coursier's order. A direct `workspace:*` reference lands on the lists its declaring scope feeds (table above), so one under `testDependencies` is on the test lists only. From there the closure follows each upstream module's `dependencies` on every list and its `runtimeDependencies` on the runtime lists, never its provided or test dependencies. An opt-in `workspace:test` entry in `testDependencies` additionally contributes `{ module: util@jvm-3, test: true }` (`test-classes`, `testResources`) and follows upstream `providedDependencies`, `testDependencies`, and transitive `workspace:test` edges on the test classpaths (`scpk convert testkit` migrates these to regular `*-testkit` modules).
- **Resolution is joint within each classpath.** Each variant resolves its own applicable dependencies together with those exported by its upstream variants, separately for compile, runtime, test compile and test runtime. The same coordinate may request different exact versions across scopes. Overlapping requests reconcile to one version per classpath under the usual conflict policy.
- **Exact versions only, no `catalogs` or `specifiers` lock tables.** Because manifests, catalogs, and BOMs hold exact versions (§5.5), there are no range selections to pin across re-locks and moving an exact version into a catalog does not alter `inputsHash`. A joint resolution applies one version per BOM coordinate: the variant's own, else the nearest upstream variant's. A Java-only module skips workspace BOMs written `org::name`; its own are errors.
- **`inputsHash`** is a sha256 over every effective input that affects the variant's resolution, after presets and `variants` (§4.4): platform and full Scala version, dependencies of every scope (catalog references replaced by their entries), `compilerPlugins`, BOMs, overrides, repositories (ids, URLs and `groups`), the system set, `lock.jdk`, the configured native overrides (`natives:`, `lock.nativeClassifiers`; built-in mappings are versioned in the header instead, "Systems", below) and `policy.minimumReleaseAge` / `minimumReleaseAgeExclude`, plus what joint resolution consumes from each upstream variant in its workspace closure: its compile and runtime dependencies, BOMs and Scala version. An upstream variant's test or provided dependencies and compiler plugins don't affect downstream variants, so editing them re-locks only that variant.
- A variant with `compilerPlugins` also has an ordered `compilerPlugins` list.

**Artifacts** are keyed `group:artifact:version[:classifier][@type]`, with `@type` omitted for `jar`. Each file has one entry, shared by every variant that uses it, holding `repo`, `sha256` and `size`. Version 1 records flattened classpaths. Today `scpk why` reconstructs paths with `rustier` (see the shared graph proposal below). Declared classifiers and types (`classifier: sources`, `type: exe`, `aar`, `test-jar`, `bundle`, …) are locked like any other file, and a direct dependency that resolves to no file is an error naming it, except a plain POM-packaged aggregator (no classifier or non-jar type, such as `groovy-all`), which contributes only its transitive artifacts. **IDE sources jars are not in the lock.** They are fetched on demand and verified against the repository's checksum.

**Boot** records external compiler, bridge and helper runtime dependencies by reference to `artifacts`. The compile worker and test runner themselves ship with the binary (§5.2.1). Rustier is linked into scpk.

#### Shared dependency graphs ([#244](https://github.com/gatorcse/scpk/issues/244))

The ordered classpaths answer *which files load, in what order?* A graph answers *who asked for this module and why did this version win?* Capture those facts from the same resolution that produces each classpath. Offline `why`, tree views, SBOMs and GitHub dependency snapshots can then use the reviewed lock even with an empty cache. Keep the existing artifact table, digest verification and classpath order authoritative for restore.

**What to preserve.** For each root and parent → child relationship, retain the pre-management request when present, the effective request before reconciliation, the selection and any exceptional decision such as an override or eviction. A declaration of `bom`, a managed request of `1.4` and a selection of `1.6` are three different facts. Join declarations from the workspace by their effective inputs so moving an unchanged pin into a catalog does not invalidate the lock. Record the supplying BOM only when the resolver identifies it. A winning BOM group, artifact and version suffice where known. Leave the source unknown where attribution is unavailable. Omit solver traces and precomputed chains.

**Capture boundary.** [`ResolverContext::resolve_with_evidence`](../crates/scpk-resolve/src/resolver/mod.rs) opts into [Rustier graph capture](https://github.com/gatorcse/rustier/blob/68bae277e897b7d79073c6b7adc310838b0b3574/docs/locked-resolution.md) for each request and system. It captures the graph and ordered publication outcomes from the same fetch that produces the classpath, before merging systems. Root order preserves separate requests even when they select one module. Keep graph IDs local to each capture. Publication positions include omitted native siblings and repeated requests, so they cannot index the merged classpath. A failed capture fails that request. New workspaces default to v1 and skip capture.

**How to share data.** Resolve independently first. Share only equivalent results.

1. Each variant has four ordered classpaths across the locked systems, usually 20 combinations. Keep plugin and boot closures distinct from application dependencies. A context identifies the variant and classpath (or a boot entry) and system.
2. Group identical graphs, including their roots and request details. For overlapping graphs, store shared outgoing relationships once and encode only differences in the contexts that need them. For example, two variants might share the same runtime graph, tests add a framework, and only Linux adds a native classifier. A different selected version must replace the affected edge in that context, including any changed descendants. Support removals and an explicit empty child list.
3. Keep distinct paths through the same module when exclusions or transitivity differ. A global union of children can invent a path from a root that excluded it. Preserve classifier/type distinctions, cycles and nodes without JARs. Reconstruct classpath order separately, including the existing per-system fallback when orders conflict.
4. Use deterministic references and ordering. Avoid choosing the first variant as a base or renumbering unrelated nodes on insertion. Compare whole-graph sharing with common edges plus sparse differences. A change to one variant should leave unrelated sections stable.

**Sizing experiment (2026-12-19).** An offline probe at `2847ecb` replayed the four classpath requests per variant and four boot closures per workspace through `rustier` on all five systems. The selected module/version sets matched the existing locks in all 300 contexts. These were local Scala 3 validation subsets of the projects below. Figures are uncompressed YAML bytes added to the unchanged v1 lock.

| Workspace subset | Variants | v1 bytes | Whole graphs, compact | Shared edges, compact | Shared edges, full |
|---|---:|---:|---:|---:|---:|
| Cats | 2 | 14,811 | 4,064 (+27%) | 3,135 (+21%) | 8,121 (+55%) |
| Cats Effect | 7 | 28,494 | 9,873 (+35%) | 5,895 (+21%) | 14,433 (+51%) |
| http4s | 3 | 38,328 | 25,324 (+66%) | 9,311 (+24%) | 24,699 (+64%) |

The sketch used the most frequent outgoing list per path node, grouped contexts with the same roots and exceptions, and recorded requested versions when they differed from the selection. It reconstructed the sampled reachable edges. Compact references used eight hex digits derived from existing coordinate keys, with a disambiguator for repeated path nodes. Full references spelled out the coordinates. These are sizing alternatives only. A production encoding must handle collisions, stable path identity and readable diffs.

**Full evidence experiment (2026-12-20).** The [Rust prototype](../benchmarks/lock_graphs/evidence.md) round-trips complete Rustier fetches, including ordered publication outcomes. On the same 300 contexts, standalone shared graphs added **64–85%**. Using the existing artifact table for ordinary nodes brought that down to **49–61%** (9,027 to 22,169 bytes). Budget about half again as much space on similar workspaces. The earlier 21–24% measured a smaller set of facts. The small synthetic case more than tripled in total size because fixed costs dominate a 643-byte v1 lock. The experiment leaves installs and v1 bytes unchanged.

Version 2 stores environments once per system and groups matching roots, child-list replacements and publication outcomes across contexts. Common child lists are chosen per path occurrence by frequency, with a deterministic tie break. Decode follows only reachable requests in discovery order, then uses Rustier to validate the reconstructed records. Explicit exceptions preserve forced versions, different BOM requests and selections, omitted files, and nonstandard publications. A short reference can abbreviate an existing artifact only if its full definition matches unambiguously. It never substitutes for a digest. The `graphs` mapping binds the fragment to a fingerprint of the same lock serialized as v1. Readers validate one group at a time and check system coverage and ordered publications against the classpaths.

**Migration.** `scpk install --lock-graphs` creates a v2 lock or re-resolves v1 in full. All subsequent writers retain v2. For a partial update, replace stale contexts, drop removed contexts and repack surviving graphs together. Frozen commands never migrate. A missing graph, unsupported format or invalid reference in v2 is an error. The [complete files](../benchmarks/lock_graphs/evidence.md#version-2-lockfiles) grew by 54.5–67.9% on the three subsets, including the YAML indentation.

#### Systems: a universal lock

> New locks default to the standard five systems. `lock.systems` selects an explicit set.

**Terms.** A **system** is an OS and CPU architecture pair (`linux-x86_64`, `macos-aarch64`), following Nix's use of the word. **Platform** keeps its §4.5 meaning: `jvm`, `js` or `native`. The names `lock.systems`, `--system`, `--all-systems`, `natives:` and `lock.nativeClassifiers` were confirmed by the user.

**The lock covers every system the project supports, and each machine uses its own.**

- **The system set** is `lock.systems`. For a new lock the default is the standard set: `linux-aarch64`, `linux-x86_64`, `macos-aarch64`, `macos-x86_64` and `windows-x86_64`. A project can narrow it (`lock.systems: [linux-x86_64, macos-aarch64]`), or extend it with any other system scpk knows the JVM properties for (§5.2.1's table, e.g. `windows-aarch64`).
- **The JDK** is `lock.jdk`, by default the project JDK's major version.
- **Sorting.** The lock's header, every entry's system list and the default set are all sorted, so the same set always serializes the same way.
- **Every variant is resolved per system**, Scala.js and Scala Native ones too. Their artifacts depend on the platform rather than the OS, but an OS-activated POM profile anywhere in the graph still applies, and one resolution would hand some systems the wrong dependencies. In practice their per-system results are identical, so the merge writes plain strings and the lock looks as if they were resolved once; the cost is a few warm resolves on metadata already in memory. Native mappings apply only to JVM variants.

This is the *universal lock* other ecosystems settled on:
- npm, pnpm and Yarn platform packages with `os`/`cpu`: installs skip the other systems, and `supportedArchitectures` fetches them;
- Cargo's `[target.'cfg(...)'.dependencies]`;
- uv and Poetry locks, which record every system's wheel.

scpk needs no change from library authors: the system-specific jars and profiles already exist on Maven Central.

| What differs by system | How scpk handles it | Config |
|---|---|---|
| A dependency a POM switches on with an OS/arch profile (e.g. JavaFX: OS-activated profiles set `javafx.platform`, which picks the classifier jar) | Every classpath is resolved once per system, with that system's OS and arch (§5.2.1) | None |
| A native published as a classifier (Netty's `netty-transport-native-epoll`/`-kqueue`, LWJGL's `natives-*`) | A system → classifier mapping per module adds that system's jar | scpk's built-in mappings; a `natives:` entry overrides one |
| One jar with every native inside (sqlite-jdbc, JNA) | Nothing to do | None |

**Native mappings.** An override looks like this:

```yaml
dependencies:
  - dep: io.netty:netty-transport-native-epoll:4.1.115.Final
    natives:                         # system -> classifier; replaces scpk's built-in mapping
      linux-x86_64: linux-x86_64
      linux-aarch64: linux-aarch_64
      # other systems in the set: no native jar for this module
```

- **Built-in mappings.** scpk ships a mapping table keyed by module, with a version range where a library renamed its classifiers: for example Netty's epoll, kqueue and io_uring transports, and LWJGL's modules. A mapping applies wherever its module appears in a JVM variant's graph, direct or transitive. Rustier then adds the mapped classifier jar at the resolved version, from the repository that served the module. Most projects never write a mapping.
- **Versioned table.** The table has a version number. Each entry keeps a short change log: for every table version that changed it, the **touched range**, the union of the entry's version range before and after that change. A deleted entry leaves a tombstone whose touched range is its last range. So the binary can list, for any (N, M], every version range whose mapping changed, including the parts a newer range dropped (an entry narrowed from 1–3 to 2–3 has touched range 1–3), without shipping old tables.
- **Mapped modules contribute a jar.** A mapping applies only to a module that has an entry on the variant's locked classpaths; the native jar is added next to that entry. A module that is only a POM in the graph (a parent, a BOM, a `type: pom` dependency) gets no native jar. Every library in the built-in table publishes its natives next to a regular jar, so this costs nothing, and it is what makes "affected" decidable from the lock alone.
- **Overrides.**
  - A `natives:` map on a direct dependency replaces the built-in mapping for that module.
  - `lock.nativeClassifiers` in the workspace does the same for a module that only arrives transitively, as `[{module: org:name, natives: {…}}]`.
  - `natives: {}` turns a mapping off.
- **Systems a mapping doesn't list** get no native jar for that module. `scpk install` notes this in its summary. Built-in mappings list only the systems a library supports, so for those it is a note, not a warning.
- **Boot closures** are resolved per system too, because profiles apply there as well. Mappings don't apply to them: none of scpk's boot tools uses classifier natives.

**What decides the system set and the mappings.** A lock must not go stale just because a newer scpk binary has a different default set or a newer mapping table. So both are recorded in the lock's header, and **built-in mappings are not part of `inputsHash`**:

- **The system set.**
  - When `lock.systems` is unset and the header carries `defaultSystems: <set version>`, **the header governs** (default; user may revisit).
  - The binary's default set applies only to a new lock, to `scpk install --reset-systems`, and to a header without `defaultSystems`: one written from an explicit `lock.systems` that has since been removed falls back to the current default.
  - A header from an older default set moves to the current one at an explicit `scpk install`; never frozen.
- **`nativeMappings: <table version>`** in the header (N) is compared with the binary's table (M).

  | Run | N vs M | What happens |
  |---|---|---|
  | Frozen | any difference | Never stale because of mappings. The lock is used as it is, with a note: "lock uses mapping table N, this scpk has M" |
  | Non-frozen | M > N | Re-lock, in this same run, every **affected** variant: one whose locked classpaths have a module at a version inside a **touched range** of a change in (N, M] (entries and tombstones alike). A change to the Netty 4.2 entry doesn't re-lock 4.1 users; narrowing an entry from 1–3 to 2–3 does re-lock 1.x users, so they lose the old mapping. **Whenever the install writes the lock at all**, the header becomes M: every affected variant was re-locked in the same run, so all variants match M. An install that writes nothing leaves the header alone, so jar-only projects see no churn |
  | Non-frozen | M < N | Never downgrade. An install that would re-lock anything stops with "lock uses mapping table N; upgrade scpk". One with nothing to re-lock only restores |

  A mapping for a module that first arrives in a re-lock is applied by that re-lock. A lock without `nativeMappings` gets it on the next re-lock.
- **`inputsHash`** covers the system set and `lock.jdk`, and the configured overrides (`natives:`, `lock.nativeClassifiers`), which live in the manifest like any other dependency setting. The **whole** workspace-level `lock.nativeClassifiers` list is in every JVM variant's hash, not just the entries that apply to it, so any edit to it re-locks every JVM variant. Nothing in it depends on the lock or on the binary's table, so it can be computed before resolving.
- **`bootInputs`** covers the repositories, the system set, the JDK and any active release-age policy. No mappings apply to boot closures.

**Lock format.** An entry that is on every system stays a plain string. Only an entry that isn't carries `systems`:

```yaml
lockfileVersion: 1
systems: [linux-aarch64, linux-x86_64, macos-aarch64, macos-x86_64, windows-x86_64]
defaultSystems: 1                    # the header came from scpk's default set, version 1
nativeMappings: 7                    # the built-in mapping table this lock was written with
jdk: 25
variants:
  server@jvm-3:
    runtimeClasspath:
      - org.typelevel:cats-core_3:2.13.0
      - io.netty:netty-transport-native-epoll:4.1.115.Final
      - { artifact: io.netty:netty-transport-native-epoll:4.1.115.Final:linux-aarch_64, systems: [linux-aarch64] }
      - { artifact: io.netty:netty-transport-native-epoll:4.1.115.Final:linux-x86_64, systems: [linux-x86_64] }
      - …
artifacts:                           # every system's files, one entry each, all pinned by sha256
  io.netty:netty-transport-native-epoll:4.1.115.Final:linux-aarch_64: { repo: central, sha256: …, size: … }
  io.netty:netty-transport-native-epoll:4.1.115.Final:linux-x86_64: { repo: central, sha256: …, size: … }
```

- **Projection.** A system's classpath is the list filtered to the entries without `systems` or listing that system, in list order. It equals the resolver's order for that system.
- **Canonical merge.** scpk merges the per-system orders deterministically, so every machine writes the same bytes:
  - The Maven lock key identifies an entry by `(group, artifact, version, classifier, extension)`.
  - The merge is a Kahn topological sort over the union of the per-system orders, with an edge from each entry to the next one in every system's list.
  - Among the entries ready at each step, the one earliest in the first system of the sorted header goes first (entries absent there come after those present), then the smallest key.
  - Each system's projection is then exactly its own order.
- **`bySystem`.** Only when that union has a cycle is the classpath written as `bySystem: {<system>: [...]}`, and it then replaces the whole classpath, not part of it. A cycle needs two systems to order shared entries differently, which can happen whenever a node that appears on only some systems has transitive dependencies shared with the others. Tests cover both forms.
- **Version differences.** A library that resolves to different versions on different systems (a profile pulls in a newer one) appears as two keys, each with its own `systems`.
- **No churn for jar-only projects.** A project with no system-specific dependency, which covers most JVM-only Scala projects, has no `systems` entry anywhere. Its classpaths read exactly as a single-system lock's, and only the header differs.
- Boot closures use the same form. `boot.jdk` already has one entry per system, and now has one for each system in the set.
- `artifacts` holds every system's files, so any machine can fetch any system's variant without re-resolving: for example, to package for Linux from a Mac.

**Using it.**

- **The host system is the project JDK's system** (default; user may revisit): the JDK of `toolchain.jdk` (§6.3), which runs `run` and `test`, the only tasks that load project natives. It is read from the `OS_NAME` and `OS_ARCH` lines of that JDK's `release` file, not from the OS and arch scpk's own binary was built for. An x86_64 JDK under Rosetta therefore gets x86_64 natives. Every consumer below (classpaths, the restore projection and the CI cache key) uses this one JDK's system, so a task never gets natives for a different JVM than the one it runs on. The compile worker's JDK (the one `detect_java` finds) may be a different JDK, but **it must be the same system**: macros and compiler plugins run inside the worker and can load natives from the compile classpath, and the worker's boot closures are restored for the host system too. A mismatch (say an aarch64 worker JDK next to an x86_64 project JDK) is an error naming both JDKs, their systems and `SCPK_JAVA`, raised before anything is compiled or restored. So one system governs the project's classpaths, the boot closures and the macros alike. If the project JDK isn't available yet, scpk falls back to the OS and arch it runs on, with a note.
- **Classpaths.** `compile`, `run`, `test`, `classpath`, BSP and `mbt.json` use the host system's projection. `--system <s>` selects another system for `classpath`, `run` and packaging.
- **A host outside the set** (default; user may revisit) is an error only when the lock has system-specific entries. The error names the host and suggests adding it to `lock.systems`; scpk doesn't guess a nearby system. When the lock has no system-specific entries, scpk uses the common projection and prints a note. `install --frozen` makes this check before downloading anything.
- **Restores.** A frozen restore downloads only the host system's files: the projection of every variant and boot entry. CI therefore downloads what it runs and no more. `scpk install --system <s>[,…]` or `--all-systems` also fetches others. The `setup-scpk` cache key includes the host system, computed by the same rule (the project JDK's `release` file, else scpk's own OS and arch), so the project JDK must be set up before that step.
- **Packaging** (Phase 4) uses the target system's projection.
- **`why`** explains the host system’s classpath or the one selected with `--system`.
- **Cost.**
  - The resolver evaluates affected classpaths for each locked system concurrently in process (§5.2).
  - A re-lock also **downloads every system's files**, because Rust hashes them for the lock. JavaFX or LWJGL natives are then fetched five times over (once per system), on a re-lock only. Restores still fetch only the host's.

**Default systems and compatibility.** The [lock writer](../crates/scpk-model/src/lockfile.rs) defaults to `lockfileVersion: 1` and supports version 2 with graphs. With no explicit `lock.systems`, scpk remembers the default set recorded by an existing lock. An explicit non-frozen install can advance an older default. `--reset-systems` requests the current default when no explicit set is configured. See [system selection](../crates/scpk-resolve/src/install/mod.rs) and [install options](../docs/cli/install.md).

The [earlier migration plan](https://github.com/gatorcse/scpk/blob/9e53ef26129c0f359295ac5b9fcfdaf7c64624b8/internal-docs/design.md#L998-L1027) described switching between the Coursier CLI and the resolver sidecar. Its version 2 markers and resolver switches are historical.

#### Resolution context and repositories

- **Resolution context.** scpk supplies the selected systems and JDK to Rustier for profile activation (§5.2).
- **Mirrors** are applied at fetch time and never recorded. They are machine settings (§5.9).
- **Which repositories serve which artifacts comes from config rules, never from discovering where bytes came from.** An artifact's identity is its key and sha256; where the bytes come from doesn't change what is built. This is the pattern of npm/pnpm scopes (scope → registry), Cargo (a logical source, with source replacement), Gradle (`content { includeGroup }`) and Maven 3.9 (repository filtering by group prefix).
  - **`exclusiveGroups:`** on a repository (`- {id: acme, url: …, exclusiveGroups: [com.acme, org.acme.internal]}`; renamed from `groups:`, which is now a load-time error directing users to `exclusiveGroups:` or `alsoServes:`) lists group-id prefixes, matched at a dot boundary: `com.acme` covers `com.acme` and `com.acme.util`, not `com.acmes`. An artifact whose group a repository's `exclusiveGroups` covers comes only from the repositories with the **longest** covering prefix (several, in declared order, when they list the same one): it is resolved, locked and restored from them and never requested from any other repository, so internal names don't reach Central. That holds for the repositories scpk is configured with: a machine's catch-all mirror (a Nexus group proxying Central, say) can still forward a request for an internal name upstream, which is that machine's choice and outside what `exclusiveGroups` can see.
  - **`alsoServes:`** on a repository (`- {id: confluent, url: …, exclusiveGroups: [io.confluent], alsoServes: [org.apache.kafka]}`) lists non-exclusive group-id prefixes (like Gradle's plain `includeGroup`). For groups covered by no `exclusiveGroups` rule, a repository whose `alsoServes` covers the group is added to the candidate list alongside unrestricted repositories (those with neither `exclusiveGroups` nor `alsoServes`), in declared order, without taking the group away from them. A repository that sets `exclusiveGroups` and/or `alsoServes` never serves groups matched by neither, and an artifact it serves anyway is refused (below). If every repository restricts its groups (`exclusiveGroups` or `alsoServes`) and none covers an artifact, that is an error naming the group. `central` is an ordinary repository here: the built-in name has neither key, a full `{id: central, url: …, exclusiveGroups: […]}` may, and scpk never uses coursier's default repositories. Empty lists and anything but dot-separated names are config errors. Both `exclusiveGroups` and `alsoServes` are part of `inputsHash` and `bootInputs`, so changing them re-locks (repositories without them keep their previous hash).
  - **Vendor repositories with mixed groups.** Vendor repositories that host forks of public groups next to their own (such as Confluent's `org.apache.kafka:kafka-clients:*-ccs` builds beside `io.confluent`) combine `exclusiveGroups: [io.confluent]` with `alsoServes: [org.apache.kafka]`: `io.confluent*` never reaches Central, `org.apache.kafka*` resolves from both Central and the vendor in declared order, and unrelated public groups are never requested from the vendor.
  - scpk passes the routing rules to Rustier. They apply during resolution, including transitive dependencies. A restricted group cannot fall back to an unrelated repository.
- **`repo`** in the lock is a hint. scpk derives it from an allowed configured repository matching the artifact URL. A mirror can represent several repositories. scpk prefers an existing applicable hint, then declaration order.
  - Before writing the lock, [scpk checks the download URL](../crates/scpk-resolve/src/install/lock.rs) against the configured repositories and mirrors allowed for the artifact's group. It refuses a file from an unknown or disallowed source and aborts the re-lock. Check the named artifact and source against the group's routing rules and the effective mirror in `scpk config explain`.
  - **Restore** asks the recorded repository first, if the artifact's group may come from it; on a 404 (or 410), or when a source can't be asked at all (its credential variable is unset, or its scheme's proxy is unusable), it asks the other allowed repositories, in declared order, each with its own credentials, cache path and proxy route; any other answer, such as a 401 or 403, ends the search, and a source's problem is reported only if no source has the file; the sha256 decides that the file is the locked one. A recorded id that is no longer configured is simply not asked, instead of being an error. A copy already cached from the first of them is used as is (like any cache hit); one cached from another allowed repository is used once its sha256 matches the lock, and classpaths then name it.
  - **Trade-off:** after a wrong hint, a restore may ask a later repository about the name once. `groups:` is how internal names are kept from repositories that must not see them.
  - Changing repositories still re-locks every variant and boot entry (they are in `inputsHash` and `bootInputs`), which re-derives every hint.

#### Staleness and commands

A variant is **stale** when its recomputed `inputsHash` differs from the lock's.

- `scpk install` — re-lock stale variants, then fetch whatever is missing.
- `scpk install --frozen` — the default when `CI=true`; a stale variant is an error.
- `scpk install --verify` — also re-hash cached files against the lock and re-download any that don't match.
- A corrupt or merge-conflicted lock is re-locked from scratch (with a warning); with `--frozen` (and so in CI) it is an error suggesting to resolve the conflict, or to re-create the lock locally with a non-frozen `scpk install` and commit it.
- `scpk compile|test|run` — locally, a stale lock is installed first (aube-style install-before-run) and scpk prints what changed. With `CI=true` or `--frozen`, a stale lock is an error.
- `scpk ci` — `scpk install --frozen`, then `compile` and `test` over the whole workspace (or the `-F` selection), on a foreground worker; from Phase 3, `scpk install --frozen` then `scpk pipeline`.
- `scpk eject -F <module> <coordinate>[@<version>]` replaces a direct catalog reference with an exact module-local pin. A shared catalog stays unchanged.
- `scpk update [selector]` — update exact versions in manifests/catalogs (defaulting to binary-compatible bumps per `versionScheme`) and re-lock.
- `scpk outdated` — list newer versions.
- `scpk why <coord>` explains a coordinate on the test runtime classpath for the chosen system. Version 2 supplies the recorded paths. Version 1 uses a live `rustier` graph query. Both report the declaring variant and evictions, and flag matches without a chain. `--offline` requires current variant inputs and a v2 graph for the system. It bypasses installation and resolution.
- `scpk dedupe` — collapse duplicate versions.

### 5.5 Exact versions only (no manifest semver ranges)

Manifests, catalogs, BOMs, compiler plugins, and overrides require **exact** versions (`workspace:*` is allowed for sibling workspace modules, and `catalog`/`catalog:<name>` for catalog lookups). Version ranges (`^`, `~`, comparators, Maven intervals, wildcards, unions, and Ivy `+` revisions) are rejected at config load time.

Why exact versions instead of npm/Cargo-style ranges:
1. The JVM has a flat classpath with Maven/Coursier upward reconciliation, not multi-version constraint solving; ranges in manifests only delayed picking an exact version until lock time without solving across the graph.
2. Maven Central does not enforce SemVer, mixes qualifier flavours (`-jre`, `-android`, `.Final`), and hides `info.versionScheme` inside POMs.
3. Exact versions keep manifests transparent, make version bumps explicit in manifest diffs, and avoid `scpk publish` lower-bound vs. locked-version ambiguity.
4. `scpk config` records a `source` provenance chain (`inline`, `catalog`, …) with each step's `declared` literal alongside the resolved `version`, while keeping provenance out of `inputsHash` and `scpk-lock.yaml` so refactoring inline versions into a catalog never invalidates the lock.
5. Bounded, compatibility-aware updates (`early-semver` / `info.versionScheme`) belong in `scpk outdated` and `scpk update`, which rewrite exact versions in manifests/catalogs and re-lock.

Transitive Maven ranges inside third-party POMs continue to be resolved by Rustier and pinned by `scpk-lock.yaml`. After resolution, future conflict policy checks every eviction against the evicted library's `info.versionScheme` (`early-semver`, `pvp`, `semver-spec`, `strict`, `always`), as sbt does.

### 5.6 Supply-chain policy (cheap wins borrowed from pnpm 11 / aube)

- **sha256 in the lock**, verified on every fetch. Central reliably serves `.sha1` and `.md5` but not always `.sha256`, so we compute sha256 at lock time.
- **`minimumReleaseAge`** is opt-in. Use the [workspace policy](../docs/configuration/workspace.md#minimum-release-age) for a positive whole number of minutes, hours or days. Automatic selection skips young and undated versions. A failed lookup is an error. Resolve exact pins normally, then reject ineligible selections before writing either lock format. Include the dependency path when available. Restoring a current lock requires no release-date evidence.
- **`trustPolicy: no-downgrade`** for PGP or Sigstore signatures (later).
- **Vulnerability audit.** `scpk audit` checks every locked artifact in one `POST https://api.osv.dev/v1/querybatch`. OSV covers Maven, including GHSA data. OSV's Maven package names are `groupId:artifactId`, so Scala artifacts are queried with the suffixed artifactId, e.g. `org.typelevel:cats-core_3`.

#### Release-age evidence and ownership

[Rustier #92](https://github.com/gatorcse/rustier/issues/92) owns versioned POM `Last-Modified` retrieval. Reuse evidence from successful downloads and issue a lazy HEAD on a cache miss. Candidate queries use the first eligible repository listing that exact version spelling, even if another repository has an older copy. During resolution use the selected POM's repository, which can differ from the artifact download source. Check explicit BOM imports separately. Respect mirrors, exclusive groups and credentials throughout. Keep dates out of locks. No separate Central search, directory parsing or local file timestamps.

Mirror entries default to `releaseDatesFrom: mirror`. With [`releaseDatesFrom: upstream`](../docs/configuration/user-config.md#release-dates-through-a-mirror), the eligible logical source ID determines the original repository for date probes. Check eligibility against the full repository set before switching endpoints. Keep the original credential scope and HTTP opt-in separate from the mirror. Preserve the selected snapshot filename and bind BOM checks to their resolved project. Missing upstream evidence stays unknown. The setting never changes version discovery, file downloads, lock inputs or frozen restores.

The HTTP date estimates publication time. A mirror can rewrite or omit it. scpk neither infers private status nor exempts a repository automatically. Use `minimumReleaseAgeExclude` with concrete Maven names, including Scala suffixes. A structured exception targets one exact version and can expire at UTC midnight. A clock change alone never invalidates a current lock. A policy edit changes the input hashes. Recheck every selected module of each re-resolved classpath, plugin or boot request, including transitives and POM-only nodes.

scpk filters common versions, prereleases and compatibility before probing candidates. For a shared owner each non-exempt consumer must qualify. Use the newest observed timestamp when evidence covers every consumer. The [candidate contract](../docs/cli/candidates.md) also supports opt-in inspection without a policy. Bot ignores and additional cooldowns belong in the client.

#### Overriding the release-age gate for CVE fixes (planned audit integration)

Prior art:
- **pnpm**: `minimumReleaseAgeExclude` takes names, globs or exact versions. `pnpm audit --fix` *writes* an exact-version exclusion for you when the gate would block a patched version. Resolution itself has no automatic bypass.
- **scala-steward**: `updates.cooldown.minimumAge` with `skipForVulnerabilityCheck = true` (the default). Updates that fix a known OSV vulnerability skip the cooldown.
- **aube**: no advisory bypass at all.

scpk follows pnpm: **the bypass is explicit (`scpk audit --fix`) and always written down.** Resolution never calls an advisory database by default. A network lookup inside `install` would make locking depend on OSV's availability and on when an advisory happened to be published, and the lock should depend only on its inputs and the repositories. The [planned update Action](dependency-automation.md#2-ship-the-two-actions) can request an explicit exemption by running `scpk audit --fix` once #53 lands.

```yaml
policy:
  minimumReleaseAge: 1d
  minimumReleaseAgeExclude:
    - com.acme:*                                   # our own artifacts: always exempt
    - coord: com.fasterxml.jackson.core:jackson-databind@2.20.2   # exact version only
      reason: GHSA-xxxx-xxxx-xxxx                   # written by `scpk audit --fix` / the update bot
      expires: 2026-12-24                          # removed by `scpk audit --prune` once the version ages in
  # securityBypass is reserved for future work.
```

How it works:

0. `scpk audit` sends every locked artifact to OSV in one `querybatch` request and only reports. When `install` rejects a version for being too young, the error suggests `scpk audit --fix` but doesn't look anything up itself.
1. `scpk audit --fix` finds the **smallest version that the advisory lists as fixed** for each vulnerable locked artifact.
2. If the age gate blocks that version, scpk adds an **exact-version** exemption with the advisory ID and an expiry, then updates the lock. The exemption never covers a package glob or a range, so a later malicious release isn't exempted too.
3. The exemption shows up in the PR diff, where a reviewer sees *why* a 3-hour-old jar is being pulled.
4. A one-off override for local experiments is `scpk add … --allow-young`. It is never valid with `--frozen`.

The trust anchor is the advisory database's "fixed in" data (curated GHSA/OSV), not the package author's claim. That's what makes the bypass acceptable, explicit or automated.

**Opt-in `securityBypass: advisory-fixed`.** For teams that want scala-steward's behaviour during ordinary installs: when the gate would block a version that is being selected, scpk queries OSV for that artifact. Results are cached briefly. If an advisory affecting the current version lists the blocked version as fixed, scpk allows it and writes the same exemption entry. Never with `--frozen`. If OSV is unreachable there is no bypass, just a warning, and the install never fails because of it.

- **Compile-time code execution.** Macros and compiler plugins run arbitrary code at compile time, so an `allowBuilds` analogue can't be enforced the way npm's lifecycle scripts can. At minimum, report which deps contribute compiler plugins or annotation processors.

### 5.7 Enterprise repositories (optional fast paths)

**Credentials.** scpk reads repository credentials from the workspace and user configuration (§5.9). `env:VAR` specifies a token and `{user: env:U, password: env:P}` specifies basic authentication. scpk passes credentials directly to the in-process resolver. Use `scpk config explain` to inspect credential sources and ignored foreign settings.

**Plain HTTP.** Credentials only go over HTTPS by default. Configured `credentials` on an `http://` repository are a config error unless the repository sets `allowInsecureCredentials: true`. With the opt-in, credentials go to exactly that repository's scheme, host and port, never to the rest of the host. The opt-in is per repository, but coursier scopes credentials by origin only, so it can't cover a peer: when another repository reached at the same `http://` origin doesn't opt in, no user config entry goes to that origin, and a repository there with its own credentials is an error for a re-lock (the fetcher sends them to that repository alone). A user config mirror may opt in too (`allowInsecureCredentials: true` on the mirror entry, §5.9): it covers exactly the mirror's own origin, for the repositories reached through that mirror, and nothing else.

A fully cached frozen restore can work without credential variables. Resolution and `why` may need access to uncached POMs. A successful cached operation does not establish that remote credentials work.

The following proposed repository integrations would accelerate metadata and checksum queries. Rustier remains responsible for resolution.

**Artifactory**

- **OneModel GraphQL** (`POST /onemodel/api/v1/graphql`, Bearer token) is the batch path. One request covers many packages using GraphQL aliases, one per package:
  ```graphql
  query {
    cats: storedPackages { searchPackageVersions(
      where: { hasPackageWith: { name: "cats-core_3", typeIn: ["maven"] } },
      first: 50, orderBy: { field: VERSION, direction: DESC }) {
        edges { node { version createdAt } } } }
    circe: storedPackages { searchPackageVersions(
      where: { hasPackageWith: { name: "circe-core_3", typeIn: ["maven"] } },
      first: 50, orderBy: { field: VERSION, direction: DESC }) {
        edges { node { version createdAt } } } }
  }
  ```
  - Search results do not supply the release-age check. Use the routed POM date described in §5.6.
  - Requires Artifactory **7.104+**. Self-managed instances must set `metadata.onemodel.enabled: true`.
  - Alias batching is standard GraphQL, but JFrog's docs don't show it **[verify]**.
  - **Caveat: it indexes *stored* packages** (local repos and the cached part of remote repos), most likely not everything upstream on Central **[verify]**. So it can't be the only source for `outdated`.
  - Plan: query OneModel first, and fall back to `maven-metadata.xml` through the remote repo for anything it doesn't know.
  - The older Metadata GraphQL (`/metadata/api/v1/query`) exposes `latestVersion` and `versionsCount` on older instances.
  - AQL works too, but is capped at 3 concurrent queries and a 6,000-character body.
- `GET /api/search/latestVersion?g=&a=&repos=` — latest version, one package per call.
- `GET /api/storage/{repo}/{path}` — sha256 without downloading the file.
- Preemptive auth by default, because "hide existence of unauthorized resources" returns 404 instead of 401.

**GitHub Packages**
- `maven.pkg.github.com/OWNER/REPO`.
- Auth is required even for public packages, and only classic PATs or `GITHUB_TOKEN` work. Coordinates must be lowercase.
- **GraphQL for packages is deprecated for Maven.** Use REST `GET /orgs/{org}/packages/maven/{name}/versions`, one package per call; there is no batch API.
- A future `scpk login github` could populate scpk user credentials.

**Maven Central**
- Search API for `outdated`.
- Send a tool-specific User-Agent (Central asks tools to identify themselves, and rate-limits with 429).

### 5.8 Dependency inventory and automated updates

[Dependency automation](dependency-automation.md) connects offline inspection, repository queries and guarded edits. [#250](https://github.com/gatorcse/scpk/pull/250) shipped the inventory and targeted edits. The [Renovate preset and lock fix-up Action](../docs/guide/dependencies.md#renovate-automation) remain available.

1. Read [`scpk deps --json`](../docs/cli/deps.md) to find effective declarations and their consumers. No lock, JDK, repository access or project code is needed. A current v1 lock adds selected artifacts by variant, classpath and system. Use `--locked` to require them. Parent edges need the graph evidence described in §5.4.
2. Query [`scpk outdated --json`](../docs/cli/outdated.md) for compatible and latest releases. One catalog entry can supply multiple Scala suffixes. Distinct pins of the same coordinate can have different compatibility constraints.
3. Preview and apply a [guarded update](../docs/cli/update.md#targeted-updates) using each owner's opaque ID, expected old version and exact target. scpk validates the batch before editing, refreshes the universal lock once and rolls back on installation failure. Explicit pins require the caller to check eligibility first.

The [workstream tracker](https://github.com/gatorcse/scpk/issues/257) separates versioned CLI contracts, first-party GitHub Actions, shared lock graphs and [native Dependabot integration](dependabot.md). Submission and first-party update PRs can ship on lock v1.

### 5.9 Machine-local settings

Some settings legitimately differ between a laptop and CI: a developer reaches Artifactory through the office mirror and a keychain token, while CI uses a secret in an environment variable. Other settings must never differ, because they change what a build resolves. scpk keeps the two apart, and it is the **only** program that reads the machine-local ones.

**Two kinds of setting.**

| Kind | Examples | Where it lives | Can it change the lock? |
|---|---|---|---|
| **Project**: *what* resolves | repositories, catalogs, BOMs, overrides, `lock.systems` and `lock.jdk`, native overrides (`natives:`, `lock.nativeClassifiers`), release-age policy | `scpk.yaml`, recorded in `scpk-lock.yaml` | Yes, and that is the point: it is reviewed and committed |
| **Machine**: *how the bytes are reached* | credentials, mirrors, proxies, the cache directory | the environment and the user config (below) | **Not a fresh lock**: changing one never makes the lock stale, a frozen restore downloads exactly what the lock pins (repository ids and sha256 values, §5.4), and mirror URLs are never recorded. A re-lock that goes through a mirror can still pick different versions (below) |

A machine setting therefore decides whether a download *succeeds*, not *what* a restore downloads: the lock's sha256 values settle that. A difference between a laptop and CI fails loudly (a 401 naming the repository) instead of silently building something else. One caveat for re-locking: a mirror is another server and may not hold exactly what the repository does. A mirror for one id that points at a Nexus group can serve artifacts the real repository lacks (the lock then names a repository that, reached directly, answers 404; a restore without the mirror then asks the other repositories allowed for the artifact, §5.4, and fails only if none has it), and stale mirror metadata can change which version a range or `latest` picks. The re-lock is reviewed like any other lock change. sbt draws this line less firmly: `~/.sbt/1.0/global.sbt` can add plugins and change settings, so the same commit builds differently per machine. scpk has no user-level file that can do that.

**Machine settings for resolution and restore.** scpk resolves machine configuration in Rust before passing explicit repositories, credentials, cache settings and proxies to the in-process resolver or restore path. A project can therefore use the same mirror for a fresh resolution and a later frozen restore. The [old subprocess isolation rules](https://github.com/gatorcse/scpk/blob/9e53ef26129c0f359295ac5b9fcfdaf7c64624b8/internal-docs/design.md#L1201-L1225) documented how the retired `cs` adapter isolated the same inputs.

**Where machine settings come from**, highest precedence first:

1. **The project declares the need; the machine supplies the secret.** A repository's `credentials: env:ACME_TOKEN` in `scpk.yaml` (§5.7). The requirement is reviewed and committed, only the value is local, and a missing value fails with the variable's name: `repository acme needs ACME_TOKEN, which is not set`. This is the preferred form for anything CI must reach.
2. **The user config**, scpk's own file for machine settings: `<config dir>/scpk/config.yaml` (`~/.config/scpk` on Linux, `~/Library/Application Support/scpk` on macOS, `%APPDATA%\scpk` on Windows), or the file `SCPK_CONFIG` names. It holds only machine settings, never anything that makes the lock stale or changes what a frozen restore downloads:
   ```yaml
   credentials:                       # matched by scheme, host and port, like §5.7; a path prefix narrows it
     - url: https://acme.jfrog.io
       token: env:ACME_TOKEN          # bearer; or user/password, each `env:VAR`, `file:PATH` or a literal
     - url: https://nexus.example.com/repository/
       user: alice
       password: file:~/.secrets/nexus
   mirrors:                           # applied at fetch time, never recorded (§5.4)
     - url: https://nexus.example.com/repository/maven-public
       mirrorOf: [central]            # repository ids, URL prefixes, or "*"
       # releaseDatesFrom: upstream        # direct POM date checks for this mirror only
       # allowInsecureCredentials: true   # only for an http:// mirror; covers exactly its origin (below)
   proxy:
     https: http://proxy.example.com:3128
     noProxy: [localhost, .example.com]
   ```
   Literal secrets are allowed, as in `credentials.properties`, but scpk warns when the file is readable by group or others. A credential for a mirror is matched against the mirror's URL, not the repository it replaces.

   Details settled in the implementation:
   - The file is parsed strictly (an unknown key is an error, like the workspace files); a missing file, even one `SCPK_CONFIG` names, means no settings (with a warning when `SCPK_CONFIG` names it). `scpk schema user-config` prints its JSON Schema.
   - Item 1's `credentials` live on the repository definitions in `scpk-workspace.yaml`.
   - When several credential entries match a URL, the longest path wins. A `file:` value is read without one trailing newline; `~` is the home directory and a relative path is relative to the user config's directory.
   - **One origin, one set of credentials for resolution.** scpk groups credentials by scheme, host and effective port. It rejects conflicting readable credentials for the same origin during resolution. Repository paths alone cannot isolate credentials.
   - A mirror whose `mirrorOf` names the repository's id or a prefix of its URL wins over one for `*`; otherwise the first entry wins.
   - **A mirrored repository's workspace credentials are not sent to the mirror**, which is another host: they were declared for the repository. Its credentials are the user config's entry for the mirror's URL.
   - **Plain HTTP:** user config credentials for an `http://` URL need the repository's `allowInsecureCredentials`, or the mirror's it is reached through (§5.7). For a mirrored repository the opt-in covers the mirror's scheme, host and port, the origin actually contacted, and nothing else. One repository's opt-in can't cover a peer: scpk scopes credentials by origin, so every repository reached at a plain-HTTP origin that gets credentials must opt in itself. A user config mirror of `central` onto a plain-HTTP Nexus that also hosts an opted-in private repository therefore needs an opt-in for `central` too; otherwise a re-lock is refused, and the error says how. The natural one is the mirror's: `mirrors: [{url: 'http://nexus.local:8081/repository/group/', mirrorOf: [central], allowInsecureCredentials: true}]`. It covers exactly that mirror's scheme, host and port, for the repositories reached through it: user config credentials for that origin may then go there, on both paths and for restore fallbacks. It covers no other origin, and doesn't opt in those repositories anywhere else. It belongs to the machine because the mirror does: the workspace never chose to send anything over plain HTTP, the machine that routes Central through an `http://` server did. Without it, credentials stay off plain HTTP as before. The no-peer-cover rule still holds for a repository reached at that origin directly, not through the mirror: it must opt in itself. `central` written out in full with its own `allowInsecureCredentials: true` works too. `scpk config explain` shows where an opt-in comes from (`repository`, or `user config, mirror <url>`).
   - Repositories that share one mirror (`mirrorOf: ["*"]`) can't be told apart by URL. The lock's `repo` is only a hint (§5.4): an artifact already in the lock keeps its id if that is one of them, and a new one gets the first of them allowed for its group, in declared order. Nothing is probed and nothing fails (except an artifact refused because its group is restricted, §5.4). Hints can differ between machines behind such a mirror for an artifact first locked on each, a round of harmless churn until an existing id is kept. A restore without the mirror that misses at the hint asks the other allowed repositories, and the sha256 decides. So the mirror never decides which repositories an artifact may come from (`groups` do), only which one is asked first.
   - **Future: project-level mirrors (not in this PR).** `mirrors:` would also be allowed in the workspace config (and in shared configs, once they exist), with the same schema as the user config's, and could be marked `required`, so that a user config can add mirrors but not bypass that one, like Gradle's `FAIL_ON_PROJECT_REPOS`, a committed `.npmrc`, or Cargo's committed source replacement. Credentials stay machine-only. This is safe because a mirror can't change what is built: the lock pins sha256 values and never records mirrors.
   - **Proxies.** Configure an HTTP proxy as `http://host[:port]`. The user configuration’s `proxy` key replaces the environment, including when no server is specified. Only plain HTTP proxy URLs are supported. scpk rejects proxy credentials, `https://` and SOCKS proxy URLs. A malformed user configuration is an error at load time. A malformed environment proxy affects requests of the corresponding scheme that need that proxy. A repository can still use HTTPS through an HTTP proxy.
   - `noProxy` entries match a host and its subdomains. `*` covers everything. Loopback addresses are always direct. Use `scpk config explain` to inspect ignored entries.
   - **Redirects** from HTTPS to plain HTTP are refused by both paths (coursier's default), so neither credentials nor artifacts travel unencrypted after a redirect.
3. **Proxy environment variables**: the standard `HTTPS_PROXY` / `HTTP_PROXY` / `NO_PROXY` variables when the user config sets no proxy.

**Ignored on purpose:** Maven `settings.xml`, coursier's mirror and credential files/variables (`mirror.properties`, `COURSIER_MIRRORS`, `COURSIER_CREDENTIALS`, `credentials.properties`, `credentials/*.properties`), the Scala CLI config, and JVM proxy properties. They belong to other tools, live in places nobody looks (coursier's macOS config directory is `~/Library/Application Support/Coursier`), and reading them live is how the two paths drifted (and couples `scpk` to Coursier config semantics). When one of them configures something for a repository or host the current command uses, scpk prints one notice naming the file (or variable) and the setting, and points to `scpk config explain` (a planned `scpk config import maven` would convert `settings.xml` mirrors, servers and proxies into the user config, once and explicitly). There is no notice for sources that don't touch the repositories in use.

**Seeing it: `scpk config explain`.** Prints, per configured repository, the URL, the effective URL after mirrors, where its credentials come from (the variable or file name, never the value), and the proxy that applies, then every ignored foreign source it found that would have applied. `--json` gives the same for scripts and agents (§9.3).

```text
$ scpk config explain
central  https://repo1.maven.org/maven2/
         via mirror https://nexus.example.com/repository/maven-public/  (user config, mirrorOf central)
         credentials: user alice, password from file ~/.secrets/nexus  (user config)
         proxy: none (nexus.example.com matches noProxy)
acme     https://acme.jfrog.io/artifactory/maven/
         credentials: bearer token from env ACME_TOKEN (not set)  (scpk-workspace.yaml)
         proxy: http://proxy.example.com:3128  (user config)
config   ~/Library/Application Support/scpk/config.yaml
ignored  ~/.m2/settings.xml: mirror "corp" for * (https://corp.example) (would apply to central, acme)
```

As implemented: credentials name their source (`scpk-workspace.yaml` or `user config`) and say when a variable is not set or a file is missing; notes say when a user config credential is held back by the plain-HTTP policy or workspace credentials are not sent to a mirror. `scpk config [targets]` still prints variants; a module named `explain` is selected with `-F explain`. Foreign sources are found by a shallow read: `settings.xml` mirrors (Maven `mirrorOf` rules), servers (by repository or mirror id) and active proxies (assumed to apply to every repository; `nonProxyHosts` is not evaluated); `mirror.properties` (`COURSIER_MIRRORS`, else coursier's config directory) and `COURSIER_EXTRA_MIRRORS` by `from` prefix; Coursier credentials (`COURSIER_CREDENTIALS` inline/file or `<coursier config dir>/credentials*.properties`) by host (never retaining or displaying usernames or passwords); the Scala CLI config's `repositories.credentials` (by `host`) and `repositories.mirrors` (by `from`), matching every repository when entries have another shape. Inherited `COURSIER_*` and `CS_*` variables `cs` doesn't get (other than those naming the files above, and those scpk reads itself) are listed by name only, never by value, as applying to every repository, and only when the command ran `cs`. JVM proxy properties can't be detected. Other tools' URLs are shown as `scheme://host[:port]` only, since they may hold credentials, and not at all when a numeric "port" could be the start of a password. The notice names the first applying setting and counts the rest, and is printed (on stderr, and as `notices` in `--json`) only when the command contacted a repository (a re-lock, a download, `why`) or failed while doing so; `scpk config import maven` is planned, not implemented.

**Out of scope.** Proxy authentication and per-repository proxies.

---

## 6. Compilation: daemon or not?

### 6.1 Measurements

*Measured* on an M2 Pro, JDK 25, a synthetic 40-file module of ~3k lines; numbers are noisy, about ±15%:

| | Scala 3.9 | Scala 2.13.18 |
|---|---|---|
| Cold first compile (fresh JVM, in-process) | 12.9–15.7 s | 9.9 s |
| Warm steady state (10th+ iteration) | ~3.2 s | ~2.9 s |
| Cold ÷ warm | **4–5×** | **3.4×** |
| Hello-world process | 1.5 s | 1.5 s |
| + JDK 25 AOT cache (JEP 483/514/515): hello | 0.78 s | 0.65 s |
| + JDK 25 AOT cache: first compile | 7.6 s (−41%) | 5.9 s (−40%) |

There is no maintained native-image `scalac` (the only one we found was a 2018 Scala 2.12 experiment).

**Caveat on the AOT rows.** The JDK AOT cache covers only classes loaded by the built-in class loaders from a class path matching the training run. These numbers ran scalac directly on the application class path. Zinc loads scalac through a per-Scala-version `ScalaInstance` class loader, so the gain may not carry over; the Phase 0 spike must measure through Zinc.

### 6.2 Conclusion

- **A warm JVM matters for interactive dev.** A 3.4–5× difference in compile time is the difference between a fast edit-compile loop and a slow one. There is no way around JIT warmup today: the AOT cache halves *startup*, but warm code still needs profiling. JEP 544 (AOT code compilation, JDK 28 EA) and CRaC (Linux) may change this later.
- **A daemon does *not* matter for CI, as long as one job uses one JVM.** What kills CI is a JVM per module (sbt forks, Maven reactor plugins) or `sbt` boot plus project loading. A foreground worker that lives for the whole `scpk pipeline` invocation pays warmup once per job.
- **The largest CI win is not compiling at all**: remote cache plus affected-only selection, as bleep's 22 min → 16 s result shows. Then come the AOT cache, the warm coursier cache, and the cached JDK.

### 6.3 Design

**Two JDKs:**

| | Worker JDK | Project JDK |
|---|---|---|
| Chosen by | scpk: the JDK pinned per scpk release (25+), or the project JDK if that is newer; found on the machine in Phase 1 (`SCPK_JAVA`, `SCPK_JAVA_HOME`, `JAVA_HOME`, `PATH`; no `cs java-home`) | `toolchain.jdk` in the workspace |
| Runs | `scpkd`: Zinc, scalafmt, scalafix, linkers | tests and `run` (forked JVMs) |
| Also | The AOT cache applies here | Java release target: scalac `-release` / `-java-output-version`, javac `--release`; a module's `release:` overrides the default (its major version) |

scpk picks a worker JDK at least as new as the project JDK, so any release target can be compiled.

**Locally:**
- One shared `scpkd` per `(scpk version, worker JDK)` per user. It serves every workspace and worktree.
- It listens on a unix socket in `~/.cache/scpk/daemons/`.
- It shuts down after 1 h idle, with a heap cap and ZGC (bleep's defaults).
- `scpk daemon ls|top|stop|logs` with OOM reporting, so stale daemons don't pile up.
- `--no-daemon` runs the worker in the foreground.

**In CI** (detected via `CI=true`):
- Foreground worker, never detached.
- Started **in parallel with** lockfile restore and remote-cache restore, so JVM boot overlaps network I/O.
- It is started **only if** at least one compile task misses the cache.

**AOT cache:**
- Generated on first run per `(worker JDK, scpk version, Scala version)` and stored in `~/.cache/scpk/aot/`.
- The `setup-scpk` action caches it.
- We could also pre-build AOT caches per release for the common JDK/Scala pairs **[needs validation that the AOT cache is portable across machines with the same JDK build]**.

**Zinc 2.1, embedded directly:**
- **Portable analysis**: a `MappedFileConverter` maps paths to `${WS}/`, `${CACHE}/`, `${JDK}/` markers, so analysis can be shared across machines, worktrees and the remote cache.
- Scala 3 pipelining (now fixed in 2.1) for more parallelism.

**Why not Bloop:**
- We need structured diagnostics, cancellation, our own scheduling and portable analysis.
- bleep and Mill both moved off it or never used it, and bleep documented why.
- Its last remaining reason to exist (Metals v1 integration) is covered by BSP plus `mbt.json`.

### 6.4 Can the daemon be Rust?

**Partly, and that is the recommended shape.** Scheduling, file watching, hashing and caching could live in a long-running Rust process (`scpk watch`, `scpk bsp`). The compiler itself must run in a JVM, because scalac and Zinc are JVM programs and no native compiler exists. So:

- a Rust orchestrator, optionally long-lived for watch and BSP;
- with JVM compile workers behind a narrow protocol.

A Rust daemon is not needed for speed: the Rust CLI starts in about 1 ms.

---

## 7. Worktrees

Inspired by aube's and pnpm's global virtual store. In the JVM world most of it is free, because classpaths point into the shared coursier cache and nothing is symlinked per project.

| Resource | Sharing across worktrees |
|---|---|
| Dependency jars | Coursier cache (already global). |
| JDKs, compiler, tools | JDK from the environment or external tool manager. Compiler dependencies use the shared Coursier cache. |
| Compile daemon | One per `(scpk, worker JDK)` per user; workspaces are keyed by absolute path. |
| Build outputs + Zinc analysis | **Per worktree** (`.scpk/out/`), but **seeded** on creation (below). |
| Task-result cache | Global local cache at `~/.cache/scpk/tasks`, keyed by content hash, so a hit in one worktree is a hit in all. |

`scpk worktree add <path> <branch>` does the following:

1. Runs `git worktree add`.
2. Finds the nearest worktree, or remote cache entry, whose outputs were built from the merge base.
3. Clones those outputs copy-on-write: APFS `clonefile` or Linux reflink, with a plain copy as fallback.
4. Rewrites nothing, because the Zinc analysis is portable.

The first compile in the new worktree is then an *incremental* compile of the diff. That's the JVM equivalent of aube's "install after `git pull` in 192 ms", and it matters most for agents that create many short-lived worktrees.

`scpk worktree prune` cleans up the local task cache entries no worktree references.

---

## 8. Tasks, pipelines, filtering

We copy pnpm 12's semantics almost verbatim, so the docs can say "same as pnpm".

**Tasks**
- A task is identified as `<module>#<task>`.
- In `dependsOn`, `^task` means that task in each upstream module; a bare `task` means the same module.
- Tasks are scheduled as soon as their dependencies finish, not by topological level.
- `concurrencyGroup` limits apply machine-wide across processes, e.g. to limit concurrent test JVMs.
- `--dry-run --json` prints the graph; `--resume-from <module>` reruns a failed run.

**Built-in tasks** are implemented natively rather than as shell commands, and need no `run:`. A custom task that wants a built-in with arguments writes `run: builtin:<name> <args>`:
- `compile`, `test`, `run`, `console`
- `fmt`, `fmt:check`, `lint` (scalafix)
- `package` (jar, assembly), `link` (Scala.js / Native)
- `mima`, `doc`, `publish`

**Custom tasks** are either:
- shell commands (`run:`), or
- **script modules**: an ordinary module whose `mainClass` is run with its classpath (`run: scpk run codegen -- …`). This is bleep-style scripting without compiling the build definition.

**Filtering** uses pnpm's selector syntax:
- `-F core...` — core and its dependencies
- `-F ...core` — core and its dependents
- `-F 'core*^...'` and `-F '...^core*'` follow dependencies and dependents respectively, then exclude every variant initially matched by `core*`, even if traversal reached it again.
- `-F '[origin/main]'` — modules changed since the merge base
- `-F ./modules/**` — by path
- `!` excludes
- Variant-aware: `core@jvm-3`, `core@jvm-*`; a bare `core` selects every variant.

**`scpk pipeline`** (the CI entry point from Phase 3; `scpk ci` = `scpk install --frozen`, then `scpk pipeline`):
1. Install: auto-install locally, an error on a stale lock in CI (§5.4).
2. Affected modules plus dependents, since `pipelineBase`. A module also counts as changed when one of its catalog entries changes.
3. Restore from cache.
4. Run the graph, continuing past failures so every error is reported in one run.
5. Push to the cache.
6. Render reports.

**Caching**
- Opt-in via declared `outputs`; `outputs: []` makes tests and lints cacheable.
- The key covers:
  - inputs (git blob OIDs of tracked files, plus hashes of untracked non-ignored files)
  - the task definition
  - upstream task keys
  - the variant's lock entry
  - toolchain IDs
  - declared env vars
- On a hit we restore outputs and **replay the event log**, so annotations still appear on a cached run.
- Remote cache: speak an existing protocol, either the Turborepo Remote Cache HTTP API (what pnpm 12 uses) or the Bazel remote cache. Entries are signed and verified against `trustedKeys`. An unreachable cache never fails the build. GitHub Actions cache can also serve as a backend.

---

## 9. Reporting (the plugin API's centre of gravity)

### 9.1 Event stream

Every run writes `.scpk/runs/<run-id>.ndjson` and streams the same events to reporters. Sketch of the schema:

```jsonc
{"t":"run.start","run":"r_…","argv":[…],"ci":"github"}
{"t":"task.start","task":"core@jvm-3#compile","cached":false}
{"t":"diagnostic","task":"core@jvm-3#compile","severity":"error","file":"modules/core/src/Foo.scala",
 "range":{"start":{"line":41,"col":7},"end":{"line":41,"col":19}},"code":"E007","category":"type-mismatch",
 "message":"Found: Int\nRequired: String","rendered":"…ansi…","actions":[{"title":"Insert .toString","edit":…}]}
{"t":"test.case","task":"core@jvm-3#test","suite":"FooSuite","name":"parses","status":"failed","durationMs":12,
 "failure":{"message":"…","file":"…","line":88}}
{"t":"dependency.fact","module":"core@jvm-3","coord":"io.circe:circe-core_3:0.14.14","scope":"compile","direct":true}
{"t":"task.end","task":"core@jvm-3#compile","status":"failed","durationMs":2140}
{"t":"run.end","status":"failed","summary":{…}}
```

Diagnostics carry Scala 3 error codes and structured actions (Scala 3's `-rewrite` / actionable diagnostics), so agents can apply fixes mechanically.

### 9.2 Reporters

| Reporter | Notes |
|---|---|
| `tty` | Default for interactive use; pnpm-like compact progress. |
| `plain` | Default when not a TTY; terse; tuned for agents and token budgets. |
| `json` | `--json` on every command, stable schema, documented exit codes. |
| `github` | Automatic when `GITHUB_ACTIONS=true`; see below. |
| `junit` | Per test task. |
| `sarif` | Upload to code scanning, for persistent findings such as warnings and lint. |
| `mcp` | `scpk mcp`, see §9.3. |

**GitHub specifics:**
- Workflow-command annotations are capped (reported as 10 per type per step and 50 per job, **[verify]**) and truncate silently. scpk therefore:
  1. ranks diagnostics: errors first, then files changed in the PR, then warnings;
  2. emits up to the cap;
  3. writes the full table to `$GITHUB_STEP_SUMMARY`;
  4. states "N more" explicitly;
  5. can optionally create a **Check Run** via the Checks API, which allows 50 annotations per update and multiple updates.
- **Dependency Submission API** (#246). Submit a current locked Maven inventory for GitHub's dependency graph, review and alerts (§5.8). The initial snapshot works with v1. Shared graph data (§5.4) adds parent relationships.

### 9.3 MCP server (`scpk mcp`)

Agents are a primary user, so the MCP server is a first-class front-end next to the CLI and BSP, not an afterthought. It is a thin layer: every MCP tool maps onto a CLI command's `--json` output, and the same event stream backs both, so the two can't drift apart.

**Design rules**

- **Token-frugal by default.** A green compile returns about one line (bleep reports 25 tokens, versus 31k for `mvn test`). Failures return structured diagnostics, capped and ranked like the GitHub reporter, with a `more` cursor to page through the rest.
- **Long operations stream progress.** They return a run ID that can be polled or cancelled, so an agent is never blocked waiting on a 3-minute test run.
- **Uses the shared daemon.** The MCP server is a Rust process. From Phase 2 it reuses the warm `scpkd`, so it starts nothing heavy and serves every worktree an agent opens. In Phase 1, before the daemon exists, `scpk mcp` owns a foreground worker for its lifetime.
- **Edits go through the same code paths as the CLI.** `add_dependency` edits the YAML (preserving comments) and updates the lock, exactly like `scpk add`.
- **Tools are scoped to the workspace root it was started in.** It never touches paths outside that root.

**Tool surface (first cut)**

| Tool | Returns |
|---|---|
| `compile(filter?)` | status, diagnostics (with Scala 3 codes and fix actions) |
| `test(filter?, testName?)` | status, failed cases with message and location |
| `diagnostics(file?)` | current diagnostics from the last run, without rebuilding |
| `graph(filter?)`, `why(coord)` | module graph, dependency path to a coordinate |
| `config(module, resolved?)` | the module's manifest, optionally fully expanded |
| `add_dependency`, `remove_dependency`, `update(selector)` | manifest and lock diff |
| `outdated(filter?)` | available updates, with advisory info |
| `classpath(module, scope)` | for agents that want to run tools themselves |
| `run(module, main?, args)` | output, capped |
| `explain(code)` | long-form explanation of an scpk or compiler error code |

**Resources:** `scpk://workspace` (module list), `scpk://module/<id>` (resolved config), `scpk://run/<id>` (event log of a run).

### 9.4 Plugins: out-of-process, data-first

Ordered by how much we expect people to need each kind:

1. **Shell tasks and script modules** cover most "plugin" needs: codegen, buildinfo, docker, assembly.
2. **Reporter plugins**: executables that read the NDJSON event stream from stdin. They are trivial to write in any language.
3. **Provider plugins**, launched over a JSON-RPC protocol. These are executables or coursier-launched JVM apps that the tool can *ask* for things:
   - source and resource generators (`generate(module) -> files`)
   - extra facts: licences, SBOM entries, vulnerability data
   - extra task kinds
   They're declared in the workspace, and the plugin artifacts are pinned in the lockfile's boot section.
4. **No in-process API.** Plugins never reach into the build model at runtime. This keeps startup fast and the config inspectable, and avoids the binary-compatibility treadmill sbt plugins live on.

---

## 10. IDE integration

### 10.1 Metals

- **Metals v2: write `.metals/mbt.json`** on `install` and whenever config changes. Metals v2's language server reads only that file, never the build files directly. It contains dependency modules (jar and sources), per-namespace sources, `dependsOn`, scalac and javac options, `javaHome`, and main and test classes. This puts us on Metals v2's fast path with no build-server round trips.

**Built (M8): `scpk ide metals-v2`**. The format matches scalameta/metals branch `main-v2` at commit `aa5a3bac` (2026-11-25, after v2.0.0-RC1): `docs/build-tools/mbt.schema.json` plus the Gson classes Metals actually reads it into (`MbtBuild`, `MbtNamespace`, `MbtDependencyModule`, `MbtMainClass`), and the namespaces its built-in Maven importer (`MbtMojoImpl`) writes.

- **Namespaces.** Each variant is a namespace keyed by its id (`core@jvm-3`), and its tests a second namespace keyed `core@jvm-3:test`. Metals treats a namespace as a test target by that `:test` suffix, and its Maven importer writes the same pair. The test namespace `dependsOn` the main one.
- **Fields.**
  - `sources` are workspace-relative and `/`-separated.
  - `scalacOptions` and `javacOptions` are exactly what `scpk compile` passes: the variant's own options, the release target, and `-Xplugin:<jar>` for each compiler plugin.
  - `scalaVersion` picks the presentation compiler. Java-only variants have none.
  - `javaHome` is the JDK scpk runs (`SCPK_JAVA_HOME`, `JAVA_HOME`, then `java` on `PATH`).
  - `classDirectories` are scpk's own outputs, `.scpk/out/<id>/classes` and `test-classes`.
  - `mainClasses` comes from `mainClass`.
- **Classpaths come from the lock**, following the Maven importer's split. A main namespace gets the compile classpath (compile + provided). A test namespace gets the test compile classpath plus anything that is only on the test runtime classpath. Upstream workspace variants become `dependsOn` (transitively, as on the locked classpath). Jars are `file:` URIs into the coursier cache, and each dependency module is listed once and shared.
- **Sources jars are not in the lock**, as §5.4 says.
  - For each artifact, scpk uses `<artifact>-<version>-sources.jar` if it is already next to the jar in the cache.
  - Explicit `scpk ide …` commands request missing sources through Rustier’s in-process sources API.
  - Modules that publish no sources jar are listed in `.scpk/ide/no-sources` so they aren't requested again. The list is tagged with a fingerprint of the repositories (ids and URLs) and the user each one authenticates as, never a secret, and is dropped when that changes. `--refresh-sources` asks again regardless.
  - A failed fetch (offline, HTTP 429, …) is a warning, and nothing is recorded, so the next `scpk ide …` retries.
  - `--no-sources` uses only cached jars.
- **When it runs.**
  - `scpk ide metals-v2 [--output FILE] [--no-sources | --refresh-sources] [--frozen]` installs first if the lock is stale, then always writes the file (if its content changed).
  - Automatic refreshes run after a non-frozen `scpk install` and after the install-before-run step of `compile`, `test`, `run`, `why` and `classpath` (never with `--frozen` or in CI). Config edits that don't re-lock (`scalacOptions`, sources, `release`, `mainClass`) reach the file this way too.
  - A refresh regenerates the file only if scpk wrote its current content, which it checks against a sha256 kept in `.scpk/ide/mbt.json.sha256`, or if the workspace sets `ide: {metals: true}`. So when Metals or another importer replaces the file, scpk leaves it alone until `scpk ide metals-v2` runs again.
  - When a Metals script importer (`*.mbt.sh`, `*.mbt.scala`, `*.mbt.java`, `*.mbt.bat`) is at the workspace root, Metals merges and writes the file itself, so refreshes skip it, with a warning if `ide.metals` is set.
  - Refreshes use cached sources jars only and write only when the content changes. A no-op refresh costs a few file reads and stats, starts no `cs` and no JVM, and returns at once in a workspace with no IDE files.
- **`--output`** suits a Metals script importer: a `scpk.mbt.sh` at the workspace root containing `exec "${SCPK:-scpk}" ide metals-v2 --output "$MBT_OUTPUT_FILE"`.
- **Deviations from the published schema.**
  - `scalaVersion` and `classDirectories` are not in `mbt.schema.json` (which says `additionalProperties: false`), but `MbtNamespace` reads both and Metals' own importers write both. Without `scalaVersion`, every namespace would get Metals' fallback Scala version.
  - `testClasses` are not written: scpk only knows them after compiling. Metals discovers tests itself.
  - Run and debug in Metals v2 go through a build-tool launcher (Maven, Gradle, Bazel or sbt), and scpk doesn't have one yet. That is BSP territory (§10.3).
- **Cross-built modules** give two namespaces the same shared source directories (`src/main/scala`). As with sbt cross builds over BSP, Metals picks one of them for a shared file.
- **Validation.** The generated files for the `app`, `basic` and `java-deps` fixtures were loaded with Metals v2.0.0-RC1's own `MbtBuild.fromWorkspace` and `mbtTargets`, which parsed them without warnings and derived the expected targets, Scala versions, classpaths and dependency sources. A full editor session (navigation through the language server) has not been tried yet.
- **Scala versions.** v2 (2.0.0-RC1) is **not Scala 2-only**, although its build file lists only 2.12/2.13: that list covers the presentation compilers Metals builds itself.
  - Scala 3's presentation compiler ships inside scala/scala3 and v2 uses it.
  - v2's test suite runs mbt.json with mixed 2.13 and 3 modules.
  - **v2's sourcepath-based fast navigation needs Scala 3.3.8+ (LTS) or 3.8.4+.** Older Scala 3 compilers silently ignore the sourcepath and probably fall back to slower behaviour **[inferred]**.
  - `scpk doctor` should warn when a module's Scala 3 version is below that floor.
- **Metals v1** is still maintained in parallel (1.6.9, with features landed twice), and the Metals site recommends it for smaller projects. It needs BSP, below.

### 10.2 IntelliJ: why BSP feels like a downgrade, and what to do about it

What actually differs between IntelliJ's *native* sbt import and a BSP import (from the intellij-scala `bsp-builtin` sources and the sbt 2 docs):

- **Same in both:** highlighting (IntelliJ's own type-checker by default), the project/module/library model (BSP import is itself an IntelliJ "ExternalSystem"), PSI refactorings and inspections.
- **Different:**
  - *Build*: native uses JPS plus IDEA's in-process Zinc; BSP sends `buildTarget/compile` to the server.
  - *Run/test/debug*: IntelliJ's own runners **only if** the server implements `jvmRunEnvironment` / `jvmTestEnvironment` well.
  - *Source jars*: quality depends on the server's `dependencySources`.
  - *Sync*: IntelliJ **ignores `buildTarget/didChange`**, so every build change needs a manual "Refresh". bleep#306, open since 2023.
  - *Other*: no sbt shell, and worksheets need a target picked by hand.
- sbt's own 2.x docs rate BSP import "less mature" than native import.

So the downgrade is mostly **server quality plus IntelliJ's weaker BSP sync UX**, not highlighting. To find out which baseline you're comparing to, import one project three ways: native sbt, sbt-BSP and bleep. If sbt-BSP is as bad as bleep, the problem is IntelliJ's BSP client; if only bleep is bad, it's bleep's server.

**Plan: offer three IntelliJ paths, cheapest first.**

1. **A good BSP server (Phase 2)**, needed anyway for Metals v1 and other editors.
   - Implement `jvmRunEnvironment`, `jvmTestEnvironment`, `dependencySources` and `javacOptions`/`scalacOptions` carefully, since those are what drive the native runners.
   - Its compile shares the daemon's warm Zinc, so there is no double compile.
2. **`scpk ide idea` (Phase 2)**, which generates `.idea/` module, library and SDK XML directly from the resolved config, like Mill's GenIdea.
   - Gets IntelliJ's native JPS build and runners today, with no plugin.
   - Costs: re-run on config changes (the CLI can do that automatically after `install`); IDE and CLI compile separately into different output dirs; generated sources must be produced first.
   - Mill's docs call GenIdea "probably the preferred way" for polyglot or unusual projects.

   **Built (M8): `scpk ide idea`**. The XML follows Mill's GenIdea: `runner/idea/src/mill/idea/GenIdeaImpl.scala` and the expected files under `integration/feature/gen-idea/resources/`, at com-lihaoyi/mill commit `cf391cdb` (2026-11-25).
   - **One IntelliJ module per scpk module**, written to `.idea/modules/<module>.iml`. It is built from the module's *primary* variant: the first variant (the first Scala version listed), or the one `ide: {primary: <selector>}` in the module file names. A selector that matches no variant is a config error at `ide.primary`. IntelliJ can't have two modules share a content root, so a cross-built module's other variants are not IntelliJ modules.
     - **Deviation from GenIdea:** main and test sources share one module (`isTestSource`), as Maven and Gradle imports do. GenIdea writes a separate test module instead.
   - **Dependencies come from the lock's four classpaths.**
     - An entry on both the compile and runtime classpaths is COMPILE. One on the compile classpath only is PROVIDED, on the runtime classpath only is RUNTIME, and on the test classpaths only is TEST.
     - External artifacts are project libraries named `scpk: <lock key>`, in `.idea/libraries/scpk__*.xml`, with sources jars attached as for Metals.
     - Workspace dependencies become module dependencies. They are not exported, because each module already lists its whole jointly resolved classpath. Following GenIdea, they come after the libraries.
     - When a dependency points at a variant that isn't its module's primary, the module gets a module library on scpk's output for that variant (`.scpk/out/<id>/classes`) instead, and scpk warns that `scpk compile` must produce it.
   - **Scala SDKs.** Each Scala version gets a Scala SDK library, `scpk: scala-sdk-<version>` (`type="Scala"`). It has `<language-level>Scala_<major>_<minor>` (intellij-scala's `ScalaLanguageLevel`) and a `<compiler-classpath>` taken from the lock's `scala-compiler@<version>` boot entry. Scala 3 SDKs also get `<compiler-bridge-binary-jar>` from the `compiler-bridge@<version>` boot entry, as the sbt and Gradle importers set. Non-jar artifacts (`@aar`, `@exe`) are left out of IntelliJ and of mbt.json. Scalac options and plugin jars go into `scala_compiler.xml` profiles. A module whose own `release` differs from the project JDK gets `LANGUAGE_LEVEL="JDK_<n>"`.
   - **Output directories.** IntelliJ's JPS compiles into `.scpk/idea-out/<id>/{classes,test-classes}`, never into scpk's `.scpk/out`.
   - **Ownership.** scpk generates these files, and each starts with a "Generated by scpk" comment:
     - `modules.xml`, keeping entries for modules scpk didn't generate;
     - the `.iml` files;
     - `libraries/scpk__*.xml`;
     - `scala_compiler.xml`;
     - `misc.xml` (project JDK named by its major version, e.g. `25`).

     **An existing file is replaced only if scpk owns it:** it still carries the comment, or it is listed in `.scpk/idea-out/generated`, the files scpk wrote last time. The manifest is needed because IntelliJ drops comments when it re-saves a file. Any other existing file, such as a hand-made `util.iml` or a `scala_compiler.xml` with the user's own options, is left alone with a warning naming it; `scpk ide idea --force` replaces it.
     - `misc.xml` is stricter, because the IDE keeps the project JDK there: it is written only when it doesn't exist or still carries the comment (or with `--force`).
     - Everything else in `.idea` (`workspace.xml`, run configurations, …) is never touched.
     - Modules and libraries that scpk generated before and no longer generates are deleted.
     - Two modules sharing an out-of-tree source directory (`../shared`): only the first gets it as a content root, and scpk warns.
     - Files are written `0644` (a replaced file keeps its mode), and only when their content changes.
     - After `scpk ide idea` has run once (or always, with `ide: {idea: true}`), the same automatic refreshes as for Metals regenerate the files, with cached sources jars only.
   - **Not validated in IntelliJ yet.** The output is checked structurally (tests on the fixtures) and against GenIdea's shapes, but no IntelliJ instance has opened it. Javac options per module (`compiler.xml`) and generated sources are not written yet.
3. **A native IntelliJ ExternalSystem plugin (Phase 5).** This is what Gradle, Maven and sbt (via sbt-structure) do, and the real "native" experience: IntelliJ owns the project model and sync, with a choice of JPS or scpk builds.
   - **Much cheaper for us than for sbt.** sbt's importer has to run sbt plus a plugin to extract the structure. Ours just runs `scpk config --resolved --json` (the same model `mbt.json` comes from) and watches the YAML files, so sync is instant and automatic.
   - **This is a concrete differentiator.** bleep's IntelliJ plugin is only a BSP launcher and wrapper, not a native importer.
   - The cost is maintaining a Kotlin plugin against IntelliJ API churn. Start it once the config model has stabilised.

### 10.3 BSP scope

`scpk bsp` is a Rust front-end that delegates compile, test, run and debug to `scpkd`. The spec has been stagnant since 2.2.0-M3, so we implement a narrow, stable subset well rather than all of it.

**Built (M9): `scpk bsp`**, BSP 2.1.0 over stdio with LSP-style `Content-Length` framing. The subset is what the two clients that matter actually send. That was taken from their sources: intellij-scala `bsp-builtin/bsp` (`BspProjectResolver`, `BspResolverLogic`, `BspTask`, `BspJvmEnvironment`, `BspTestRunner`) and Metals `main` (`BuildServerConnection`, `ImportedBuild`, `Diagnostics`, `ForwardingMetalsBuildClient`, `BuildTargetClasses`).

- **Connection file.**
  - `scpk ide bsp` writes `.bsp/scpk.json`: `name`, `version`, `bspVersion`, `languages` (`scala`, `java`), and `argv`, which is scpk plus `bsp`. Clients start that command in the workspace root.
  - The binary is recorded by the path it was invoked through, made absolute but **not resolved**: `argv[0]` if it is a path, else where `PATH` finds it. A Homebrew or mise shim therefore stays a shim, and upgrades, which delete the versioned target, keep working.
  - Ownership follows the mbt.json rule. An existing file is replaced only if its sha256 matches `.scpk/ide/bsp.json.sha256` (what scpk last wrote), or with `--force`.
    - While writing, the marker lists both the old and the new hash, so a write interrupted at any step leaves the file owned and repairable.
    - `scpk ide bsp` and install refreshes hold `.scpk/ide/bsp.json.lock` from the ownership check through both writes, so a refresh can't overwrite a concurrent `scpk ide bsp`.
  - The automatic IDE refresh after a non-frozen install only repairs an owned file. If the recorded binary no longer exists, it is re-pointed at the scpk running now. If the recorded binary is this same binary (compared after resolving symlinks), only the `version` is brought up to date. Any other scpk binary leaves it alone, so `scpk2 install` doesn't take over the workspace. The refresh never creates the file.
  - `scpk ide bsp` warns if the workspace also has native IntelliJ files from `scpk ide idea`, because the two setups conflict.
- **Lifecycle.**
  - `build/initialize` (every capability flag is sent explicitly, because both clients unbox them), `build/initialized`, `build/shutdown`, `build/exit` and `$/cancelRequest`.
  - Requests before `initialize` get -32002, and requests after `shutdown` get -32600, and so do builds that were still waiting for the build lock when `shutdown` came. `exit` without `shutdown` exits 1. On `exit` (or the end of input) in-flight work is cancelled, and the server waits at most 5 s for it: a request that can't be cancelled, such as a resolve in progress, doesn't hold the exit.
  - Unknown methods get -32601. Errors are JSON-RPC errors, and a cancelled request is answered with -32800.
  - **A broken config** (or a failing resolve) doesn't take the server down. The last good model keeps being served, and the client gets one `build/showMessage` (error) with the diagnostic per distinct failure. An invalid config is not reloaded again until a file changes; a transient failure (a resolve or download, e.g. offline) is also retried every 30 s. The server recovers by itself once the problem is gone. The failure is recorded against the revision that was tried: if a file changed during the attempt, the next request tries again. An explicit `workspace/reload` answers with the error. With no good model yet, requests fail with -32603.
  - Only protocol messages reach stdout. On Unix the real stdout is moved to a private descriptor (close-on-exec), and descriptor 1 is pointed at stderr, so stray output from scpk or from a child process can't corrupt the stream. Logs go to stderr.
- **Targets** (`workspace/buildTargets`).
  - Each variant is a target with displayName `core@jvm-3`. Its tests are a second target, `core@jvm-3:test`, if a test source directory exists.
  - Target ids are `<module dir URI>/?id=<displayName>`.
  - Both targets have the module directory as `baseDirectory`. IntelliJ merges targets that share a base directory into one module, putting the `test`-tagged one in its test scopes. That is also why the test target is separate: its classpath carries the test-only dependencies. Metals ignores tags and uses `scalaTestClasses`.
  - The test target lists the main target first in `dependencies`. IntelliJ turns classpath entries that equal a dependency's `classDirectory` into module dependencies.
  - Tags are `application` (the variant has a `mainClass`), `library` or `test`.
  - Data:
    - `scala` for Scala variants: `scalaOrganization`, `scalaVersion`, `scalaBinaryVersion`, platform JVM, `jars` (the locked `scala-compiler@<version>` boot closure), and `jvmBuildTarget` with `javaHome` and `javaVersion`.
    - `jvm` (`jvmBuildTarget`) for Java-only variants.
  - **Deviation:** variants of a cross-built module other than its `ide.primary` one carry the spec's `no-ide` tag. Otherwise IntelliJ would merge them into the primary's module and pick the higher Scala version, with both versions' jars on the classpath. This matches `scpk ide idea`. Metals honours the tag too, so like sbt's BSP it only sees one Scala version per module.
- **Queries.**
  - `buildTarget/sources`: source directories, `kind: 2`, `generated: false`, with a trailing slash (IntelliJ needs it).
  - `buildTarget/resources` and `buildTarget/inverseSources`. The latter also matches files reached through a symlinked source directory, comparing resolved paths.
  - `buildTarget/outputPaths`: `.scpk/out/<id>/`, or for a module at the workspace root, the whole of `.scpk/`, `.metals/` and `.bsp/`.
    - IntelliJ applies outputPaths only under the module's own base directory, and only to modules with a source root there (`BspResolverLogic.createModuleNode`). Its synthetic `<dir>-root` module, which covers the workspace root when no module lives there, gets only `.bsp`, `.bloop` and its own output directory excluded.
    - **Gap:** in a workspace without a root module, IntelliJ indexes `.scpk/`. Mark it excluded once in IntelliJ (Mark Directory as → Excluded), (not verified to survive a re-import). A synthetic root target would fix it, but every client would see that target.
  - `buildTarget/scalacOptions` (Scala targets only) and `buildTarget/javacOptions` (all targets). Options come from `compiler_options`, and the classpath and `classDirectory` are exactly what `scpk compile` compiles with. A test target's classpath is the main classes directory plus the test-compile classpath.
  - **SemanticDB** (`ide: {semanticdb: true}` in the workspace file). Metals v1 needs it for references, rename, implementations and run/test code lenses. `compiler_options` adds it, so `scpk compile`, `scpk bsp` and mbt.json all get the same options and fingerprints don't thrash between them.
    - Output goes to the classes directory, under `META-INF/semanticdb/<path relative to the workspace root>.semanticdb`, which is where Metals looks (`FileSystemSemanticdbs`, `ScalaTarget.targetroot`).
    - Scala 3 always gets `-sourceroot <workspace>` unless explicitly configured. Relative overrides resolve from the workspace root. This keeps source annotations and Zinc API hashes stable across compiler working directories. SemanticDB adds `-Xsemanticdb -semanticdb-target <classes>` and uses the same source root.
    - Scala 2: the `org.scalameta:semanticdb-scalac_<full>` plugin, locked as the boot entry `semanticdb@<full>+<version>`. The plugin is published per Scala patch version, and each scalameta release covers only a window of them, so scpk maps each version to the newest scalameta release publishing it (`4.17.4` for 2.13.15–18 and 2.12.18–21, older ones for older patches). A Scala 2 version outside the table (before 2.12.4, or newer than scpk knows) is an install error naming it, plus `-Yrangepos -P:semanticdb:sourceroot:<root> -P:semanticdb:targetroot:<classes> -P:semanticdb:failures:warning`.
    - The worker stores workspace-local Scala 3 source roots relative to `${WS}` in Zinc analysis. Other absolute options such as the SemanticDB target can still trigger a recompile after moving a worktree.
    - `scpk ide idea` leaves these options out, since IntelliJ's own compiler must not write into scpk's outputs. Java-only modules get no SemanticDB (no semanticdb-javac yet).
    - When the client is Metals (its `displayName`, or `semanticdbVersion` in the initialize data) and the setting is off, the server sends one `build/showMessage` naming the setting.
  - `buildTarget/dependencySources` returns cached sources and requests missing ones through the in-process resolver, with the same no-sources memory.
  - `buildTarget/dependencyModules`: `maven` data with the jar and, if cached, the `sources` artifact.
  - `buildTarget/jvmRunEnvironment` and `buildTarget/jvmTestEnvironment`, which drive IntelliJ's and Metals' own runners.
    - The classpath is `scpk run`'s or `scpk test`'s runtime classpath, with outputs listed even before they exist.
    - Also: the variant's `jvmOptions` and `env`.
    - The working directory is the module directory for tests (as `scpk test`) and the workspace root for programs.
    - `mainClasses` (IntelliJ ignores them).
  - `buildTarget/scalaMainClasses`: the configured `mainClass` first, then every public class with `public static void main(String[])` found by reading the compiled class files' method tables. This covers Scala objects, `@main` methods and Java.
  - `buildTarget/scalaTestClasses`: the test runner's new `discover` method (worker protocol). It loads the compiled test classes with the same framework fingerprints `scpk test` uses, without running anything, and gives one item per framework. Results are cached per variant until its test-compile fingerprint changes. Uncompiled tests list nothing. Discovery that takes more than 60 s is killed and lists nothing, with a `build/logMessage`.
- **Builds.** Builds run one at a time on the shared worker slot (the daemon when available, as for `scpk mcp`), holding the workspace's `.scpk/out/.lock`. A cancel also breaks the wait for that lock.
  - `buildTarget/compile` runs `compile::compile`, with test targets as `--tests`, and returns a `StatusCode`. A compile of no targets, which is Metals' liveness ping, is answered at once without waiting for a running build.
    - Every request gets a `build/taskStart`/`taskFinish` pair, with `build/taskProgress` after each task. Each scpk task gets `compile-task` / `compile-report` (`errors`, `warnings`, `time`, `noOp` for up-to-date tasks; Metals needs both). `eventTime` is always set.
    - Each task starts and finishes once per request. A request with both test and main targets compiles in two passes, and the second pass's up-to-date repeats of tasks already reported are dropped.
    - Tasks stopped by a cancel finish as cancelled (status 3), with no error log. That covers tasks killed mid-compile and those skipped after them.
    - After each compile task, `build/publishDiagnostics` goes out per file with `reset: true`. Files that had diagnostics and are now clean get an empty reset.
    - An up-to-date task republishes the diagnostics `scpk compile` persisted for it, so warnings survive a server restart. A skipped or crashed task leaves them alone.
    - Lines and characters are 0-based. Single-file quick fixes become `scala` diagnostic data (`ScalaAction`).
  - `buildTarget/test` compiles like `scpk test`, then runs `testing::run_tests` per variant.
    - `scala-test` (`testClasses`, as IntelliJ's BSP test runner sends), `scala-test-suites` and `scala-test-suites-selection` select suites and cases. A `scala-test` selection whose targets no longer exist is rejected (-32602) instead of running every suite. Cases chosen per suite run as one runner request per suite, each with its own report (`test-reports/junit.xml`, `junit-2.xml`, …).
    - Output goes out as `build/logMessage`. Each case gets a `test-start`/`test-finish` pair with the failure location, and each variant a `test-task`/`test-report`.
  - `buildTarget/run` compiles, then runs `scpk run`'s command, with `scala-main-class` data (class, arguments, JVM options, environment), `arguments`, `environmentVariables` and `workingDirectory`. Output lines become `build/logMessage`s, and the exit code becomes the status.
    - The run ends when the JVM exits. If a process it started keeps its stdout or stderr open, the pipes get a 2 s grace period, then the program's process group is killed (with a warning). The build and workspace locks are never held for such a process.
    - The target, main class, JVM options and environment are resolved from the same model the build compiles with, even if the model reloads while the request waits for the build lock. `compile` and `test` re-resolve their targets the same way, and fail (status 2, with a message) if one of them no longer exists. A request for no targets stays a no-op.
  - Cancellation:
    - Compiles are cancelled in the daemon.
    - Test JVMs are killed.
    - A program's process group is killed.
  - `buildTarget/cleanCache` deletes a target's classes, analysis, fingerprint and saved diagnostics, under the build lock, and answers `cleaned: true` (IntelliJ refuses to rebuild otherwise).
- **Reloading.** The server keeps the loaded workspace and lock. The automatic IDE refresh that comes with a reload updates `.metals/mbt.json` and `.bsp/scpk.json` but **not** the native IntelliJ files of `scpk ide idea`, which would fight a BSP import. Before each request it stats the workspace file, the module files the `modules` globs match now (so a new or deleted module counts), the test source directories and the lock.
  - The stamp is taken after a load. A config file whose modification time is at or after the load's start (less 1 s, for coarse timestamps) is recorded as unknown, so an edit made while loading triggers a reload on the next request. The lock is exempt, because the load writes it itself. If one changed, it reloads, installing a stale lock as every CLI command does, and sends `buildTarget/didChange` for the targets whose answers changed (created, changed or deleted). `workspace/reload` reloads unconditionally, without waiting for a running build (builds keep the model they started with), and also notifies only on real changes: IntelliJ calls `reload` at the start of every import and re-imports on `didChange`, so always notifying would loop.
- **Deviations and gaps.**
  - No debugging (`debugProvider` is empty, so Metals runs locally from the JVM environments).
  - No `buildTarget/wrappedSources`, `jvmCompileClasspath` or `run/readStdin`; a program's stdin is empty.
  - `arguments` of `compile` and `test` are ignored.
  - `test`'s `environmentVariables` and `workingDirectory` are not applied: tests run with the variant's own `env` in the module directory, like `scpk test`.
  - SemanticDB is opt-in (`ide.semanticdb`, above). It is not switched on per client, because the options must stay exactly what `scpk compile` uses.
  - In a workspace without a root module, IntelliJ indexes `.scpk/` (above).
- **Validation.**
  - `crates/scpk/tests/integration/bsp.rs` drives `scpk bsp` over its real stdio against copies of the `app`, `basic` and `java-deps` fixtures. It covers:
    - the lifecycle;
    - targets, sources and options, the environments, discovery and `didChange`;
    - each task finishing exactly once;
    - diagnostics published and cleared through the daemon;
    - tests and runs;
    - cancellation of a running program, of a test request and of a compile mid-way (reported as cancelled);
    - SemanticDB options and files for Scala 3 and 2.13, with `scpk compile` up to date afterwards, and the Metals hint;
    - a broken config that keeps the last good model.
  - A bsp4j 2.1.1 client (the library IntelliJ and Metals use), with lsp4j's strict message validation on, ran every supported request and accepted every response and notification.
  - IntelliJ and Metals themselves have not been tried yet.

---

## 11. Release management

Copied from pnpm 11.11+ with JVM-specific checks added:

- **`scpk change`** writes changesets-format intent files to `.changes/*.md`.
- **`scpk change check`** runs on every PR. Beyond pnpm, it **validates the declared bump against reality**:
  - runs MiMa on every Scala and Java module (bytecode compatibility), plus tasty-mima for Scala 3 modules (TASTy compatibility), against the last published version;
  - a binary-breaking change declared as a patch or minor fails;
  - this is checked against the module's `versionScheme`, which is also written to the POM as `info.versionScheme`.
- **`scpk version -r`**:
  - bumps versions;
  - propagates bumps through `workspace:` edges;
  - writes changelogs;
  - appends to an append-only **ledger** (`.changes/ledger.yaml`), so cherry-picks between release branches stay safe;
  - creates no commit.
- **Lanes**: a module on a lane releases pre-releases alongside stable modules. The format must sort correctly under **Maven/coursier version ordering**: `1.4.0-RC1`, `1.4.0-M2`, not pnpm's `-rc.1` **[verify coursier ordering of the chosen format]**. `scpk lane main -F mod` graduates a module back to stable.
- **Fixed groups** and **epics**, as pnpm defines them.
- **`scpk publish -r`**:
  - rewrites `workspace:` and `catalog:` to concrete versions;
  - signs with PGP (Central requires it), optionally adding Sigstore;
  - publishes to the Central Portal Publisher API (bundle upload, then poll status), GitHub Packages or Artifactory.
  - It may embed `scala/scala-publish`.

---

## 12. Answers to the open questions

**Single root config vs per-module?**
Split (§4). Explicitness is kept by explicit `workspace:` edges plus `scpk graph`. Sharing is via catalogs, root task defaults, presets with `extends:` and, later, config dependencies. There is no implicit directory inheritance.

**CLI language?**
Rust.
- Scala Native is out: there is no coursier core for it (only version-parsing and coordinate-parsing artifacts), multithreading only stabilised in 0.5.12, and Windows support is weak.
- scala-cli with GraalVM native-image is a credible second choice (bleep, Mill, sbtn and cs all use it). It would let the CLI share model code with the daemon. But it gives up the Intel-mac binary, needs one native build per OS and architecture, and makes the JVM-free fast paths (fetching, hashing, HTTP cache) less natural to write.
- The decisive argument is not the 1 ms vs 10–70 ms startup. It is that a Rust CLI can own *all* the non-compile work without a JVM.

**Can we call coursier from Rust?**
- Initially: not directly (no C ABI), so `scpk` started by spawning `cs` (~40–130 ms per warm resolve) and then moved to a JVM resolver sidecar on the coursier API (§5.2.1) rather than reimplementing Maven resolution from scratch inside `scpk`.
- **Current (PR #127):** `scpk` now uses [`rustier`](https://github.com/gatorcse/rustier), a standalone Coursier-compatible Maven resolver in pure Rust, in-process—eliminating the JVM dependency for resolution while preserving Coursier semantics.

**Rust CLI with a Scala daemon?**
Yes. That's the recommended architecture, with the daemon kept deliberately narrow.

**A Rust daemon calling scalac some other way?**
Only as an orchestrator. Compilation has to happen in a JVM (no native scalac), so it's a Rust orchestrator plus JVM workers.

**Is a daemon needed, or can Zinc start fast enough?**
- Locally: a daemon is needed. Cold is 3.4–5× slower than warm, and still ≈2–2.4× with an AOT cache (§6.1).
- In CI: no detached daemon. Use one foreground worker per job, an AOT cache, and above all the remote cache.

**How much can coursier do; where are its limits?**
See §5.1. It does resolution, BOMs, overrides, cache, mirrors, credentials and the JVM index. Its limits: no lockfile, no sha256 in reports, no semver policy, no publish, no non-JVM API, no range unions.

**Artifactory / GitHub extras?**
Optional fast paths for latest-version and checksum lookups, plus better auth UX (§5.7). There's also GitHub Dependency Submission and the Checks API (§9.2).

**Can we allow npm-style ranges without breaking the ecosystem?**
No longer needed — we chose exact versions only in manifests (§5.5), keeping compatible upgrade bounds in `scpk outdated`/`scpk update` instead.

---

## 13. Things you didn't ask about

1. **The name.** Use `scpk` for the executable and Cargo package and `scpk-*` for the workspace crates. Before publishing, recheck package availability and trademarks. Schema links point to the files in the GitHub repository.
2. **bleep overlap.** Decide deliberately whether to compete, collaborate or fork (§2). At the very least, read bleep's compile-server and portable-analysis code before writing ours.
3. **JDK management** is part of "fast CI". Pin the project JDK in the lock (`boot.jdk`), so `actions/setup-java` isn't needed. Phase 1 uses the JDK found on the machine (no `cs java-home`); a Rust fetcher reading coursier's JVM index replaces that in Phase 3.
4. **Test running** is its own subsystem:
   - sbt `test-interface` for munit, ScalaTest, weaver and ZIO Test, in forked JVMs;
   - structured per-test events;
   - test sharding across CI matrix jobs (`scpk test --shard 2/4`, balanced by recorded durations);
   - flaky-test retry with reporting.
5. **Formatting and linting are first-class**, as they are in the TS world (`biome`, `eslint`):
   - scalafmt and scalafix run *inside the warm worker*, not via coursier-launched JVMs;
   - versions are pinned in the lock;
   - `scpk fmt` should feel instant.
6. **sbt import** decides adoption. Most target repos are sbt, so we need `scpk import sbt`:
   - run sbt once to dump settings, as bleep does;
   - generate the workspace, module manifests and catalogs;
   - map common sbt plugins (buildinfo, assembly, native-packager, scalajs-bundler, sbt-ci-release) to built-ins or script modules.
7. **Mixed Java and Kotlin.** Java is free via Zinc. Kotlin is a real ask in mixed shops; bleep cites it as a reason it dropped Bloop. Plan for Kotlin in the worker protocol even if it's not implemented.
8. **Scala.js and Scala Native linking.** These are long-running, memory-hungry tasks that belong in the worker too, with incremental linker state cached like Zinc analysis.
9. **Dependency update automation.** This is the first thing people automate. See §5.8 for the Renovate preset, lock fix-up Action and proposed first-party update bot.
10. **Windows.** Unix sockets exist on Windows 10+, `fcntl` locking does not (coursier uses `LockFileEx` via the JDK there), and copy-on-write clones are only possible on ReFS. Decide early whether Windows is tier 1.
11. **Tool version pinning and self-bootstrap (Phase 3).** `scpk: 0.4.2` in the workspace file means any `scpk` binary re-execs the pinned version (bleep does this; so do pnpm's `packageManager` field and Corepack). Distribute via mise, Homebrew, `curl | sh`, a GitHub Action, and `cs install`.
12. **Telemetry.** None by default. Write local timing data to the event log instead. `scpk report --since 7d` gives people the performance insight without phoning home.
13. **Hermeticity limits.** Macros, annotation processors and `sourceGenerators` can read the filesystem and network. The cache key can't see that, so provide `inputs`/`env` declarations and an `--no-cache` escape hatch, and say so plainly in the docs.

---

## 14. Risks

| Risk | Mitigation |
|---|---|
| Scope: this is pnpm + sbt + changesets + turbo. | Strict phasing (see [roadmap](roadmap.md)): each phase must be useful on its own. Phase 1 alone (lockfile, catalogs, fast compile, GitHub annotations) is already better than the status quo. |
| bleep closes the gap first. | Differentiate on the package-manager half (lock, catalogs, provenance, releases); consider collaborating. |
| Writing to the coursier cache from Rust corrupts it. | The cache interoperability suite runs `cs` and Rust concurrently on one cache (locks, `.part` files). |
| Daemons accumulate memory (bleep's experience). | Idle timeout, heap governor, `scpk daemon top`, and one daemon per worker JDK rather than per workspace. |
| Zinc portable analysis has edge cases (Zinc 2.1 just fixed several). | Fall back to a full compile on analysis mismatch, and report it as an event so it's visible. |
| Ranges confuse users coming from Maven/sbt. | Exact versions only in manifests; bounded upgrades live in `scpk outdated`/`scpk update`. |
| Comment-preserving YAML round-trip editing is weak in Rust; it affects `scpk add` and the MCP edit tools. | Edit by span: parse with positions, splice the minimal text change into the original, re-parse to check. Refuse with a diff rather than reformat the file. |
