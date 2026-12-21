# `scpk graph`

Print the workspace dependency graph in topological order, respecting `-F/--filter`.

## Examples

```bash
scpk graph
scpk graph --format dot | dot -Tsvg > graph.svg
scpk graph --format json
```

## Reference

<!-- BEGIN:CLI:graph -->
```text
Print the module graph

Usage: scpk graph [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --format <FORMAT>    [default: text] [possible values: text, json, dot]
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPK_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:graph -->
