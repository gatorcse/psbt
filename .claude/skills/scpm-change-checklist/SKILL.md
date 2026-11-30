---
name: scpm-change-checklist
description: Use before committing, or before asking for review, on any scpm code change — especially one that changes a default, renames a key, file or flag, adds an error path or CLI option, or adds or re-gates tests. A self-review built from what fresh reviewers kept finding on this repo's PRs.
---

# Before review: what reviewers keep finding

1. **Sweep for drift.** For every term, default, file name, flag or resolver path you changed,
   search the whole tree for the old one: `git grep -nF --untracked -e '<old term>' -- ':/'` (`:/` is the repository root, wherever you run it) (that includes CLAUDE.md,
   `.claude/skills`, `schema/` and `scripts/`).
   Fix help text and notes, test names, headers and skip messages, design.md tables and "As
   implemented" sections, roadmap rows, and comments like "in M1" or "opt-in". Stale text was the
   most common review finding by far.
2. **No silent skips.** Guard a test's prerequisites with the `skip()` pattern from
   tests/resolver.rs, which panics when `CI` is set, never `eprintln!("skipping…"); return`.
   The older guards in tests/{compile,ide,install,bsp}.rs are known debt: don't copy them.
   When a default changes, run the tests that don't depend on it on the new default; don't pin
   them to the old behaviour.
3. **Prove each new test.** Undo the fix (keep the test) and watch the test fail, then restore
   it. A test that passes without the fix gets flagged. If it won't fail, it is testing a
   different path: say so, or find the right trigger.
4. **Error paths.**
   - Keep the error's variant when you wrap or move it, so a config error still exits 2 and the
     `--json` error kind is still right.
   - Help text names the file that actually holds the setting (in a single-module project,
     `scpm.yaml`, not `scpm-workspace.yaml`) and doesn't tell people to set what is already set.
   - With `--json`, stdout holds exactly one JSON document.
   - Notes pushed before an error are lost: put that context into the error itself.
5. **CI semantics.** `in_ci()` (`CI=true`) means frozen installs, no shared daemon and no IDE-file
   refresh. Check what your command does with `CI` set and unset (Jenkins and others don't set
   it).
6. **Platforms.** No `\\?\` paths handed to Java, no `/`-joined OS paths, and say what is
   `#[cfg(unix)]` only. Run release clippy when you gate code on `debug_assertions`.
7. **Timing.** Give wall-clock assertions at least three times the time they take on a 2-vCPU
   CI runner.
8. **Sibling PRs.** Before merging two PRs that touch the same area, test-merge them: each was
   only tested against the old main. `git merge-tree --write-tree <a> <b>` shows conflicts
   without touching anything; to build and test the result, merge in a scratch worktree
   (`git worktree add --detach <scratch> <a>`, then `git merge <b>` there) and run clippy and
   the tests in it.
9. **Workflows and scripts.** Changed `.github/` or `scripts/`? `jactionlint` and `shellcheck`
   are clean for what you touched (CI runs neither yet).
10. **Helper jars.** If `worker/` changed, did you re-pin with `scripts/helper-list.sh` in the
   same commit? (scpm-helper-jars skill.)
