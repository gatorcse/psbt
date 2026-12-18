# `scpm dedupe`

Collapse divergent dependency versions across workspace declarations and evicted direct dependencies to a single unified exact version (respecting `versionScheme` compatibility unless `--force` is passed), then re-lock.

With `-F`, only [module-owned versions](/guide/dependencies#which-version-will-change) can change. Omit the filter and use `--dry-run` to preview edits to shared versions and see all affected variants.

When one version covers multiple Scala artifacts, scpm checks repository metadata for the proposed version on every artifact it would change. For a single artifact, scpm checks metadata if dependency resolution did not confirm the proposed version. These checks also run with `--no-install`.

Each version being upgraded follows the [update compatibility rules](/cli/update#compatibility). A published `info.versionScheme` takes precedence over `--scheme`, with `early-semver` as the default. Changes and conflicts report the scheme and its source. If the current version's metadata cannot be verified, dedupe stops unless you explicitly pass `--force`.

## Examples

```bash
scpm dedupe
scpm dedupe --check
scpm dedupe org.typelevel::cats-core --dry-run
```

## Reference

<!-- BEGIN:CLI:dedupe -->
```text
Collapse divergent dependency versions across workspace declarations and evicted dependencies

Usage: scpm dedupe [OPTIONS] [DEP]...

Arguments:
  [DEP]...  Specific coordinates to deduplicate; default: all

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --force              Unify even across versions that violate `versionScheme` compatibility
      --check              Report divergent versions without modifying files (exits 1 if duplicates exist)
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
      --scheme <SCHEME>    Fallback when the current POM omits `info.versionScheme` (default `early-semver`) [possible values: early-semver, semver-spec, pvp, strict, always]
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --no-install         Edit manifests without re-locking or downloading artifacts
      --dry-run            Show planned changes without writing any files
  -h, --help               Print help
```
<!-- END:CLI:dedupe -->
