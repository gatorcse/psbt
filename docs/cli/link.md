# `scpm link`

Compile and link Scala.js or Scala Native variants into `.js` bundles or native binaries under `.scpm/out/<variant>/link/`.

## Examples

```bash
scpm link
scpm link app@js-3 --full
scpm link app@native-3
```

## Reference

<!-- BEGIN:CLI:link -->
```text
Compile and link Scala.js / Scala Native variants (produces `.js` bundles or native binaries in `.scpm/out/<variant>/link/`)

Usage: scpm link [OPTIONS] [TARGETS]...

Arguments:
  [TARGETS]...  Module names or variant ids; shorthand for `-F`

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --full               Optimize for release (Scala.js fullLink / Scala Native release-full)
      --frozen             
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:link -->
