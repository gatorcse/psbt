# `scpm update`

Re-resolve version ranges within their declared bounds, or with `--latest` bump exact, range, and catalog dependency specs in manifests to the latest available releases — including rewriting version ranges across major-version boundaries. When `--latest` edits a shared declaration (such as a catalog entry or a multi-variant module manifest), it selects the newest release available to every affected variant across the workspace, including consumers outside `-F`.

## Examples

```bash
scpm update
scpm update org.typelevel::cats-core
scpm update --latest --dry-run
```

## Reference

<!-- BEGIN:CLI:update -->
```text
Re-resolve version ranges within their declared bounds (or bump specs with `--latest`)

Usage: scpm update [OPTIONS] [SELECTOR]...

Arguments:
  [SELECTOR]...  Optional dependency coordinate selectors (`org::name`, `name`, `org::*`)

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --latest             Bump exact and catalog specs in manifests to the latest available release
      --dry-run            Show planned updates without modifying manifests or `scpm-lock.yaml`
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:update -->
