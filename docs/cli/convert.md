# `scpm convert`

Convert a single-module project into a multi-module workspace without invalidating `scpm-lock.yaml`.

## Examples

```bash
# Move scpm.yaml and sources to modules/<name>/ and create scpm-workspace.yaml
scpm convert workspace

# Choose a custom module directory
scpm convert workspace --module-dir libs/core
```

## Notes

- Workspace-level keys (such as `catalog`, `repositories`, `toolchain`, `lock`, `presets`, `ide`) are split into `scpm-workspace.yaml`, preserving comments where possible.
- Module name and variant IDs stay unchanged so existing locks and build outputs remain valid.
- Rolls back cleanly on any error.

## Reference

<!-- BEGIN:CLI:convert -->
### `scpm convert --help`

```text
Convert a project to another layout

Usage: scpm convert [OPTIONS] <COMMAND>

Commands:
  workspace  Turn a single-module project into a workspace: the module moves to `modules/<name>` (its scpm.yaml and source directories) and the workspace settings move into a new scpm-workspace.yaml, comments included. The lock stays valid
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
