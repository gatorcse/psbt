# `scpm ci`

Run the full CI pipeline for selected variants: frozen lock restore, test+main compilation, and test execution in one consolidated run—using a foreground compile worker and leaving IDE files untouched.

## Examples

```bash
scpm ci
scpm ci -F '...[origin/main]'
scpm ci --timeout 300 --json
```

## Notes

- When `scpm-lock.yaml` is up to date, `scpm ci` needs only a JDK 17+ (no resolver sidecar or `cs` binary).
- Automatically emits GitHub Actions annotations and `$GITHUB_STEP_SUMMARY` when `GITHUB_ACTIONS=true`.

## Reference

<!-- BEGIN:CLI:ci -->
```text
What CI runs: a frozen install (a missing or stale lock is an error), then compile every selected variant with its test sources and run its tests. Covers the whole workspace unless `-F` narrows it. Needs only a JDK when the lock is up to date: no `cs`. Compiles on a worker of its own, never the shared daemon, so nothing outlives the build

Usage: scpm ci [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --timeout <TIMEOUT>  Kill a variant's test JVM after this many seconds (0: never) [default: 1800]
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:ci -->
