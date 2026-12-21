# Workspaces & Modules

`scpk` supports two project layouts: a **single-module project** (`scpk.yaml` at the root) and a **multi-module workspace** (`scpk-workspace.yaml` at the root plus one `scpk.yaml` per module).

## Single-module projects

If `scpk` walks up from the working directory (or `-C <DIR>`) and finds no `scpk-workspace.yaml`, the nearest `scpk.yaml` defines a single-module project.

A single-module `scpk.yaml` accepts both module keys (`dependencies`, `scala`, `mainClass`, `scalacOptions`) and workspace-level settings (`catalog`, `bundles`, `repositories`, `toolchain`, `lock`, `presets`, `ide`), **except** `modules:`.

```yaml
# scpk.yaml
toolchain:
  scala: 3.9.0

catalog:
  org.scalameta::munit: 1.2.1

mainClass: hello.Main

testDependencies:
  org.scalameta::munit: catalog
```

When the project outgrows one module, convert it in place:

```bash
scpk convert workspace
```

This moves `scpk.yaml` and source directories (`src/`, or any custom `sources`/`resources`/`testSources`/`testResources` directories) into `modules/<name>/` and splits workspace settings into `scpk-workspace.yaml`. Your module name, variant IDs, and `scpk-lock.yaml` stay valid.

## Multi-module workspaces

A workspace root is marked by `scpk-workspace.yaml`. Its `modules:` list holds directory globs containing `scpk.yaml`:

```yaml
# scpk-workspace.yaml
modules:
  - modules/*
  - apps/*
  - "!modules/experimental"

organization: com.example

toolchain:
  scala: 3.9.0
```

Discovery rules:
- Directories matching `modules:` are scanned for `scpk.yaml` (`!` prefixes exclude matches).
- `.git`, `target`, `node_modules`, `.scpk`, and hidden directories are always skipped.
- If a `scpk.yaml` sits at the workspace root itself, it is included automatically as a root module too.

To add a new library module inside an existing workspace:

```bash
scpk init modules/core --scala 3.9.0
```

Inside a workspace, `scpk init <DIR>` verifies that `<DIR>` matches the `modules:` globs in `scpk-workspace.yaml` so you never create an orphaned module.

## Source & resource layout

By default, each module uses standard sbt/Maven directories relative to the module directory:

| Setting | Default directories |
|---|---|
| `sources` | `src/main/scala`, `src/main/java`, plus existing `src/main/scala-<suffix>` |
| `resources` | `src/main/resources` |
| `testSources` | `src/test/scala`, `src/test/java`, plus existing `src/test/scala-<suffix>` |
| `testResources` | `src/test/resources` |

For version- and platform-specific directories, `scpk` checks `scala-<major>`, `scala-<binary>` (when different, e.g. `scala-2.13`), and `scala-<platform>` (e.g. `scala-jvm`) in order, including any that exist on disk.

Custom relative paths may point anywhere **inside** the workspace root (including shared directories such as `../shared/src`), but may not escape the workspace root or be absolute paths.

## Inter-module dependencies (`workspace:*` and `workspace:test`)

Modules depend on sibling modules in the same workspace using the `workspace:*` protocol:

```yaml
# modules/app/scpk.yaml
dependencies:
  core: workspace:*
```

By default, `workspace:*` exposes only the target module's main classes, resources, and `compile`/`runtime` dependencies—even when declared under `testDependencies`.

If you need another module's `test` classes, `testResources`, and `testDependencies`/`providedDependencies` (sbt's `test->test`), you can opt in explicitly inside `testDependencies`:

```yaml
# modules/app/scpk.yaml
dependencies:
  core: workspace:*

testDependencies:
  core: workspace:test
```

::: tip Prefer Dedicated Testkit Modules
`workspace:test` couples test compilation and test dependencies across modules (`scpk doctor` and builds will remind you when it is active). For better incremental caching and cleaner IDE support, extract shared test helpers into a regular `*-testkit` module and depend on it with `workspace:*`—or let `scpk convert testkit <module>` migrate it automatically.
:::

::: info Protocol Scope
Only `workspace:*` (and `workspace:test` in `testDependencies`) are supported (`workspace:^` and `workspace:~` are rejected). Unlike plain `workspace:*` test edges, `workspace:test` edges cannot form cycles.
:::
