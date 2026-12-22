# `scpk update`

Update exact dependency versions in module manifests, presets, and catalogs, then re-lock `scpk-lock.yaml`.

Automatic selection honors [minimum release age](/configuration/workspace#minimum-release-age), including with `--latest`. Exact pins and batches are checked when the lock is resolved. A manifest-only preview or `--no-install` edit does not certify that the eventual lock will pass.

With `-F`, only [module-owned versions](/guide/dependencies#which-version-will-change) can change. Omit the filter and use `--dry-run` to preview edits to shared versions and see all affected variants.

Mix exact pins and automatic updates in any order. A pin sets the requested version directly. With only pins, `--no-install` works offline. Repeated identical requests count once. Unmatched arguments, conflicting pins, and a pin plus an automatic request for the same declaration fail before any writes (exit 2). The short form `org:name` can also match `org::name`.

## Targeted updates

Use the opaque `id` and `current` from [`scpk deps --json`](/cli/deps) or [`scpk outdated --json`](/cli/outdated) to change one version owner. This keeps separate pins of the same coordinate independent. With a shared catalog pin, every consumer sees the change.

```bash
scpk update --id "$id" --from 2.12.0 --to 2.13.0 --dry-run --json
```

For a group of updates, pass a JSON array in a file relative to the invocation directory (after `-C`). For example, prepare all compatible suggestions and inspect the changes before applying them.

```bash
scpk outdated --json | jq -e '[.outdated[] | select(.compatible != null) |
  {id, from: .current, to: .compatible}] | select(length > 0)' > pins.json
scpk update --batch pins.json --dry-run --json
scpk update --batch pins.json --json
```

Each object must have exactly three string fields, `id`, `from` and `to`. Targeted pins are explicit. Do not mix them with coordinate arguments, `--latest`, `--pre` or `--scheme`. The same filter restrictions as ordinary updates apply. An unreadable or empty batch, unknown ID, changed old version, conflicting pin or invalid target fails before writing with exit code 2 and JSON error kind `usage`. Identical entries count once.

A successful batch re-locks once. If installation fails, scpk rolls back the edits. Use `--no-install` for offline manifest-only changes. Each reported change includes its owner ID.

The [v1 JSON contracts](/cli/#versioned-json-contracts) cover the batch input, previews and results. A preview, no-op or `--no-install` response omits `install`. The `schemeSource` of a targeted change is `pin`, so retain the original `outdated` evidence when explaining an automatic update.

## Compatibility

For each automatic update, scpk reads `info.versionScheme` from the **currently declared version's POM**. A literal `default` in a POM means `pvp`, as in the resolver. If the property is absent, scpk uses `--scheme` or, if omitted, `early-semver`. A shared version must satisfy every affected artifact's scheme. A failed lookup or an unrecognized scheme stops the update before writing. Use `--latest` to allow incompatible versions explicitly.

JSON changes include `versionScheme` and `schemeSource` (`pom`, `flag`, or `default`). A pin reports `pin`. If metadata is unavailable with `--latest`, scpk warns and reports `unavailable`. In those two cases `versionScheme` is null.

## Examples

```bash
scpk update
scpk update org.typelevel::cats-core
scpk update io.circe::circe-core --latest
scpk update org.typelevel::cats-core:2.13.0 io.circe::circe-core --dry-run
```

## Reference

<!-- BEGIN:CLI:update -->
```text
Update exact dependency versions within `versionScheme` compatibility bounds and re-lock

Usage: scpk update [OPTIONS] [DEP]...

Arguments:
  [DEP]...  Mix automatic updates (`org::name`) and exact pins (`org::name:version`). Omit to update all

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --id <ID>            Target one version owner from `scpk deps --json` (requires --from and --to)
      --from <FROM>        Expected current version of the targeted declaration
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPK_NO_DAEMON=1`; always the case in CI)
      --to <TO>            New exact version of the targeted declaration
      --batch <FILE>       Read a JSON array of {id, from, to} pins from a file relative to -C
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --latest             Allow breaking/major updates beyond `versionScheme` compatibility bounds
      --pre                Include pre-release candidate versions (`-RC`, `-M`, `-alpha`, `-beta`)
      --scheme <SCHEME>    Fallback when the current POM omits `info.versionScheme` (default `early-semver`) [possible values: early-semver, semver-spec, pvp, strict, always]
      --no-install         Edit manifests without re-locking or downloading artifacts
      --dry-run            Show planned updates without writing any files
  -h, --help               Print help
```
<!-- END:CLI:update -->
