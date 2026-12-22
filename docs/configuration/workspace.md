# `scpk-workspace.yaml`

`scpk-workspace.yaml` marks the root of a multi-module workspace. Every key documented here (except `modules`) is also accepted at the top level of a single-module `scpk.yaml`.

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
| `ide` | WorkspaceIde | — | IDE project files that a non-frozen `scpk install` keeps up to date (design §10). |
| `include` | map&lt;string, (`organization` \| `toolchain` \| `repositories` \| `catalog` \| `boms` \| `overrides` \| `policy` \| `versioning` \| `testWorkingDir` \| `lock` \| `ide` \| `catalogs` \| `bundles` \| `presets` \| `settings` \| any)[]&gt; | — | Local files and the complete workspace keys or named entries they own. Paths are relative to the root manifest. Includes cannot be nested. |
| `lock` | LockSettings | `{}` | — |
| `modules` | string[] | `[]` | Globs of module directories (each containing `scpk.yaml`). `!` excludes. |
| `organization` | string | — | Default organization (groupId) for modules. |
| `overrides` | map&lt;string, string \| integer&gt; | `{}` | Forced versions applied workspace-wide. |
| `policy` | Policy | `{}` | — |
| `presets` | map&lt;string, ModuleFile&gt; | `{}` | Named fragments that modules merge in with `extends:`. |
| `repositories` | (`central` \| RepositoryDef)[] | `[]` | Maven repositories, in resolution order. Defaults to `[central]`. |
| `scpk` | string \| integer | — | <Badge type="warning" text="Planned (Phase 3)" /> Pinned scpk version. |
| `settings` | map&lt;string, Settings&gt; | — | Named settings. Consumers request individual keys with `use`. |
| `testWorkingDir` | `module` \| `workspace` | — | Default working directory for forked test JVMs: `module` (default) or `workspace` (workspace root). Modules and variants may override. |
| `toolchain` | Toolchain | `{}` | — |
| `versioning` | Versioning | — | <Badge type="warning" text="Planned (Phase 4)" /> — |
<!-- END:SCHEMA:workspace-top -->

## `settings`

