# `scpm update`

Update exact dependency versions in module manifests, presets, and catalogs (defaulting to binary-compatible upgrades per each library's POM `info.versionScheme`, or `early-semver` when unspecified), then re-lock `scpm-lock.yaml`.

With `-F`, only [module-owned versions](/guide/dependencies#which-version-will-change) can change. Omit the filter and use `--dry-run` to preview edits to shared versions and see all affected variants.

## Examples

```bash
scpm update
scpm update org.typelevel::cats-core
scpm update io.circe::circe-core --latest
scpm update org.typelevel::cats-core:2.13.0
```

## Reference

<!-- BEGIN:CLI:update -->
```text
Update exact dependency versions within `versionScheme` compatibility bounds and re-lock

Usage: scpm update [OPTIONS] [DEP]...

Arguments:
  [DEP]...  Specific coordinates to update (`org::name` or pinned `org::name:version`); default: all

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --latest             Allow breaking/major updates beyond `versionScheme` compatibility bounds
      --json               Machine-readable JSON output (including errors)
      --pre                Include pre-release candidate versions (`-RC`, `-M`, `-alpha`, `-beta`)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
      --scheme <SCHEME>    Compatibility scheme when a dependency's POM omits `info.versionScheme` [possible values: early-semver, semver-spec, pvp, strict, always]
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --no-install         Edit manifests without re-locking or downloading artifacts
      --dry-run            Show planned updates without writing any files
  -h, --help               Print help
```
<!-- END:CLI:update -->
