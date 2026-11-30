# scpm

A Scala build tool: a Rust CLI (`crates/scpm`) plus JVM helpers built with sbt 2 in `worker/`
(compile worker, test runner, resolver sidecar). Design: `docs/design.md`; plan: `docs/roadmap.md`.

Skills in `.claude/skills/` hold the details: `scpm-dev-loop` (building and testing),
`scpm-helper-jars` (worker/ and helper jar pins), `scpm-change-checklist` (self-review before a
PR) and `scpm-pr-workflow` (reviews, bots, merging).

## Every session and subagent

- **Shell:** zsh with `noclobber`. Overwrite with `>|`, and quote glob arguments
  (`--include='*.rs'`, `'README*'`). macOS has no `timeout`, and `sed` is BSD (`sed -i ''`, no
  `\s`). Pass multi-word arguments as arrays. For multi-line edits prefer the Edit tool; a
  script that replaces text must re-read the file after `cargo fmt` has reflowed it.
- **Tools:** never run `mise trust`. Prefix commands with
  `MISE_TRUSTED_CONFIG_PATHS=$PWD/mise.toml mise exec -- <cmd>`. Run tests with
  `cargo nextest run` as CI does (fall back to `cargo test` where nextest isn't installed; doc
  tests need `cargo test --doc`). Before pushing a change to `.github/` run `jactionlint`, and to
  a shell script `shellcheck`.
- **Worker jars:** after changing `worker/`, rebuild before the Rust tests, from the repository
  root: `MISE_TRUSTED_CONFIG_PATHS=$PWD/mise.toml mise exec -- sh -c 'cd worker && sbt --server -batch "package; resolver/stage"'`
  (`--server` runs sbt in the foreground, so no server is left behind). Re-pin with
  `scripts/helper-list.sh` in the same commit.
- **Processes:** other agents run scpm daemons on this machine. Use a private
  `SCPM_DAEMON_DIR`, kill only pids you started, and stop sbt servers you start.
- **Git:** commit or push only when asked; never merge a PR without the user's say-so; never
  push a `v*` tag or publish a release without the user's explicit yes.
- **GitHub:** every PR body, comment, review and reply you post ends with
  `🤖 Generated with [Claude Code](https://claude.com/claude-code)`.
