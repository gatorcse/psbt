# `scpk test`

Compile main and test sources and execute each selected variant's tests in a forked JVM with the module directory as its working directory.

## Examples

```bash
scpk test
scpk test core --suite "*LockfileSuite"
scpk test -t "handles empty input"
scpk test core --debug=5005 --jvm-opt -Xmx512m
scpk test core@jvm-3 --print-command --json --suite "*LockfileSuite"
scpk test --timeout 120 --frozen
```

## Notes

- JUnit XML reports are written to `.scpk/out/<variant>/test-reports/junit.xml`.
- If `--suite` or `-t/--test` is passed and matches zero executed tests, `scpk test` exits with a failure.
- `--print-command` requires narrowing to a single test variant, skips automatic IDE file refresh, and ignores `--timeout` since no test JVM is spawned.
- With `--print-command --json`, launch `program` with `args` from `cwd`, applying `env` over the inherited environment. The arguments include the helper JVM flags and an absolute classpath. Write `stdin` exactly as supplied (including its final newline) and keep the pipe open until the runner replies. Closing it early stops the tests.

## Reference

<!-- BEGIN:CLI:test -->
```text
Compile and run tests (forked JVM per variant; JUnit XML in .scpk/out/<id>/test-reports). Tests run with the module directory as their working directory by default (`testWorkingDir: workspace` uses the workspace root)

Usage: scpk test [OPTIONS] [TARGETS]... [-- <ARG>...]

Arguments:
  [TARGETS]...  Module names or variant ids; shorthand for `-F`
  [ARG]...      Extra arguments passed through to the test framework (after `--`, e.g. `-- -o '*pattern*'`)

Options:
  -C, --dir <DIR>              Run as if started in this directory
      --suite <GLOB>           Only suites whose fully qualified name matches this glob (repeatable)
      --json                   Machine-readable JSON output (including errors)
  -t, --test <NAME>            Only test cases with this name (repeatable)
      --no-daemon              Don't use the shared compile daemon; run a worker for this command only (also `SCPK_NO_DAEMON=1`; always the case in CI)
      --suite-parallelism <N>  Maximum number of test suites to run concurrently inside each test JVM (overrides `testParallelism` in `scpk.yaml`; default 1, forced to 1 under `--debug`)
  -F, --filter <SELECTOR>      Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --timeout <SECS>         Kill a variant's test JVM after this many seconds (0: never; default 1800, or disabled under --debug)
      --jvm-opt <OPT>          Extra JVM option passed to the test JVM (repeatable)
      --debug[=<PORT>]         Start the test JVM with a JDWP debug agent suspended on PORT (default 5005, or 0 for an ephemeral port)
      --print-command          Print the test runner launch command after compiling instead of running tests (`--timeout` is accepted and ignored since no test JVM is spawned)
      --frozen                 Fail if the lockfile is out of date instead of updating it (default when CI=true)
  -h, --help                   Print help
```
<!-- END:CLI:test -->
