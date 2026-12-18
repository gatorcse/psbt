# `scpm-workspace.yaml`

`scpm-workspace.yaml` marks the root of a multi-module workspace. Every key documented here (except `modules`) is also accepted at the top level of a single-module `scpm.yaml`.

```yaml
modules:
  - modules/*

organization: com.example

toolchain:
  scala: catalog

catalog:
  scala: 3.9.0
  org.typelevel::cats-effect: 3.5.7
  org.scalameta::munit: 1.2.1

repositories:
  - central

lock:
  jdk: 25

ide:
  semanticdb: true
```

## Top-level keys

<!-- BEGIN:SCHEMA:workspace-top -->
| Key | Type | Default | Description |
|---|---|---|---|
| `$schema` | string | — | — |
| `boms` | map&lt;string, string \| integer&gt; | `{}` | BOMs applied to every module: `org:name: <version>`, where the version is exact, `catalog`, or `catalog:<name>` (looked up by the BOM's coordinate). |
| `bundles` | map&lt;string, Bundle&gt; | — | Named external dependency groups. Use a coordinate-to-version map, or a list of coordinates to take all versions from the default catalog. |
| `catalog` | map&lt;string, string \| integer&gt; | `{}` | The default catalog, referenced as `catalog:`. |
| `catalogs` | map&lt;string, map&lt;string, string \| integer&gt;&gt; | `{}` | Named catalogs, referenced as `catalog:<name>`. |
| `ide` | WorkspaceIde | — | IDE project files that a non-frozen `scpm install` keeps up to date (design §10). |
| `lock` | LockSettings | `{}` | — |
| `modules` | string[] | `[]` | Globs of module directories (each containing `scpm.yaml`). `!` excludes. |
| `organization` | string | — | Default organization (groupId) for modules. |
| `overrides` | map&lt;string, string \| integer&gt; | `{}` | Forced versions applied workspace-wide. |
| `pipelineBase` | string | — | <Badge type="danger" text="Superseded (#51)" /> — |
| `pipelines` | map&lt;string, string[]&gt; | `{}` | <Badge type="danger" text="Superseded (#51)" /> — |
| `policy` | Policy | `{}` | — |
| `presets` | map&lt;string, ModuleFile&gt; | `{}` | Named fragments that modules merge in with `extends:`. |
| `repositories` | (`central` \| RepositoryDef)[] | `[]` | Maven repositories, in resolution order. Defaults to `[central]`. |
| `scpm` | string \| integer | — | <Badge type="warning" text="Planned (Phase 3)" /> Pinned scpm version. |
| `tasks` | map&lt;string, TaskDef&gt; | `{}` | <Badge type="danger" text="Superseded (#51)" /> Task defaults inherited by every module. |
| `testWorkingDir` | `module` \| `workspace` | — | Default working directory for forked test JVMs: `module` (default) or `workspace` (workspace root). Modules and variants may override. |
| `toolchain` | Toolchain | `{}` | — |
| `versioning` | Versioning | — | <Badge type="warning" text="Planned (Phase 4)" /> — |
<!-- END:SCHEMA:workspace-top -->

## `toolchain`

::: warning `toolchain.jdk` Is Not Enforced Yet
Setting `toolchain.jdk` (e.g. `temurin:25`) sets the default JDK major version used for `lock.jdk`, `release`, and IntelliJ `misc.xml` fallback. Enforcement against your ambient JDK is planned in [`#39`](https://github.com/gatorcse/scpm/issues/39); JDK installation is delegated to `mise` (ensure JDK 17+ is available).
:::

<!-- BEGIN:SCHEMA:workspace-toolchain -->
| Key | Type | Default | Description |
|---|---|---|---|
| `jdk` | string | — | JDK, e.g. `temurin:25`. |
| `scala` | string \| integer | — | Default Scala version (or `catalog:`/`catalog:<name>`, looked up under the key `scala`). |
<!-- END:SCHEMA:workspace-toolchain -->

## `lock`

<!-- BEGIN:SCHEMA:workspace-lock -->
| Key | Type | Default | Description |
|---|---|---|---|
| `jdk` | string \| integer | — | The JDK major version POM profiles are activated for when locking. Default: the project JDK's major version (`toolchain.jdk`), else 25. |
| `nativeClassifiers` | NativeClassifiers[] | — | Native mappings for modules that arrive only transitively: each replaces scpm's built-in mapping for its module (`natives: {}` turns it off). Direct dependencies use `natives:`. |
| `systems` | string[] | — | The systems (OS and CPU architecture pairs, e.g. `linux-x86_64`, `macos-aarch64`) every classpath is locked for; each machine uses its own. Unset: scpm's default set, which the lock's header then records. |
<!-- END:SCHEMA:workspace-lock -->

## `repositories[]` object form

The shorthand string `'central'` expands to Maven Central (`https://repo1.maven.org/maven2/`). Custom repositories use this object shape:

<!-- BEGIN:SCHEMA:workspace-repository -->
| Key | Type | Default | Description |
|---|---|---|---|
| `allowInsecureCredentials` | boolean | — | Send credentials to this `http://` repository although plain HTTP exposes them on the network. Without it, credentials only ever go over HTTPS. They are then sent to exactly this URL's scheme, host and port. |
| `alsoServes` | string[] | — | Non-exclusive group-id prefixes (`org.apache.kafka` covers `org.apache.kafka` and `org.apache.kafka.*`): adds this repository as a candidate for these groups in declared order without taking them away from other repositories (unless an `exclusiveGroups` rule claims them). Other groups are not requested from this repository unless matched by `exclusiveGroups`. |
| `credentials` | string \| { user, password } | — | Omit for anonymous access, or configure machine-local credentials in the user config (`config.yaml`). |
| `exclusiveGroups` | string[] | — | Exclusive group-id prefixes (`com.acme` covers `com.acme` and `com.acme.*`): covered groups come only from repositories listing the longest matching prefix, and this repository serves nothing else unless `alsoServes` lists it. Without `exclusiveGroups` or `alsoServes`, the repository serves every group no `exclusiveGroups` rule claims. |
| `id` | string | required | — |
| `url` | string | required | — |
<!-- END:SCHEMA:workspace-repository -->

## `ide`

<!-- BEGIN:SCHEMA:workspace-ide -->
| Key | Type | Default | Description |
|---|---|---|---|
| `idea` | boolean | — | Regenerate the IntelliJ project files (`scpm ide idea`) after every non-frozen install. Without it, they are regenerated only when scpm generated them before. |
| `metals` | boolean | — | Regenerate `.metals/mbt.json` (Metals v2) after every non-frozen install. Without it, the file is regenerated only when it already exists. |
| `semanticdb` | boolean | — | Compile Scala sources with SemanticDB output (in each classes directory, under `META-INF/semanticdb`), which Metals v1 needs over BSP for references, rename, implementations and code lenses. `scpm compile` and `scpm bsp` both apply it, so they share build outputs. Scala 3 uses the compiler's own `-Xsemanticdb`; Scala 2 the locked `semanticdb-scalac` compiler plugin. |
<!-- END:SCHEMA:workspace-ide -->

## `policy`

`policy.versionConflicts` is active; `policy.*` keys marked `Planned (Phase 3)` fail validation at load time until Phase 3 lands.

<!-- BEGIN:SCHEMA:workspace-policy -->
| Key | Type | Default | Description |
|---|---|---|---|
| `minimumReleaseAge` | string | — | <Badge type="warning" text="Planned (Phase 3)" /> Refuse to lock versions younger than this, e.g. `1d`, `12h`. |
| `minimumReleaseAgeExclude` | ReleaseAgeExclude[] | — | <Badge type="warning" text="Planned (Phase 3)" /> — |
| `securityBypass` | string | — | <Badge type="warning" text="Planned (Phase 3)" /> `advisory-fixed` (default) or `off`. |
| `versionConflicts` | VersionConflictPolicy | — | `error` (default), `warn`, or `off`: evictions that violate the evicted library's `info.versionScheme`. |
<!-- END:SCHEMA:workspace-policy -->

## `versioning` <Badge type="warning" text="Planned (Phase 4)" />

All `versioning.*` keys are accepted by the JSON Schema but currently fail validation at load time until Phase 4 lands.

<!-- BEGIN:SCHEMA:workspace-versioning -->
| Key | Type | Default | Description |
|---|---|---|---|
| `changes` | string | — | — |
| `fixed` | string[][] | — | — |
| `ignore` | string[] | — | — |
| `lanes` | map&lt;string, string&gt; | — | — |
| `maxBump` | string | — | — |
<!-- END:SCHEMA:workspace-versioning -->
