---
name: scpm-dev-loop
description: >-
  Use before building, testing, or running anything in the scpm repo (cargo build/test/clippy/fmt,
  sbt in worker/, regenerating schema/*.json, running the scpm binary against a scratch workspace)
  and when diagnosing local test failures (HTTP 429s, flakes, "skipping:" lines). Covers mise in
  fresh worktrees, helper jars needed by Rust tests, and environmental failures.
---

# scpm Dev Loop

Tools are pinned in `mise.toml` (Rust with `rustfmt` and `clippy`, Java 25, `coursier`, `sbt` 2, `shellcheck`, `jactionlint`, `cargo-nextest`). Run them via `MISE_TRUSTED_CONFIG_PATHS=$PWD/mise.toml mise exec -- <cmd>` (or permitted mise shims).

## Commands
- **Pre-push checks:**
  - `cargo fmt --check`
  - `cargo clippy --all-targets -- -D warnings`
  - `cargo nextest run --no-fail-fast` (matches CI; each test runs in its own process)
  - `cargo test --doc` (or `cargo test --no-fail-fast` if nextest is unavailable)
  - Add `cargo clippy --release --all-targets -- -D warnings` when touching `#[cfg(...)]` or `debug_assertions`.
- **Silent nextest check:** If `cargo nextest run` suppresses output or you need explicit per-test pass counts observed directly, verify with `cargo test --test <name> -- --nocapture` (or `--lib`).
- **Workflows & scripts:** Run `jactionlint` (checks `.github/workflows` from anywhere in the repo) and `shellcheck scripts/*.sh` before pushing changes to them.
- **Timing claims:** Measure startup / cold vs. warm timings with `hyperfine`, not a single `time` invocation.

## JVM Helpers (`worker/`)
- Rust integration tests run this checkout's own helper jars. After any change under `worker/`, or after switching to a branch that changed `worker/`, rebuild from the repository root before running Rust tests:
  ```bash
  MISE_TRUSTED_CONFIG_PATHS=$PWD/mise.toml mise exec -- sh -c 'cd worker && sbt --server -batch "package; resolver/stage"'
  ```
  Stale jars cause failures that look like Rust bugs (e.g., BSP "unknown method").
- **sbt 2 quirks:**
  - Pass multiple commands as one quoted string (`sbt -batch package testFull` fails with `"Expected whitespace character"`).
  - `test` runs `testQuick`; use `testFull` or `resolver/testFull`.
  - Prefer `sbt --server -batch "…"` (runs in foreground and leaves no daemon). Plain `sbt -batch` starts a background server that outlives the command and ignores updated environment variables; stop one with `sbt -batch shutdown`. Pass values as task arguments (`sbt --server -batch "helperList v0.2.0"`).
- Changed a helper jar? Re-pin `worker/helpers.txt` in the same commit (see the `scpm-helper-jars` skill).

## JSON Schemas
After changing config structs in `crates/scpm/src/config.rs`, regenerate all four schemas or `committed_schemas_are_up_to_date` in `crates/scpm/tests/cli.rs` will fail:

```bash
for k in workspace module single-module user-config; do
  cargo run -q -p scpm -- schema "$k" >| "schema/$k.json"
done
```

## Running `scpm` by Hand
- Use a scratch workspace, a private `SCPM_DAEMON_DIR`, and `SCPM_NO_DAEMON=1` for one-shot runs.
- **Java lookup order:** `SCPM_JAVA`, then `SCPM_JAVA_HOME`, `JAVA_HOME`, `PATH`. `mise exec` sets `JAVA_HOME`. A fake JDK in tests must be a JDK home directory containing `bin/java` and a `release` file (not just a wrapper on `PATH`); the resolver sidecar refuses a `java` without a JDK home.
- `CI=true` forces frozen installs and disables the shared daemon; unset it (`env -u CI`) when testing commands that write `scpm-lock.yaml`.

## Reading Failures
- **Maven Central rate limits:** HTTP 429 (or `"no version … matches (latest release: none found)"`) is environmental — re-run that test individually later; CI covers it.
- **Flakes vs. real regressions:** A test that fails once under full-suite load and passes alone 3 times is a flake; report it clearly and give wall-clock assertions ample headroom (CI runs on `ubuntu-24.04-arm`).
- **Skip lines:** Any `"skipping:"` output means the test did not exercise the code path; build the missing jar or tool and re-run it.
