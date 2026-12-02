# `scpm idea`

Top-level shortcut for `scpm ide idea`: generate native IntelliJ IDEA project files in `.idea/` (with compile outputs routed to `.scpm/idea-out/`).

See [IntelliJ IDEA](/ide/intellij) for details on `ide.primary`, ownership checks, and limitations.

## Examples

```bash
scpm idea
scpm idea --force --refresh-sources
```

## Reference

<!-- BEGIN:CLI:idea -->
```text
Generate native IntelliJ project files in `.idea/` (same as `scpm ide idea`)

Usage: scpm idea [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --no-sources         Don't download missing sources jars; use only those already in the coursier cache
      --json               Machine-readable JSON output (including errors)
      --refresh-sources    Ask again for sources jars of modules recorded as publishing none
      --force              Also replace IntelliJ files that scpm didn't generate (by default they are left alone)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --frozen             
  -h, --help               Print help
```
<!-- END:CLI:idea -->
