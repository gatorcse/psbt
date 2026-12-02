# `scpm classpath`

Print the resolved classpath (`compile`, `runtime`, `test-compile`, or `test-runtime`) for a single variant, installing stale entries first unless `--frozen` is passed.

## Examples

```bash
scpm classpath core@jvm-3
scpm classpath core@jvm-3 --kind test-runtime
scpm classpath core@jvm-3 --system linux-x86_64 --json
```

## Reference

<!-- BEGIN:CLI:classpath -->
```text
Print a variant's classpath (installs first if the lockfile is stale)

Usage: scpm classpath [OPTIONS] <TARGET>

Arguments:
  <TARGET>  Variant id, e.g. `core@jvm-3`, or a module with a single variant

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --kind <KIND>        [default: compile] [possible values: compile, runtime, test-compile, test-runtime]
      --frozen             
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
      --system <SYSTEM>    Print this system's classpath (e.g. `linux-x86_64`) instead of the host system's; its files are restored too
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:classpath -->
