# Configuring Java

`scpm` requires **JDK 17 or newer** to run its JVM helpers (`compile-worker` and `test-runner`; dependency locking and restore run in pure Rust and need no JDK). **JDK 25 or newer** is strongly recommended so `scpm` can use Project Leyden ahead-of-time (AOT) caching automatically.

## How `scpm` finds your JDK

`scpm` looks for a JDK in this order:

1. `SCPM_JAVA` — explicit path to a `java` executable
2. `SCPM_JAVA_HOME` — explicit JDK home directory
3. `JAVA_HOME` — standard JDK home directory
4. `PATH` — resolved to its enclosing JDK home

`scpm` reads the JDK home's `release` file (`OS_NAME` and `OS_ARCH`) to determine your host system. That ensures an `x86_64` JDK running under Rosetta on Apple Silicon resolves and restores `macos-x86_64` native JARs rather than `macos-aarch64` ones, and prevents mixing incompatible compile-worker and project JDK architectures.

## Workspace `toolchain.jdk`

You can record the expected JDK in `scpm-workspace.yaml` (or a single-module `scpm.yaml`):

```yaml
toolchain:
  jdk: temurin:25
```

Today, `toolchain.jdk` sets the default major version for:
- `lock.jdk` (POM profile activation when resolving dependencies)
- Module `release` targets (when `release:` is omitted on a module)
- IntelliJ `.idea/misc.xml` fallback when generating project files

It is also enforced against your active JDK:
- **Locally** (`scpm install`, `compile`, `test`, `run`): mismatches emit a warning pointing you to `mise` or `SCPM_JAVA_HOME` / `SCPM_JAVA`.
- **In CI / frozen mode** (`scpm install --frozen`, `compile --frozen`, `test --frozen`, `run --frozen`, and `scpm ci`): mismatches fail the command (and emit file-anchored GitHub Actions `::error` annotations under `scpm ci`).

The MCP `install`, `compile` and `test` tools apply the same major-version check. They return local warnings and fail on a mismatch when `CI=true`. The MCP `install` tool also enforces the requirement with `frozen: true`.

Installing the JDK itself is delegated to your toolchain manager (`mise`, SDKMAN!, Homebrew, etc.). Run `scpm doctor` to inspect your detected JDK, architecture parity, `toolchain.jdk` match, and Project Leyden AOT readiness.

## Targeting an older Java release (`release:`)

Even when compiling on a JDK 25 worker, individual modules can target an older bytecode/API release using `release:` in `scpm.yaml`:

```yaml
# modules/legacy-api/scpm.yaml
release: 17
```

`scpm` translates `release: 17` into:
- `--release 17` for `javac`
- `-java-output-version 17` for Scala 3
- `-release:17` for Scala 2

## JDK 25+ Project Leyden AOT caching

On **JDK 25 or newer**, `scpm` automatically trains and uses Project Leyden `.aot` archives (`-XX:AOTCacheOutput` / `-XX:AOTCache`) for `compile-worker`, cutting cold JVM startup latency noticeably.

- Cache directory: `<cache>/scpm/aot/` (override with `SCPM_AOT_DIR`)
- Opt out: set `SCPM_NO_AOT=1`
- Incompatible JVM flags (such as `-javaagent:` or `-Xshare:`) bypass AOT automatically.

See [Shared Daemon & AOT Caching](/guide/daemon) for details on daemon lifecycle and heap tuning.
