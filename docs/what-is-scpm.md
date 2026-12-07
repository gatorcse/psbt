# What is scpm?

`scpm` is a **Cargo-like build and workspace tool for Scala**. Instead of compiling and executing a Scala meta-build just to understand your project, `scpm` reads declarative YAML manifests (`scpm-workspace.yaml` and `scpm.yaml`), locks dependencies into `scpm-lock.yaml`, and orchestrates Coursier, Zinc, and test runners from a native Rust CLI.

::: warning Pre-Alpha Status
`scpm` is under heavy active development. Core JVM, Scala.js, and Scala Native dependency locking, incremental compilation and linking, `generators:`, forked testing, `scpm console`, `scpm add`/`update`, CI reporting, `scpm doctor`, IDE generation, BSP, and MCP work today; portable remote compile caching and `scpm publish` are still on the roadmap. Read [Current Status & Roadmap](/status) for the full breakdown.
:::

## What makes `scpm` different in Scala

- **Simple, static YAML—no meta-build to compile**: `scpm-workspace.yaml` and `scpm.yaml` are plain, schema-validated files (with strict unknown-key rejection and explicit quoting checks for versions like `'2.10'`). Humans, editors, dependency bots, and external tools can read and edit your build without booting a JVM.
- **Snappy native CLI & zero-JVM no-ops**: Commands like `scpm ls`, `scpm graph`, `scpm config`, and `scpm why` run directly in Rust. Before compiling, `scpm` fingerprints sources, options, and classpath inputs in Rust and skips unchanged variants without starting or waking a JVM.
- **Modern, visible dependency management**: `scpm-lock.yaml` pins every direct and transitive artifact—plus SHA-256 digests and compiler boot JARs—for Linux, macOS, and Windows in one pass, alongside first-class `catalog:`/`catalogs:`, `boms:`, `overrides:`, and `workspace:*` module links. When the lock is current, `scpm install --frozen` and `scpm ci` restore JARs in pure Rust with no resolver JVM.
- **Low overhead across checkouts and worktrees**: Instead of leaving a heavy per-repo build server running, `scpm` shares one idle-reaping Zinc daemon (`scpm daemon`) per toolchain across every checkout and git worktree—keeping memory light even when spinning up parallel worktrees or coding agents.
- **Start single-module, promote without friction**: Begin with one `scpm.yaml` (which accepts workspace keys like `catalog:` and `repositories:`). When the project grows, `scpm convert workspace` promotes it to `scpm-workspace.yaml` + `modules/<name>` while keeping your existing `scpm-lock.yaml` valid.
- **First-class CI, IDE, and agent tooling**: `scpm ci` runs frozen foreground builds with GitHub Actions annotations, step summaries, and JUnit XML; `scpm ide metals`, `scpm idea`, and `scpm bsp` integrate with editors; and `scpm mcp` + `--json` + `.scpm/runs/latest.ndjson` expose compact, structured build state to agents.

## How scpm is structured

Instead of running an embedded build tool inside one monolithic JVM process, `scpm` separates fast orchestration from thin, single-purpose JVM workers:

- **Rust CLI (`scpm`)**: Parses and validates YAML against JSON Schemas, merges presets and variant overlays, filters the workspace graph (`-F`), hashes inputs for no-op detection, restores locked JARs over HTTP/2 into the Coursier cache, and renders terminal, GitHub Actions, JSON, BSP, and MCP outputs.
- **Resolver sidecar**: A JVM helper wrapping Coursier (`2.1.27`) over JSON-lines stdio (one-shot for CLI commands, kept alive with a 10-minute idle timeout in `scpm bsp` and `scpm mcp`). It locks all target OS/architecture systems at once, enforces repository `exclusiveGroups:` and `alsoServes:` routing, applies built-in and custom native classifier mappings, and powers `scpm why` and source JAR lookups.
- **Compile worker (`scpmd`)**: A stateless Zinc `2.1.0` incremental compiler over JSON-lines stdio. Outside CI, a single Unix daemon keeps one worker JVM warm per `(scpm build, JDK, worker classpath, JVM options)` across workspaces and worktrees, using JDK 25+ Project Leyden AOT caches when available.
- **Test runner**: A plain-Java runner (`sbt.testing.Framework`) launched in a forked JVM per variant so tests execute on a clean, flat classpath with no Scala standard library version conflicts.
