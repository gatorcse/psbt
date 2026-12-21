# Configuring Java

`scpk` requires **JDK 17 or newer** to run its JVM helpers (`compile-worker` and `test-runner`; dependency locking and restore run in pure Rust and need no JDK). **JDK 25 or newer** is strongly recommended so `scpk` can use Project Leyden ahead-of-time (AOT) caching automatically.

## How `scpk` finds your JDK

`scpk` looks for a JDK in this order:

1. `SCPK_JAVA` — explicit path to a `java` executable
2. `SCPK_JAVA_HOME` — explicit JDK home directory
3. `JAVA_HOME` — standard JDK home directory
4. `PATH` — resolved to its enclosing JDK home

`scpk` reads the JDK home's `release` file (`OS_NAME` and `OS_ARCH`) to determine your host system. That ensures an `x86_64` JDK running under Rosetta on Apple Silicon resolves and restores `macos-x86_64` native JARs rather than `macos-aarch64` ones, and prevents mixing incompatible compile-worker and project JDK architectures.

## Workspace `toolchain.jdk`

You can record the expected JDK in `scpk-workspace.yaml` (or a single-module `scpk.yaml`):

```yaml
toolchain:
  jdk: temurin:25
```

Today, `toolchain.jdk` sets the default major version for:
- `lock.jdk` (POM profile activation when resolving dependencies)
- Module `release` targets (when `release:` is omitted on a module)
- IntelliJ `.idea/misc.xml` fallback when generating project files

It is also enforced against your active JDK:
- **Locally** (`scpk install`, `compile`, `test`, `run`): mismatches emit a warning pointing you to `mise` or `SCPK_JAVA_HOME` / `SCPK_JAVA`.
- **In CI / frozen mode** (`scpk install --frozen`, `compile --frozen`, `test --frozen`, `run --frozen`, and `scpk ci`): mismatches fail the command (and emit file-anchored GitHub Actions `::error` annotations under `scpk ci`).

The MCP `install`, `compile` and `test` tools apply the same major-version check. They return local warnings and fail on a mismatch when `CI=true`. The MCP `install` tool also enforces the requirement with `frozen: true`.

Installing the JDK itself is delegated to your toolchain manager (`mise`, SDKMAN!, Homebrew, etc.). Run `scpk doctor` to inspect your detected JDK, architecture parity, `toolchain.jdk` match, and Project Leyden AOT readiness.

## Targeting an older Java release (`release:`)

Even when compiling on a JDK 25 worker, individual modules can target an older bytecode/API release using `release:` in `scpk.yaml`:

```yaml
# modules/legacy-api/scpk.yaml
release: 17
```

`scpk` translates `release: 17` into:
- `--release 17` for `javac`
- `-java-output-version 17` for Scala 3
- `-release:17` for Scala 2

## JDK 25+ Project Leyden AOT caching

On **JDK 25 or newer**, `scpk` automatically trains and uses Project Leyden `.aot` archives (`-XX:AOTCacheOutput` / `-XX:AOTCache`) for `compile-worker`, cutting cold JVM startup latency noticeably.

- Cache directory: `<cache>/scpk/aot/` (override with `SCPK_AOT_DIR`)
- Opt out: set `SCPK_NO_AOT=1`
- Incompatible JVM flags (such as `-javaagent:` or `-Xshare:`) bypass AOT automatically.

See [Shared Daemon & AOT Caching](/guide/daemon) for details on daemon lifecycle and heap tuning.
