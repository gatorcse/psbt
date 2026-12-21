# `scpk bsp`

Serve Build Server Protocol `2.1.0` over stdio for IntelliJ IDEA, Metals v1, and other BSP clients (started via `.bsp/scpk.json`, which `scpk ide bsp` writes).

See [Build Server Protocol (BSP)](/ide/bsp) for supported methods and current limitations.

## Examples

```bash
# Write .bsp/scpk.json once at the workspace root
scpk ide bsp
scpk ide bsp --force

# Serve BSP 2.1.0 on stdio (normally invoked by your editor via .bsp/scpk.json)
scpk bsp
```

## Reference

<!-- BEGIN:CLI:bsp -->
```text
Serve the Build Server Protocol on stdio, for IntelliJ, Metals v1 and other BSP clients (they start it through `.bsp/scpk.json`; `scpk ide bsp` writes that file)

Usage: scpk bsp [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPK_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:bsp -->
