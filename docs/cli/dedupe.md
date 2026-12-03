# `scpm dedupe`

Collapse duplicate or diverging dependency versions across workspace modules and catalogs.

## Examples

```bash
scpm dedupe --dry-run
scpm dedupe
scpm dedupe --catalog
```

## Reference

<!-- BEGIN:CLI:dedupe -->
```text
Collapse duplicate or diverging dependency versions across workspace modules and catalogs

Usage: scpm dedupe [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --catalog            Promote coordinates shared by multiple modules into the default `catalog:`
      --dry-run            Show planned changes without modifying files or updating `scpm-lock.yaml`
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
      --no-lock            Edit manifests without running `scpm install` to update `scpm-lock.yaml`
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:dedupe -->
