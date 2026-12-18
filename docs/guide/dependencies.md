# Dependencies, Catalogs & BOMs

`scpm` resolves Maven and Scala dependencies in pure Rust using [`rustier`](https://github.com/gatorcse/rustier) (Coursier-compatible semantics), with familiar coordinate syntax and centralized version management.

## Coordinate syntax

Dependency keys follow Coursier / Mill conventions:

| Syntax | Meaning | Example |
|---|---|---|
| `org:name` | Java / uncross-built artifact | `com.google.guava:guava` |
| `org::name` | Scala binary-versioned (`_3`, `_2.13`, `_2.12`) | `org.typelevel::cats-core` |
| `org:::name` | Full Scala-versioned (`_3.9.0`, `_2.13.18`) | `org.scalameta:::semanticdb-scalac` |
| `<module>` with `workspace:*` | Sibling workspace module (main outputs) | `core: workspace:*` |
| `<module>` with `workspace:test` | Sibling module test outputs (`testDependencies` only) | `core: workspace:test` |

A dependency value is either a version specifier string or a detailed object:

```yaml
dependencies:
  org.typelevel::cats-core: 2.13.0
  io.netty:netty-transport-native-epoll:
    version: 4.1.115.Final
    natives:
      linux-x86_64: linux-x86_64
  com.example::legacy-lib:
    version: 1.4.0
    exclude:
      - "commons-logging:*"
    classifier: shaded
    transitive: true
```

## Dependency scopes

| Key | Compile | Runtime | Test compile | Test runtime | Propagated downstream |
|---|---|---|---|---|---|
| `dependencies` | Yes | Yes | Yes | Yes | Compile + Runtime |
| `providedDependencies` | Yes | No | Yes | Yes | Not propagated |
| `runtimeDependencies` | No | Yes | No | Yes | Runtime only |
| `testDependencies` | No | No | Yes | Yes | Not propagated |
| `compilerPlugins` | `-Xplugin` | No | `-Xplugin` | No | Not propagated |

You can request different versions of the same library in different scopes. scpm resolves each classpath independently. For example, if `dependencies` requests `1.0.0` and `testDependencies` requests `1.1.0`, only the test classpaths see both requests. Normal version reconciliation and `policy.versionConflicts` apply wherever requests overlap. A test declaration does not force a downgrade.

`compilerPlugins` are rejected on Java-only (`scala: none`) modules.

## Version specifiers

`scpm` requires **exact** versions (ranges such as `^`, `~`, `>=`, `[1.0,2.0)`, `1.2.+`, `1.2.x`, and `*` are rejected at load time). Share versions across modules via `catalog:` or `boms:`:

- **Exact**: `'3.9.0'`, `'1.2.1'`, `'4.1.115.Final'`
- **Catalog references**: `catalog`, `'catalog:'`, `catalog:<name>`
- **BOM-managed dependencies** use `bom` to request a version from an explicitly imported BOM.
- **Workspace links**: `workspace:*` (or `workspace:test` inside `testDependencies` to expose upstream test classes and dependencies; prefer `scpm convert testkit`)

::: tip Quote Dot-Separated Versions in YAML
YAML parsers read unquoted `2.10` as the floating-point number `2.1`. Always quote versions like `'2.10'` or `'2.10.0'`—`scpm` rejects unquoted YAML floats with a helpful error rather than silently corrupting them.
:::

## Catalogs (`catalog:` and `catalogs:`)

Define shared dependency versions once in `scpm-workspace.yaml` (or a single-module `scpm.yaml`) and reference them with `catalog` (or `catalog:<name>`):

```yaml
# scpm-workspace.yaml
toolchain:
  scala: catalog

catalog:
  scala: 3.9.0
  org.typelevel::cats-effect: 3.5.7
  org.scalameta::munit: 1.2.1
  io.grpc:grpc-bom: 1.69.0

catalogs:
  logging:
    ch.qos.logback:logback-classic: 1.5.12
```

```yaml
# modules/api/scpm.yaml
dependencies:
  org.typelevel::cats-effect: catalog
  ch.qos.logback:logback-classic: catalog:logging

testDependencies:
  org.scalameta::munit: catalog
```

- `catalog`, `'catalog:'` (quoted—an unquoted value ending in `:` is invalid YAML), and `catalog:default` all refer to the top-level `catalog:` map.
- `catalogs.default` is reserved and rejected as a config error.
- Catalog entries must be concrete versions (not another `catalog` or `workspace:*` pointer).
- `toolchain.scala` and module `scala` can also reference `catalog` (looked up under the key `scala`).

## BOMs and overrides

### `boms:`

Import Maven Bills of Materials workspace-wide or per module as a map of `org:name: <version>`:

```yaml
boms:
  com.fasterxml.jackson:jackson-bom: 2.18.2
  io.grpc:grpc-bom: catalog
```

Module-level BOMs override workspace BOMs for the same coordinate, and the nearest BOM wins across upstream workspace dependencies. Scala-suffixed BOMs are skipped on Java-only (`scala: none`) modules.

Use `bom` on an external dependency to request the managed version for each classpath. With the BOM already imported, run `scpm add com.fasterxml.jackson.core:jackson-databind@bom` to add the dependency shown below.

```yaml
boms:
  com.fasterxml.jackson:jackson-bom: 2.18.2

dependencies:
  com.fasterxml.jackson.core:jackson-databind: bom
```

The module or workspace must explicitly import a BOM. Resolution fails if no applicable BOM manages the requested artifact, even if another declaration supplies an exact version. The same form works in provided, runtime and test dependencies. Compiler plugins and BOM imports require exact versions or catalog references.

`scpm config` shows the declared `bom` source. The lock records the selected artifact versions. To upgrade a managed version, update the BOM import or its catalog entry. Dependency maintenance commands leave the member's `bom` reference intact.

### `overrides:`

Force exact versions workspace-wide in `scpm-workspace.yaml`:

```yaml
overrides:
  com.google.guava:guava: 33.3.1-jre
```

Overrides must specify **exact** versions.

## Dependency maintenance & `versionScheme` checks

`scpm` provides comment-preserving, rollback-safe dependency maintenance commands:

- [`scpm add`](/cli/add): add exact dependencies (or resolve latest stable versions), `bom` requests, `catalog` references, or `workspace:*` module links and re-lock.
- [`scpm remove`](/cli/remove): remove dependencies from module manifests (optionally pruning unused catalog entries with `--prune-catalog`) and re-lock.
- [`scpm outdated`](/cli/outdated): check repositories (`refresh: true`) for newer compatible (`versionScheme`) and latest versions.
- [`scpm eject`](/cli/eject) replaces a direct catalog reference with a local pin. Other consumers keep tracking the catalog.
- [`scpm update`](/cli/update): bump exact versions within `versionScheme` bounds (or `--latest` for breaking bumps) across manifests, presets, and catalogs.
- [`scpm dedupe`](/cli/dedupe): align divergent versions across modules and scopes, including evicted direct dependencies. Run `scpm dedupe --dry-run` first if you intentionally use different versions in different scopes.

During resolution and updates, `policy.versionConflicts` (`error` by default, `warn`, or `off`) checks evicted artifacts against their POM `info.versionScheme` (`early-semver`, `semver-spec`, `pvp`, `strict`, `always`).

### Editing one variant

`add` and `remove` normally edit a module's top-level dependency block, so `-F` must select the whole module. Use `--variant` to edit a specific `variants` block. In every selected module the selector must match at least one variant, and the filter must include **all** of its matches. The same rules apply to MCP `targets` and `variant`.

If `core` builds for both Scala 3 and 2.13 on the JVM, scpm rejects `-F core@3 --variant jvm` because the JVM block also covers Scala 2.13. Use `--variant 3` to edit only the Scala 3 block.

```bash
scpm add org.typelevel::cats-core -F core@3 --variant 3 --dry-run
```

An unpinned add looks up versions only for the matching variants, even without `-F`. To change an existing version with `add --catalog`, select every variant that uses it. This also applies when you run the command from a module directory. In JSON, module changes list the affected IDs in `variants` and include `variant` for an explicit selector.

### Which version will change?

`update` and `dedupe` edit the declaration that supplies the effective version. For example, if a preset's variant overrides a module dependency, a workspace update changes the preset. A `catalog` reference stays in place when its version changes.

With `-F` (or MCP `targets`), an edit can change only a module's own versions and must leave excluded variants untouched. This also protects a version shared by several variants of one module. Catalogs, presets and workspace BOMs remain workspace-owned even if you select every consumer. A bulk operation skips protected edits with a warning. Naming a dependency that requires a protected edit fails before any files change.

Run `scpm update --dry-run` or `scpm dedupe --dry-run` without a filter to see which variants a shared edit would affect. In JSON, each change includes the owning `file`, the YAML mapping `path` above the coordinate, and the affected `variants`. `scpm outdated --json` reports the version's file and path alongside the selected consumers for each scope.

### Concurrent edits

`eject`, `add`, `remove`, `update` and `dedupe` plan changes before taking the workspace's `.scpm/install.lock`. Version lookups can run concurrently. Before writing, scpm checks that the workspace settings, module list and manifest contents still match the plan. If another writer changed them, review the changes and retry the command.

These commands share the lock with non-frozen installs, including installs started by a build. An ordinary install releases it before downloading missing artifacts. A dependency edit holds it through installation and any rollback, so another writer may have to wait for downloads. `--no-install` still locks while applying and validating changes. Dry runs, `dedupe --check` and frozen installs skip this lock.

### Rollback

If a dependency edit fails or is cancelled, scpm checks each manifest and lockfile against the bytes it wrote before undoing that change. If it detects a later save or deletion, it leaves that file alone and continues restoring the others. A saved manifest may still contain part of the attempted edit, even if the command failed.

If scpm reports an incomplete rollback, review the listed files, reconcile any dependency and catalog changes, then run `scpm install`. For cancelled MCP requests, check the server's stderr. The checks are best effort, so avoid editing the same files during a dependency command.

## Renovate automation

The repository ships a shareable Renovate JSONata preset (`renovate/default.json`) covering `scpm.yaml` and `scpm-workspace.yaml` catalogs (cross-build `::` / `:::` dependencies declared inside child module manifests need a local `scala:` version or `variants.<scala>` block for single-file matching; workspace catalogs and presets use `scpm-workspace.yaml`), plus a composite lockfile fix-up GitHub Action (`.github/actions/lock-fixup/action.yml`) for free hosted Renovate PRs:

```json
{
  "$schema": "https://docs.renovatebot.com/renovate-schema.json",
  "extends": ["github>gatorcse/scpm//renovate/default.json"]
}
```

```yaml
on:
  pull_request:
jobs:
  lock-fixup:
    if: startsWith(github.head_ref, 'renovate/')
    runs-on: ubuntu-24.04
    permissions:
      contents: write
    steps:
      - uses: actions/checkout@v4
        with:
          ref: ${{ github.head_ref }}
      - uses: jdx/mise-action@v5
        with:
          install_args: java scpm
      - uses: gatorcse/scpm/.github/actions/lock-fixup@main
```
