# Build Server Protocol (BSP)

`scpk bsp` implements a narrow **BSP 2.1.0** server over stdio for IntelliJ IDEA, Metals v1, and other BSP clients.

## Setup

Run `scpk ide bsp` once at the workspace root:

```bash
scpk ide bsp
```

This writes `.bsp/scpk.json` using the exact `scpk` path you invoked (preserving shims or symlinks). Afterwards, open/import the directory as a BSP project in your editor.

- If `.bsp/scpk.json` already exists and wasn't created by `scpk`, `scpk ide bsp` refuses to overwrite it unless you pass `--force`.
- A non-frozen `scpk install` only repairs `.bsp/scpk.json` if the recorded binary path disappeared or `scpk`'s version changed for the same binary.
- In IntelliJ IDEA without a root module, mark `.scpk/` as excluded once. Do not combine a BSP import with `scpk ide idea`.

## Target model

- Every variant exposes `<variant>` (for example `core@jvm-3`) and `<variant>:test` (when test source directories exist).
- Variants of a cross-built module other than its `ide.primary` variant are tagged `no-ide` so editors pick one primary target per content root.
- Compiles, tests, and runs share the exact same Rust/daemon pipeline as `scpk compile`, `scpk test`, and `scpk run`.

## Supported BSP methods

| Category | Methods |
|---|---|
| Lifecycle | `build/initialize`, `build/initialized`, `build/shutdown`, `build/exit`, `$/cancelRequest` |
| Queries | `workspace/buildTargets`, `workspace/reload`, `buildTarget/sources`, `buildTarget/resources`, `buildTarget/outputPaths`, `buildTarget/inverseSources`, `buildTarget/scalacOptions`, `buildTarget/javacOptions`, `buildTarget/dependencySources`, `buildTarget/dependencyModules`, `buildTarget/jvmRunEnvironment`, `buildTarget/jvmTestEnvironment`, `buildTarget/scalaMainClasses`, `buildTarget/scalaTestClasses` |
| Actions | `buildTarget/compile`, `buildTarget/test`, `buildTarget/run`, `debugSession/start`, `buildTarget/cleanCache` |
| Notifications | `build/taskStart`, `build/taskProgress`, `build/taskFinish`, `build/publishDiagnostics`, `build/logMessage`, `build/showMessage`, `buildTarget/didChange` |

## Debugging (`debugSession/start`)

`scpk bsp` advertises `debugProvider` (`["scala", "java"]`) and `canDebug: true`, and handles `debugSession/start` via [`scala-debug-adapter`](https://github.com/scalacenter/scala-debug-adapter) for:
- `scala-main-class`
- `scala-test-suites` and `scala-test-suites-selection`
- `scala-attach-remote`

`scala-debug-adapter`, `scala-expression-compiler`, and `scala-debug-decoder` artifacts are resolved on demand into your Coursier cache when starting a debug session.

## Current limitations

- **No `jvmCompileClasspathProvider`**: `jvmCompileClasspathProvider` is `false`.
- **Live editor sessions**: verified against `bsp4j 2.1.1` strict message validation and automated DAP socket tests (`launch`, `test`, `attach`); interactive verification inside live IntelliJ IDEA and Metals GUI sessions remains manual.
