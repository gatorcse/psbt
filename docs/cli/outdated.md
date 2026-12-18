# `scpm outdated`

Check configured dependencies, compiler plugins, and BOMs against configured repositories (`refresh: true`) and report newer compatible (`versionScheme`) and latest versions.

Like [update](/cli/update#compatibility), scpm prefers the current POM's `info.versionScheme`, then `--scheme`, then `early-semver`. If the POM lookup fails, scpm warns and can still show the latest version. It omits the compatible suggestion and reports `schemeSource: unavailable` in JSON.

## Examples

```bash
scpm outdated
scpm outdated -F core --json
scpm outdated --pre --scheme pvp
```

## Reference

<!-- BEGIN:CLI:outdated -->
```text
Check configured dependencies for newer compatible and latest versions

Usage: scpm outdated [OPTIONS] [DEP]...

Arguments:
  [DEP]...  Specific coordinates to check; default: all dependencies in selected modules

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --pre                Include pre-release candidate versions
      --json               Machine-readable JSON output (including errors)
      --scheme <SCHEME>    Fallback when the current POM omits `info.versionScheme` (default `early-semver`) [possible values: early-semver, semver-spec, pvp, strict, always]
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:outdated -->
