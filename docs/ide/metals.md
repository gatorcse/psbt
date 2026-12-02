# Metals

`scpm` supports **Metals v2** natively via `.metals/mbt.json` and **Metals v1** via [BSP](/ide/bsp).

## Metals v2 (`scpm ide metals`)

Generate `.metals/mbt.json` from your workspace and `scpm-lock.yaml`:

```bash
scpm ide metals
```

What this writes:
- `dependencyModules` (`id`, `jar`, and cached/fetched `-sources.jar`)
- `namespaces` for every variant (`<variant>` and `<variant>:test`) with `sources`, `scalacOptions`, `javacOptions`, `scalaVersion`, `javaHome`, `dependsOn`, `classDirectories`, and `mainClasses`

### Sources JARs

Sources JARs are never stored in `scpm-lock.yaml`. Running `scpm ide metals` fetches missing `-sources.jar` files on demand through the resolver sidecar (or `cs` under `SCPM_RESOLVER=cs`), caching modules that publish no sources in `.scpm/ide/no-sources`.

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
`.metals/mbt.json` matches Metals `main-v2` (`v2.0.0-RC1`+), and `scpm bsp` passes `bsp4j 2.1.1` strict protocol tests. Full end-to-end validation in live Metals v1/v2 editor sessions (plus a Metals v2 build-tool launcher for run/debug) is still listed as pending in `internal-docs/roadmap.md`.
:::
