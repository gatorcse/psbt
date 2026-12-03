# `scpm daemon`

Inspect, tail logs from, or stop shared Unix compile daemons.

## Examples

```bash
scpm daemon ls
scpm daemon top
scpm daemon top --once
scpm daemon top --json
scpm daemon logs --tail 50
scpm daemon stop
scpm daemon stop --force
```

## Notes

- Shared compile daemons are Unix-only today (Windows runs foreground workers).
- `scpm daemon top` refreshes live in interactive terminals (press `q` or `Ctrl-C` to exit) and emits a single snapshot automatically when stdout is not a TTY, with `--once`, or with `--json`.

## Reference

<!-- BEGIN:CLI:daemon -->
### `scpm daemon --help`

```text
Manage the shared compile daemon

Usage: scpm daemon [OPTIONS] <COMMAND>

Commands:
  ls    List running daemons
  top   Live monitoring view of running compile daemons
  stop  Stop every running daemon (waiting up to 30 s for active compiles)
  logs  Print the log of the most recently active daemon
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
Live monitoring view of running compile daemons

Usage: scpm daemon top [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --interval <MS>      Refresh interval in milliseconds [default: 1000]
      --json               Machine-readable JSON output (including errors)
      --once               Print a single snapshot and exit instead of refreshing continuously (automatic when stdout is not a TTY or with `--json`)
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
