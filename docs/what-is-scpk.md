# What is scpk?

`scpk` is a **Cargo-like build and workspace tool for Scala**. Instead of compiling and executing a Scala meta-build just to understand your project, `scpk` reads declarative YAML manifests (`scpk-workspace.yaml` and `scpk.yaml`), locks dependencies into `scpk-lock.yaml` in pure Rust using [`rustier`](https://github.com/gatorcse/rustier), and orchestrates Zinc and test runners from a native Rust CLI.

::: warning Pre-Alpha Status
`scpk` is under heavy active development. Core JVM dependency locking, incremental compilation, `generators:`, forked testing, `scpk console`, `scpk add`/`update`, CI reporting, `scpk doctor`, IDE generation, BSP, and MCP work today; Scala.js/Native, portable remote compile caching, and `scpk publish` are still on the roadmap. Read [Current Status & Roadmap](/status) for the full breakdown.
:::

## What makes `scpk` different in Scala

- **Simple, static YAML—no meta-build to compile**: `scpk-workspace.yaml` and `scpk.yaml` are plain, schema-validated files (with strict unknown-key rejection and explicit quoting checks for versions like `'2.10'`). Humans, editors, dependency bots, and external tools can read and edit your build without booting a JVM.
- **Snappy native CLI & zero-JVM no-ops**: Commands like `scpk ls`, `scpk graph`, `scpk config`, and `scpk why` run directly in Rust. Before compiling, `scpk` fingerprints sources, options, and classpath inputs in Rust and skips unchanged variants without starting or waking a JVM.
- **Modern, visible dependency management**: `scpk-lock.yaml` pins every direct and transitive artifact—plus SHA-256 digests and compiler boot JARs—for Linux, macOS, and Windows in one pass, alongside first-class `catalog:`/`catalogs:`, `boms:`, `overrides:`, and `workspace:*` module links. Both locking (`rustier`) and cache restore run in pure Rust with no JVM required.
- **Low overhead across checkouts and worktrees**: Instead of leaving a heavy per-repo build server running, `scpk` shares one idle-reaping Zinc daemon (`scpk daemon`) per toolchain across every checkout and git worktree—keeping memory light even when spinning up parallel worktrees or coding agents.
- **Start single-module, promote without friction**: Begin with one `scpk.yaml` (which accepts workspace keys like `catalog:` and `repositories:`). When the project grows, `scpk convert workspace` promotes it to `scpk-workspace.yaml` + `modules/<name>` while keeping your existing `scpk-lock.yaml` valid.
- **First-class CI, IDE, and agent tooling**: `scpk ci` runs frozen foreground builds with GitHub Actions annotations, step summaries, and JUnit XML; `scpk ide metals-v2`, `scpk ide idea`, and `scpk ide bsp` / `scpk bsp` integrate with editors; and `scpk mcp` + `--json` + `.scpk/runs/latest.ndjson` expose compact, structured build state to agents.

## How scpk is structured

Instead of running an embedded build tool inside one monolithic JVM process, `scpk` separates fast orchestration from thin, single-purpose JVM workers:

- **Rust CLI (`scpk`)**: Parses and validates YAML against JSON Schemas, merges presets and variant overlays, filters the workspace graph (`-F`), hashes inputs for no-op detection, resolves dependency graphs across all target OS/architecture systems via `rustier`, restores locked JARs over HTTP/2 into the Coursier cache, powers `scpk why` and source JAR lookups, and renders terminal, GitHub Actions, JSON, BSP, and MCP outputs.
- **Compile worker (`scpkd`)**: A stateless Zinc `2.1.0` incremental compiler over JSON-lines stdio. Outside CI, a single Unix daemon keeps one worker JVM warm per `(scpk build, JDK, worker classpath, JVM options)` across workspaces and worktrees, using JDK 25+ Project Leyden AOT caches when available.
- **Test runner**: A plain-Java runner (`sbt.testing.Framework`) launched in a forked JVM per variant so tests execute on a clean, flat classpath with no Scala standard library version conflicts.
