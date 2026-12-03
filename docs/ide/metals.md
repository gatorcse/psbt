# Metals

`scpm` supports **Metals v2** natively via `.metals/mbt.json` and **Metals v1** via [BSP](/ide/bsp).

## Metals v2 (`scpm ide metals`)

Generate `.metals/mbt.json` from your workspace and `scpm-lock.yaml`:

```bash
scpm ide metals
```

What this writes:
- `dependencyModules` (`id`, `jar`, and cached/fetched `-sources.jar`)
- `namespaces` for every variant (`<variant>` and `<variant>:test`) with `sources`, `scalacOptions`, `javacOptions`, `scalaVersion`, `javaHome`, `dependsOn`, `classDirectories`, `mainClasses` (configured + compiled `@main`/entrypoint scan), and `testClasses` (populated from cached `.scpm/out/<variant>/test-classes.json` discovery when compiled)

### Sources JARs & Importer

Sources JARs are never stored in `scpm-lock.yaml`. Running `scpm ide metals` fetches missing `-sources.jar` files on demand through the resolver sidecar, caching modules that publish no sources in `.scpm/ide/no-sources`.

- `--no-sources`: use only sources JARs already in your Coursier cache
- `--refresh-sources`: re-check modules previously recorded as publishing no sources
- `--output <FILE>`: write to a custom path (for example `"$MBT_OUTPUT_FILE"` inside a Metals `*.mbt.sh` importer script)
- `--write-importer`: opt-in helper that writes an executable `scpm.mbt.sh` Metals importer script invoking `scpm ide metals --output "$MBT_OUTPUT_FILE"` (guarded against overwriting non-scpm scripts unless `--force` is passed)

### Metals v2 Run / Test Launcher (`scpm ide launch`)

Launch or debug any Metals v2 namespace directly:

```bash
scpm ide launch app@jvm-3 --main com.example.Main -- arg1
scpm ide launch app@jvm-3:test --suite "*MainSuite" --test "greets" --debug=5005
scpm ide launch app@jvm-3 --print-command --json
```

Use `--debug[=PORT]` (default port `5005`; also supported on `scpm run` and `scpm test`) to pass JDWP agent options and `--jvm-opt` to forward extra JVM flags.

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
`.metals/mbt.json` matches Metals `main-v2` (`v2.0.0-RC1`+), `scpm ide launch` provides the Metals v2 run/debug launcher, and `scpm bsp` passes `bsp4j 2.1.1` strict protocol tests plus automated DAP debugging tests. Live interactive Metals v1/v2 editor GUI testing remains manual (`#49`), and Metals `--watch` is tracked in `#93`.
:::
