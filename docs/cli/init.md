# `scpm init`

Initialize a new single-module project, start a multi-module workspace with `--workspace`, or add a library module inside an existing workspace. Works completely offline and never overwrites existing files.

## Examples

```bash
# Single-module project in ./hello (Scala 3.9.0, munit 1.2.1)
scpm init hello

# Multi-module workspace with scpm-workspace.yaml and modules/app
scpm init my-repo --workspace

# Add a library module inside an existing workspace
scpm init modules/core --scala 3.9.0
```

## Notes

- Inside an existing workspace, `DIR` must match the `modules:` globs in `scpm-workspace.yaml`.
- `--scala` refuses `2.12.*` and Scala `3.0`–`3.2` because the generated `munit 1.2.1` test suite requires Scala `>= 3.3` or `2.13`.
- Automatically appends `.scpm/` to `.gitignore` if absent. If `.gitignore` is a symbolic link, scpm leaves it untouched and warns you to check the ignore rules.

## Reference

<!-- BEGIN:CLI:init -->
```text
Start a single-module project (or with --workspace, a workspace with one app module), or add a module to the workspace around DIR. Never overwrites a file; needs no network

Usage: scpm init [OPTIONS] [DIR]

Arguments:
  [DIR]  The directory to initialize (created if missing). Inside a workspace, it becomes a new library module, and the workspace's `modules:` must match it [default: .]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --name <NAME>        The module's name: default `app` in a new workspace, else the directory's name
      --json               Machine-readable JSON output (including errors)
      --scala <VERSION>    A full Scala version, e.g. `2.13.18`: the new project's or workspace's (default `3.9.0`), or the new module's own
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
      --workspace          Start a workspace (`scpm-workspace.yaml` and the module in `modules/<name>`) instead of a single-module project
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:init -->
