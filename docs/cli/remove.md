# `scpm remove`

Remove dependencies from a module's `scpm.yaml` (preserving comments and formatting) and update `scpm-lock.yaml`.

## Examples

```bash
scpm remove org.typelevel::cats-core
scpm remove org.scalameta::munit --test --prune-catalog
```

## Reference

<!-- BEGIN:CLI:remove -->
```text
Remove dependencies from a module's `scpm.yaml` (preserving comments) and update `scpm-lock.yaml`

Usage: scpm remove [OPTIONS] <COORD>...

Arguments:
  <COORD>...  Dependency coordinates (or workspace module names) to remove

Options:
  -C, --dir <DIR>          Run as if started in this directory
  -m, --module <MODULE>    Target module name (inferred in single-module projects or when run inside a module directory)
      --json               Machine-readable JSON output (including errors)
      --test               Remove only from `testDependencies`
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
      --provided           Remove only from `providedDependencies`
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --runtime            Remove only from `runtimeDependencies`
      --plugin             Remove only from `compilerPlugins`
      --prune-catalog      Also remove unreferenced entries from the workspace catalog
      --dry-run            Show what would change without modifying files or updating `scpm-lock.yaml`
      --no-lock            Edit manifests without running `scpm install` to update `scpm-lock.yaml`
  -h, --help               Print help
```
<!-- END:CLI:remove -->
