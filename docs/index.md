---
layout: home

hero:
  name: scpm
  text: Cargo-style builds for Scala
  tagline: Static YAML manifests, a universal Coursier lockfile, a shared Zinc compile daemon, and native CI & MCP output.
  actions:
    - theme: brand
      text: Get Started
      link: /getting-started
    - theme: alt
      text: What Works Today
      link: /status
    - theme: alt
      text: View on GitHub
      link: https://github.com/gatorcse/scpm

features:
  - icon: 📄
    title: Simple, static config
    details: Plain, schema-validated YAML—no meta-build to compile and run just to understand your project. Easy for humans, editors, and external tools to inspect directly.
  - icon: ⚡
    title: Snappy CLI
    details: A native Rust binary with no config project to boot. Commands start immediately, and unchanged compiles are skipped before a JVM ever starts.
  - icon: 📦
    title: Modern dependency management
    details: Dependencies live in plain sight for update bots like Renovate. A universal scpm-lock.yaml makes the full resolved dependency chain visible and SHA-256 verified, with first-class catalogs, BOMs, and overrides.
  - icon: 🪶
    title: Low overhead
    details: No per-repo build server—one shared, idle-reaping Zinc daemon serves every checkout, so you can spin up parallel git worktrees or coding agents without blowing up your laptop.
---

::: warning Early Work in Progress
`scpm` is pre-alpha and **not ready for production use**. There are no prebuilt releases yet—you currently build it from a git checkout—and several major features (Scala.js/Native, `scpm publish`, and remote compile cache) are not implemented yet. See [Current Status & Roadmap](/status) before relying on it.
:::

## A quick look

A single-module project starts with one `scpm.yaml` and grows into a multi-module workspace with `scpm convert workspace` without invalidating your lockfile.

```yaml
# scpm-workspace.yaml
modules:
  - modules/*

toolchain:
  scala: 3.9.0

catalog:
  org.typelevel::cats-effect: 3.5.7
  org.scalameta::munit: 1.2.1

presets:
  lib:
    scalacOptions: [-Werror, -Wunused:all]
```

```yaml
# modules/core/scpm.yaml
extends: [lib]

dependencies:
  org.typelevel::cats-effect: catalog

testDependencies:
  org.scalameta::munit: catalog
```

## What works today

| Area | Status | Where to look |
|---|---|---|
| Single & multi-module configs, catalogs, BOMs, presets, variants | Implemented | [Workspaces](/guide/workspaces), [Dependencies](/guide/dependencies) |
| Universal 5-system `scpm-lock.yaml`, Rust HTTP/2 restore & `scpm add`/`update`/`outdated`/`dedupe` | Implemented | [Lockfile & Installs](/guide/lockfile), [Dependencies](/guide/dependencies) |
| JVM compilation (Scala 3, 2.13, 2.12, Java), forked tests, `scpm run`, `scpm console` | Implemented | [Compiling & Testing](/guide/build-and-test) |
| Shared Unix compile daemon + JDK 25 Leyden AOT cache | Implemented | [Daemon & AOT](/guide/daemon) |
| `scpm ci`, `scpm doctor`, `--json`, GitHub annotations, JUnit XML | Implemented | [CI & Reporting](/guide/ci), [scpm doctor](/cli/doctor) |
| Metals v2 (`mbt.json`), IntelliJ (`.idea/`), BSP 2.1.0, MCP server | Implemented (early) | [IDEs & Agents](/ide/) |
| Source and resource generators | Available | [Generators](/configuration/module#generators-generatordef) |
| Scala.js/Native, `scpm publish`, remote compile cache | Planned | [Status & Roadmap](/status) |
