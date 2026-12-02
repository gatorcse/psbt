# `scpm schema`

Print the JSON Schema (draft `2020-12`) for one of `scpm`'s configuration files to stdout.

## Examples

```bash
mkdir -p schema
scpm schema workspace > schema/workspace.json
scpm schema module > schema/module.json
scpm schema single-module > schema/single-module.json
scpm schema user-config > schema/user-config.json
```

## Reference

<!-- BEGIN:CLI:schema -->
```text
Print the JSON Schema of a configuration file

Usage: scpm schema [OPTIONS] <FILE>

Arguments:
  <FILE>
          Possible values:
          - workspace
          - module
          - single-module: A single-module project's `scpm.yaml`: module and workspace keys
          - user-config:   The user config with machine-local settings (design §5.9)

Options:
  -C, --dir <DIR>
          Run as if started in this directory

      --json
          Machine-readable JSON output (including errors)

      --no-daemon
          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)

  -F, --filter <SELECTOR>
          Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`

  -h, --help
          Print help (see a summary with '-h')
```
<!-- END:CLI:schema -->
