# `scpk import`

Import an existing sbt project (sbt 1.x or sbt 2.x) into `scpk-workspace.yaml` and per-module `scpk.yaml` files.

`scpk import sbt` runs `sbt` once with a temporary in-memory `AutoPlugin` injected via `--addPluginSbtFile` (without modifying your `build.sbt` or `project/` files), extracts the evaluated build graph—including per-`crossScalaVersions` snapshots, dependencies/scopes, `scalacOptions`, `javacOptions`, compiler plugins, repositories, enabled plugins, and user-authored custom settings/tasks—and validates written files with `scpk`'s own workspace loader and graph builder (rolling back on error), while `--dry-run` validates YAML syntax/schema without writing to disk.

## Examples

```bash
# Preview the import and any warnings without writing files
scpk import sbt --dry-run

# Import an sbt build in the current directory
scpk import sbt

# Replace existing scpk-workspace.yaml / scpk.yaml files
scpk import sbt --force

# Inline all dependency versions instead of generating a workspace catalog
scpk import sbt --no-catalog

# Save the raw evaluated sbt JSON snapshot for inspection or offline re-import
scpk import sbt --write-export sbt-export.json
scpk import sbt --from-export sbt-export.json --dry-run
```

## Supported sbt Features

- **Project layouts:** Single-module sbt builds become a single root `scpk.yaml`; multi-module builds become `scpk-workspace.yaml` plus per-module `scpk.yaml` files (skipping empty root aggregate projects).
- **Cross-Scala builds:** Evaluates each entry in `crossScalaVersions` (`2.12`, `2.13`, `3`), factors common dependencies/options into the module base, and places version-specific entries into quoted `variants:` overlays (`'2.13'`, `'3'`, `'2.12'`).
- **Java-only modules:** Modules with `crossPaths := false` and `autoScalaLibrary := false` map to `scala: none`.
- **Dependencies & scopes:** Maps `Compile`, `Provided` / `compile-internal`, `Runtime`, `Test` / `test-internal`, `compilerPlugin` (`plugin`), `workspace:*` inter-module `.dependsOn(...)` (and `test->test` to `workspace:test` in `testDependencies`), `exclusions`, `classifier`, artifact `type`, `intransitive()`, `CrossVersion` (`java` / `binary` / `full` / `For3Use2_13` / `For2_13Use3`), `dependencyOverrides`, and custom `MavenRepository` resolvers.
- **Options & IDE settings:** Lifts `--release` / `-release` / `-java-output-version` to `release:`, strips machine-local `-Xplugin:` paths, maps `SemanticdbPlugin` (`semanticdbEnabled := true`) to `ide.semanticdb: true`, and hoists shared dependency versions across 2+ modules into `catalog:`.
- **Diagnostics:** Emits clear warnings for unsupported custom sbt settings/tasks (with file and line number), non-Maven resolvers, version ranges, `sourceGenerators`, unmanaged JARs, `test->test` dependencies (recommending `scpk convert testkit <module>`), and non-JVM platforms.

## Common sbt Plugin Mappings

| sbt plugin | `scpk` handling / migration |
|---|---|
| `SemanticdbPlugin` | Mapped to `ide.semanticdb: true` when enabled |
| `JUnitXmlReportPlugin`, `DependencyTreePlugin` | Built into `scpk test`, `scpk graph`, and `scpk why` |
| `sbt-tpolecat`, `sbt-typelevel-settings`, `sbt-wartremover` | Evaluated `scalacOptions` and compiler plugins imported directly |
| `sbt-bloop`, `sbt-metals` | Replaced by `scpk ide metals-v2`, `scpk ide idea`, and `scpk ide bsp` |
| `sbt-scalafmt`, `sbt-scalafix` | Warned; run standalone `scalafmt` / `scalafix` via `mise` |
| `sbt-buildinfo`, `sbt-protoc`, `smithy4s`, `sbt-twirl` | Warned with detected hints (migrate to declarative `generators:`) |
| `sbt-assembly`, `sbt-native-packager` | Warned with recipe using `scpk classpath --kind runtime` / `mise` |
| `ScalaJSPlugin`, `ScalaNativePlugin`, `scalajs-bundler` | Skips non-JVM targets with warning (`platforms: [js, native]` planned in Phase 2, `#46`) |
| `sbt-ci-release`, `sbt-pgp`, `sbt-sonatype`, `sbt-dynver`, `sbt-mima` | Preserves `publish:` & `versionScheme:`; warns (`scpk publish` / `change` planned in Phase 4, `#54`) |
| `sbt-updates`, `sbt-dependency-check` | Warned (planned `scpk outdated`/`update` and `scpk audit`) |
| Unrecognized AutoPlugins | Warned by plugin FQCN and affected modules |

## Reference

<!-- BEGIN:CLI:import -->
### `scpk import --help`

```text
Import an existing project from another build tool

Usage: scpk import [OPTIONS] <COMMAND>

Commands:
  sbt   Import an sbt project into `scpk-workspace.yaml` and per-module `scpk.yaml` files
  help  Print this message or the help of the given subcommand(s)

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPK_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```

### `scpk import sbt --help`

```text
Import an sbt project into `scpk-workspace.yaml` and per-module `scpk.yaml` files

Usage: scpk import sbt [OPTIONS]

Options:
  -C, --dir <DIR>            Run as if started in this directory
      --force                Overwrite existing `scpk-workspace.yaml` and `scpk.yaml` files
      --dry-run              Show what would be generated and any warnings without writing files
      --json                 Machine-readable JSON output (including errors)
      --no-catalog           Inline every dependency version instead of creating a workspace `catalog:`
      --no-daemon            Don't use the shared compile daemon; run a worker for this command only (also `SCPK_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>    Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --sbt <PATH>           Path to the `sbt` executable (default: `sbt` from PATH)
      --from-export <FILE>   Import from a pre-exported JSON build description instead of running sbt
      --write-export <FILE>  Also save the raw sbt build export JSON to this file
  -h, --help                 Print help
```
<!-- END:CLI:import -->
