# `scpm run`

Compile a single variant and its runtime dependencies, then execute its main class in **your current working directory** (not the module directory and not `-C`), passing arguments after `--` and forwarding the child process's exit code.

## Examples

```bash
# Single-module project
scpm run -- hello world

# Multi-module workspace
scpm run app -- --port 8080
scpm run app@jvm-2.13 --main com.example.AdminMain -- --dry-run

# Debug with JDWP suspended on port 5005 (or 0 for an ephemeral port)
scpm run app --debug -- --port 8080
scpm run app --jvm-opt=-Xmx2g --debug=5005
```

## Reference

<!-- BEGIN:CLI:run -->
```text
Compile a module and run its main class with the remaining arguments. The program runs in the current directory (not the module's, and not `-C`'s), like `java` would

Usage: scpm run [OPTIONS] [TARGET] [-- <ARGS>...]

Arguments:
  [TARGET]   Variant id or a module with a single variant; may be left out when there is only one module
  [ARGS]...  Arguments for the program (after `--`)

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --main <MAIN>        Main class (default: the module's `mainClass`)
      --json               Machine-readable JSON output (including errors)
      --jvm-opt <OPT>      Extra JVM option for the launched JVM (repeatable), e.g. `--jvm-opt=-Xmx2g`
      --debug[=<PORT>]     Start the JVM suspended with JDWP listening on `127.0.0.1:<PORT>` (default 5005; use `--debug=0` for an ephemeral port)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --frozen             
  -h, --help               Print help
```
<!-- END:CLI:run -->
