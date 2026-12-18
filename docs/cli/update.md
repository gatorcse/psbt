# `scpm update`

Update exact dependency versions in module manifests, presets, and catalogs, then re-lock `scpm-lock.yaml`.

With `-F`, only [module-owned versions](/guide/dependencies#which-version-will-change) can change. Omit the filter and use `--dry-run` to preview edits to shared versions and see all affected variants.

Mix exact pins and automatic updates in any order. A pin sets the requested version directly. With only pins, `--no-install` works offline. Repeated identical requests count once. Unmatched arguments, conflicting pins, and a pin plus an automatic request for the same declaration fail before any writes (exit 2). The short form `org:name` can also match `org::name`.

## Compatibility

For each automatic update, scpm reads `info.versionScheme` from the **currently declared version's POM**. A literal `default` in a POM means `pvp`, as in the resolver. If the property is absent, scpm uses `--scheme` or, if omitted, `early-semver`. A shared version must satisfy every affected artifact's scheme. A failed lookup or an unrecognized scheme stops the update before writing. Use `--latest` to allow incompatible versions explicitly.

JSON changes include `versionScheme` and `schemeSource` (`pom`, `flag`, or `default`). A pin reports `pin`. If metadata is unavailable with `--latest`, scpm warns and reports `unavailable`. In those two cases `versionScheme` is null.

## Examples

```bash
scpm update
scpm update org.typelevel::cats-core
scpm update io.circe::circe-core --latest
scpm update org.typelevel::cats-core:2.13.0 io.circe::circe-core --dry-run
```

## Reference

<!-- BEGIN:CLI:update -->
```text
Update exact dependency versions within `versionScheme` compatibility bounds and re-lock

Usage: scpm update [OPTIONS] [DEP]...

Arguments:
  [DEP]...  Mix automatic updates (`org::name`) and exact pins (`org::name:version`). Omit to update all

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --latest             Allow breaking/major updates beyond `versionScheme` compatibility bounds
      --json               Machine-readable JSON output (including errors)
      --pre                Include pre-release candidate versions (`-RC`, `-M`, `-alpha`, `-beta`)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
      --scheme <SCHEME>    Fallback when the current POM omits `info.versionScheme` (default `early-semver`) [possible values: early-semver, semver-spec, pvp, strict, always]
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --no-install         Edit manifests without re-locking or downloading artifacts
      --dry-run            Show planned updates without writing any files
  -h, --help               Print help
```
<!-- END:CLI:update -->
