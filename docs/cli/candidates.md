# `scpk candidates`

List compatible releases for a declaration ID from [`scpk deps --json`](/cli/deps). Use this query when a bot might ignore the version suggested by [`outdated`](/cli/outdated).

```bash
scpk candidates "$id" --json
```

The command queries repository metadata for every Maven module sharing that pin, including cross-built variants. It rejects `-F` because a partial view could recommend an unavailable version. Separate pins for the same coordinate keep separate IDs. For a BOM-managed member use the BOM import's ID.

`modules` gives each current POM's compatibility rule and its source. `candidates` contains exact newer versions listed for every module and compatible under every rule. They are ordered newest first by Maven version, with ties sorted by spelling. As with `outdated`, prereleases require `--pre` unless the pin is already a prerelease. JDK and Android flavors stay separate.

An empty array means there is no common eligible version. Missing version listings, failed lookups or unavailable compatibility evidence produce an error. The query checks version lists and current POMs without downloading every candidate. Verify the selected files by applying a [guarded update](/cli/update#targeted-updates) in an isolated checkout using `id` and `current`.

`releasedAt` is null when the release time is unknown. The current resolver supplies no per-release dates. Clients enforcing a cooldown should skip undated candidates unless they have independent evidence for every module. Use the newest date among those modules.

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
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPK_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:candidates -->
