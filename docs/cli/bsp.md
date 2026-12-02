# `scpm bsp`

Write `.bsp/scpm.json` (`--setup`) or serve Build Server Protocol `2.1.0` over stdio for IntelliJ IDEA, Metals v1, and other BSP clients.

See [Build Server Protocol (BSP)](/ide/bsp) for supported methods and current limitations.

## Examples

```bash
scpm bsp --setup
scpm bsp --setup --force
```

## Reference

<!-- BEGIN:CLI:bsp -->
```text
Serve the Build Server Protocol on stdio, for IntelliJ, Metals v1 and other BSP clients (they start it through `.bsp/scpm.json`; `--setup` writes that file)

Usage: scpm bsp [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --setup              Write `.bsp/scpm.json` (pointing at this scpm binary) instead of serving, so BSP clients find scpm. A non-frozen `scpm install` keeps it up to date afterwards
      --force              With --setup: replace a `.bsp/scpm.json` that scpm didn't write
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:bsp -->
