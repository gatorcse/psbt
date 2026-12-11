# Environment Variables

## `scpm` variables

| Variable | Description |
|---|---|
| `SCPM_CONFIG` | Override path to the machine-local user config YAML file |
| `SCPM_CACHE_DIR` | Override root directory for scpm's own caches (`helpers/`, `aot/`, `daemons/`; default `<cache>/scpm`). Overridden per subdirectory by `SCPM_AOT_DIR` and `SCPM_DAEMON_DIR` |
| `SCPM_JAVA` | Explicit `java` executable path (highest priority; overrides `SCPM_JAVA_HOME`, `JAVA_HOME`, `PATH`) |
| `SCPM_JAVA_HOME` | Explicit JDK home directory (checked before `JAVA_HOME` and `PATH`) |
| `SCPM_NO_DAEMON` | Set to any non-empty value other than `"0"` to disable the shared compile daemon |
| `SCPM_DAEMON_DIR` | Override directory for shared daemon sockets, locks, metadata, and logs |
| `SCPM_DAEMON_HEAP` | Override daemon JVM `-Xmx` heap size (default `4g`, minimum `16m`; sets `SoftMaxHeapSize` to half) |
| `SCPM_WORKER_HEAP` | Override foreground compile-worker JVM `-Xmx` heap size (minimum `16m`) |
| `SCPM_WORKER_STACK` | Override compile-worker and daemon JVM `-Xss` thread stack size (default `8m`, minimum `256k`) |
| `SCPM_DAEMON_IDLE_SECS` | Idle timeout in seconds before a shared daemon shuts down (default `3600`) |
| `SCPM_NO_AOT` | Set to any non-empty value other than `"0"` to disable JDK 25+ Leyden AOT caching |
| `SCPM_AOT_DIR` | Override directory for Project Leyden `.aot` cache files (default `<cache>/scpm/aot`) |
| `SCPM_WORKER_JAR` | Development override for the `compile-worker` JAR (skips SHA-256 pin check; prints a notice) |
| `SCPM_TEST_RUNNER_JAR` | Development override for the `test-runner` JAR (skips SHA-256 pin check; prints a notice) |
| `SCPM_NO_TESTKIT_NOTICE` | Set to any non-empty value other than `"0"` to silence the `workspace:test` migration notice during installs and builds |

## Standard & third-party variables

| Variable | How `scpm` uses it |
|---|---|
| `CI` | When `"true"` (case-insensitive), implies `--frozen` installs and disables the shared compile daemon |
| `GITHUB_ACTIONS`, `GITHUB_WORKSPACE`, `GITHUB_STEP_SUMMARY` | Automatically enables GitHub Actions annotations and step summaries |
| `JAVA_HOME`, `PATH` | Fallback JDK discovery (minimum JDK 17) |
| `COURSIER_CACHE` | Override location of the shared Coursier artifact cache |
| `HTTPS_PROXY`, `HTTP_PROXY`, `NO_PROXY` | HTTP proxy settings when user-config `proxy:` is unset |
| `SSL_CERT_FILE` | Custom CA PEM bundle for HTTPS downloads and dependency resolution |
| `JAVA_TOOL_OPTIONS`, `_JAVA_OPTIONS`, `JDK_JAVA_OPTIONS` | Inspected to skip Leyden AOT if conflicting flags are set; stripped from the shared compile daemon |

::: info Ignored Foreign Variables
Other `COURSIER_*` / `CS_*` variables (including `COURSIER_CREDENTIALS`, `COURSIER_CONFIG_DIR`, `COURSIER_MIRRORS`, `COURSIER_EXTRA_MIRRORS`, `COURSIER_MAVEN_SETTINGS`, `CS_MAVEN_HOME`, `MAVEN_HOME`, and `SCALA_CLI_CONFIG`) are intentionally **ignored** during resolution and restore so builds stay reproducible. `scpm config explain` lists any that are detected.
:::
