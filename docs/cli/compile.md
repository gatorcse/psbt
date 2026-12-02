# `scpm compile`

Install any stale lock entries (unless `--frozen` or `CI=true`), then compile selected variants and their upstream dependencies in topological order using Zinc `2.1.0`.

## Examples

```bash
scpm compile
scpm compile --tests
scpm compile core@jvm-3 --frozen
scpm compile --json
```

## Reference

<!-- BEGIN:CLI:compile -->
```text
Compile modules (and what they depend on). Unchanged variants are skipped without a JVM

Usage: scpm compile [OPTIONS] [TARGETS]...

Arguments:
  [TARGETS]...  Module names or variant ids; shorthand for `-F`

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --tests              Also compile test sources
      --frozen             
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:compile -->
