# Dependencies, Catalogs & BOMs

`scpm` resolves Maven and Scala dependencies through Coursier (`2.1.27`) inside its resolver sidecar, using familiar coordinate syntax and centralized version management.

## Coordinate syntax

Dependency keys follow Coursier / Mill conventions:

| Syntax | Meaning | Example |
|---|---|---|
| `org:name` | Java / uncross-built artifact | `com.google.guava:guava` |
| `org::name` | Scala binary-versioned (`_3`, `_2.13`, `_2.12`) | `org.typelevel::cats-core` |
| `org:::name` | Full Scala-versioned (`_3.9.0`, `_2.13.18`) | `org.scalameta:::semanticdb-scalac` |
| `<module>` with `workspace:*` | Sibling workspace module | `core: workspace:*` |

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

::: warning Duplicate Coordinates Across Scopes
Declaring the same dependency coordinate in two scopes (for example `dependencies` and `testDependencies`) with **different versions** is a load-time configuration error.
:::

## Dependency scopes

| Key | Compile | Runtime | Test compile | Test runtime | Propagated downstream |
|---|---|---|---|---|---|
| `dependencies` | Yes | Yes | Yes | Yes | Compile + Runtime |
| `providedDependencies` | Yes | No | Yes | Yes | Not propagated |
| `runtimeDependencies` | No | Yes | No | Yes | Runtime only |
| `testDependencies` | No | No | Yes | Yes | Not propagated |
| `compilerPlugins` | `-Xplugin` | No | `-Xplugin` | No | Not propagated |

`compilerPlugins` are rejected on Java-only (`scala: none`) modules.

## Version specifiers

Prefer exact versions (pinned once in `scpm-lock.yaml`, or shared via `catalog:`):

- **Exact**: `'3.9.0'`, `'1.2.1'`, `'4.1.115.Final'`
- **Catalog references**: `catalog:`, `catalog:<name>`
- **Workspace links**: `workspace:*`

*(Version range syntax such as `^`, `~`, `[1.0,2.0)`, and `1.2.+` is also accepted by the current parser and resolved at lock time, though range semantics may change before `v0.1.0`.)*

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

### `overrides:`

Force exact versions workspace-wide in `scpm-workspace.yaml`:

```yaml
overrides:
  com.google.guava:guava: 33.3.1-jre
```

Overrides must specify **exact** versions (ranges are rejected).
