# Build Server Protocol (BSP)

`scpm bsp` implements a narrow **BSP 2.1.0** server over stdio for IntelliJ IDEA, Metals v1, and other BSP clients.

## Setup

Run `--setup` once at the workspace root:

```bash
scpm bsp --setup
```

This writes `.bsp/scpm.json` using the exact `scpm` path you invoked (preserving shims or symlinks). Afterwards, open/import the directory as a BSP project in your editor.

- If `.bsp/scpm.json` already exists and wasn't created by `scpm`, `--setup` refuses to overwrite it unless you pass `--force`.
- A non-frozen `scpm install` only repairs `.bsp/scpm.json` if the recorded binary path disappeared or `scpm`'s version changed for the same binary.
- In IntelliJ IDEA without a root module, mark `.scpm/` as excluded once. Do not combine a BSP import with `scpm idea`.

## Target model

- Every variant exposes `<variant>` (for example `core@jvm-3`) and `<variant>:test` (when test source directories exist).
- Variants of a cross-built module other than its `ide.primary` variant are tagged `no-ide` so editors pick one primary target per content root.
- Compiles, tests, and runs share the exact same Rust/daemon pipeline as `scpm compile`, `scpm test`, and `scpm run`.

## Supported BSP methods

| Category | Methods |
|---|---|
| Lifecycle | `build/initialize`, `build/initialized`, `build/shutdown`, `build/exit`, `$/cancelRequest` |
| Queries | `workspace/buildTargets`, `workspace/reload`, `buildTarget/sources`, `buildTarget/resources`, `buildTarget/outputPaths`, `buildTarget/inverseSources`, `buildTarget/scalacOptions`, `buildTarget/javacOptions`, `buildTarget/dependencySources`, `buildTarget/dependencyModules`, `buildTarget/jvmRunEnvironment`, `buildTarget/jvmTestEnvironment`, `buildTarget/scalaMainClasses`, `buildTarget/scalaTestClasses` |
| Actions | `buildTarget/compile`, `buildTarget/test`, `buildTarget/run`, `buildTarget/cleanCache`, `debugSession/start` |
| Notifications | `build/taskStart`, `build/taskProgress`, `build/taskFinish`, `build/publishDiagnostics`, `build/logMessage`, `build/showMessage`, `buildTarget/didChange` |

## Debugging (`debugSession/start`)

`scpm bsp` advertises `debugProvider` for `scala` and `java` and sets `canDebug: true` on all build targets:
- Supports `scala-main-class`, `scala-test-suites`, `scala-test-suites-selection`, and `scala-attach-remote`.
- Pre-compiles the requested target(s), binds a local ephemeral DAP TCP listener (`tcp://127.0.0.1:<port>`), and speaks Debug Adapter Protocol (DAP) backed by a built-in JDWP client (breakpoints, stepping, threads, stack traces, local variables, `noDebug` execution, stdout/stderr streaming, and clean session teardown on `disconnect`/`terminate`/`build/shutdown`).

## Current limitations

- **No `jvmCompileClasspathProvider`**: `jvmCompileClasspathProvider` is `false`.
- **Expression evaluation in DAP**: `evaluate` / conditional breakpoints are not implemented yet; line breakpoints, stepping, threads, stack frames, and local variables are supported.
- **Live editor sessions**: verified automatically against BSP framing, `bsp4j` schemas, and live JDWP/DAP debug sessions; interactive GUI verification in IntelliJ and Metals sessions remains open for manual sign-off.
