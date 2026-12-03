# `scpm ide`

Generate IDE project files (`.metals/mbt.json` for Metals v2 or native `.idea/` files for IntelliJ IDEA) from the workspace configuration and `scpm-lock.yaml`.

See [Metals](/ide/metals) and [IntelliJ IDEA](/ide/intellij) for ownership rules and details.

## Examples

```bash
scpm ide metals
scpm ide metals --no-sources
scpm ide metals --write-importer
scpm ide launch app@jvm-3 --main com.example.Main
scpm ide launch app@jvm-3:test --suite "*MainSuite" --debug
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
  launch  Run or test a Metals v2 namespace (e.g. `app@jvm-3` or `app@jvm-3:test`)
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
      --write-importer     Also generate an executable `scpm.mbt.sh` Metals v2 importer script at the workspace root
      --force              With --write-importer: replace an existing `scpm.mbt.sh` that scpm didn't generate
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --no-sources         Don't download missing sources jars; use only those already in the coursier cache
      --refresh-sources    Ask again for sources jars of modules recorded as publishing none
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

### `scpm ide launch --help`

```text
Run or test a Metals v2 namespace (e.g. `app@jvm-3` or `app@jvm-3:test`)

Usage: scpm ide launch [OPTIONS] <NAMESPACE> [-- <ARGS>...]

Arguments:
  <NAMESPACE>  Namespace id (`<variant>` or `<variant>:test`)
  [ARGS]...    Arguments for a main class (after `--`)

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --main <MAIN>        Main class (main namespaces only; default: the module's `mainClass`)
      --json               Machine-readable JSON output (including errors)
      --suite <GLOB>       Only suites whose fully qualified name matches this glob (test namespaces only)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -t, --test <NAME>        Only test cases with this name (test namespaces only)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --timeout <SECS>     Kill a test JVM after this many seconds (0: never)
      --jvm-opt <OPT>      Extra JVM option passed to the launched JVM (repeatable)
      --debug[=<PORT>]     Start the JVM with a JDWP debug agent suspended on PORT (default 5005, or 0 for an ephemeral port)
      --print-command      Print the launch command after compiling instead of running it
      --frozen             
  -h, --help               Print help
```
<!-- END:CLI:ide -->
