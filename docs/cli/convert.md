# `scpm convert`

Convert a project or module layout without losing configuration or comments.

## Examples

```bash
# Move scpm.yaml and sources to modules/<name>/ and create scpm-workspace.yaml
scpm convert workspace

# Choose a custom module directory
scpm convert workspace --module-dir libs/core

# Extract shared test helpers from `core` (used via `workspace:test`) into `core-testkit`
scpm convert testkit core --dry-run
scpm convert testkit core
```

## Notes

- **`scpm convert workspace`**: Splits workspace-level keys (`catalog`, `repositories`, `toolchain`, `lock`, `presets`, `ide`) into `scpm-workspace.yaml`, keeping module name, variant IDs, and locks valid.
- **`scpm convert testkit`**: Creates a `<module>-testkit` module, moves shared test helpers/abstract suites to its `src/main/`, keeps concrete test suites in `<module>/src/test/`, and rewrites downstream `workspace:test` entries to `workspace:*`. On validation or installation failure, scpm attempts to undo the conversion and reports any [rollback conflicts](/guide/dependencies#rollback).

## Reference

<!-- BEGIN:CLI:convert -->
### `scpm convert --help`

```text
Convert a project to another layout

Usage: scpm convert [OPTIONS] <COMMAND>

Commands:
  workspace  Turn a single-module project into a workspace: the module moves to `modules/<name>` (its scpm.yaml and source directories) and the workspace settings move into a new scpm-workspace.yaml, comments included. The lock stays valid
  testkit    Extract shared test helpers from a module into a dedicated `<module>-testkit` module, replacing `workspace:test` dependencies with standard `workspace:*` dependencies
  help       Print this message or the help of the given subcommand(s)

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```

### `scpm convert workspace --help`

```text
Turn a single-module project into a workspace: the module moves to `modules/<name>` (its scpm.yaml and source directories) and the workspace settings move into a new scpm-workspace.yaml, comments included. The lock stays valid

Usage: scpm convert workspace [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --module-dir <DIR>   Where the module goes, relative to the root (default `modules/<name>`)
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:convert -->
