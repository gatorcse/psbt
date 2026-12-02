# `scpm mcp`

Start a Model Context Protocol (MCP) server on stdio exposing compact build, test, diagnostics, graph, and classpath tools for AI coding agents.

See [AI Agents & MCP](/ide/mcp) for the full list of tools, resources, and client configuration.

## Reference

<!-- BEGIN:CLI:mcp -->
```text
Serve the Model Context Protocol on stdio for agents (keeps a compile worker warm)

Usage: scpm mcp [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:mcp -->
