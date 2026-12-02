# AI Agents & MCP

`scpm mcp` runs a **Model Context Protocol (MCP)** server over newline-delimited JSON-RPC on stdio, designed so coding agents can build, test, and inspect a Scala workspace without wasting tokens on noisy logs.

## Client configuration

Point your MCP-capable editor or agent harness at `scpm mcp` inside your workspace directory (or pass `-C /path/to/workspace`):

```json
{
  "mcpServers": {
    "scpm": {
      "command": "scpm",
      "args": ["mcp"]
    }
  }
}
```

`scpm mcp` uses the shared compile daemon when enabled (or keeps a warm foreground compile worker across calls) and supports `notifications/cancelled` plus `_meta.progressToken` progress notifications. Read-only tools execute concurrently while build actions serialize cleanly.

Supported MCP protocol versions: `2025-11-25`, `2025-06-18`, `2025-03-26`, `2024-11-05`.

## Tools (9 available)

| Tool | Inputs | Behavior |
|---|---|---|
| `compile` | `targets?: string[]`, `tests?: boolean`, `maxItems?: integer` (default `30`) | Compiles selected targets; omits green task lists, truncates long messages (`1500` chars), caps ranked diagnostics at `maxItems` |
| `test` | `targets?: string[]`, `suites?: string[]`, `tests?: string[]`, `timeoutSeconds?: integer`, `maxItems?: integer` | Compiles and runs tests; returns counts and capped failure details |
| `diagnostics` | `file?: string`, `offset?: integer`, `withActions?: boolean`, `maxItems?: integer` | Reads persisted diagnostics from `.scpm/out/*/fingerprint.diagnostics.json` without rebuilding (errors first, paged) |
| `ls` | `targets?: string[]` | Lists matching variants and directories |
| `graph` | `targets?: string[]` | Returns topological `order` and `edges` |
| `config` | `targets?: string[]` | Returns resolved variant configurations |
| `install` | `frozen?: boolean` | Installs/restores dependencies and returns `InstallSummary` |
| `why` | `artifact: string` (required), `targets?: string[]` | Explains why an artifact is on the host classpath |
| `classpath` | `target: string` (required), `kind?: compile\|runtime\|test-compile\|test-runtime` | Returns resolved classpath entries |

## Resources (2 available)

| URI | MIME type | Contents |
|---|---|---|
| `scpm://workspace` | `application/json` | Workspace variants (`ls` output) |
| `scpm://run/latest` | `application/x-ndjson` | Raw NDJSON event log from `.scpm/runs/latest.ndjson` |

::: info Not Yet Implemented in MCP
MCP write tools (`add_dependency`, `remove_dependency`, `update`, `outdated`) and MCP `prompts/*` are planned for Phase 2 and are not implemented yet.
:::
