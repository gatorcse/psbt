# `scpk install`

Lock stale variants into `scpk-lock.yaml` in pure Rust using `rustier` and restore locked artifacts into the shared Coursier cache over HTTP/2.

When [minimum release age](/configuration/workspace#minimum-release-age) is enabled, a newly resolved classpath must meet the policy before scpk writes the lock. Restoring a current lock does not query dates.

Use [`--lock-graphs`](../guide/lockfile.md#offline-dependency-explanations) once to capture dependency paths in a v2 lock. Later installs keep the format automatically.

## Examples

```bash
# Lock stale variants and restore host system JARs
scpk install

# Fail if scpk-lock.yaml is missing or stale (default when CI=true)
scpk install --frozen

# Re-verify cached JAR SHA-256 digests and re-fetch mismatches
scpk install --verify

# Also restore artifacts for another system (or all locked systems)
scpk install --system linux-x86_64
scpk install --all-systems
```

## Notes

- A non-frozen `scpk install` upgrades older default system sets and refreshes owned/enabled IDE files (`.metals/mbt.json`, `.idea/`, `.bsp/scpk.json`) using cached sources JARs only.

## Reference

<!-- BEGIN:CLI:install -->
```text
Lock stale variants and restore every locked artifact into the coursier cache

Usage: scpk install [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --lock-graphs        Create or migrate to a v2 lock with dependency graphs for offline explanations
      --frozen             Fail if the lockfile is out of date instead of updating it (default when CI=true)
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPK_NO_DAEMON=1`; always the case in CI)
      --verify             Re-hash cached artifacts against the lock and re-download any that don't match
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --system <SYSTEM>    Also restore these systems' files (e.g. `linux-x86_64`), besides the host system's
      --all-systems        Restore every system's files, not just the host system's
      --reset-systems      Lock for scpk's current default system set, replacing the one the lock's header recorded (only when `lock.systems` is unset)
  -h, --help               Print help
```
<!-- END:CLI:install -->
