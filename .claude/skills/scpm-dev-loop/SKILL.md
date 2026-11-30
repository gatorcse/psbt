---
name: scpm-dev-loop
description: Use before building, testing or running anything in the scpm repo (cargo build/test/clippy/fmt, sbt in worker/, regenerating schema/*.json, running the scpm binary against a scratch workspace) and when reading a local test failure (429s, flakes, "skipping:" lines). Covers mise in fresh worktrees, the helper jars the Rust tests need, and which failures are environmental.
---

# scpm dev loop

Tools come from `mise.toml` (Rust with rustfmt and clippy, Java 25, coursier, sbt 2).

## Commands
- Never run `mise trust`. In a fresh worktree, prefix commands with
  `MISE_TRUSTED_CONFIG_PATHS=$PWD/mise.toml mise exec -- <cmd>`.
- Locally use `cargo test`: cargo-nextest is installed on CI only. Before pushing:
  `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test --no-fail-fast`.
  Add `cargo clippy --release --all-targets -- -D warnings` when you touched `cfg` or test gating
  (debug-only code turns into dead code in release).
- Run long suites in the background, writing to a new file in the scratchpad with `>|`
  (zsh has noclobber). Never read an older log as the new result.

## JVM helpers (worker/)
- The Rust tests run the checkout's own helper jars. After any change under `worker/`, or after
  switching to a branch that changed it, rebuild before running them:
  `(cd worker && sbt -batch "package; resolver/stage")`.
  Stale jars cause failures that look like code bugs, such as BSP's "unknown method".
- sbt 2:
  - Pass several commands as one quoted string. `sbt -batch package testFull` fails with
    "Expected whitespace character".
  - `test` is testQuick; use `testFull` or `resolver/testFull`.
  - Tasks run in a long-lived server that doesn't see your environment variables: pass values
    as task arguments (`sbt "helperList v0.2.0"`).
  - Run `sbt --server -batch "…"` to keep it in the foreground, or stop the servers you start
    (`sbt shutdown`, or kill by pid).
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
- Kill only processes you started, by pid: other agents run scpm daemons on this machine.

## Reading failures
- Maven Central rate limits (HTTP 429, also "no version … matches (latest release: none found)")
  are environmental: re-run that test alone later; CI covers it.
- A test that fails once under load and passes alone three times is a flake: say so, and give
  wall-clock limits room (CI runners have 2 vCPUs; a cold compile there takes about 30 s).
- A "skipping:" line means the test proved nothing: build the missing jar or tool and re-run it.