Define reusable groups of module settings by name. Each [`use`](/configuration/module#use) selects the keys to share. Here `common` tracks the release from `base` and supplies its own Java compiler options. Changing `base.jvmOptions` has no effect on `common`.

```yaml
# scpk-workspace.yaml
settings:
  base:
    release: 17
    jvmOptions: [-Xmx1g]
  common:
    use:
      base: [release]
    javacOptions: [-Xlint]
  scala2:
    scalacOptions: [-deprecation, -Xfatal-warnings]
  scala3:
    scalacOptions: [-deprecation, -Werror]
```

A group can provide the following keys.

- Compiler and runtime options include `release`, `scalacOptions`, `javacOptions` and `jvmOptions`.
- Layout keys include `sources`, `resources`, `testSources` and `testResources`. Paths are relative to each module that uses them.
- Other supported keys are `testParallelism`, `testWorkingDir` and `versionScheme`.

Keep `mainClass`, module identity and variants on the module. Use [bundles](/guide/dependencies#dependency-bundles) for shared dependencies. scpk validates every group, including unused groups, and rejects cycles and duplicate providers.

To move `scala3` to a separate file, remove its definition from the root and add `include: {./config/compiler.yaml: [settings.scala3]}` there. Put the definition under `settings` in the delegated file. Modules continue to use the name `scala3`.

## `include`

The root manifest can give a local file ownership of complete workspace keys or named entries. For example, keep repository rules separate from dependency pins.

```yaml
# scpk-workspace.yaml
modules: [modules/*]
include:
  ./config/security.yaml: [repositories, policy]
  ./config/deps.yaml: [catalog, bundles]
  ./config/legacy.yaml: [catalogs.legacy]
catalogs:
  current:
    org.example:lib: 2.0.0
```

```yaml
# config/security.yaml
repositories: [central]
policy: {}
```

```yaml
# config/deps.yaml
catalog:
  org.example:lib: 2.0.0
bundles:
  core:
    org.example:lib: catalog
```

```yaml
# config/legacy.yaml
catalogs:
  legacy:
    org.example:lib: 1.0.0
```

In a single-module project put `include` in `scpk.yaml`. Paths always start at the root manifest's directory. Use local files with forward slashes. Absolute paths, URLs, `..`, globs, symlinks and nested includes are rejected.

- `$schema`, `scpk`, `modules` and `include` stay in the root. Delegate any other workspace key as a whole. For `catalogs`, `bundles`, `settings`, `presets`, `tasks` and `pipelines`, you can also delegate one complete named entry. A pin inside a catalog cannot be delegated individually.
- Only the root can declare `$schema`. Included files omit it. A module manifest cannot also serve as an included file.
- In a single-module project keep `ide.primary` in `scpk.yaml`. A delegated `ide` can supply the workspace options `metals`, `idea` and `semanticdb`.
- Each declaration has one owner. Delegating `catalogs` and `catalogs.legacy` together is an error. Inline siblings such as `catalogs.current` can coexist with a delegated `catalogs.legacy`.
- Each file must supply exactly its delegated keys with the usual workspace YAML structure. To start an empty catalog, write `catalog: {}`. The loader checks every included file, even when no module uses its settings.

Run `scpk config explain` to see file ownership. Workspace dependency edits go to the owner automatically. For example, `scpk add --catalog -F app org.example:other@1.0.0` writes the pin to `config/deps.yaml` and the reference to the app's manifest. Moving an unchanged declaration between files leaves dependency resolution and the lockfile unchanged.

To require reviews from the teams that maintain each file, protect the delegation itself and the rules file in `.github/CODEOWNERS` as well. Replace these example teams and enable required code owner reviews on the branch.

```text
/.github/CODEOWNERS    @example/platform
/scpk-workspace.yaml   @example/platform
/config/security.yaml  @example/security
/config/deps.yaml      @example/dependencies
/config/legacy.yaml    @example/dependencies
```

## `toolchain`

::: warning `toolchain.jdk` Is Not Enforced Yet
Setting `toolchain.jdk` (e.g. `temurin:25`) sets the default JDK major version used for `lock.jdk`, `release`, and IntelliJ `misc.xml` fallback. Enforcement against your ambient JDK is planned in [`#39`](https://github.com/gatorcse/scpk/issues/39); JDK installation is delegated to `mise` (ensure JDK 17+ is available).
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
| `nativeClassifiers` | NativeClassifiers[] | — | Native mappings for modules that arrive only transitively: each replaces scpk's built-in mapping for its module (`natives: {}` turns it off). Direct dependencies use `natives:`. |
| `systems` | string[] | — | The systems (OS and CPU architecture pairs, e.g. `linux-x86_64`, `macos-aarch64`) every classpath is locked for; each machine uses its own. Unset: scpk's default set, which the lock's header then records. |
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
| `idea` | boolean | — | Regenerate the IntelliJ project files (`scpk ide idea`) after every non-frozen install. Without it, they are regenerated only when scpk generated them before. |
| `metals` | boolean | — | Regenerate `.metals/mbt.json` (Metals v2) after every non-frozen install. Without it, the file is regenerated only when it already exists. |
| `semanticdb` | boolean | — | Compile Scala sources with SemanticDB output (in each classes directory, under `META-INF/semanticdb`), which Metals v1 needs over BSP for references, rename, implementations and code lenses. `scpk compile` and `scpk bsp` both apply it, so they share build outputs. Scala 3 uses the compiler's own `-Xsemanticdb`; Scala 2 the locked `semanticdb-scalac` compiler plugin. |
<!-- END:SCHEMA:workspace-ide -->

## `policy`

`securityBypass` is reserved for a future release and fails validation today.

<!-- BEGIN:SCHEMA:workspace-policy -->
| Key | Type | Default | Description |
|---|---|---|---|
| `minimumReleaseAge` | string | — | Require POM Last-Modified evidence at least this old, e.g. `1d`, `12h` or `30m`. |
| `minimumReleaseAgeExclude` | ReleaseAgeExclude[] | — | Exempt concrete Maven modules, patterns or exact versions from the release-age policy. |
| `securityBypass` | string | — | <Badge type="warning" text="Planned (Phase 3)" /> `advisory-fixed` (default) or `off`. |
| `versionConflicts` | VersionConflictPolicy | — | `error` (default), `warn`, or `off`: evictions that violate the evicted library's `info.versionScheme`. |
<!-- END:SCHEMA:workspace-policy -->

### Minimum release age

To give new releases time to settle, add a delay in `scpk-workspace.yaml` or the single-module `scpk.yaml`. Omit the setting to disable it. Durations are positive whole minutes (`m`), hours (`h`) or 24-hour days (`d`).

```yaml
policy:
  minimumReleaseAge: 3d
  minimumReleaseAgeExclude:
    - 'com.acme:*'
    - coord: 'org.example:parser_3@1.2.3'
      reason: 'Reviewed security fix'
      expires: '2027-01-15'
```

The example lets internal `com.acme` modules update immediately and exempts one Scala 3 release until the start of January 15, 2027 UTC. Strings match concrete Maven names (`group:artifact`, including Scala suffixes) with optional `*` wildcards and an optional exact `@version`. Object entries require an exact module and version. Use a reason and expiry to explain and limit a temporary exception.

- Bare `add`, automatic `update`, `outdated` and [`candidates`](/cli/candidates) skip releases that are too new or lack a date. Every non-exempt consumer must pass. A repository access failure stops selection.
- When resolving a lock, scpk checks the selected direct and transitive modules, explicit BOM imports, compiler plugins and boot entries. The date for a BOM import belongs to the repository that supplied its POM, even if another repository also hosts it. An ineligible selection prevents the lock write. This applies to exact pins too.
- Restoring a current lock, including `--frozen`, makes no date requests. Changing the policy invalidates the relevant lock inputs. Expiry takes effect on the next selection or resolution. Time passing alone never changes the lock.

scpk estimates age from the versioned POM's HTTP `Last-Modified` header. Rustier reuses cached evidence or makes a `HEAD` request through the configured repository route. A mirror may rewrite or omit the header. By default, date checks stay on the download route. You can [check the original repository for dates](/configuration/user-config#release-dates-through-a-mirror) for a specific mirror. For a private or local repository without reliable headers, explicitly exempt only the modules you trust. This delay cannot guarantee the authenticity or safety of a release.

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
