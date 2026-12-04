---
name: scpm-dev-loop
description: >-
  Use before building, testing, or running anything in the scpm repo (cargo build/test/clippy/fmt,
  sbt in worker/, regenerating schema/*.json, running the scpm binary against a scratch workspace)
  and when diagnosing local test failures (HTTP 429s, flakes, "skipping:" lines). Covers mise in
  fresh worktrees, helper jars needed by Rust tests, and environmental failures.
---

# scpm Dev Loop

Tools are pinned in `mise.toml` (Rust with `rustfmt`, `clippy`, and `mr_boxington = true`, `mr-boxington`, Java 25, `coursier`, `sbt` 2, `shellcheck`, `jactionlint`, `cargo-nextest`). Run them via `MISE_TRUSTED_CONFIG_PATHS=$PWD/mise.toml mise exec -- <cmd>` (or permitted mise shims).

## Commands
- **Pre-push checks:**
  - `cargo fmt --check`
  - `cargo clippy --all-targets -- -D warnings`
  - `cargo nextest run --no-fail-fast` (matches CI; each test runs in its own process; `.config/nextest.toml` caps JVM-spawning suites `bsp::`, `compile::`, `ide::`, `install::`, `resolver::` in the `jvm` test-group at `max-threads = 4` while keeping fast pure-Rust tests `lib`, `cli::`, `fetch::`, `test_cache::`, `fixture_lock::` at full CPU parallelism)
  - `cargo test --doc` (or `cargo test --no-fail-fast` if nextest is unavailable)
  - Add `cargo clippy --release --all-targets -- -D warnings` when touching `#[cfg(...)]` or `debug_assertions`.
- **Running a single integration suite:** All integration tests live in the single consolidated `integration` binary (`crates/scpm/tests/integration/main.rs`), e.g. `cargo nextest run -E 'test(/^compile::/)'` or `cargo test --test integration compile:: -- --nocapture`.
- **Silent nextest check:** If `cargo nextest run` suppresses output or you need explicit per-test pass counts observed directly, verify with `cargo test --test integration -- --nocapture` (or `--lib`).
- **Workflows & scripts:** Run `jactionlint` (checks `.github/workflows` from anywhere in the repo) and `shellcheck scripts/*.sh` before pushing changes to them.
- **Timing claims:** Measure startup / cold vs. warm timings with `hyperfine`, not a single `time` invocation.

## Shared Test Cache (`SCPM_TEST_CACHE_DIR`)
- Integration tests share `<user-cache-dir>/scpm/test-cache` (`coursier-cache/` and `fixture-locks/`) across worktrees so new worktrees reuse downloaded Maven artifacts and seeded `scpm-lock.yaml` files instead of hitting Maven Central or paying cold resolver startups.
- Set `SCPM_TEST_CACHE_DIR` to override the shared root; if the user cache directory is unavailable or read-only (such as inside a restricted sandbox), tests automatically fall back to `CARGO_TARGET_TMPDIR`. Tests that specifically verify cold/no-sources behavior still use isolated per-test tempdirs.

## JVM Helpers (`worker/`)
- Rust integration tests run this checkout's own helper jars. In a fresh worktree that does not modify `worker/`, run `scripts/ensure-helpers.sh` instead of rebuilding from scratch: when `worker/` is clean it reuses dereferenced helper JARs from the shared dev-helpers cache (`SCPM_DEV_HELPERS_CACHE`, defaulting to `<user-cache-dir>/scpm/dev-helpers`) or a matching clean sibling worktree (using APFS reflinks on macOS), and falls back to `sbt --server -batch "package; resolver/stage"` when needed.
  - Pass `--rebuild` to force a fresh local `sbt` build, or `--print-env` (e.g. `eval "$(scripts/ensure-helpers.sh --print-env)"`) to export `SCPM_WORKER_JAR`, `SCPM_TEST_RUNNER_JAR`, and `SCPM_RESOLVER_CLASSPATH` directly.
- After any change under `worker/`, or after switching to a branch that changed `worker/`, rebuild from the repository root before running Rust tests:
  ```bash
  MISE_TRUSTED_CONFIG_PATHS=$PWD/mise.toml mise exec -- sh -c 'cd worker && sbt --server -batch "package; resolver/stage"'
  ```
  Stale jars cause failures that look like Rust bugs (e.g., BSP "unknown method").
- **sbt 2 quirks:**
  - Pass multiple commands as one quoted string (`sbt -batch package testFull` fails with `"Expected whitespace character"`).
  - `test` runs `testQuick`; use `testFull` or `resolver/testFull`.
  - Prefer `sbt --server -batch "…"` (runs in foreground and leaves no daemon). Plain `sbt -batch` starts a background server that outlives the command and ignores updated environment variables; stop one with `sbt -batch shutdown`.
- Changed resolver dependencies in `worker/`? Re-pin `worker/helpers.txt` in the same commit (see the `scpm-helper-jars` skill).

## Cross-Worktree Rust Caching (`mr-boxington` / `mbx`)
- `mr-boxington` (`mbx`) is configured project-scoped in `mise.toml` (`rust = { ..., mr_boxington = true }` and a pinned `mr-boxington` version):
  - With `mise >= 2026.9.2` (enforced via `min_version` in `mise.toml`), `mise exec -- cargo ...` and plain `cargo` in an activated `mise` shell or shims automatically route through `mbx` (no manual `mbx setup` or `RUSTC_WRAPPER` needed).
  - Uses APFS reflinks on macOS for cross-worktree `target/` reuse with automatic LRU garbage collection and a cross-worktree build permit pool (no persistent daemon).
  - Preserves Rust incremental compilation — do **not** set `RUSTC_WRAPPER=sccache` alongside `mbx` so incremental builds stay enabled.
  - Compatible with `scpm`'s `checkout_ancestors` binary/checkout lookup and `.gitignore` (`/target` ignores symlinks).
  - Set `MBX_DISABLE=1` to bypass `mbx`; for a truly uncached diagnostic build, also point `CARGO_TARGET_DIR` at a fresh directory (e.g. `CARGO_TARGET_DIR=/tmp/scpm-uncached MBX_DISABLE=1 cargo ...`) so Cargo does not reuse previously restored artifacts in `target/`.
  - CI (`.github/workflows/ci.yml`) installs `mr-boxington` via `jdx/mise-action` and caches via `jdx/mr-boxington-action`.
  - In sandboxed environments, if `MISE_TRUSTED_CONFIG_PATHS=$PWD/mise.toml mise exec -- ...` fails with `Operation not permitted` writing mise trust state, set `MISE_STATE_DIR=/tmp/mise-state` (still never run `mise trust`).

## JSON Schemas
After changing config structs in `crates/scpm/src/config.rs`, regenerate all four schemas or `committed_schemas_are_up_to_date` in `crates/scpm/tests/integration/cli.rs` will fail:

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
