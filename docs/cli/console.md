# `scpm console`

Compile a single JVM Scala variant and its upstream workspace dependencies, then launch an interactive Scala REPL on its classpath in **your current working directory** (not the module directory and not `-C`), forwarding the REPL's exit code.

- By default, the REPL starts with the variant's compiled classes and resources, upstream workspace modules, and both `dependencies` and `runtimeDependencies` (plus any `providedDependencies` not already on the runtime classpath).
- With `--tests`, the REPL also includes `test-classes` (when present), `testResources`, and `testDependencies`.
- Scala 3.8+ variants resolve the separate `scala3-repl_3` boot closure; Scala 3.0–3.7 and Scala 2.12/2.13 use `scala-compiler`.

## Examples

```bash
# Single-module, single-variant project
scpm console

# Multi-module workspace
scpm console app
scpm console util@jvm-2.13
scpm console app --tests
scpm console app --debug=5005 --jvm-opt -Xmx1g
scpm console app -- -color:never
```

## Reference

<!-- BEGIN:CLI:console -->
```text
Compile a module and start an interactive Scala REPL on its classpath. The REPL runs in the current directory (not the module's, and not `-C`'s)

Usage: scpm console [OPTIONS] [TARGET] [-- <ARGS>...]

Arguments:
  [TARGET]   Variant id or a module with a single variant; may be left out when there is only one module
  [ARGS]...  Extra arguments passed to the Scala REPL (after `--`)

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --tests              Include test classes, test resources, and test dependencies on the REPL classpath
      --json               Machine-readable JSON output (including errors)
      --jvm-opt <OPT>      Extra JVM option passed to the REPL JVM (repeatable)
      --debug[=<PORT>]     Start the REPL JVM with a JDWP debug agent suspended on PORT (default 5005, or 0 for an ephemeral port)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --frozen             
  -h, --help               Print help
```
<!-- END:CLI:console -->
