# `scpk add`

Add external Maven/Scala dependencies or workspace module links (`workspace:*`) to module manifests—and optionally a workspace catalog—preserving comments and formatting, then update `scpk-lock.yaml` with `versionScheme` conflict checks. If validation or installation fails, scpk attempts to [roll back its edits](/guide/dependencies#rollback) while preserving later saves.

For a bare coordinate, scpk applies [minimum release age](/configuration/workspace#minimum-release-age) when choosing the version. Explicit pins are checked during lock resolution.

For [variant-specific edits](/guide/dependencies#editing-one-variant), `--variant` must match in every selected module and `-F` must include all matches.

## Examples

```bash
scpk add org.typelevel::cats-core:2.13.0
scpk add org.scalameta::munit:1.2.1 --test -F core
scpk add org.typelevel::cats-effect --catalog
# If the workspace imports jackson-bom
scpk add com.fasterxml.jackson.core:jackson-databind@bom
scpk add util -F app
```

## Reference

<!-- BEGIN:CLI:add -->
```text
Add dependencies to a module (and optionally a workspace catalog) and update the lockfile

Usage: scpk add [OPTIONS] <DEP>...

Arguments:
  <DEP>...  Dependencies (`org::name:version`, `org::name`, `org::name:catalog`, `org::name@bom`, or workspace module name)

Options:
  -C, --dir <DIR>           Run as if started in this directory
      --test                Target `testDependencies`
      --json                Machine-readable JSON output (including errors)
      --provided            Target `providedDependencies`
      --no-daemon           Don't use the shared compile daemon; run a worker for this command only (also `SCPK_NO_DAEMON=1`; always the case in CI)
      --runtime             Target `runtimeDependencies`
  -F, --filter <SELECTOR>   Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --plugin              Target `compilerPlugins`
      --catalog[=<NAME>]    Add the exact version to a workspace catalog (`--catalog` for default, `--catalog=NAME` for named) and reference it
      --variant <SELECTOR>  Target a `variants.<selector>` block instead of the module's top-level scope
      --no-install          Edit manifests and validate config without re-locking or downloading artifacts
      --dry-run             Show planned manifest edits without writing any files
  -h, --help                Print help
```
<!-- END:CLI:add -->
