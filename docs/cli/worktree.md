# `scpk worktree`

Manage git worktrees with copy-on-write seeding of `.scpk/out/` build outputs and portable Zinc analysis so the first compile in a new worktree can run incrementally when a sibling worktree has reusable outputs.

## Examples

```bash
scpk worktree add ../feat-branch -b feat
scpk worktree prune --dry-run
scpk worktree prune
```

## Reference

<!-- BEGIN:CLI:worktree -->
### `scpk worktree --help`

```text
Manage git worktrees with copy-on-write seeding of `.scpk/out/` build outputs

Usage: scpk worktree [OPTIONS] <COMMAND>

Commands:
  add    Create a git worktree and copy-on-write seed `.scpk/out/` from the nearest sibling worktree
  prune  Prune stale git worktrees, scpk worktree metadata, and stale daemon workspace entries
  help   Print this message or the help of the given subcommand(s)

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPK_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```

### `scpk worktree add --help`

```text
Create a git worktree and copy-on-write seed `.scpk/out/` from the nearest sibling worktree

Usage: scpk worktree add [OPTIONS] <PATH> [BRANCH]

Arguments:
  <PATH>    Path where the new worktree will be created
  [BRANCH]  Existing branch or commit to check out

Options:
  -b <NEW_BRANCH>          Create a new branch at the starting point
  -C, --dir <DIR>          Run as if started in this directory
  -B <BRANCH>              Create or reset a branch at the starting point
      --json               Machine-readable JSON output (including errors)
      --detach             Detach HEAD in the new worktree
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPK_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --no-seed            Do not seed `.scpk/out/` from an existing worktree
      --from <WORKTREE>    Seed `.scpk/out/` from this worktree instead of auto-selecting the nearest one
  -h, --help               Print help
```

### `scpk worktree prune --help`

```text
Prune stale git worktrees, scpk worktree metadata, and stale daemon workspace entries

Usage: scpk worktree prune [OPTIONS]

Options:
  -C, --dir <DIR>          Run as if started in this directory
  -n, --dry-run            Report what would be pruned without removing anything
      --json               Machine-readable JSON output (including errors)
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPK_NO_DAEMON=1`; always the case in CI)
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
  -h, --help               Print help
```
<!-- END:CLI:worktree -->
