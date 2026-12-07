# `scpm ide`

Generate IDE project files and connection configurations (`.metals/mbt.json` for Metals v2, `.bsp/scpm.json` for BSP clients, or native `.idea/` files for IntelliJ IDEA).

See [Metals](/ide/metals), [Build Server Protocol (BSP)](/ide/bsp), and [IntelliJ IDEA](/ide/intellij) for ownership rules and details.

## Examples

```bash
scpm ide metals-v2
scpm ide metals-v2 --no-sources
scpm ide metals-v2 --write-importer
scpm ide bsp
scpm ide bsp --force
scpm ide idea
scpm ide idea --force
```

## Reference

<!-- BEGIN:CLI:ide -->
### `scpm ide --help`

```text
Set up IDE integration (Metals v2, BSP, or native IntelliJ `.idea/` files). A non-frozen `scpm install` keeps generated files up to date

Usage: scpm ide [OPTIONS] <COMMAND>

Commands:
  metals-v2  Write `.metals/mbt.json`, the build description Metals v2 reads
  bsp        Write `.bsp/scpm.json` (pointing at this scpm binary), so Metals v1, IntelliJ BSP, and other BSP clients find `scpm`. A non-frozen `scpm install` keeps it up to date afterwards
  idea       Write native IntelliJ project files in `.idea/`: one module per scpm module (its `ide.primary` variant), libraries, Scala SDKs and the project JDK
  help       Print this message or the help of the given subcommand(s)

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```

### `scpm ide metals-v2 --help`

```text
Write `.metals/mbt.json`, the build description Metals v2 reads

Usage: scpm ide metals-v2 [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --output <FILE>      Write the file here instead (e.g. `"$MBT_OUTPUT_FILE"` in a Metals `*.mbt.sh` importer script)
      --json               Machine-readable JSON output (including errors)
      --write-importer     Also generate an executable `scpm.mbt.sh` Metals v2 importer script at the workspace root
      --force              With --write-importer: replace an existing `scpm.mbt.sh` that scpm didn't generate
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --no-sources         Don't download missing sources jars; use only those already in the coursier cache
      --refresh-sources    Ask again for sources jars of modules recorded as publishing none
      --frozen             
  -h, --help               Print help
```

### `scpm ide bsp --help`

```text
Write `.bsp/scpm.json` (pointing at this scpm binary), so Metals v1, IntelliJ BSP, and other BSP clients find `scpm`. A non-frozen `scpm install` keeps it up to date afterwards

Usage: scpm ide bsp [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --force              Replace a `.bsp/scpm.json` that scpm didn't write
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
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
