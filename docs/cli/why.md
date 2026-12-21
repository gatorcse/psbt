# `scpk why`

Explain why a dependency artifact is present on the classpath (`org::name`, `org:name_3`, or `name`). For a system recorded in a v2 lock, scpk reads paths from the locked test runtime graph. For v1 or a system outside the lock that can use the common classpath, it asks `rustier` to reconstruct them and may need Maven metadata.

Use `--offline` to require a current [v2 lock](../guide/lockfile.md#offline-dependency-explanations). This skips installation, downloads and resolution, even when the cache is empty.

## Examples

```bash
scpk why munit
scpk why --offline munit
scpk why org.typelevel::cats-core -F api
scpk why io.netty:netty-transport-native-epoll --system linux-x86_64
```

## Reference

<!-- BEGIN:CLI:why -->
```text
Explain why an artifact is on the classpath (`org::name`, `org:name_3` or `name`)

Usage: scpk why [OPTIONS] <ARTIFACT>

Arguments:
  <ARTIFACT>  

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --offline            Require current locked graphs. Never resolve, download or update the lock
      --json               Machine-readable JSON output (including errors)
      --system <SYSTEM>    Explain this system's classpath instead of the host system's
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPK_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:why -->
