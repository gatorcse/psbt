# IntelliJ Baseline Spike: Native sbt vs sbt-BSP vs bleep-BSP vs `scpm`

> **Status:** Protocol, capability, target-model, and latency measurements were collected headlessly on a real 3-module mixed Scala/Java project (`sbt 1.10.7`, `bleep 1.0.0-M15`, `scpm 0.1.0` on macOS Apple Silicon, JDK 25). **IntelliJ IDEA was not installed on the test host**, so interactive GUI observations (highlighting, gutter runners, visual reload UX) are explicitly separated into the [Manual IntelliJ GUI Checklist](#manual-intellij-gui-checklist) below—no GUI timings or observations are fabricated.

## 1. Objective (Issue #57)

Determine whether IntelliJ IDEA's weaker BSP experience compared to native sbt import comes primarily from **IntelliJ's BSP client** or from **BSP server implementations**, and decide whether `scpm idea` (native `.idea/` XML generation) or `scpm bsp` should be the primary recommended IntelliJ workflow.

## 2. Test Project

All four paths (`sbt-BSP`, `bleep-BSP`, `scpm bsp`, and `scpm idea`) were evaluated against the exact same 3-module workspace (based on `crates/scpm/tests/fixtures/app`, aligned to Scala `3.6.4` / `2.13.16` for cross-tool parity):

- **`javalib`** — Java-only module (`autoScalaLibrary := false` / `scala: none`), `org.slf4j:slf4j-api:2.0.17`, `javacOptions: [-parameters, -Xlint:all]`.
- **`util`** — Cross-built Scala library (`3.6.4` and `2.13.16`) depending on `org.typelevel::cats-core:2.13.0`, with version-specific source directories (`src/main/scala-3`, `src/main/scala-2.13`).
- **`app`** — Scala `3.6.4` application (`mainClass: app.Main`) depending on `util` and `javalib`, with MUnit `1.2.1` test suite in `src/test/scala`.

## 3. Measured Protocol & Capability Comparison

Measurements were taken by driving each tool's `.bsp/*.json` `argv` over stdio with `Content-Length`-framed BSP 2.1.0 JSON-RPC requests (`build/initialize`, `workspace/buildTargets`, `sources`, `scalacOptions`, `javacOptions`, `dependencySources`, `jvmRunEnvironment`, `jvmTestEnvironment`, `outputPaths`, `workspace/reload`).

### 3.1 Capabilities & Target Model

| Dimension | Native sbt (IntelliJ plugin) | `sbt-BSP` (`1.10.7`) | `bleep-BSP` (`1.0.0-M15`) | `scpm bsp` (`0.1.0`) | `scpm idea` (`0.1.0`) |
|---|---|---|---|---|---|
| **Protocol / format** | sbt-structure XML + JPS | BSP `2.1.0-M1` | BSP `2.2.0` | BSP `2.1.0` | Native `.idea/` XML + JPS |
| **Advertised languages** | Scala + Java | `["scala"]` only | `["scala", "java", "kotlin"]` | `["scala", "java"]` | Scala + Java |
| **Java-only target typing** | Native Java module | Emitted as `dataKind: "scala"` (`3.6.4`) | `dataKind: "jvm"` | `dataKind: "jvm"` | Java-only `.iml` (no Scala SDK) |
| **Cross-built `util` (3 + 2.13)** | Active `scalaVersion` only | Active `scalaVersion` only (`3.6.4`) | Emits **both** `util@jvm3` and `util@jvm213` with identical `baseDirectory` and **no `no-ide` tag** | Primary `util@jvm-3` active; `util@jvm-2.13` tagged `no-ide` (`ide.primary` configurable) | Primary variant per module (`ide.primary` configurable) |
| **Targets emitted (3 modules)** | 3 modules (main + test) | 9 (adds `root`, `root-test`, `root-build`, empty test targets) | 5 (`app`, `app-test`, `javalib`, `util@jvm3`, `util@jvm213`) | 5 (`app@jvm-3`, `app@jvm-3:test`, `javalib@jvm`, `util@jvm-3`, `util@jvm-2.13 [no-ide]`) | 3 `.iml` modules (main + test roots combined) |
| **`javacOptions` support** | Via sbt-structure | Timed out (>15 s) on `buildTarget/javacOptions` | Supported (`10.4 ms`, 5 items) | Supported (`5.1 ms`, 5 items) | Per-module `.idea/compiler.xml` (`ADDITIONAL_OPTIONS_OVERRIDE`) |
| **`debugProvider` / `debugSession/start`** | Native IntelliJ JDWP | Not advertised (requires external `sbt-debug-adapter`) | `debugProvider` omitted in `initialize` (despite `canDebug: true` on targets) | Advertised for `["scala", "java"]`; built-in DAP/JDWP (`main`, `test`, `attach`) | Native IntelliJ JDWP |
| **`jvmRunEnvironment` / `jvmTestEnvironment`** | Native JPS runner | Supported | Supported | Supported | Native JPS runner |
| **`inverseSourcesProvider` / `dependencyModulesProvider`** | Native model | Not advertised | Supported | Supported | Native model |
| **`buildTargetChangedProvider`** | Automatic sbt-shell/file watch | Not advertised | Supported (ignored by IntelliJ) | Supported (ignored by IntelliJ) | Auto-refreshed on `scpm install` |
| **Side effects on workspace** | None | Writes `.bsp/sbt.json` | `bleep setup-ide` moves `build.sbt` & `project/` into `bleep-moved-files-0/` | Writes `.bsp/scpm.json` (warns if `.idea/` from `scpm idea` exists) | Writes marker-owned `.idea/` files; isolates outputs in `.scpm/idea-out/` |

### 3.2 Measured Headless Latencies (Single-Run Baseline, ms)

> Note: Single-run probe latencies are shown to illustrate order-of-magnitude structural differences (JVM boot vs native binary); they are not `hyperfine` microbenchmarks.

| Operation | `sbt-BSP` (cold server) | `sbt-BSP` (warm server) | `bleep-BSP` | `scpm bsp` | `scpm idea` (`--no-sources`) |
|---|---:|---:|---:|---:|---:|
| Setup / generate | — | — | `389.6 ms` (`bleep setup-ide`) | `< 10 ms` (`scpm bsp --setup`) | **`52.2 ms`** (all 18 XML files) |
| `build/initialize` | `28,813.7 ms` | `1,985.0 ms` | `1,978.2 ms` | **`0.6 ms`** | n/a (static XML) |
| `workspace/buildTargets` | `1,376.4 ms` | `117.7 ms` | `130.2 ms` | **`33.3 ms`** | n/a |
| `buildTarget/sources` | `138.1 ms` | `66.7 ms` | `8.8 ms` | **`0.5 ms`** | n/a |
| `buildTarget/scalacOptions` | `483.7 ms` | `72.5 ms` | `8.4 ms` | **`2.0 ms`** | n/a |
| `buildTarget/javacOptions` | timed out (>15 s) | timed out (>15 s) | `10.4 ms` | **`5.1 ms`** | n/a |
| `buildTarget/jvmRunEnvironment` | `41,670.2 ms` | `195.7 ms` | `6.3 ms` | **`5.3 ms`** | n/a |
| `buildTarget/jvmTestEnvironment` | `1,291.1 ms` | `231.5 ms` | `3.9 ms` | **`2.5 ms`** | n/a |
| `workspace/reload` (no-op) | `1,792.0 ms` | `772.1 ms` | **`5.9 ms`** | `37.9 ms` | n/a |

## 4. Analysis: IntelliJ Client vs BSP Servers

Comparing `sbt-BSP`, `bleep-BSP`, `scpm bsp`, and `intellij-scala`'s `bsp-builtin` architecture separates the pain points cleanly:

### What is caused by **IntelliJ's BSP client** (shared across all BSP servers)
1. **Manual sync on build edits:** IntelliJ's BSP client ignores `buildTarget/didChange` notifications (open upstream since 2023, `bleep#306`), forcing a manual "Reload All BSP Projects" after editing build config.
2. **Base-directory module merging:** `BspResolverLogic.createModuleNode` merges all non-`no-ide` targets sharing a `baseDirectory` into one IntelliJ module. If a BSP server exposes multiple cross-built targets at the same directory without `no-ide` (as observed in `bleep-BSP` above), IntelliJ collides their Scala SDKs and classpaths.
3. **Root output exclusions:** IntelliJ only applies `buildTarget/outputPaths` under a module's own `baseDirectory`. In workspaces without a root module, `.scpm/` is not excluded automatically on IntelliJ's synthetic root module and must be marked excluded once.
4. **Build/runner indirection:** Compiles route through `buildTarget/compile` rather than IntelliJ's JPS incremental compiler, and Scala worksheets require manual target selection.

### What is caused by **BSP server quality** (where `scpm bsp` improves on `sbt-BSP` and `bleep-BSP`)
1. **Cold/warm metadata startup:** `scpm bsp` is a native Rust front-end reading `scpm-lock.yaml` directly—`build/initialize` takes `< 1 ms` and all metadata queries finish in single-digit milliseconds without starting a JVM, versus `~2 s` warm / `~29 s` cold for `sbt-BSP` and `~2 s` for `bleep-BSP`.
2. **Cross-build hygiene:** `scpm bsp` tags non-primary variants `no-ide` (matching `scpm idea`'s `ide.primary`), avoiding both `bleep-BSP`'s duplicate `baseDirectory` collision and `sbt-BSP`'s noisy root/empty-test targets.
3. **Java & debugging completeness:** `scpm bsp` advertises `java` + `scala`, answers `javacOptions` reliably (where `sbt-BSP 1.10.7` timed out), types Java-only modules as `jvm` (where `sbt-BSP` typed `javalib` as Scala 3.6.4), and ships built-in `debugSession/start` DAP/JDWP support without external plugins.

## 5. Recommendation

1. **Lead with `scpm idea` for IntelliJ IDEA users today.**
   - Generating `.idea/` takes ~52 ms with zero JVM startup, auto-refreshes on `scpm install`, now emits per-module `javacOptions` and bytecode target levels in `.idea/compiler.xml`, avoids IntelliJ's BSP sync/exclusion/cross-build quirks entirely, and gives users IntelliJ's native JPS compiler, test runners, and debugger out of the box.
2. **Keep `scpm bsp` as a first-class alternative (and the primary path for Metals v1).**
   - Users who want IntelliJ to compile through `scpm`'s shared warm Zinc daemon (avoiding double compilation with the CLI) get a much faster and cleaner BSP server than `sbt-BSP` or `bleep-BSP`, now including `debugSession/start` debugging.
3. **Defer a native IntelliJ ExternalSystem plugin to Phase 5** (once the `scpm.yaml` schema settles), using `scpm config --resolved --json` as its instant sync source.

## 6. Manual IntelliJ GUI Checklist {#manual-intellij-gui-checklist}

Because IntelliJ IDEA was not installed on the test machine, complete this checklist on a workstation with IntelliJ IDEA + the Scala plugin installed before closing `#57` and the manual GUI portion of `#49`:

| Check | Native sbt | `sbt-BSP` | `bleep-BSP` | `scpm idea` | `scpm bsp` |
|---|---|---|---|---|---|
| **Import / open latency** (cold & warm wall-clock to indexing complete) | ☐ | ☐ | ☐ | ☐ | ☐ |
| **Go-to-definition & type info** (Scala 3, Scala 2.13, Java, external `-sources.jar`) | ☐ | ☐ | ☐ | ☐ | ☐ |
| **Per-module `javacOptions`** (`-parameters`, `-Xlint:all` reflected in Java Compiler settings & JPS/BSP build) | ☐ | ☐ | ☐ | ☐ | ☐ |
| **Run main class (`app.Main`)** from gutter icon (classpath, working dir, output) | ☐ | ☐ | ☐ | ☐ | ☐ |
| **Run MUnit suite (`app.MainSuite`)** from gutter icon (per-test tree, failure navigation) | ☐ | ☐ | ☐ | ☐ | ☐ |
| **Debug breakpoint** in `app.Main` and `app.MainSuite` (stop, stack frames, locals, continue) | ☐ | ☐ | ☐ | ☐ | ☐ |
| **Edit build file & reload** (add dependency / change `scalacOptions`, measure reload cost & whether manual refresh is needed) | ☐ | ☐ | ☐ | ☐ | ☐ |
| **Cross-built `util` (3 + 2.13)** (no classpath/SDK collision; switching `ide.primary`) | ☐ | ☐ | ☐ | ☐ | ☐ |
| **Workspace exclusions** (`.scpm/` excluded from indexing and Find in Files) | ☐ | ☐ | ☐ | ☐ | ☐ |
