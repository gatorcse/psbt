# `scpm daemon`

Inspect, tail logs from, or stop shared Unix compile daemons.

## Examples

```bash
scpm daemon ls
scpm daemon top
scpm daemon logs --tail 50
scpm daemon stop
scpm daemon stop --force
```

## Notes

- Shared compile daemons are Unix-only today (Windows runs foreground workers).
- `scpm daemon top` polls running daemons (use `--once` or `--json` for non-interactive snapshots).

## Reference

<!-- BEGIN:CLI:daemon -->
### `scpm daemon --help`

```text
Manage the shared compile daemon

Usage: scpm daemon [OPTIONS] <COMMAND>

Commands:
  ls    List running daemons
  stop  Stop every running daemon (waiting up to 30 s for active compiles)
  logs  Print the log of the most recently active daemon
  top   Monitor running daemons (snapshot when piped or `--once`)
  help  Print this message or the help of the given subcommand(s)

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```

### `scpm daemon ls --help`

```text
List running daemons

Usage: scpm daemon ls [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```

### `scpm daemon top --help`

```text
Monitor running daemons (snapshot when piped or `--once`)

Usage: scpm daemon top [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --interval <SECS>    Refresh interval in seconds for the interactive view [default: 1]
      --json               Machine-readable JSON output (including errors)
      --once               Print one snapshot and exit
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```

### `scpm daemon stop --help`

```text
Stop every running daemon (waiting up to 30 s for active compiles)

Usage: scpm daemon stop [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --force              Cancel active compiles instead of waiting for them
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```

### `scpm daemon logs --help`

```text
Print the log of the most recently active daemon

Usage: scpm daemon logs [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --tail <N>           Only the last N lines
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:daemon -->
