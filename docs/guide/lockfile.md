# Lockfile & Multi-System Installs

`scpm-lock.yaml` (`lockfileVersion: 2`) pins the exact dependency graph, SHA-256 digests, and compiler boot jars for your entire workspace across operating systems and CPU architectures.

## How resolution and restore are split

`scpm` separates **locking** from **restoring**:

1. **Locking** runs only when `scpm-lock.yaml` is missing or stale (for example after changing dependencies, Scala version, catalogs, BOMs, repositories, or `lock.*` settings). It invokes the JVM **resolver sidecar** (Coursier `2.1.27`), writes `scpm-lock.yaml`, and tracks each variant's `inputsHash`.
2. **Restoring** runs in **pure Rust** over HTTP/2 directly into the shared Coursier cache, checking every downloaded JAR against the lockfile's `sha256` and byte `size`. When the lock is current, **no JVM or `cs` binary is needed to restore dependencies**.

::: tip Local vs. CI Behavior
- Locally, `scpm compile`, `scpm test`, and `scpm run` automatically run a non-frozen install if the lock is stale, printing what changed.
- Under `CI=true` or `--frozen`, a missing or stale lockfile is a hard error naming the stale variants.
:::

## Universal multi-system locking

By default, the resolver sidecar locks every variant across **five standard systems** in one pass:

- `linux-aarch64`
- `linux-x86_64`
- `macos-aarch64`
- `macos-x86_64`
- `windows-x86_64`

(`windows-aarch64` is also a known system and can be added via `lock.systems`.)

When restoring locally, `scpm install` downloads only the artifacts needed for your **host system**—detected from your project JDK's `release` file (`OS_NAME` and `OS_ARCH`), so an `x86_64` JDK running under Rosetta on Apple Silicon correctly gets `macos-x86_64` natives.

To narrow or expand the locked systems in `scpm-workspace.yaml` (or single-module `scpm.yaml`):

```yaml
lock:
  systems:
    - linux-x86_64
    - macos-aarch64
    - windows-aarch64
  jdk: 25
```

If an older lockfile recorded an earlier default system set and `lock.systems` is unset, a non-frozen `scpm install` (or `scpm install --reset-systems`) upgrades it to the current default set.

## Native classifier mappings

Libraries such as Netty and LWJGL publish platform-specific native JARs via Maven classifiers. The resolver sidecar applies a built-in native mapping table automatically for:

- `io.netty:netty-transport-native-epoll` (`>= 4.1.0.Final`)
- `io.netty:netty-transport-native-kqueue` (`>= 4.1.11.Final`)
- `io.netty:netty-transport-native-io_uring` (`>= 4.2.0.Final`)
- `org.lwjgl:lwjgl` and `lwjgl-{glfw,jemalloc,openal,opengl,stb}` (`>= 3.3.0`)

You can override or add mappings in two places:
- **Direct dependency** (`natives:`): replaces the built-in mapping for that coordinate (`natives: {}` disables it).
- **Transitive dependencies** (`lock.nativeClassifiers` in workspace config): overrides mappings for dependencies you don't declare directly.

```yaml
lock:
  nativeClassifiers:
    - module: com.example:native-lib
      natives:
        linux-x86_64: linux-x86_64
        macos-aarch64: osx-aarch64
```

## Useful install & inspection commands

```bash
# Restore only host files, failing if lockfile is stale
scpm install --frozen

# Re-hash cached JARs against scpm-lock.yaml and re-fetch corrupted entries
scpm install --verify

# Pre-populate cache for another OS/arch (e.g., building a Docker image)
scpm install --system linux-x86_64
scpm install --all-systems

# Inspect why an artifact is on the classpath (supports --system)
scpm why cats-effect
scpm why io.netty:netty-transport-native-epoll --system linux-x86_64

# Print the resolved classpath for a variant
scpm classpath core@jvm-3 --kind test-runtime
```

## Coursier CLI fallback (`SCPM_RESOLVER=cs`)

If needed, `SCPM_RESOLVER=cs` falls back to invoking a local `cs` binary (overridable with `SCPM_CS`). This fallback is limited to a single system (`linux-x86_64` by default) and does not apply native classifier mappings or cross-system `scpm why --system`.
