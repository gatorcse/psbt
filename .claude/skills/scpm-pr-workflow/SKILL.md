---
name: scpm-pr-workflow
description: Use when opening, reviewing, restacking or merging scpm PRs on gatorcse/scpm, when handling Auto-fix CI, conflict or review-comment events, and when writing the brief for a reviewer, fixer or babysitter subagent. Holds the user's standing rules for this repo and the subagent brief that otherwise gets retyped.
---

# PR workflow on gatorcse/scpm

## Review
- Each PR is reviewed by fresh subagents, round after round, until one says LGTM. Then post a
  review-log comment on the PR: rounds, findings and fixes, what was checked.
- A reviewer works in its own scratch worktree
  (`git fetch origin pull/N/head:<scratch-branch>`, then `git worktree add <scratch> <scratch-branch>`),
  never the author's checkout. It is read-only, posts nothing unless asked to, reports
  blocker / should-fix / nit with a concrete failure scenario, and checks whether the PR's tests
  printed "skipping:".

## Every subagent brief includes
A subagent working in an older branch's worktree may not get CLAUDE.md or these skills, so the
brief repeats what matters:
- Never run `mise trust`; use `MISE_TRUSTED_CONFIG_PATHS=$PWD/mise.toml mise exec -- <cmd>`.
- A private `SCPM_DAEMON_DIR`; kill only pids you started; stop any sbt server you start.
- Rebuild the worker jars before the Rust tests if `worker/` differs from what was built.
- Push only to your own branch, fast-forward only.
- Don't call the task-list or wrap-up tools (they belong to the main session).

## Attribution
Commits end with the `Co-Authored-By` trailer the session gives. Everything posted on GitHub
(PR bodies, comments, review bodies, inline review comments, thread replies, edits of them)
ends with `🤖 Generated with [Claude Code](https://claude.com/claude-code)`; a subagent that
posts gets the same line in its brief.

## Bots and events
- CodeRabbit: fix its findings without replying; it resolves its threads itself. Reply only
  to disagree or to ask. Its "review in progress" comment needs nothing.
- Macroscope: reply in its threads and resolve them.
- Auto-fix events: compare the failing head with yours and ignore heads you already replaced.
  Classify the failure (a billing block, a Maven Central 429, a flake, or real) before changing
  code; rerun a job that failed for network reasons (`gh run rerun <id> --failed`).
- To wait for CI before a merge the user asked for, run one background
  `gh pr checks N --repo gatorcse/scpm --watch`; otherwise wait for the Auto-fix event.

## Merging
- Merge only when the user says so, at the head that was reviewed and is green:
  `gh api -X PUT repos/gatorcse/scpm/pulls/N/merge-async -f merge_method=merge -f merge_action=direct_merge -f sha=<head>`.
  Then check `gh api repos/gatorcse/scpm/pulls/N/merge-async/<uuid>` until its `status` is no
  longer `pending`, and report a failure. `gh pr merge`, update-branch and changing the base all
  refuse stacked PRs.
- Merging a stacked PR also merges the open PRs below it in the stack: before the request, list
  every PR it includes, and make sure the user approved each one, at its reviewed, green head.
- Before `git checkout -B <branch>`, run `git worktree list`: if another worktree has that
  branch, work there.
- Merging main into a branch: never `git merge … || …`, search for `^<<<<<<<` before
  committing, and resolve conflicts keeping both sides' intent.
- Stacked PRs: keep a lower PR's fixes on its own branch until it merges; don't carry them into
  the upper branches first. Then restack each upper PR as one commit onto the new lower head,
  diffing from where the upper branch left the lower one: the newest commit on the lower
  branch's first-parent history that the upper branch contains. (A diff from the lower head
  would revert fixes the upper branch never got; `git merge-base` can pick an older base when
  main was merged into both.)
  `base=$(git rev-list --first-parent <old lower head> | while read c; do git merge-base --is-ancestor "$c" <old upper head> && { echo "$c"; break; }; done)`,
  then `git diff --binary "$base" <old upper head> | git apply -3`. If the upper branch merged
  main since, main's changes are in that diff too: resolve a conflict by keeping both main's
  change (already on the new lower head) and the upper branch's own edit on top of it. Run `git apply --check` first; it fails
  the whole patch on a file the new lower head no longer has (main deleted it in both), so
  re-run with `--exclude=<path>` for each such path.
  Push with `git push --atomic --force-with-lease=<branch>:<old sha> …` (in zsh, build the lease
  arguments as an array). Force-with-lease only during a restack. `gh stack rebase` replays this
  repo's merge history badly.
