# Compiling, Testing & Running

## Compiling (`scpm compile`)

`scpm compile` ensures `scpm-lock.yaml` is installed (updating it if stale unless `--frozen` or `CI=true`), then compiles variants in topological dependency order:

```bash
scpm compile                 # compile all main sources
scpm compile --tests         # also compile test sources
scpm compile core@jvm-3      # compile a specific variant (and its upstream deps)
```

### Zero-JVM no-op detection

Before touching a JVM, `scpm` computes a SHA-256 fingerprint for each variant from:
- Resolved Scala & Java options, release target, compiler plugins, and SemanticDB setting
- Upstream variant fingerprints
- Exact source, resource, and dependency JAR contents/hashes

If the fingerprint and output directories match the previous successful build (`.scpm/out/<variant>/fingerprint.json`), `scpm` skips the variant in Rust without launching or messaging a JVM.

### Incremental compilation with Zinc

Changed variants compile via Zinc `2.1.0` inside `compile-worker` (running on the shared daemon outside CI, or in a foreground worker with `--no-daemon` / `CI=true`). Outputs go to:

- `.scpm/out/<variant>/classes`
- `.scpm/out/<variant>/test-classes`
- `.scpm/out/<variant>/analysis.zip`

### Code & resource generators (`generators:`)

Modules can declare out-of-process `generators:` in `scpm.yaml` using either external `run:` commands or locked Maven/Coursier `tool:` dependencies (resolved into `scpm-lock.yaml` `boot:` and warmed with JDK 25+ Leyden AOT caching). Before compiling a module or any downstream `workspace:*` dependent, `scpm` hashes `inputs`, generator config, locked tool/upstream JARs, and upstream resources in Rust:

- When inputs are unchanged (unless `cache: false`), generators are skipped in Rust without launching any generator command or tool JVM.
- When inputs change, outputs are written to a staging directory (`${outDir}`) and atomically synced into `.scpm/gen/<module>/<gen>/` (or `.scpm/gen/<module>/@<variant>/<gen>/` with `perVariant: true`), pruning deleted outputs and automatically updating `.metals/mbt.json`, `.idea/`, and BSP targets.

## Testing (`scpm test`)

`scpm test` compiles main and test sources, links Scala.js and Scala Native test binaries when needed, and runs each selected variant's tests in a **forked runner** with the module directory as its working directory (plain-Java `test-runner` for JVM, or `TestAdapter` via Node.js / native binary for JS and Native):

```bash
scpm test                              # run all tests across the workspace
scpm test core -t "parses semver"      # run tests with a specific test name
scpm test --suite "*LockfileSuite"     # filter suites by glob (repeatable)
scpm test --timeout 120                # kill a variant's test JVM after 120s (default: 1800s; 0 disables)
```

### Supported test frameworks

The plain-Java `test-runner` discovers and runs any `sbt.testing.Framework` on the test classpath without dragging a Scala version onto it. Auto-detected frameworks:

- MUnit (`munit.Framework`)
- ScalaTest (`org.scalatest.tools.Framework`)
- Weaver (`weaver.framework.CatsEffect`)
- ZIO Test (`zio.test.sbt.ZTestFramework`)
- uTest (`utest.runner.Framework`)
- Specs2 (`org.specs2.runner.Specs2Framework`)
- ScalaCheck (`org.scalacheck.ScalaCheckFramework`)
- JUnit 4 via `junit-interface` (`com.novocode.junit.JUnitFramework`)

JUnit XML reports are written to `.scpm/out/<variant>/test-reports/junit.xml`. If `--suite` or `-t/--test` is specified and matches zero executed tests, `scpm test` exits with a failure.

## Running (`scpm run`)

`scpm run` compiles the target variant and its runtime dependencies, links Scala.js (`node`) or Scala Native (`clang++`) executables when targeting `js` or `native` (cached by input fingerprint), shuts down any foreground compile worker handle, and executes `java`, `node <main.js>`, or the native binary (via `exec` on Unix) in **your current working directory** (not the module directory and not `-C`'s directory), passing stdout/stderr/exit code directly through:

```bash
scpm run app -- --port 8080
scpm run app@jvm-2.13 --main com.example.Worker -- --once
scpm run app@js-3 -- --flag
scpm run app@native-3 -- --flag
```

In a single-module project (or a workspace with one module and one variant), `<target>` may be omitted:

```bash
scpm run -- arg1 arg2
```

JVM flags (`jvmOptions:`) and environment variables (`env:`) configured on the module or variant apply to `scpm run`, `scpm test`, and `scpm console`.

## Interactive REPL (`scpm console`)

`scpm console` compiles a JVM Scala variant (and its upstream workspace dependencies), shuts down any foreground compile worker handle, and launches an interactive Scala REPL (`dotty.tools.repl.Main` for Scala 3, `scala.tools.nsc.MainGenericRunner` for Scala 2) in **your current working directory** with the variant's `scalacOptions`, compiler plugins, and release target:

```bash
scpm console                      # single-module, single-variant project
scpm console app                  # multi-module workspace
scpm console util@jvm-2.13        # specific cross-built variant
scpm console app --tests          # include test classes, test resources, and testDependencies
scpm console app -- -color:never  # pass extra arguments to the Scala REPL
```

Java-only variants (`scala: none`) cannot start a Scala REPL.
