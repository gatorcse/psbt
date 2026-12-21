# `scpk convert`

Convert a project or module layout without losing configuration or comments.

## Examples

```bash
# Move scpk.yaml and sources to modules/<name>/ and create scpk-workspace.yaml
scpk convert workspace

# Choose a custom module directory
scpk convert workspace --module-dir libs/core

# Extract shared test helpers from `core` (used via `workspace:test`) into `core-testkit`
scpk convert testkit core --dry-run
scpk convert testkit core
```

## Notes

- **`scpk convert workspace`**: Splits workspace-level keys (`catalog`, `repositories`, `toolchain`, `lock`, `presets`, `ide`) into `scpk-workspace.yaml`, keeping module name, variant IDs, and locks valid.
- **`scpk convert testkit`**: Creates a `<module>-testkit` module, moves shared test helpers/abstract suites to its `src/main/`, keeps concrete test suites in `<module>/src/test/`, and rewrites downstream `workspace:test` entries to `workspace:*`. On validation or installation failure, scpk attempts to undo the conversion and reports any [rollback conflicts](/guide/dependencies#rollback).

## Reference

<!-- BEGIN:CLI:convert -->
### `scpk convert --help`

```text
Convert a project to another layout

Usage: scpk convert [OPTIONS] <COMMAND>

Commands:
  workspace  Turn a single-module project into a workspace: the module moves to `modules/<name>` (its scpk.yaml and source directories) and the workspace settings move into a new scpk-workspace.yaml, comments included. The lock stays valid
  testkit    Extract shared test helpers from a module into a dedicated `<module>-testkit` module, replacing `workspace:test` dependencies with standard `workspace:*` dependencies
  help       Print this message or the help of the given subcommand(s)

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPK_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```

### `scpk convert workspace --help`

```text
Turn a single-module project into a workspace: the module moves to `modules/<name>` (its scpk.yaml and source directories) and the workspace settings move into a new scpk-workspace.yaml, comments included. The lock stays valid

Usage: scpk convert workspace [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --module-dir <DIR>   Where the module goes, relative to the root (default `modules/<name>`)
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPK_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:convert -->
