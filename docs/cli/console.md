# `scpm console`

Launch an interactive Scala REPL on a variant's compile and runtime classpath (compiling the module and its upstream workspace dependencies first).

## Examples

```bash
scpm console
scpm console core@jvm-3
scpm console core@jvm-3 --test
```

## Reference

<!-- BEGIN:CLI:console -->
```text
Launch an interactive Scala REPL on a variant's classpath (compiles the module and its dependencies first)

Usage: scpm console [OPTIONS] [TARGET] [-- <ARGS>...]

Arguments:
  [TARGET]   Variant id or a module with a single variant; may be left out when there is only one module
  [ARGS]...  Arguments passed directly to the Scala REPL (after `--`)

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --test               Include test classes and test dependencies on the REPL classpath
      --frozen             
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
      --print-command      Print the resolved REPL command without launching it (supported with `--json`)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:console -->
