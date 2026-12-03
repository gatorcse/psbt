# `scpm ide`

Generate IDE project files (`.metals/mbt.json` for Metals v2 or native `.idea/` files for IntelliJ IDEA) from the workspace configuration and `scpm-lock.yaml`.

See [Metals](/ide/metals) and [IntelliJ IDEA](/ide/intellij) for ownership rules and details.

## Examples

```bash
scpm ide metals
scpm ide metals --no-sources
scpm ide metals --write-importer
scpm ide launch app@jvm-3 --mode run -- hello
scpm ide launch app@jvm-3:test --mode test-debug --debug-port 5005 --print-command --json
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
  metals  Write `.metals/mbt.json`, the build description Metals v2 reads (or `scpm.mbt.sh` with `--write-importer`)
  launch  Compile, run, test, or debug a Metals v2 MBT namespace (run/debug launcher bridge)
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
Write `.metals/mbt.json`, the build description Metals v2 reads (or `scpm.mbt.sh` with `--write-importer`)

Usage: scpm ide metals [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --output <FILE>      Write the file here instead (e.g. `"$MBT_OUTPUT_FILE"` in a Metals `*.mbt.sh` importer script)
      --json               Machine-readable JSON output (including errors)
      --write-importer     Write an executable `scpm.mbt.sh` Metals v2 script importer instead of `.metals/mbt.json`
      --force              With `--write-importer`: replace an existing `scpm.mbt.sh` that scpm didn't generate
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --no-sources         Don't download missing sources jars; use only those already in the coursier cache
      --refresh-sources    Ask again for sources jars of modules recorded as publishing none
      --frozen             
  -h, --help               Print help
```

### `scpm ide launch --help`

```text
Compile, run, test, or debug a Metals v2 MBT namespace (run/debug launcher bridge)

Usage: scpm ide launch [OPTIONS] <NAMESPACE> [-- <ARGS>...]

Arguments:
  <NAMESPACE>  MBT namespace id (`core@jvm-3`, `core@jvm-3:test`, or `mbt://namespace/core@jvm-3`)
  [ARGS]...    Arguments for the program (after `--`)

Options:
  -C, --dir <DIR>           Run as if started in this directory
      --mode <MODE>         Action to perform (default: `test` for `:test` namespaces, `run` otherwise; upgrades to `debug`/`test-debug` when a debug flag is passed) [possible values: compile, run, debug, test, test-debug]
      --json                Machine-readable JSON output (including errors)
      --main <MAIN>         Main class to run or debug (default: the variant's `mainClass`)
      --no-daemon           Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
      --suite <GLOB>        Only test suites matching this glob (repeatable)
  -F, --filter <SELECTOR>   Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -t, --test <NAME>         Only test cases with this name (repeatable)
      --jvm-opt <OPT>       Extra JVM option (repeatable), e.g. `--jvm-opt=-Xmx2g`
      --env <KEY=VALUE>     Extra environment variable (`KEY=VALUE`, repeatable)
      --debug-port <PORT>   Listen for JDWP on `127.0.0.1:<PORT>` (use 0 for an ephemeral port)
      --debug-agent <FLAG>  Explicit JDWP agent flag (e.g. `-agentlib:jdwp=transport=dt_socket,server=y,suspend=y,quiet=n`)
      --print-command       Print the launch command plan (or JSON with `--json`) without executing it
      --frozen              
  -h, --help                Print help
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
