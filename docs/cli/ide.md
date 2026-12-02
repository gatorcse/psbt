# `scpm ide`

Generate IDE project files (`.metals/mbt.json` for Metals v2 or native `.idea/` files for IntelliJ IDEA) from the workspace configuration and `scpm-lock.yaml`.

See [Metals](/ide/metals) and [IntelliJ IDEA](/ide/intellij) for ownership rules and details.

## Examples

```bash
scpm ide metals
scpm ide metals --no-sources
scpm ide idea
scpm ide idea --force
```

## Reference

<!-- BEGIN:CLI:ide -->
### `scpm ide --help`

```text
Generate IDE project files from the workspace and the lockfile (installs first if the lock is stale). A non-frozen `scpm install` keeps generated files up to date

Usage: scpm ide [OPTIONS] <COMMAND>

Commands:
  metals  Write `.metals/mbt.json`, the build description Metals v2 reads
  idea    Write native IntelliJ project files in `.idea/`: one module per scpm module (its `ide.primary` variant), libraries, Scala SDKs and the project JDK
  help    Print this message or the help of the given subcommand(s)

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```

### `scpm ide metals --help`

```text
Write `.metals/mbt.json`, the build description Metals v2 reads

Usage: scpm ide metals [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --output <FILE>      Write the file here instead (e.g. `"$MBT_OUTPUT_FILE"` in a Metals `*.mbt.sh` importer script)
      --json               Machine-readable JSON output (including errors)
      --no-sources         Don't download missing sources jars; use only those already in the coursier cache
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
      --refresh-sources    Ask again for sources jars of modules recorded as publishing none
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --frozen             
  -h, --help               Print help
```

### `scpm ide idea --help`

```text
Write native IntelliJ project files in `.idea/`: one module per scpm module (its `ide.primary` variant), libraries, Scala SDKs and the project JDK

Usage: scpm ide idea [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --no-sources         Don't download missing sources jars; use only those already in the coursier cache
      --json               Machine-readable JSON output (including errors)
      --refresh-sources    Ask again for sources jars of modules recorded as publishing none
      --force              Also replace IntelliJ files that scpm didn't generate (by default they are left alone)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --frozen             
  -h, --help               Print help
```
<!-- END:CLI:ide -->
