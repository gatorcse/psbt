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

## Tools

| Tool | Inputs | Behavior |
|---|---|---|
| `compile` | `targets?: string[]`, `tests?: boolean`, `maxItems?: integer` | Compiles selected targets; omits green task lists, truncates long messages (`1500` chars), caps ranked diagnostics at `maxItems` |
| `test` | `targets?: string[]`, `suites?: string[]`, `tests?: string[]`, `frameworkArgs?: string[]`, `suiteParallelism?: integer` (1–2147483647), `timeoutSeconds?: integer`, `maxItems?: integer` | Compiles and runs tests; returns counts and capped failure details |
| `diagnostics` | `file?: string`, `offset?: integer`, `withActions?: boolean`, `maxItems?: integer` | Reads `fingerprint.diagnostics.json` and `test-fingerprint.diagnostics.json` under `.scpm/out/<variant>/` for current variants, including failed compiles. Hides cached test diagnostics as soon as the last test source is removed. Pages by severity (errors first), file, position, task, code and message without rebuilding. |
| `ls` | `targets?: string[]` | Lists matching variants and directories |
| `graph` | `targets?: string[]` | Returns topological `order` and `edges` |
| `config` | `targets?: string[]` | Returns resolved variant configurations |
| `install` | `frozen?: boolean` | Restores dependencies and returns `InstallSummary`. See [JDK checks and IDE updates](#jdk-checks-and-ide-updates). |
| `why` | `artifact: string` (required), `targets?: string[]` | Explains why an artifact is on the host classpath |
| `classpath` | `target: string` (required), `kind?: compile\|runtime\|test-compile\|test-runtime` | Returns resolved classpath entries |
| `add_dependency` | `dependencies: string[]` (required), `targets?: string[]`, `scope?: compile\|provided\|runtime\|test\|plugin`, `catalog?: string`, `variant?: string`, `noInstall?: boolean`, `dryRun?: boolean` | Adds dependencies to module manifests/catalogs (comment-preserving, rollback-safe) and re-locks |
| `remove_dependency` | `dependencies: string[]` (required), `targets?: string[]`, `scope?: compile\|provided\|runtime\|test\|plugin`, `variant?: string`, `pruneCatalog?: boolean`, `noInstall?: boolean`, `dryRun?: boolean` | Removes dependencies from module manifests (optionally pruning unused catalog entries) and re-locks |
| `eject` | `dependencies: string[]` (required), `targets?: string[]`, `scope?: compile\|provided\|runtime\|test\|plugin`, `noInstall?: boolean`, `dryRun?: boolean` | [Pins direct catalog references locally](/cli/eject). Supply `targets` for a multi-module workspace and `scope` when ambiguous. |
| `update` | `dependencies?: string[]`, `targets?: string[]`, `latest?: boolean`, `pre?: boolean`, `scheme?: early-semver\|semver-spec\|pvp\|strict\|always`, `noInstall?: boolean`, `dryRun?: boolean` | Updates exact dependency versions (compatible by default; `latest` may cross `versionScheme` bounds) and re-locks unless `noInstall` or `dryRun` |
| `outdated` | `dependencies?: string[]`, `targets?: string[]`, `pre?: boolean`, `scheme?: early-semver\|semver-spec\|pvp\|strict\|always` | Lists outdated dependencies with compatible (`versionScheme`) and latest versions |

`maxItems` defaults to 30. Pass `frameworkArgs` to `test` as an array of strings, one per framework argument. For example, `{"frameworkArgs":["-o","*pattern*"],"suiteParallelism":2}` passes two arguments to the framework and runs up to two suites concurrently per test JVM. Omit `suiteParallelism` to keep the module’s `testParallelism`.

The `update` tool accepts automatic coordinates and exact pins together, for example `["org.typelevel::cats-core:2.13.0", "io.circe::circe-core"]`. Both `update` and `outdated` follow the [CLI compatibility rules](/cli/update#compatibility). The published POM scheme wins, followed by `scheme`, then `early-semver`. Check `schemeSource` in each result. Failed POM lookups block compatible updates and leave compatibility unavailable in `outdated`.

### JDK checks and IDE updates

By default, `install`, `compile` and `test` can update `scpm-lock.yaml`. If the project sets [`toolchain.jdk`](/guide/java), a missing JDK or a different major version produces a warning. Tasks that need Java still require a working JDK.

After a successful non-frozen install, including the one that prepares a build, scpm refreshes IDE files it manages, including `.metals/mbt.json`, IntelliJ project files under `.idea/` and `.bsp/scpm.json`. The tool result includes JDK and refresh warnings in `warnings`, repository notices in `notices` and test dependency guidance in `notes` when applicable.

With `CI=true`, all three tools check the configured JDK major before checking for a missing or stale lockfile. Either problem fails the operation. The lockfile and IDE files stay unchanged. The `install` tool also supports `frozen: true` for this behavior outside CI.

## Tool errors

When `result.isError` is true, read `result.structuredContent.error.kind` and `.message`. These follow the [CLI error contract](/cli/#json-error-envelope), including `error.diagnostics` for configuration failures. The text content contains the same JSON. Clients that previously read a string at `structuredContent.error` should now read `structuredContent.error.message`.

An executed compile or test can return `isError: false` with `structuredContent.ok: false`. Inspect the task problems, diagnostics and test failures. Invalid JSON-RPC requests still use the protocol's top-level `error.code` and `error.message`.

## Resources (2 available)

| URI | MIME type | Contents |
|---|---|---|
| `scpm://workspace` | `application/json` | Workspace variants (`ls` output) |
| `scpm://run/latest` | `application/x-ndjson` | Raw NDJSON event log from `.scpm/runs/latest.ndjson` |

::: info Not Yet Implemented in MCP
MCP `prompts/*` are planned for a future release and are not implemented yet.
:::
