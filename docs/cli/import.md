# `scpm import`

Import an existing project from another build tool (currently sbt) into `scpm-workspace.yaml` and `scpm.yaml` files.

## Examples

```bash
scpm import sbt --dry-run
scpm import sbt
scpm import sbt ../legacy-sbt-repo --output .
```

## Reference

<!-- BEGIN:CLI:import -->
### `scpm import --help`

```text
Import an existing project from another build tool

Usage: scpm import [OPTIONS] <COMMAND>

Commands:
  sbt   Import an sbt project (`build.sbt`, `project/plugins.sbt`, `project/*.scala`) into `scpm-workspace.yaml` and `scpm.yaml` manifests
  help  Print this message or the help of the given subcommand(s)

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```

### `scpm import sbt --help`

```text
Import an sbt project (`build.sbt`, `project/plugins.sbt`, `project/*.scala`) into `scpm-workspace.yaml` and `scpm.yaml` manifests

Usage: scpm import sbt [OPTIONS] [PATH]

Arguments:
  [PATH]  Path to the sbt project directory (default `.`) [default: .]

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --dry-run            Preview planned files and warnings without modifying the output directory (validation uses temporary storage)
      --force              Overwrite existing `scpm.yaml` / `scpm-workspace.yaml` files
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
      --output <DIR>       Write generated manifests into DIR instead of the sbt project root
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:import -->
