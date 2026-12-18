# `scpm.yaml`

`scpm.yaml` configures a single module inside a workspace—or, when no ancestor directory contains `scpm-workspace.yaml`, a standalone single-module project.

The same module shape is also used inside [`presets`](/configuration/workspace#top-level-keys) and `variants` overlays (with `name`, `extends`, `platforms`, `scala`, `variants`, and `ide` disallowed inside `variants`).

```yaml
name: core
scala: ['3.9.0', '2.13.18']

dependencies:
  org.typelevel::cats-core: 2.13.0

testDependencies:
  org.scalameta::munit: catalog

variants:
  '2.13':
    scalacOptions: [-Xlint:unused]
```

Select [named dependency bundles](/guide/dependencies#dependency-bundles) in any of the four dependency scopes, including in a variant overlay.

## Module keys

<!-- BEGIN:SCHEMA:module-top -->
| Key | Type | Default | Description |
|---|---|---|---|
| `$schema` | string | — | — |
| `boms` | map&lt;string, string \| integer&gt; | — | BOMs: `org:name: <version>` (exact, `catalog`, or `catalog:<name>`). |
| `compilerPlugins` | map&lt;string, Ver \| DepDetails&gt; | — | Compiler plugins (`org:::name` for full-cross Scala 2 plugins); added as `-Xplugin`. |
| `dependencies` | map&lt;string, Ver \| DepDetails&gt; + `bundles` (string[]) | — | Main dependencies (`org::name: <version>`, `<module>: workspace:*` or `bundles: [name]`). |
| `env` | map&lt;string, string&gt; | — | Environment variables for forked `run` and `test` JVMs. |
| `extends` | string[] | — | Presets to merge in, in order. |
| `generatedSources` | string[] | — | <Badge type="danger" text="Superseded (#51)" /> Directories under `${outDir}` (`.scpm/out/<variant>/`) written by tasks and compiled with the main sources. |
| `ide` | ModuleIde | — | IDE settings (not allowed in `variants` overrides). |
| `javacOptions` | string[] | — | — |
| `jvmOptions` | string[] | — | JVM options for forked `run` and `test` JVMs. |
| `mainClass` | string | — | — |
| `name` | string | — | Module name; defaults to the directory name. |
| `organization` | string | — | — |
| `platforms` | (`jvm` \| `js` \| `native`)[] | — | Defaults to `[jvm]`. |
| `providedDependencies` | map&lt;string, Ver \| DepDetails&gt; + `bundles` (string[]) | — | Compile-only dependencies (Maven `provided`), including `bundles: [name]`. |
| `publish` | boolean | — | <Badge type="warning" text="Planned (Phase 4)" /> — |
| `release` | string \| integer | — | Java release target, e.g. `17`. Defaults to the project JDK's major version. |
| `resources` | string[] | — | — |
| `runtimeDependencies` | map&lt;string, Ver \| DepDetails&gt; + `bundles` (string[]) | — | Runtime-only dependencies, including `bundles: [name]`. |
| `scala` | Ver \| Ver[] | — | Scala version(s). A list cross-builds. `none` marks a Java-only module. Defaults to `toolchain.scala`. |
| `scalacOptions` | string[] | — | — |
| `sources` | string[] | — | Source directories relative to the module. Default `src/main/scala`, `src/main/java` plus version- and platform-specific `src/main/scala-<x>` directories that exist. |
| `tasks` | map&lt;string, TaskDef&gt; | — | <Badge type="danger" text="Superseded (#51)" /> — |
| `testDependencies` | map&lt;string, Ver \| DepDetails&gt; + `bundles` (string[]) | — | Test dependencies (`bundles: [name]`, `org::name: <version>`, `<module>: workspace:*`, or `<module>: workspace:test` to depend on another module's `test` sources and dependencies; extracting shared helpers with `scpm convert testkit` is recommended). |
| `testParallelism` | integer | — | Maximum number of test suites to run concurrently inside the forked test JVM (default `1`, sequential). |
| `testResources` | string[] | — | — |
| `testSources` | string[] | — | — |
| `testWorkingDir` | `module` \| `workspace` | — | Working directory for forked test JVMs: `module` (default) or `workspace` (workspace root). |
| `use` | map&lt;string, (`scalacOptions` \| `javacOptions` \| `release` \| `jvmOptions` \| `sources` \| `resources` \| `testSources` \| `testResources` \| `testParallelism` \| `testWorkingDir` \| `versionScheme`)[]&gt; | — | Named settings and the exact keys to copy from each. |
| `variants` | map&lt;string, #&gt; | — | Overrides for variants matching a selector such as `2.13`, `js` or `js-2.13`. |
| `version` | string \| integer | — | — |
| `versionScheme` | `early-semver` \| `semver-spec` \| `pvp` \| `strict` \| `always` | — | <Badge type="warning" text="Planned (Phase 3 / 4)" /> — |
<!-- END:SCHEMA:module-top -->

## `use`

Choose individual keys from [workspace settings](/configuration/workspace#settings). With the groups defined in the workspace example, this module shares a Java release and selects Scala compiler options independently for each Scala version.

```yaml
# scpm.yaml
scala: [2.13.16, 3.9.0]
use:
  common: [release, javacOptions]
variants:
  '2.13':
    use:
      scala2: [scalacOptions]
  '3':
    use:
      scala3: [scalacOptions]
```

Each selection takes the entire value, including a complete list. Changes to selected values propagate to consumers. Adding another key to `common` requires an explicit selection before it affects this module. Use a group name and a nonempty list of keys. Paths, wildcards, missing keys and unknown names are errors.

For each effective variant, only one provider can supply a selected key. For example, to experiment with local `javacOptions`, remove `javacOptions` from the selection above and declare it locally. The module still tracks `release`. The same rule applies to overlapping variants and to keys supplied by `extends`. Existing presets keep their merge behavior and cannot contain `use`.

In a single-module project, define `settings` and `use` in the same `scpm.yaml`. Run [`scpm config`](/cli/config) to see the source of each selected value.

## Detailed dependency object (`DepDetails`)

When a dependency entry is an object instead of a version string, it accepts these fields:

<!-- BEGIN:SCHEMA:module-dep-details -->
| Key | Type | Default | Description |
|---|---|---|---|
| `classifier` | string | — | — |
| `exclude` | string[] | — | `org:name` patterns; `*` allowed in either part. |
| `natives` | object | — | System → classifier of this module's native jar (e.g. `linux-x86_64: linux-x86_64`), replacing scpm's built-in mapping for it (and, in a preset or variant overlay, the whole inherited map); systems not listed get no native jar, and `{}` turns the mapping off. |
| `transitive` | boolean | — | Default `true`. |
| `type` | string | — | Artifact type, default `jar`. |
| `version` | string \| integer | required | — |
<!-- END:SCHEMA:module-dep-details -->

## Module `ide`

<!-- BEGIN:SCHEMA:module-ide -->
| Key | Type | Default | Description |
|---|---|---|---|
| `primary` | string | — | The variant `scpm ide idea` turns into this module's IntelliJ module, as a variant selector (`2.13`, `jvm-3`, …). IntelliJ modules can't share a content root, so a cross-built module gets one IntelliJ module. Default: the first variant (the first Scala version listed). |
<!-- END:SCHEMA:module-ide -->

## Single-module `ide`

When `scpm.yaml` is the root of a single-module project, `ide` combines module and workspace IDE flags:

<!-- BEGIN:SCHEMA:single-module-ide -->
| Key | Type | Default | Description |
|---|---|---|---|
| `idea` | boolean | — | Regenerate the IntelliJ project files (`scpm ide idea`) after every non-frozen install. Without it, they are regenerated only when scpm generated them before. |
| `metals` | boolean | — | Regenerate `.metals/mbt.json` (Metals v2) after every non-frozen install. Without it, the file is regenerated only when it already exists. |
| `primary` | string | — | The variant `scpm ide idea` turns into this module's IntelliJ module, as a variant selector (`2.13`, `jvm-3`, …). IntelliJ modules can't share a content root, so a cross-built module gets one IntelliJ module. Default: the first variant (the first Scala version listed). |
| `semanticdb` | boolean | — | Compile Scala sources with SemanticDB output (in each classes directory, under `META-INF/semanticdb`), which Metals v1 needs over BSP for references, rename, implementations and code lenses. `scpm compile` and `scpm bsp` both apply it, so they share build outputs. Scala 3 uses the compiler's own `-Xsemanticdb`; Scala 2 the locked `semanticdb-scalac` compiler plugin. |
<!-- END:SCHEMA:single-module-ide -->

## `tasks` <Badge type="danger" text="Superseded (#51)" />

`tasks`, `pipelines`, and `generatedSources` are legacy schema placeholders currently rejected at load time: repo-wide task orchestration is delegated to `mise`, and module-level code generation will use declarative `generators:` ([`#51`](https://github.com/gatorcse/scpm/issues/51)).

<!-- BEGIN:SCHEMA:module-task -->
| Key | Type | Default | Description |
|---|---|---|---|
| `concurrencyGroup` | string | — | — |
| `dependsOn` | string[] | — | `^task` = that task in each upstream module; `task` = same module. |
| `env` | string[] | — | Environment variables that are part of the cache key. |
| `inputs` | string[] | — | — |
| `outputs` | string[] | — | Declared outputs make the task cacheable; `[]` means "no files". |
| `run` | string | — | Shell command, or `builtin:<name> [args]`. Omitted for built-in tasks like `compile`. |
<!-- END:SCHEMA:module-task -->
