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
- Never run `mise trust`; use `MISE_TRUSTED_CONFIG_PATHS=$PWD/mise.toml mise exec -- <cmd>`.
- A private `SCPM_DAEMON_DIR`; kill only pids you started; stop any sbt server you start.
- Rebuild the worker jars before the Rust tests if `worker/` differs from what was built.
- Push only to your own branch, fast-forward only.
- Don't call the task-list or wrap-up tools (they belong to the main session).

## Bots and events
- CodeRabbit: fix its findings without replying; it resolves its threads itself. Reply only
  to disagree or to ask. Its "review in progress" comment needs nothing.
- Macroscope: reply in its threads and resolve them.
- Auto-fix events: compare the failing head with yours and ignore heads you already replaced.
  Classify the failure (a billing block, a Maven Central 429, a flake, or real) before changing
  code; rerun a job that failed for network reasons (`gh run rerun <id> --failed`).
- Don't poll CI with sleep loops: wait for the event. If you must wait on something, use the
  Monitor tool with an until-loop, or one background `gh pr checks N --watch`.

## Merging
- Merge only when the user says so, at the head that was reviewed and is green:
  `gh api -X PUT repos/gatorcse/scpm/pulls/N/merge-async -f merge_method=merge -f merge_action=direct_merge -f sha=<head>`,
  then `gh api repos/gatorcse/scpm/pulls/N/merge-async/<uuid>`. `gh pr merge`, update-branch and
  changing the base all refuse stacked PRs.
- Before `git checkout -B <branch>`, run `git worktree list`: if another worktree has that
  branch, work there.
- Merging main into a branch or restacking: never `git merge … || …`, search for `^<<<<<<<`
  before committing, and resolve conflicts keeping both sides' intent. Force-with-lease only
  during a restack, after the lower PR merged.
