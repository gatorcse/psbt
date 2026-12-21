# `scpk.yaml`

`scpk.yaml` configures a single module inside a workspace—or, when no ancestor directory contains `scpk-workspace.yaml`, a standalone single-module project.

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
| `generators` | map&lt;string, GeneratorDef&gt; | — | Declarative out-of-process code or resource generators for this module. |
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
| `testDependencies` | map&lt;string, Ver \| DepDetails&gt; + `bundles` (string[]) | — | Test dependencies (`bundles: [name]`, `org::name: <version>`, `<module>: workspace:*`, or `<module>: workspace:test` to depend on another module's `test` sources and dependencies; extracting shared helpers with `scpk convert testkit` is recommended). |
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
# scpk.yaml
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

In a single-module project, define `settings` and `use` in the same `scpk.yaml`. Run [`scpk config`](/cli/config) to see the source of each selected value.

## Detailed dependency object (`DepDetails`)

When a dependency entry is an object instead of a version string, it accepts these fields:

<!-- BEGIN:SCHEMA:module-dep-details -->
| Key | Type | Default | Description |
|---|---|---|---|
| `classifier` | string | — | — |
| `exclude` | string[] | — | `org:name` patterns; `*` allowed in either part. |
| `natives` | object | — | System → classifier of this module's native jar (e.g. `linux-x86_64: linux-x86_64`), replacing scpk's built-in mapping for it (and, in a preset or variant overlay, the whole inherited map); systems not listed get no native jar, and `{}` turns the mapping off. |
| `transitive` | boolean | — | Default `true`. |
| `type` | string | — | Artifact type, default `jar`. |
| `version` | string \| integer | required | — |
<!-- END:SCHEMA:module-dep-details -->

## Module `ide`

<!-- BEGIN:SCHEMA:module-ide -->
| Key | Type | Default | Description |
|---|---|---|---|
| `primary` | string | — | The variant `scpk ide idea` turns into this module's IntelliJ module, as a variant selector (`2.13`, `jvm-3`, …). IntelliJ modules can't share a content root, so a cross-built module gets one IntelliJ module. Default: the first variant (the first Scala version listed). |
<!-- END:SCHEMA:module-ide -->

## Single-module `ide`

When `scpk.yaml` is the root of a single-module project, `ide` combines module and workspace IDE flags:

<!-- BEGIN:SCHEMA:single-module-ide -->
| Key | Type | Default | Description |
|---|---|---|---|
| `idea` | boolean | — | Regenerate the IntelliJ project files (`scpk ide idea`) after every non-frozen install. Without it, they are regenerated only when scpk generated them before. |
| `metals` | boolean | — | Regenerate `.metals/mbt.json` (Metals v2) after every non-frozen install. Without it, the file is regenerated only when it already exists. |
| `primary` | string | — | The variant `scpk ide idea` turns into this module's IntelliJ module, as a variant selector (`2.13`, `jvm-3`, …). IntelliJ modules can't share a content root, so a cross-built module gets one IntelliJ module. Default: the first variant (the first Scala version listed). |
| `semanticdb` | boolean | — | Compile Scala sources with SemanticDB output (in each classes directory, under `META-INF/semanticdb`), which Metals v1 needs over BSP for references, rename, implementations and code lenses. `scpk compile` and `scpk bsp` both apply it, so they share build outputs. Scala 3 uses the compiler's own `-Xsemanticdb`; Scala 2 the locked `semanticdb-scalac` compiler plugin. |
<!-- END:SCHEMA:single-module-ide -->

## `generators` (`GeneratorDef`)

Declare a generator in the module that owns the generated files. A module can consist entirely of generated sources. Other modules depend on it through the usual `workspace:*` reference.

```yaml
generators:
  schema:
    inputs: ["schema/**/*.proto", "tools/generate.py"]
    run: [python3, tools/generate.py, "${outDir}"]
  metadata:
    outputKind: resources
    tool:
      coord: com.example:build-info
      version: catalog
      mainClass: com.example.BuildInfo
    args: ["--out", "${outDir}", "--name", "${name}"]
```

Each generator needs exactly one of `run` and `tool` after presets and variants are applied. An argument list invokes the program directly. A string invokes a shell. Use the argument list form when possible. In a shell command scpk quotes substitutions such as `${outDir}` and expands `${inputs}` to separate arguments. Commands run in the module directory by default. A Maven tool has its own classpath under `boot` in the lockfile. Its dependencies stay off the application classpath.

Write the complete output tree into `${outDir}`. After the command succeeds, scpk updates changed files and removes stale files under `.scpk/gen/<module>/<generator>/`. A failed command leaves the last successful output in place. The compiler, Metals, IntelliJ and BSP use these directories automatically.

By default, variants share one execution per module. Set `perVariant: true` for variant-specific output. For example, a cross-build can pass `${scalaBinaryVersion}` to generate different sources under `.scpk/gen/<module>/@<variant>/<generator>/`.

List the files that influence the result in `inputs`, including any scripts. Globs are relative to the module. Prefix a pattern with `!` to exclude files. Use `depfile: "${outDir}/inputs.json"` to report additional inputs discovered at runtime. Write a JSON array of paths or a Makefile dependency rule to `${depfile}`. A relative depfile location resolves from the module directory. Relative paths inside the file resolve from the command’s working directory (`cwd`). Set `cache: false` if inputs such as an external database cannot be tracked.

Available template variables in `run`, `args`, `env`, `cwd`, and `depfile` include `${outDir}` (staged output directory), `${inputs}`, `${moduleDir}`, `${workspaceRoot}`, `${name}`, `${variant}`, `${platform}`, `${scalaVersion}`, `${scalaBinaryVersion}`, `${organization}`, `${version}`, `${depfile}`, `${compileClasspath}`, and `${upstreamResourceDirs}`. Generated processes also receive `SCPK_GEN_OUT`, `SCPK_MODULE_DIR`, and `SCPK_WORKSPACE_ROOT` environment variables.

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
| `perVariant` | boolean | — | Run once per variant (`.scpk/gen/<module>/@<variant>/<gen>/`) instead of once per module (`.scpk/gen/<module>/<gen>/`). |
| `run` | string \| string[] | — | External command to execute (shell string or argv list). Mutually exclusive with `tool`. |
| `tool` | ToolDef | — | Locked Maven/Coursier JVM tool to execute (pinned in `scpk-lock.yaml` `boot:`). Mutually exclusive with `run`. |
<!-- END:SCHEMA:module-generator -->

### `tool` (`ToolDef`)

Instead of an external shell/process `run:` command, a generator can execute a locked Maven/Coursier JVM tool (`tool:`). Tool dependencies are locked under `boot:` in `scpk-lock.yaml`, verified by SHA-256 on restore, and warmed with JDK 25+ Leyden AOT caching. A merged `tool` requires `coord`, `mainClass`, and `version` (unless included in `coord`).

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
