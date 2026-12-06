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

## Module keys

<!-- BEGIN:SCHEMA:module-top -->
| Key | Type | Default | Description |
|---|---|---|---|
| `$schema` | string | — | — |
| `boms` | map&lt;string, string \| integer&gt; | — | BOMs: `org:name: <version>` (exact, `catalog`, or `catalog:<name>`). |
| `compilerPlugins` | map&lt;string, Ver \| DepDetails&gt; | — | Compiler plugins (`org:::name` for full-cross Scala 2 plugins); added as `-Xplugin`. |
| `dependencies` | map&lt;string, Ver \| DepDetails&gt; | — | — |
| `env` | map&lt;string, string&gt; | — | Environment variables for forked `run` and `test` JVMs. |
| `extends` | string[] | — | Presets to merge in, in order. |
| `generators` | map&lt;string, GeneratorDef&gt; | — | Declarative out-of-process code or resource generators for this module. |
| `ide` | ModuleIde | — | IDE settings (not allowed in `variants` overrides). |
| `javacOptions` | string[] | — | — |
| `jvmOptions` | string[] | — | JVM options for forked `run` and `test` JVMs. |
| `mainClass` | string | — | — |
| `name` | string | — | Module name; defaults to the directory name. |
| `organization` | string | — | — |
| `platforms` | (`jvm` \| `js` \| `native`)[] | — | Defaults to `[jvm]`. |
| `providedDependencies` | map&lt;string, Ver \| DepDetails&gt; | — | Compile-only (Maven `provided`). |
| `publish` | boolean | — | <Badge type="warning" text="Planned (Phase 4)" /> — |
| `release` | string \| integer | — | Java release target, e.g. `17`. Defaults to the project JDK's major version. |
| `resources` | string[] | — | — |
| `runtimeDependencies` | map&lt;string, Ver \| DepDetails&gt; | — | — |
| `scala` | Ver \| Ver[] | — | Scala version(s). A list cross-builds. `none` marks a Java-only module. Defaults to `toolchain.scala`. |
| `scalacOptions` | string[] | — | — |
| `sources` | string[] | — | Source directories relative to the module. Default `src/main/scala`, `src/main/java` plus version- and platform-specific `src/main/scala-<x>` directories that exist. |
| `testDependencies` | map&lt;string, Ver \| DepDetails&gt; | — | — |
| `testResources` | string[] | — | — |
| `testSources` | string[] | — | — |
| `variants` | map&lt;string, #&gt; | — | Overrides for variants matching a selector such as `2.13`, `js` or `js-2.13`. |
| `version` | string \| integer | — | — |
| `versionScheme` | `early-semver` \| `semver-spec` \| `pvp` \| `strict` \| `always` | — | <Badge type="warning" text="Planned (Phase 3 / 4)" /> — |
<!-- END:SCHEMA:module-top -->

## Detailed dependency object (`DepDetails`)

When a dependency entry is an object instead of a version string, it accepts these fields:

<!-- BEGIN:SCHEMA:module-dep-details -->
| Key | Type | Default | Description |
|---|---|---|---|
| `classifier` | string | — | — |
| `exclude` | string[] | — | `org:name` patterns; `*` allowed in either part. |
| `natives` | object | — | System → classifier of this module's native jar (e.g. `linux-x86_64: linux-x86_64`), replacing scpm's built-in mapping for it (and, in a preset or variant overlay, the whole inherited map); systems not listed get no native jar, and `{}` turns the mapping off. Needs the resolver sidecar. |
| `transitive` | boolean | — | Default `true`. |
| `type` | string | — | Artifact type, default `jar`. |
| `version` | string \| integer | required | — |
<!-- END:SCHEMA:module-dep-details -->

## Module `ide`

<!-- BEGIN:SCHEMA:module-ide -->
| Key | Type | Default | Description |
|---|---|---|---|
| `primary` | string | — | The variant `scpm idea` turns into this module's IntelliJ module, as a variant selector (`2.13`, `jvm-3`, …). IntelliJ modules can't share a content root, so a cross-built module gets one IntelliJ module. Default: the first variant (the first Scala version listed). |
<!-- END:SCHEMA:module-ide -->

## Single-module `ide`

When `scpm.yaml` is the root of a single-module project, `ide` combines module and workspace IDE flags:

