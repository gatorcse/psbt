# `scpm doctor`

Run read-only diagnostics on your local toolchain, caches, shared compile daemons, and (when invoked inside a project) workspace configuration and credentials.

## Examples

```bash
scpm doctor
scpm doctor --json
```

## Checks

| Category | Check ID | What it checks |
|---|---|---|
| `jdk` | `jdk` | Detected JDK 17+ (`SCPM_JAVA`, `SCPM_JAVA_HOME`, `JAVA_HOME`, `PATH`) and host system (`release` file) |
| `jdk` | `jdk.arch` | Compile worker JDK matches the project JDK architecture |
| `jdk` | `aot` | JDK 25+ Project Leyden AOT availability (`SCPM_NO_AOT`, incompatible ambient JVM flags, archive count) |
| `jdk` | `jdk.toolchain` | Detected JDK major version matches configured `toolchain.jdk` |
| `cache` | `cache.coursier` | Coursier artifact cache readability / writability |
| `cache` | `cache.helpers` | Helper JAR cache health (`.jar` count, corrupt `.scpm-sha256` verdicts, leftover `.part` files) |
| `cache` | `cache.aot` | AOT cache health (`.aot` archive count, stale leftover `.aot.tmp-*` files) |
| `daemon` | `daemons` | Unresponsive compile daemons and recent startup failures |
| `workspace` | `workspace` | Workspace config validity (skipped cleanly outside a project) |
| `workspace` | `lockfile` | Presence and parseability of `scpm-lock.yaml` |
| `credentials` | `credentials` | Unset credential environment variables, missing credential files, proxy errors, and config clashes (secrets are never printed) |
| `ide` | `metals.scala3` | Scala 3 variants below the Metals v2 fast-navigation floor (`3.3.8+` LTS / `3.8.4+`) |

Exits `0` when there are warnings only (or all checks pass), and `1` if any check reports `error`. Under `--json`, stdout always contains a single valid JSON report document even when exiting `1`.

## Reference

<!-- BEGIN:CLI:doctor -->
```text
Check JDKs, Leyden AOT availability, caches, daemons, credentials, and workspace health

Usage: scpm doctor [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:doctor -->
