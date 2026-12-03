# `scpm outdated`

Check configured repositories for newer versions of workspace dependencies, comparing current locked versions against in-range wanted and latest versions.

## Examples

```bash
scpm outdated
scpm outdated --all --json
scpm outdated -F core
```

## Reference

<!-- BEGIN:CLI:outdated -->
```text
Check configured repositories for newer versions of workspace dependencies

Usage: scpm outdated [OPTIONS] [TARGETS]...

Arguments:
  [TARGETS]...  Module names or variant ids; shorthand for `-F`

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --prerelease         Include pre-release versions when computing `latest`
      --all                Include up-to-date dependencies in the output as well
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:outdated -->