<!-- BEGIN:SCHEMA:single-module-ide -->
| Key | Type | Default | Description |
|---|---|---|---|
| `idea` | boolean | — | Regenerate the IntelliJ project files (`scpm idea`) after every non-frozen install. Without it, they are regenerated only when scpm generated them before. |
| `metals` | boolean | — | Regenerate `.metals/mbt.json` (Metals v2) after every non-frozen install. Without it, the file is regenerated only when it already exists. |
| `primary` | string | — | The variant `scpm idea` turns into this module's IntelliJ module, as a variant selector (`2.13`, `jvm-3`, …). IntelliJ modules can't share a content root, so a cross-built module gets one IntelliJ module. Default: the first variant (the first Scala version listed). |
| `semanticdb` | boolean | — | Compile Scala sources with SemanticDB output (in each classes directory, under `META-INF/semanticdb`), which Metals v1 needs over BSP for references, rename, implementations and code lenses. `scpm compile` and `scpm bsp` both apply it, so they share build outputs. Scala 3 uses the compiler's own `-Xsemanticdb`; Scala 2 the locked `semanticdb-scalac` compiler plugin. |
<!-- END:SCHEMA:single-module-ide -->

## `generators` (`GeneratorDef`)

Each entry in `generators:` defines a declarative out-of-process code or resource generator for the module. Generated outputs are written by `scpm` under `.scpm/gen/<module>/<gen>/` (or `.scpm/gen/<module>/@<variant>/<gen>/` when `perVariant: true`) and automatically wired into compilation, tests, `.metals/mbt.json`, `.idea/`, and BSP.

Every merged generator must specify either `run` or `tool` (never both); individual keys in `GeneratorDef` are optional in the JSON Schema so `presets:` and `variants:` overlays can customize settings such as `inputs`, `env`, or `args` on top of a shared generator.

Available template variables in `run`, `args`, `env`, `cwd`, and `depfile` include `${outDir}` (staged output directory), `${inputs}`, `${moduleDir}`, `${workspaceRoot}`, `${name}`, `${variant}`, `${platform}`, `${scalaVersion}`, `${scalaBinaryVersion}`, `${organization}`, `${version}`, `${depfile}`, `${compileClasspath}`, and `${upstreamResourceDirs}`. Generated processes also receive `SCPM_GEN_OUT`, `SCPM_MODULE_DIR`, and `SCPM_WORKSPACE_ROOT` environment variables.

<!-- BEGIN:SCHEMA:module-generator -->
| Key | Type | Default | Description |
|---|---|---|---|
| `args` | string[] | — | Arguments passed to `tool.mainClass` (valid only with `tool`). |
| `cache` | boolean | — | Cache outputs by input hash (default `true`). Set `false` to run on every build. |
| `cwd` | string | — | Working directory relative to the module directory (default: the module directory). |
| `depfile` | string | — | Optional Makefile `.d` depfile or JSON manifest path written by the generator. |
| `env` | map&lt;string, string&gt; | — | Environment variables passed to the generator process (also part of the input hash). |
| `inputs` | string[] | — | Input file globs relative to the module directory (`!` excludes). |
| `outputKind` | `sources` \| `resources` \| `test-sources` \| `test-resources` | — | How generated files are registered (`sources`, `resources`, `test-sources`, `test-resources`). |
| `perVariant` | boolean | — | Run once per variant (`.scpm/gen/<module>/@<variant>/<gen>/`) instead of once per module (`.scpm/gen/<module>/<gen>/`). |
| `run` | string \| string[] | — | External command to execute (shell string or argv list). Mutually exclusive with `tool`. |
| `tool` | ToolDef | — | Locked Maven/Coursier JVM tool to execute (pinned in `scpm-lock.yaml` `boot:`). Mutually exclusive with `run`. |
<!-- END:SCHEMA:module-generator -->

### `tool` (`ToolDef`)

Instead of an external shell/process `run:` command, a generator can execute a locked Maven/Coursier JVM tool (`tool:`). Tool dependencies are locked under `boot:` in `scpm-lock.yaml`, verified by SHA-256 on restore, and warmed with JDK 25+ Leyden AOT caching. A merged `tool` requires `coord`, `mainClass`, and `version` (unless included in `coord`).

<!-- BEGIN:SCHEMA:module-tool -->
| Key | Type | Default | Description |
|---|---|---|---|
| `classifier` | string | — | Optional Maven classifier for the primary tool artifact. |
| `coord` | string | — | Maven coordinate: `org:name`, `org::name`, or `org:::name` (with `version:`), or `org:name:version` / `org::name:version` when `version` is omitted. |
| `exclude` | string[] | — | `org:name` exclusion patterns (`*` allowed in either part). |
| `jvmOptions` | string[] | — | JVM options passed to the tool JVM (e.g. `-Xmx512m`). |
| `mainClass` | string | — | Fully qualified Java/Scala main class to invoke. |
| `transitive` | boolean | — | Resolve transitive dependencies of the tool (default `true`). |
| `version` | string \| integer | — | Exact version, `catalog`, or `catalog:<name>` (required unless included in `coord`). |
<!-- END:SCHEMA:module-tool -->
