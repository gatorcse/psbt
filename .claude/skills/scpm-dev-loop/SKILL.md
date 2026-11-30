---
name: scpm-dev-loop
description: Use before building, testing or running anything in the scpm repo (cargo build/test/clippy/fmt, sbt in worker/, regenerating schema/*.json, running the scpm binary against a scratch workspace) and when reading a local test failure (429s, flakes, "skipping:" lines). Covers mise in fresh worktrees, the helper jars the Rust tests need, and which failures are environmental.
---

# scpm dev loop

Tools come from `mise.toml` (Rust with rustfmt and clippy, Java 25, coursier, sbt 2); run them
through the `mise exec` prefix in CLAUDE.md.

## Commands
- Before pushing: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
  `cargo nextest run --no-fail-fast` (as CI does; each test in its own process) and
  `cargo test --doc`. Without nextest, `cargo test --no-fail-fast` covers both.
  Add `cargo clippy --release --all-targets -- -D warnings` when you touched `cfg` or test gating
  (debug-only code turns into dead code in release).
- Run long suites in the background, writing to a new file in the scratchpad with `>|`
  (zsh has noclobber). Never read an older log as the new result.
- Workflows and scripts: `jactionlint` (a GitHub Actions linter; it checks `.github/workflows`
  from anywhere in the repo) and `shellcheck scripts/*.sh` before pushing a change to them.
- Timing claims (startup, cold vs warm): measure with `hyperfine`, not one `time` run.

## JVM helpers (worker/)
- The Rust tests run the checkout's own helper jars. After any change under `worker/`, or after
  switching to a branch that changed it, rebuild before running them, from the repository root:
  `MISE_TRUSTED_CONFIG_PATHS=$PWD/mise.toml mise exec -- sh -c 'cd worker && sbt --server -batch "package; resolver/stage"'`.
  Stale jars cause failures that look like code bugs, such as BSP's "unknown method".
- sbt 2:
  - Pass several commands as one quoted string. `sbt -batch package testFull` fails with
    "Expected whitespace character".
  - `test` is testQuick; use `testFull` or `resolver/testFull`.
  - Always `sbt --server -batch "…"`: it runs in the foreground and leaves no server. Plain
    `sbt -batch` starts a background server that outlives the command and doesn't see your
    environment variables (stop one with `sbt shutdown`, or by pid). Pass values as task
    arguments anyway (`sbt --server -batch "helperList v0.2.0"`).
- Changed a helper jar? Re-pin it in the same commit: see the scpm-helper-jars skill.

## Schemas
After changing the config structs, regenerate all four, or `committed_schemas_are_up_to_date`
in tests/cli.rs fails:
`for k in workspace module single-module user-config; do cargo run -q -p scpm -- schema $k >| schema/$k.json; done`

## Running scpm by hand
- Use a scratch workspace, a private `SCPM_DAEMON_DIR`, and `SCPM_NO_DAEMON=1` for one-shot runs.
- Java lookup: `SCPM_JAVA`, then `SCPM_JAVA_HOME`, `JAVA_HOME`, `PATH`. `mise exec` sets `JAVA_HOME`.
  A fake JDK must be a JDK home with `bin/java` and a `release` file, not a wrapper on PATH.
  The resolver sidecar refuses a `java` without a JDK home.
- `CI=true` makes installs frozen and turns off the shared daemon: unset it (`env -u CI`) when a
  command must create a lock.

## Reading failures
- Maven Central rate limits (HTTP 429, also "no version … matches (latest release: none found)")
  are environmental: re-run that test alone later; CI covers it.
- A test that fails once under load and passes alone three times is a flake: say so, and give
  wall-clock limits room (CI runners have 2 vCPUs; a cold compile there takes about 30 s).
- A "skipping:" line means the test proved nothing: build the missing jar or tool and re-run it.
