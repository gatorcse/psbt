# `scpk config`

Print the resolved configuration of selected variants (after preset and variant overlay merging), or run `scpk config explain` to inspect machine-local credentials, mirrors, proxies, and ignored foreign tool configs.

With [root includes](/configuration/workspace#include), `scpk config explain` lists each delegated file and its keys. The JSON `include` map is omitted when all settings are inline.

For variants that [use named settings](/configuration/module#use), `scpk config --json` and the MCP `config` tool include `settingSources`. Each selected key maps to a list of `file` and `key` pairs from the module or variant selection through any intermediate groups to the original definition. Variants without selections omit this field.

## Examples

```bash
# Print resolved YAML for all variants (or pass targets / -F)
scpk config
scpk config core@jvm-3 --json

# Inspect credentials, mirrors, proxies, and ignored ~/.m2 / coursier / scala-cli settings
scpk config explain
```

## Reference

<!-- BEGIN:CLI:config -->
### `scpk config --help`

```text
Print the resolved configuration of modules or variants

Usage: scpk config [OPTIONS] [TARGETS]...
       scpk config <COMMAND>

Commands:
  explain  Show delegated workspace files and keys, the source of each repository's credentials, mirror and proxy, and which settings of other tools are ignored
  help     Print this message or the help of the given subcommand(s)

Arguments:
  [TARGETS]...  Module names or variant ids; shorthand for `-F`

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPK_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```

### `scpk config explain --help`

```text
Show delegated workspace files and keys, the source of each repository's credentials, mirror and proxy, and which settings of other tools are ignored

Usage: scpk config explain [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPK_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:config -->
