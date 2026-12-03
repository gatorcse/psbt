# `scpm add`

Add dependencies to a module's `scpm.yaml` (preserving comments and formatting) and update `scpm-lock.yaml`.

## Examples

```bash
scpm add org.typelevel::cats-core@2.13.0
scpm add org.scalameta::munit --test --catalog
scpm add io.circe::circe-core --save-range --module core
```

## Reference

<!-- BEGIN:CLI:add -->
```text
Add dependencies to a module's `scpm.yaml` (preserving comments) and update `scpm-lock.yaml`

Usage: scpm add [OPTIONS] <COORD[@VERSION]>...

Arguments:
  <COORD[@VERSION]>...  Coordinates to add (`org::name`, `org::name@2.13.0`, `org:name@^1.2.0`, `org:::name@1.0`)

Options:
  -C, --dir <DIR>          Run as if started in this directory
  -m, --module <MODULE>    Target module name (inferred in single-module projects or when run inside a module directory)
      --json               Machine-readable JSON output (including errors)
      --test               Add to `testDependencies`
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
      --provided           Add to `providedDependencies`
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --runtime            Add to `runtimeDependencies`
      --plugin             Add to `compilerPlugins`
      --catalog [<NAME>]   Write the version to the workspace catalog (`catalog:` or `catalogs.<NAME>:`) and reference `catalog` / `catalog:<NAME>` in `scpm.yaml`
      --save-range         Save a caret range (`^x.y.z`) instead of an exact version
      --dry-run            Show what would change without modifying files or updating `scpm-lock.yaml`
      --no-lock            Edit manifests without running `scpm install` to update `scpm-lock.yaml`
  -h, --help               Print help
```
<!-- END:CLI:add -->
