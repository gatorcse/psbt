# `scpk deps`

List the dependencies requested by the selected variants. This is an offline read. It needs no JDK, build, repository access, cached artifacts or lockfile. It never runs project code or repairs a lock.

```bash
scpk deps
scpk deps --json
scpk deps -F core --locked --json
```

Use [`outdated`](/cli/outdated) to query repositories for newer versions and [`update`](/cli/update#targeted-updates) to change a pin.

## Reading the JSON

Check `schemaVersion` (currently `1`) and ignore unfamiliar fields. An incompatible change requires a new schema version. Results are deterministic for the same inputs and selection.

- `dependencies` groups effective external requests by version owner, including compiler plugins and BOM imports. Unused catalog keys and shadowed declarations have no consumers and are omitted.
- `file` is relative to the workspace root. `path` lists the YAML keys leading to the map containing `coord`. For a catalog reference these fields identify the catalog entry. `current` is its exact pin. Treat the `id` as opaque and local to this workspace. Formatting and version changes preserve it. Moving the pin or changing the coordinate can change it.
- Each entry in `consumers` identifies the requesting variant, scope, declaration location, source chain and concrete `mavenModule`. A single catalog pin for `org.typelevel::cats-core` can have consumers of both `org.typelevel:cats-core_2.13` and `org.typelevel:cats-core_3`.
- A BOM-managed member has null `id` and `current`. Update the imported BOM. The source chain records the local `bom` marker. The v1 lock cannot tell which BOM supplied a version before reconciliation.
- `workspaceDependencies` groups sibling references by consuming variant. They have no external version to update.

For example, list the editable declarations and all the Maven modules that must share their version.

```bash
scpk deps --json | jq '.dependencies[] | select(.id != null) |
  {id, coord, current, modules: ([.consumers[].mavenModule] | unique)}'
```

## Locked selections

`resolution.status` is `missing`, `stale` or `current`. Missing or stale locks yield declarations alone. Use `--locked` to fail in either case. Unreadable or invalid lockfiles produce an error. Freshness covers the entire workspace's variant inputs even with `-F`. Like a frozen install, it uses the native mappings recorded in the lock. It does not check compiler boot closures or verify downloaded files.

When current, `resolution.variants` gives the selected variants' ordered [classpaths](/guide/lockfile), including compiler plugins. Look up each artifact key in `resolution.artifacts` for its group, artifact, selected version, classifier (when present) and extension. This includes transitive artifacts. A selected version can differ from a declaration's `current`.

A classpath list can contain artifact keys, workspace module references or objects with `artifact` and `systems`. Plain entries apply to every system in `resolution.systems`. A classpath with different orders uses a `bySystem` map of lists. Order does not imply a dependency edge.

### Following dependency paths

A current [v2 lock](/guide/lockfile#offline-dependency-explanations) adds `resolution.graphs`. A missing field means that topology is unavailable. Each graph serves one or more `contexts`, each naming a selected `variant`, a `classpath` (`compile`, `runtime`, `test-compile`, `test-runtime` or `plugins`) and the applicable `systems`. Boot closures stay private.

`roots` and each node’s `children` are zero-based indices into that graph’s `nodes`. A node’s `artifact` points into `resolution.artifacts` when an unambiguous publication exists. A null value can represent a POM-only dependency. Native sibling files are still on the classpath. They do not imply a dependency edge.

Follow indices within one graph at a time. Guard against cycles and keep repeated occurrences of one artifact distinct because their exclusions can differ.

## Reference

<!-- BEGIN:CLI:deps -->
```text
List dependency declarations and any current locked selections offline

Usage: scpk deps [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --locked             Require a current scpk-lock.yaml without resolving or downloading
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPK_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:deps -->
