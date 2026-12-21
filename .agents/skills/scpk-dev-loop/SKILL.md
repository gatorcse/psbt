---
name: scpk-dev-loop
description: >-
  Use before building, testing, or running anything in the scpk repo (cargo build/test/clippy/fmt,
  sbt in worker/, regenerating schema/*.json, running the scpk binary against a scratch workspace)
  and when diagnosing local test failures (HTTP 429s, flakes, "skipping:" lines). Covers mise in
  fresh worktrees, helper jars needed by Rust tests, and environmental failures.
---

# scpk Dev Loop

Run `mise status` in a new worktree to inspect the selected tools, skipped configs and lockfile offline. Set `MISE_PROMPT=0` in unattended shells so missing trust fails immediately.

Tools are declared in `mise.toml` and resolved in `mise.lock` (Rust with `rustfmt`, `clippy`, and `mr_boxington = true`, `mr-boxington`, Java 25, `coursier` for `crates/scpk/tests/integration/install.rs` Coursier-cache interop tests, `sbt` 2, `shellcheck`, `arbitre`, `cargo-nextest`, `node` 26, `aube`, `cargo-about`). Prefer `mise trust --worktrees` once per repo so all worktrees trust `mise.toml`, with `MISE_TRUSTED_CONFIG_PATHS=$PWD/mise.toml mise ...` as fallback in untrusted or sandboxed worktrees.

## Tool updates
- Run `mise lock` after editing tool pins, or `mise lock --bump` to refresh floating versions. Check `mise lock --check` and include the lockfile in the change.
- Preview the optional tool and GitHub Actions update groups with `MISE_EXPERIMENTAL=1 mise upgrade --pr --dry-run`. Keep Rust in sync with `rust-toolchain.toml` and cargo-about with both workflow pins.

## Commands
- **`mise run` tasks (defined in `mise.toml`):**
  - `mise run check`: runs `fmt-check`, `clippy`, `test`, and `docs-check` in order (ensuring `target/debug/scpk` exists before `docs-check`).
  - `mise run check-fast`: runs `fmt-check`, `clippy`, and `test-fast` (`cargo nextest run -P fast --no-fail-fast --status-level pass`) for quick local iteration.
  - `mise run docs-check`: builds `scpk` (`cargo build -p scpk`) and runs `node docs/scripts/sync-reference.mjs --check`.
  - `mise run worker`: rebuilds JVM helper JARs in `worker/` (`sbt --server -batch package`).
  - `mise run schemas`: regenerates all four JSON schemas (`workspace`, `module`, `single-module`, `user-config`).
  - `mise run lint-ci`: runs `arbitre && shellcheck scripts/*.sh`.
- **Pre-push details & test runner rules:**
  - `mise run test` (`cargo nextest run --no-fail-fast --status-level pass`) matches CI; `--status-level pass` ensures per-test pass counts and summaries print in non-TTY/background task logs; each test runs in its own process; `.config/nextest.toml` caps JVM-spawning suites `bsp::`, `compile::`, `deps::`, `ide::`, `import::`, `install::`, `resolver::`, `worktree::` in the `jvm` test-group at `max-threads = 6` while keeping fast pure-Rust tests `lib`, `cli::`, `fetch::`, `test_cache::`, `fixture_lock::` at full CPU parallelism.
  - Do **not** run raw `cargo test --no-fail-fast` for the full suite: `cargo test` ignores `.config/nextest.toml`'s `jvm` concurrency cap (`max-threads = 6`) and spawns simultaneous JVMs across all cores. Only if `nextest` is unavailable, pass `cargo test --no-fail-fast -- --test-threads=4`.
  - **Doc-tests:** `crates/scpk/src/` currently has 0 doc-tests (`cargo test --doc` spends 20–35s compiling only to report `0 passed`), so skip `cargo test --doc` locally unless you added or edited doc-test examples (CI shard 1 still runs it).
  - **Release clippy:** Run `cargo clippy --release --all-targets -- -D warnings` **only** when touching `#[cfg(...)]` or `debug_assertions` (skip it on normal edits to avoid 15–60s extra compile/lint time and doubling the `mbx` cache footprint).
- **Targeted iteration & docs-only edits:**
  - All integration tests live in the single consolidated `integration` binary (`crates/scpk/tests/integration/main.rs`). During iteration, run only the relevant slice — e.g. `cargo nextest run -E 'test(/^compile::/)' --status-level pass` or `cargo nextest run --lib --status-level pass` — and avoid re-running the full 251-test integration suite after docs, comment, or help-doc tweaks when no runtime logic changed.
  - To inspect stdout/stderr or `"skipping:"` lines on a targeted run, pass `--no-capture` or `--success-output final` to `cargo nextest run` (e.g. `cargo nextest run -E 'test(/^compile::/)' --status-level pass --success-output final`) rather than re-running the full suite under `cargo test -- --nocapture`.
  - `node docs/scripts/sync-reference.mjs --check` looks for `target/debug/scpk` (or `SCPK_BIN`), so use `mise run docs-check` (or run after `nextest` / `cargo build -p scpk`) rather than `--schemas-only` when CLI help text changed.
- **Workflows & scripts:** Run `mise run lint-ci` (`arbitre` checks `.github/workflows` from anywhere in the repo, plus `shellcheck scripts/*.sh`) before pushing changes to them.
- **Timing claims:** Measure startup / cold vs. warm timings with `hyperfine`, not a single `time` invocation.

## Shared Test Cache (`SCPK_TEST_CACHE_DIR`)
- Integration tests share `<user-cache-dir>/scpk/test-cache` (`coursier-cache/` and `fixture-locks/`) across worktrees so new worktrees reuse downloaded Maven artifacts and seeded `scpk-lock.yaml` files instead of hitting Maven Central or paying cold resolver startups.
- Set `SCPK_TEST_CACHE_DIR` to override the shared root; if the user cache directory is unavailable or read-only (such as inside a restricted sandbox), tests automatically fall back to `CARGO_TARGET_TMPDIR`. Tests that specifically verify cold/no-sources behavior still use isolated per-test tempdirs.

## JVM Helpers (`worker/`)
- **JVM Helpers (`worker/`):**
  - Rust integration tests run this checkout's own helper jars. In a fresh worktree that does not modify `worker/`, run `scripts/ensure-helpers.sh` instead of rebuilding from scratch: when `worker/` is clean it reuses dereferenced helper JARs from the shared dev-helpers cache (`SCPK_DEV_HELPERS_CACHE`, defaulting to `<user-cache-dir>/scpk/dev-helpers`) or a matching clean sibling worktree (using APFS reflinks on macOS), and falls back to `sbt --server -batch package` when needed.
  - Pass `--rebuild` to force a fresh local `sbt` build, or `--print-env` (e.g. `eval "$(scripts/ensure-helpers.sh --print-env)"`) to export `SCPK_WORKER_JAR` and `SCPK_TEST_RUNNER_JAR` directly.
- After any change under `worker/`, or after switching to a branch that changed `worker/`, rebuild from the repository root before running Rust tests:
  ```bash
  mise run worker
  ```
  Stale jars cause failures that look like Rust bugs (e.g., BSP "unknown method").
- **sbt 2 quirks:**
  - Pass multiple commands as one quoted string (`sbt -batch package testFull` fails with `"Expected whitespace character"`).
  - `test` runs `testQuick`; use `testFull`.
  - Prefer `sbt --server -batch "…"` (runs in foreground and leaves no daemon). Plain `sbt -batch` starts a background server that outlives the command and ignores updated environment variables; stop one with `sbt -batch shutdown`.

## Cross-Worktree Rust Caching (`mr-boxington` / `mbx`)
- `mr-boxington` (`mbx`) is configured project-scoped in `mise.toml` (`rust = { ..., mr_boxington = true }` and a pinned `mr-boxington` version):
  - With `mise >= 2026.12.13` (enforced via `min_version` in `mise.toml`), `mise exec -- cargo ...` and plain `cargo` in an activated `mise` shell or shims automatically route through `mbx` (no manual `mbx setup` or `RUSTC_WRAPPER` needed).
  - Uses APFS reflinks on macOS for cross-worktree `target/` reuse with automatic LRU garbage collection and a cross-worktree build permit pool (no persistent daemon).
  - Preserves Rust incremental compilation — do **not** set `RUSTC_WRAPPER=sccache` alongside `mbx` so incremental builds stay enabled.
  - Compatible with `scpk`'s `checkout_ancestors` binary/checkout lookup and `.gitignore` (`/target` ignores symlinks).
  - Set `MBX_DISABLE=1` to bypass `mbx`; for a truly uncached diagnostic build, also point `CARGO_TARGET_DIR` at a fresh directory (e.g. `CARGO_TARGET_DIR=/tmp/scpk-uncached MBX_DISABLE=1 cargo ...`) so Cargo does not reuse previously restored artifacts in `target/`.
  - CI (`.github/workflows/ci.yml`) installs `mr-boxington` via `jdx/mise-action` and caches via `jdx/mr-boxington-action`.
  - In sandboxed environments, if `MISE_TRUSTED_CONFIG_PATHS=$PWD/mise.toml mise exec -- ...` fails with `Operation not permitted` writing mise trust state, set `MISE_STATE_DIR=/tmp/mise-state` (still never run `mise trust`).
  - If `mbx[gc]` logs that free disk space is below `gc.min_free_size` (based on disk size) and repeatedly evicts shared cache objects (causing unexpected full rebuilds), preview evictions with `mbx gc --dry-run`. Free disk space or adjust `gc.min_free_size` in the user config.

## JSON Schemas
After changing config structs in `crates/scpk-model/src/config.rs`, regenerate all four schemas (`mise run schemas`) or `committed_schemas_are_up_to_date` in `crates/scpk/tests/integration/cli.rs` will fail:

```bash
mise run schemas
```

## Running `scpk` by Hand
- Use a scratch workspace, a private `SCPK_DAEMON_DIR`, and `SCPK_NO_DAEMON=1` for one-shot runs.
- **Java lookup order:** `SCPK_JAVA`, then `SCPK_JAVA_HOME`, `JAVA_HOME`, `PATH`. `mise exec` sets `JAVA_HOME`. A fake JDK in tests must be a JDK home directory containing `bin/java` and a `release` file (not just a wrapper on `PATH`).
- `CI=true` forces frozen installs and disables the shared daemon; unset it (`env -u CI`) when testing commands that write `scpk-lock.yaml`.

## Reading Failures
- **Maven Central rate limits:** HTTP 429 (or `"no version … matches (latest release: none found)"`) is environmental — re-run that test individually later; CI covers it.
- **Flakes vs. real regressions:** A test that fails once under full-suite load and passes alone 3 times is a flake; report it clearly and give wall-clock assertions ample headroom (CI runs on `ubuntu-24.04-arm`).
- **Skip lines:** Any `"skipping:"` output means the test did not exercise the code path; build the missing jar or tool and re-run it.
