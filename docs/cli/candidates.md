# `scpk candidates`

List compatible releases for a declaration ID from [`scpk deps --json`](/cli/deps). Use this query when a bot might ignore the version suggested by [`outdated`](/cli/outdated).

```bash
scpk candidates "$id" --json
scpk candidates "$id" --release-dates --limit 5 --json
```

The command queries repository metadata for every Maven module sharing that pin, including cross-built variants. It rejects `-F` because a partial view could recommend an unavailable version. Separate pins for the same coordinate keep separate IDs. For a BOM-managed member use the BOM import's ID.

`modules` gives each current POM's compatibility rule and its source. `candidates` contains exact newer versions listed for every module and compatible under every rule. They are ordered newest first by Maven version, with ties sorted by spelling. As with `outdated`, prereleases require `--pre` unless the pin is already a prerelease. JDK and Android flavors stay separate.

An empty array means there is no common eligible version. Missing version listings, failed lookups or unavailable compatibility evidence produce an error. The query checks version lists and current POMs without downloading every candidate. Verify the selected files by applying a [guarded update](/cli/update#targeted-updates) in an isolated checkout using `id` and `current`.

With [minimum release age](/configuration/workspace#minimum-release-age) enabled, scpk skips candidates that are too young or lack required dates. Use `--release-dates` to request dates even with the policy disabled. Use `--limit 5` to stop after five eligible releases. A long history can otherwise require many POM checks.

`releasedAt` is the newest POM `Last-Modified` time across required Maven modules, expressed in UTC. It estimates publication time. It is null when dates were not requested or evidence is incomplete, including an exempt module that went unchecked. Repository errors stop the query.

## Reference

<!-- BEGIN:CLI:candidates -->
```text
List compatible releases for every consumer of one editable dependency

Usage: scpk candidates [OPTIONS] <ID>

Arguments:
  <ID>  Opaque declaration ID from `scpk deps --json`

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --pre                Include pre-release candidate versions
      --json               Machine-readable JSON output (including errors)
      --release-dates      Query version-specific POM Last-Modified dates even without a workspace age policy
      --limit <LIMIT>      Stop after this many eligible releases
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPK_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:candidates -->
