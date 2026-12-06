# Presets & Variants

`scpm` keeps `scpm.yaml` concise across large monorepos using **presets** (shared configuration fragments) and **variants** (cross-build targets and per-target overrides).

## Presets (`presets:` and `extends:`)

Define reusable fragments under `presets:` in `scpm-workspace.yaml` (or a single-module `scpm.yaml`), then opt modules into them via `extends:`:

```yaml
# scpm-workspace.yaml
presets:
  common:
    scalacOptions:
      - -deprecation
      - -encoding
      - UTF-8
    testDependencies:
      org.scalameta::munit: catalog

  strict-lib:
    extends: [common]
    scalacOptions:
      - -Werror
      - -Wunused:all
```

```yaml
# modules/core/scpm.yaml
extends: [strict-lib]
```

Rules for presets:
- Presets may `extends:` other presets; `scpm` resolves them depth-first, deduplicating shared ancestors, and rejects cycles at load time.
- Presets accept the same keys as `scpm.yaml`, except they cannot set `name:`.
- Every preset is validated on load even if no module uses it.

## Variant expansion (`scala:` and `platforms:`)

Each module expands into one or more **variants** based on its `platforms` and `scala` settings:

```yaml
# modules/core/scpm.yaml
scala:
  - 3.9.0
  - 2.13.18
```

This creates two variants with deterministic IDs:
- `core@jvm-3`
- `core@jvm-2.13`

Other variant forms:
- **Cross-platform modules** (`platforms: [jvm, js, native]`): expands `<mod>@jvm-<bin>`, `<mod>@js-<bin>`, `<mod>@native-<bin>`, using `toolchain.scalaJs` (default `1.23.0`) and `toolchain.scalaNative` (default `0.5.13`), with platform-specific source directories (`src/main/scala-jvm`, `scala-js`, `scala-native`) included automatically.
- **Java-only module** (`scala: none`): produces `core@jvm` (no Scala suffix, JVM only).
- **Defaults**: If `scala` is omitted, it falls back to `toolchain.scala`. If `platforms` is omitted, it defaults to `[jvm]`.

## Per-variant overlays (`variants:`)

Apply extra dependencies, compiler flags, or source settings to specific variants using `variants:`:

```yaml
scala: ['3.9.0', '2.13.18']

variants:
  '3':
    scalacOptions: [-Wunused:all]
  '2.13':
    scalacOptions: [-Xlint:unused]
    dependencies:
      org.scala-lang:scala-reflect: 2.13.18
```

### Variant selector grammar

A selector matches `<platform>`, `<scala>`, or `<platform>-<scala>`:
- `<platform>`: `jvm`, `js`, or `native`
- `<scala>`: binary version (`3`, `2.13`, `2.12`) or full version (`3.9.0`, `3.8.0-RC1`)

Rules:
- Always quote float-like keys such as `'2.13'` or `'2.12'` so YAML does not turn `'2.10'` into `2.1`. Unquoted integers like `3` are accepted.
- In a module's own `scpm.yaml`, an unmatched `variants:` key is an error (catching typos). In a `presets:` entry, unmatched variant keys are allowed because different modules using the preset may target different Scala versions.
- Variant overlays cannot set `name`, `extends`, `platforms`, `scala`, `variants`, or `ide`.

## Merge precedence & `!replace`

When a variant is resolved, layers merge in this order:

1. `toolchain.scala` (workspace default)
2. `extends:` presets (depth-first, in listed order)
3. Module `scpm.yaml` top-level keys
4. Matching `variants:` overlays (in order)

How values combine:
- **Maps** (`dependencies`, `env`, `boms`, ...): merged key-by-key (later wins per key).
- **Scalars** (`mainClass`, `release`, `organization`, ...): later overrides earlier.
- **Lists** (`scalacOptions`, `javacOptions`, `jvmOptions`, `sources`, ...): appended in order.
- **Exceptions**: `scala` and `platforms` always replace at the top level, and a dependency's `natives:` map replaces the inherited map wholesale.

To completely overwrite or clear a list or map instead of appending/merging, use the **`!replace`** YAML tag:

```yaml
variants:
  '2.13':
    scalacOptions: !replace [-deprecation, -Xlint]
    env: !replace ~   # resets inherited env map
```

Only `!replace` is permitted—other YAML tags (such as `!!str`) are rejected.
