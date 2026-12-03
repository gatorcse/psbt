# Metals

`scpm` supports **Metals v2** natively via `.metals/mbt.json` and **Metals v1** via [BSP](/ide/bsp).

## Metals v2 (`scpm ide metals`)

Generate `.metals/mbt.json` from your workspace and `scpm-lock.yaml`:

```bash
scpm ide metals
```

What this writes:
- `dependencyModules` (`id`, `jar`, and cached/fetched `-sources.jar`)
- `namespaces` for every variant (`<variant>` and `<variant>:test`) with `sources`, `scalacOptions`, `javacOptions`, `scalaVersion`, `javaHome`, `dependsOn`, `classDirectories`, `projectPath`, `configurations`, `mainClasses` (configured `mainClass` plus discovered compiled main classes), and `testClasses` (from the test discovery cache; populated once test discovery runs, e.g. via BSP `buildTarget/scalaTestClasses` after `scpm compile --tests`)

### Metals v2 importer script & run/debug launcher

- Generate an executable `scpm.mbt.sh` script importer for Metals v2 (`ScriptMbtImporter`):
  ```bash
  scpm ide metals --write-importer
  ```
- Compile, run, test, or debug any MBT namespace (`core@jvm-3`, `core@jvm-3:test`, or `mbt://namespace/core@jvm-3`) via `scpm ide launch` (aligned with Metals v2's `MbtDebugLauncher` contract):
  ```bash
  scpm ide launch app@jvm-3 --mode run -- hello
  scpm ide launch app@jvm-3 --mode debug --debug-port 5005
  scpm ide launch app@jvm-3:test --suite app.MainSuite --debug-port 5006
  scpm ide launch app@jvm-3:test --mode test-debug --debug-port 5006 --print-command --json
  ```
- Direct CLI commands also accept `--jvm-opt` and `--debug [PORT]` (`scpm run app --debug=5005`, `scpm test app --debug=5005`).

### Sources JARs

Sources JARs are never stored in `scpm-lock.yaml`. Running `scpm ide metals` fetches missing `-sources.jar` files on demand through the resolver sidecar, caching modules that publish no sources in `.scpm/ide/no-sources`.

- `--no-sources`: use only sources JARs already in your Coursier cache
- `--refresh-sources`: re-check modules previously recorded as publishing no sources
- `--output <FILE>`: write to a custom path (for example `"$MBT_OUTPUT_FILE"` inside a Metals `*.mbt.sh` importer script)

### Automatic refresh & ownership

`scpm` records a SHA-256 hash of its generated `.metals/mbt.json` in `.scpm/ide/mbt.json.sha256`. On non-frozen `scpm install`, `scpm` refreshes `.metals/mbt.json` using cached sources JARs when **no** custom Metals importer script (`*.mbt.sh`, `*.mbt.scala`, `*.mbt.java`, `*.mbt.bat`) exists in the workspace root and either:
1. `scpm` still owns `.metals/mbt.json` (its SHA-256 matches `.scpm/ide/mbt.json.sha256`), **or**
2. `ide.metals: true` is set in workspace config (note that setting `ide.metals: true` overwrites manual edits to `.metals/mbt.json` whenever no importer script is present).

## Metals v1 (over BSP)

For Metals v1, set up BSP and enable SemanticDB emission:

```yaml
# scpm-workspace.yaml (or single-module scpm.yaml)
ide:
  semanticdb: true
```

```bash
scpm bsp --setup
```

With `ide.semanticdb: true`:
- Scala 3 compiles add `-Xsemanticdb`.
- Scala 2 (`2.12.4–2.12.21` and `2.13.0–2.13.18`) adds the locked `semanticdb-scalac` compiler plugin.
- Both `scpm compile` and `scpm bsp` apply the same setting so they share outputs cleanly.

::: info Status Note
`.metals/mbt.json` matches Metals `main-v2` (`v2.0.0-RC1`+), `scpm ide launch` and `scpm ide metals --write-importer` provide run/debug launcher and script importer integration, and `scpm bsp` passes automated protocol and DAP/JDWP debug tests. Manual interactive editor-session verification in a live Metals v1/v2 GUI remains open for user sign-off.
:::
