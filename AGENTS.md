# scpm

A fast, package-manager-first workspace tool for Scala: a Rust CLI (`crates/scpm`, Rust edition 2024) plus JVM helpers built with sbt 2 in `worker/` (`compile-worker` embedding Zinc 2.1, plain-Java `test-runner`, and `resolver` sidecar embedding Coursier).

- **Docs:** User-facing VitePress site in `docs/`; internal specs in [internal-docs/design.md](internal-docs/design.md), [internal-docs/roadmap.md](internal-docs/roadmap.md), [internal-docs/worker-protocol.md](internal-docs/worker-protocol.md), [internal-docs/releasing.md](internal-docs/releasing.md). GitHub Issues and Milestones on `gatorcse/scpm` are the live source of truth for roadmap status.
- **Skills** (`.agents/skills/`): `scpm-dev-loop`, `scpm-helper-jars`.

## Git & GitHub

- **Worktrees:** Do feature/fix work in dedicated git worktrees on branches; keep `main` clean.
- **No unapproved writes:** Commit or push only when asked. Never merge a PR, push a `v*` tag, or publish a release without explicit user approval.
- **Attribution:** End every GitHub PR body, review, comment, and thread reply posted on the user's behalf with a footer identifying the active agent (e.g., `🤖 Generated with Antigravity` or `🤖 Generated with [Claude Code](https://claude.com/claude-code)`).
- **CodeRabbit (`coderabbitai[bot]`):** Fix valid findings silently — do **not** reply just to say "fixed" (replies count against CodeRabbit's 50/hr repo chat rate limit; it re-checks and resolves threads itself). Reply only to disagree/skip (with reason) or ask for clarification. Reply freely to humans and other reviewers.
- **CI failures:** Classify before editing; rerun transient network or Maven Central HTTP 429 failures with `gh run rerun <id> --failed`.

## Tools & Processes

- **Mise:** Never run `mise trust`. Run pinned tools via `MISE_TRUSTED_CONFIG_PATHS=$PWD/mise.toml mise exec -- <cmd>` (or permitted mise shims). `mise.toml` enables project-scoped `mr-boxington` (`mbx`) for Cargo (`mr_boxington = true`); do not set `RUSTC_WRAPPER=sccache` (use `MBX_DISABLE=1` if you ever need to bypass `mbx`).
- **Processes:** Other agents may run `scpm` daemons on this machine. Always use a private `SCPM_DAEMON_DIR`, kill only PIDs you started (never broad `pkill`), and stop any `sbt` servers you start (`sbt --server -batch` runs in the foreground, or stop with `sbt -batch shutdown`).
- **Worker jars & linters:** After changing `worker/`, rebuild before running Rust tests (see `scpm-dev-loop`) and re-pin `worker/helpers.txt` in the same commit via `scripts/helper-list.sh` if resolver dependencies changed (see `scpm-helper-jars`). In fresh worktrees that do not modify `worker/`, run `scripts/ensure-helpers.sh` to reuse matching helper JARs instead of running a redundant `sbt` build. Run `jactionlint` before pushing `.github/` changes and `shellcheck scripts/*.sh` before pushing script changes.

## Code Invariants

- Use `crate::lock` for poison-recovering mutexes and `crate::protocol_stdout()` for stdio servers (`bsp`, `mcp`) so fd-1 writes cannot corrupt JSON-RPC streams.
- Guard test prerequisites with `support::skip(...)` (`crates/scpm/tests/integration/support.rs`, which panics in CI) — never bare `eprintln!("skipping…"); return`.
- Preserve error variants when wrapping/moving errors so config errors still exit `2` and `--json` error kinds stay accurate. In `--json` mode, stdout must hold exactly one JSON document, and notes pushed before an error are lost (put essential context in the error itself).
- Help text must name the file that actually holds the setting (`scpm.yaml` in single-module workspaces, not `scpm-workspace.yaml`).
- Never hand Windows `\\?\` verbatim paths to Java or join OS paths with literal `/`; run `cargo clippy --release --all-targets -- -D warnings` when touching `#[cfg(...)]` or `debug_assertions`.
- Regenerate all four schemas in `schema/` after changing config structs (`scpm-dev-loop`), and grep the repo for stale docs/help text when renaming keys, flags, or defaults.

## Locked-In Product & Architecture Decisions

Do not relitigate these without user direction:

- **Terminology:** "systems" = OS/arch (`lock.systems`, `--system`, `natives:`); "platform" = `jvm` / `js` / `native`. Universal 5-system locking via the Coursier resolver sidecar is the default.
- **Helper JARs:** `compile-worker`, `test-runner`, and `resolver`'s own JAR remain plain JARs (embedded into release binaries at build time via `SCPM_EMBED_HELPERS_DIR` and materialized into `<cache>/scpm/helpers/<sha256>.jar` at runtime, rather than fetched from GitHub Release assets). The resolver's third-party Maven dependencies are pinned by coordinate and SHA-256 in `worker/helpers.txt` and fetched into the shared Coursier cache through `scpm`'s configured Maven repositories/mirrors (future target: publishing `scpm`'s own helper JARs to Maven Central, `#60`).
- **Test runner:** `test-runner` stays plain Java (shared flat classpath with code under test; no Scala library). Tests run forked by default.
- **JVM startup caching:** JDK 25 Leyden AOT caching is used (`aot.rs`). `-XX:TieredStopAtLevel=1` (C1-only) is for short-lived/no-daemon workers only, not the kept-alive daemon.
- **Repository & dependency rules:** `allowInsecureCredentials: true` is strictly opt-in per repository (and per user-config mirror for its own origin only). Artifact identity = coordinates + sha256 (`repo` is a hint; restore falls back to other allowed repos with cached fallback verdicts). Repository `groups:` routes exclusively both ways (planned `#62`: clarify exclusivity + non-exclusive `alsoServes:`). Same coordinate in two scopes with different versions is a load-time config error.
- **`-F` filter semantics:** Target-taking commands (`run`, `classpath`) intersect `-F` with the target; excluding the target is a usage error (`"<X>" is excluded by --filter`).
- **Exact versions only:** Manifests, catalogs, BOMs, overrides, compiler plugins, and Scala versions require exact versions (`catalog:` lookups and `workspace:*` sibling references are allowed; range syntax and dynamic selectors like `LATEST` or `latest.release` are rejected at load time). `scpm config` includes a `source` provenance chain (`inline`, `catalog`) with each step's `declared` string; bounded compatible upgrades belong in `scpm outdated`/`scpm update`.
- **Future publishing & verification (`#54`):** Keyless Sigstore signing effortless / on by default in `scpm publish`; dependency verification prefers per-group Sigstore identity policies (e.g., `com.acme` signed by `github.com/acme/*` workflows) or one-line PGP fingerprints without storing full keys in the repo.
