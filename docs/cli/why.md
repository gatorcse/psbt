# `scpm why`

Explain why a dependency artifact is present on the classpath (`org::name`, `org:name_3`, or `name`), querying the resolver sidecar's dependency graph (or `cs` under `SCPM_RESOLVER=cs`).

## Examples

```bash
scpm why munit
scpm why org.typelevel::cats-core -F api
scpm why io.netty:netty-transport-native-epoll --system linux-x86_64
```

## Reference

<!-- BEGIN:CLI:why -->
```text
Explain why an artifact is on the classpath (`org::name`, `org:name_3` or `name`)

Usage: scpm why [OPTIONS] <ARTIFACT>

Arguments:
  <ARTIFACT>  

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --system <SYSTEM>    Explain this system's classpath instead of the host system's
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:why -->
