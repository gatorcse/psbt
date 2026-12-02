# IDEs & Agents

`scpm` integrates with Scala editors and AI coding agents without requiring you to maintain duplicate build definitions.

## Choose an IDE integration

| Editor | Mode | Command | Output | Best for |
|---|---|---|---|---|
| **Metals v2** | Native MBT JSON | `scpm ide metals` | `.metals/mbt.json` | Metals v2 (`main-v2` / `v2.0+`), fast zero-BSP import |
| **IntelliJ IDEA** | Native `.idea/` files | `scpm idea` (or `scpm ide idea`) | `.idea/` | Native IntelliJ indexing & compile into `.scpm/idea-out/` |
| **Metals v1 / IntelliJ BSP / Bloop alternatives** | BSP 2.1.0 server | `scpm bsp --setup` | `.bsp/scpm.json` | Compiling, testing, and running via `scpm` on the shared daemon |

::: warning Don't Mix BSP and Native `.idea/` in IntelliJ
Choose **either** `scpm idea` (native `.idea/` files) **or** `scpm bsp --setup` (BSP import) in IntelliJ. `scpm bsp --setup` warns if `scpm idea` files are already present.
:::

## How automatic refresh works

Whenever you run a non-frozen `scpm install` (or a local `compile`, `test`, or `run` that updates the lockfile), `scpm` refreshes generated IDE files that it still owns—using **only cached sources JARs** so normal installs never stall downloading sources:

- To opt a repository in automatically via `scpm-workspace.yaml` (or single-module `scpm.yaml`):
  ```yaml
  ide:
    metals: true     # keep .metals/mbt.json updated
    idea: true       # keep .idea/ updated
    semanticdb: true # emit SemanticDB (for Metals v1 over BSP)
  ```
- Ownership checks protect hand-edited `.bsp/scpm.json` and `.idea/` files, as well as `.metals/mbt.json` when no explicit `ide.metals: true` is set or when a Metals `*.mbt.*` importer script exists. Note that setting `ide.metals: true` explicitly overwrites `.metals/mbt.json` on non-frozen installs even if it was hand-edited (unless an importer script is present).

## AI Agents & MCP

`scpm mcp` runs a Model Context Protocol (MCP) server over stdio with 9 compact read/build tools (`compile`, `test`, `diagnostics`, `ls`, `graph`, `config`, `install`, `why`, `classpath`) and 2 workspace/run resources. See [AI Agents & MCP](/ide/mcp).
