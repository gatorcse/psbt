# `scpm ls`

List resolved variants and their module directories, respecting `-F/--filter`.

## Examples

```bash
scpm ls
scpm ls -F '*@2.13'
scpm ls --json
```

## Reference

<!-- BEGIN:CLI:ls -->
```text
List modules and their variants

Usage: scpm ls [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:ls -->
