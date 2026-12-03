# `scpm test`

Compile main and test sources and execute each selected variant's tests in a forked JVM with the module directory as its working directory.

## Examples

```bash
scpm test
scpm test core --suite "*LockfileSuite"
scpm test -t "handles empty input"
scpm test --timeout 120 --frozen
scpm test core --suite "*LockfileSuite" --debug=5005
```

## Notes

- JUnit XML reports are written to `.scpm/out/<variant>/test-reports/junit.xml`.
- If `--suite` or `-t/--test` is passed and matches zero executed tests, `scpm test` exits with a failure.

## Reference

<!-- BEGIN:CLI:test -->
```text
Compile and run tests (forked JVM per variant; JUnit XML in .scpm/out/<id>/test-reports). Tests run with the module directory as their working directory

Usage: scpm test [OPTIONS] [TARGETS]...

Arguments:
  [TARGETS]...  Module names or variant ids; shorthand for `-F`

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --suite <GLOB>       Only suites whose fully qualified name matches this glob (repeatable)
      --json               Machine-readable JSON output (including errors)
  -t, --test <NAME>        Only test cases with this name (repeatable)
      --jvm-opt <OPT>      Extra JVM option for the forked test JVM (repeatable), e.g. `--jvm-opt=-Xmx2g`
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
      --debug[=<PORT>]     Start the forked test JVM suspended with JDWP listening on `127.0.0.1:<PORT>` (default 5005; use `--debug=0` for an ephemeral port)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --timeout <TIMEOUT>  Kill a variant's test JVM after this many seconds [default: 1800]
      --frozen             
  -h, --help               Print help
```
<!-- END:CLI:test -->
