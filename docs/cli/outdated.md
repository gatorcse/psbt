# `scpk outdated`

Check configured dependencies, compiler plugins, and BOMs against configured repositories (`refresh: true`) and report newer compatible (`versionScheme`) and latest versions.

With a [minimum release age](/configuration/workspace#minimum-release-age), both suggestions skip young and undated versions. Check warnings for skipped candidates.

Like [update](/cli/update#compatibility), scpk prefers the current POM's `info.versionScheme`, then `--scheme`, then `early-semver`. If the POM lookup fails, scpk warns and can still show the latest version. It omits the compatible suggestion and reports `schemeSource: unavailable` in JSON.

Each JSON suggestion has the same version owner `id` as [`scpk deps`](/cli/deps). Multiple scopes can report the same ID. Pass it and the expected current version to [`scpk update`](/cli/update#targeted-updates) to change only that owner.

The [v1 JSON contract](/cli/#versioned-json-contracts) reports only owners with suggestions. For a shared pin, `compatible` reflects the intersection of available versions and compatibility rules across consumers. The reported scheme is the one that limited selection. Treat missing `compatible` as no automatic upgrade, even if `latest` is present.

For a bot that may ignore a suggested release, use [`scpk candidates`](/cli/candidates) with the owner ID to list all compatible upgrades.

## Examples

```bash
scpk outdated
scpk outdated -F core --json
scpk outdated --pre --scheme pvp
```

## Reference

<!-- BEGIN:CLI:outdated -->
```text
Check configured dependencies for newer compatible and latest versions

Usage: scpk outdated [OPTIONS] [DEP]...

Arguments:
  [DEP]...  Specific coordinates to check; default: all dependencies in selected modules

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --pre                Include pre-release candidate versions
      --json               Machine-readable JSON output (including errors)
      --scheme <SCHEME>    Fallback when the current POM omits `info.versionScheme` (default `early-semver`) [possible values: early-semver, semver-spec, pvp, strict, always]
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPK_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:outdated -->
