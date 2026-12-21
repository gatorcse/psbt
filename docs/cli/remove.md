# `scpk remove`

Remove dependencies from module manifests, pruning empty scope blocks and preserving comments, then re-lock `scpk-lock.yaml` (with automatic rollback on failure).

For [variant-specific edits](/guide/dependencies#editing-one-variant), `--variant` must match in every selected module and `-F` must include all matches.

## Examples

```bash
scpk remove org.typelevel::cats-core -F core
scpk remove org.scalameta::munit --test --prune-catalog
```

## Reference

<!-- BEGIN:CLI:remove -->
```text
Remove dependencies from module manifests and update the lockfile

Usage: scpk remove [OPTIONS] <DEP>...

Arguments:
  <DEP>...  Coordinates (`org::name`, `org:name`) or workspace module names to remove

Options:
  -C, --dir <DIR>           Run as if started in this directory
      --test                Target `testDependencies`
      --json                Machine-readable JSON output (including errors)
      --provided            Target `providedDependencies`
      --no-daemon           Don't use the shared compile daemon; run a worker for this command only (also `SCPK_NO_DAEMON=1`; always the case in CI)
      --runtime             Target `runtimeDependencies`
  -F, --filter <SELECTOR>   Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --plugin              Target `compilerPlugins`
      --variant <SELECTOR>  Remove only from `variants.<selector>`
      --prune-catalog       Also remove workspace catalog entries no longer referenced by any module or preset
      --no-install          Edit manifests and validate config without re-locking or downloading artifacts
      --dry-run             Show planned manifest edits without writing any files
  -h, --help                Print help
```
<!-- END:CLI:remove -->
