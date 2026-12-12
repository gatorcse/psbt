# Shared Daemon & AOT Caching

Starting a fresh JVM and warming up `scalac` / Zinc dominates small incremental Scala builds. `scpm` solves both with a **shared compile daemon** and **JDK 25+ Leyden AOT caching**.

## Shared compile daemon (Unix)

Outside CI, `scpm compile`, `scpm test`, `scpm run`, `scpm mcp`, and `scpm bsp` automatically connect to a shared compile daemon over a per-user Unix domain socket (`0700` directory).

One daemon is keyed by `(scpm binary stamp, JDK, worker classpath, JVM options, AOT enabled)`, so **multiple checkouts and git worktrees** using the same toolchain share a single warm Zinc JVM automatically.

### Defaults & lifecycle

- **Idle timeout**: exits automatically after `3600` seconds (`1` hour) of inactivity (`SCPM_DAEMON_IDLE_SECS`).
- **Heap & stack**: `-Xmx4g` with `-XX:+UseZGC` and `-XX:SoftMaxHeapSize=2g` (`SCPM_DAEMON_HEAP`, minimum `16m`) so idle heap memory is returned to the OS, and `-Xss8m` thread stack (`SCPM_WORKER_STACK`, minimum `256k`) for both the daemon and foreground compile workers.
- **Fallback**: if starting or connecting to the daemon fails, `scpm` falls back to a foreground worker (and writes a short `.failed` backoff marker for 5 minutes so repeated commands don't stall retrying).
- **CI**: always disabled in `scpm ci` and whenever `CI=true` is set.

### Managing daemons

```bash
scpm daemon ls             # show running daemons, PIDs, RSS, heap, and attached workspaces
scpm daemon top            # watch running daemons live (press q/Esc/Ctrl-C to exit, or pass --once)
scpm daemon logs --tail 50 # view logs from the most recently active daemon
scpm daemon stop           # graceful shutdown (waits up to 30s for active compiles)
scpm daemon stop --force   # cancel active compiles and stop immediately
```

Opt out for a single command with `--no-daemon`, or for a shell session with `SCPM_NO_DAEMON=1`. Override the socket/log directory with `SCPM_DAEMON_DIR` (useful for isolated tests or sandboxes).

::: info Platform Note
The shared daemon currently runs on Unix systems (macOS, Linux, BSD). On Windows, `scpm` runs a foreground compile worker instead.
:::

## Project Leyden AOT caching (JDK 25+)

When running on **JDK 25 or newer**, `scpm` automatically generates and uses Project Leyden ahead-of-time caches (`-XX:AOTCacheOutput` / `-XX:AOTCache`) for `compile-worker`.

The cache lives in `<cache>/scpm/aot/` (overridable via `SCPM_AOT_DIR`). If a cached archive becomes incompatible (or conflicting JVM flags like `-javaagent:` or `-Xshare:` are present), `scpm` invalidates the stale archive or skips AOT automatically.

To disable Leyden AOT caching explicitly:

```bash
export SCPM_NO_AOT=1
```
