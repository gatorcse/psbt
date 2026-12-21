# Shared Daemon & AOT Caching

Starting a fresh JVM and warming up `scalac` / Zinc dominates small incremental Scala builds. `scpk` solves both with a **shared compile daemon** and **JDK 25+ Leyden AOT caching**.

## Shared compile daemon (Unix)

Outside CI, `scpk compile`, `scpk test`, `scpk run`, `scpk mcp`, and `scpk bsp` automatically connect to a shared compile daemon over a per-user Unix domain socket (`0700` directory).

One daemon is keyed by `(scpk binary stamp, JDK, worker classpath, JVM options, AOT enabled)`, so **multiple checkouts and git worktrees** using the same toolchain share a single warm Zinc JVM automatically.

### Defaults & lifecycle

- **Idle timeout**: exits automatically after `3600` seconds (`1` hour) of inactivity (`SCPK_DAEMON_IDLE_SECS`).
- **Heap & stack**: `-Xmx4g` with `-XX:+UseZGC` and `-XX:SoftMaxHeapSize=2g` (`SCPK_DAEMON_HEAP`, minimum `16m`) so idle heap memory is returned to the OS, and `-Xss8m` thread stack (`SCPK_WORKER_STACK`, minimum `256k`) for both the daemon and foreground compile workers.
- **Fallback**: if starting or connecting to the daemon fails, `scpk` falls back to a foreground worker (and writes a short `.failed` backoff marker for 5 minutes so repeated commands don't stall retrying).
- **CI**: always disabled in `scpk ci` and whenever `CI=true` is set.

### Managing daemons

```bash
scpk daemon ls             # show running daemons, PIDs, RSS, heap, and attached workspaces
scpk daemon top            # watch running daemons live (press q/Esc/Ctrl-C to exit, or pass --once)
scpk daemon logs --tail 50 # view logs from the most recently active daemon
scpk daemon stop           # graceful shutdown (waits up to 30s for active compiles)
scpk daemon stop --force   # cancel active compiles and stop immediately
```

Opt out for a single command with `--no-daemon`, or for a shell session with `SCPK_NO_DAEMON=1`. Override the socket/log directory with `SCPK_DAEMON_DIR` (useful for isolated tests or sandboxes).

::: info Platform Note
The shared daemon currently runs on Unix systems (macOS, Linux, BSD). On Windows, `scpk` runs a foreground compile worker instead.
:::

## Project Leyden AOT caching (JDK 25+)

When running on **JDK 25 or newer**, `scpk` automatically generates and uses Project Leyden ahead-of-time caches (`-XX:AOTCacheOutput` / `-XX:AOTCache`) for `compile-worker`.

The cache lives in `<cache>/scpk/aot/` (overridable via `SCPK_AOT_DIR`). If a cached archive becomes incompatible (or conflicting JVM flags like `-javaagent:` or `-Xshare:` are present), `scpk` invalidates the stale archive or skips AOT automatically.

To disable Leyden AOT caching explicitly:

```bash
export SCPK_NO_AOT=1
```
