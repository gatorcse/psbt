# scpm

A fast, package-manager-first workspace tool for Scala: a Rust CLI (`crates/scpm`, Rust edition 2024, embedding `rustier` for Maven dependency resolution) plus JVM helpers built with sbt 2 in `worker/` (`compile-worker` embedding Zinc 2.1, plain-Java `test-runner`).

- **Docs:** User-facing VitePress site in `docs/`; internal specs in [internal-docs/design.md](internal-docs/design.md), [internal-docs/roadmap.md](internal-docs/roadmap.md), [internal-docs/worker-protocol.md](internal-docs/worker-protocol.md), [internal-docs/releasing.md](internal-docs/releasing.md). GitHub Issues and Milestones on `gatorcse/psbt` are the live source of truth for roadmap status.
- **Skills** (`.agents/skills/`): `scpm-dev-loop`, `scpm-helper-jars`.

## Git & GitHub

- **Worktrees:** Always `git fetch origin` before branching, reviewing, or checking remote state. Do feature/fix work in dedicated git worktrees on branches; keep `main` clean, and clean up merged worktrees/branches after PR merge.
- **No unapproved writes:** Commit or push only when asked. Never merge a PR, push a `v*` tag, or publish a release without explicit user approval.
- **Attribution:** End every GitHub PR body, review, comment, and thread reply posted on the user's behalf with a footer identifying the active agent (e.g., `🤖 Generated with Antigravity` or `🤖 Generated with [Claude Code](https://claude.com/claude-code)`).
- **Review:** Before opening a PR (for non-trivial changes), run a local `cubic review -b origin/main -j`, address valid P0–P2 findings (don't loop endlessly on P3 nits; re-run once if fixes were substantial). After pushing a PR, babysit CI and review bots; address (or explain away) their findings.
- **CI failures:** Classify before editing; rerun transient network or Maven Central HTTP 429 failures with `gh run rerun <id> --failed`.

## Tools & Processes

- **Mise in agents:** Start with `mise status` to check tool versions and skipped configs offline. Set `MISE_PROMPT=0` for unattended commands so a prompt fails immediately. After changing tool versions, run `mise lock` and `mise lock --check` and include `mise.lock` in the change.
- **Tasks & Mise:** Prefer the `mise run` tasks in `mise.toml`: `mise run check` (full pre-push check: `fmt-check`, `clippy`, `test`, `docs-check`), `mise run check-fast` (quick local iteration), `mise run lint-ci` (`arbitre` + `shellcheck scripts/*.sh`), `mise run worker`, `mise run schemas`, and `mise run docs-check`. Prefer `mise trust --worktrees` once per repo so all worktrees trust `mise.toml`; use `MISE_TRUSTED_CONFIG_PATHS=$PWD/mise.toml mise exec -- <cmd>` (or `MISE_TRUSTED_CONFIG_PATHS=$PWD/mise.toml mise run <task>`) as fallback in untrusted or sandboxed worktrees. `mise.toml` enables project-scoped `mr-boxington` (`mbx`) for Cargo (`mr_boxington = true`); do not set `RUSTC_WRAPPER=sccache` (use `MBX_DISABLE=1` if you ever need to bypass `mbx`).
- **Processes:** Other agents may run `scpm` daemons on this machine. Always use a private `SCPM_DAEMON_DIR`, kill only PIDs you started (never broad `pkill`), and stop any `sbt` servers you start (`sbt --server -batch` runs in the foreground, or stop with `sbt -batch shutdown`).
- **Worker jars & linters:** After changing `worker/`, rebuild (`mise run worker`) before running Rust tests (see `scpm-dev-loop`). In fresh worktrees that do not modify `worker/`, run `scripts/ensure-helpers.sh` to reuse matching helper JARs instead of running a redundant `sbt` build. Run `mise run lint-ci` before pushing `.github/` or `scripts/*.sh` changes.

## Code Invariants

- Use `scpm_fs::lock` for poison-recovering mutexes and `scpm_fs::protocol_stdout()` for stdio servers (`bsp`, `mcp`) so fd-1 writes cannot corrupt JSON-RPC streams.
- Guard test prerequisites with `support::skip(...)` (`crates/scpm/tests/integration/support.rs`, which panics in CI) — never bare `eprintln!("skipping…"); return`.
- Preserve error variants when wrapping/moving errors so config errors still exit `2` and `--json` error kinds stay accurate. In `--json` mode, stdout must hold exactly one JSON document, and notes pushed before an error are lost (put essential context in the error itself).
- Help text must name the file that actually holds the setting (`scpm.yaml` in single-module workspaces, not `scpm-workspace.yaml`).
- Never hand Windows `\\?\` verbatim paths to Java or join OS paths with literal `/`; run `cargo clippy --release --all-targets -- -D warnings` when touching `#[cfg(...)]` or `debug_assertions`.
- Regenerate all four schemas in `schema/` (`mise run schemas`) after changing config structs (`scpm-dev-loop`), and grep the repo for stale docs/help text when renaming keys, flags, or defaults.

### Pre-PR Self-Check

Check these recurring review failure modes before opening a PR:

1. **Sync docs & specs:** Keep `docs/` (`mise run docs-check`) and internal specs (`internal-docs/worker-protocol.md`, `internal-docs/roadmap.md`) in sync when changing CLI flags, file patterns, or worker RPCs.
2. **Share helpers:** Extract shared helpers instead of duplicating compile/link pipelines, dependency traversals, or warning notices across CLI commands.
3. **Preserve `Reporter` / run-log lifecycle:** Don't clobber the shared run log with a second `Reporter::new`, and always finish the run log on error, `--print-command`, and non-JSON paths.
4. **Don't drop options or flatten errors:** Never silently drop options (`--timeout`, `--debug`, JVM opts) or flatten error variants on JS/Native or `--print-command` paths.
5. **Preserve compat markers & BSP paths:** Keep backward compatibility for generated file markers (`scpm.mbt.sh`, `.idea/misc.xml`), and canonicalize/rewrite symlinked `rootUri` paths consistently in BSP.

## Locked-In Product & Architecture Decisions

Do not relitigate these without user direction:

- **Terminology:** "systems" = OS/arch (`lock.systems`, `--system`, `natives:`); "platform" = `jvm` / `js` / `native`. Universal 5-system locking via the in-process `rustier` resolver is the default.
- **Helper JARs:** `compile-worker` and `test-runner` remain plain JARs (embedded into release binaries at build time via `SCPM_EMBED_HELPERS_DIR` and materialized into `<cache>/scpm/helpers/<sha256>.jar` at runtime, rather than fetched from GitHub Release assets).
- **Test runner:** `test-runner` stays plain Java (shared flat classpath with code under test; no Scala library). Tests run forked by default.
- **JVM startup caching:** JDK 25 Leyden AOT caching is used (`aot.rs`). `-XX:TieredStopAtLevel=1` (C1-only) is for short-lived/no-daemon workers only, not the kept-alive daemon.
- **Repository & dependency rules:** `allowInsecureCredentials: true` is strictly opt-in per repository (and per user-config mirror for its own origin only). Artifact identity = coordinates + sha256 (`repo` is a hint; restore falls back to other allowed repos with cached fallback verdicts). Repository `exclusiveGroups:` routes exclusively both ways and `alsoServes:` routes non-exclusively (`#62`). The same coordinate can declare different exact versions across scopes. Reconcile the applicable requests independently for each classpath.
- **`-F` filter semantics:** Target-taking commands (`run`, `classpath`) intersect `-F` with the target; excluding the target is a usage error (`"<X>" is excluded by --filter`).
- **Exact versions only:** Manifests, catalogs, BOMs, overrides, compiler plugins, and Scala versions require exact versions (`catalog:` lookups and `workspace:*` sibling references are allowed; range syntax and dynamic selectors like `LATEST` or `latest.release` are rejected at load time). `scpm config` includes a `source` provenance chain (`inline`, `catalog`) with each step's `declared` string; bounded compatible upgrades belong in `scpm outdated`/`scpm update`.
- **Future publishing & verification (`#54`):** Keyless Sigstore signing effortless / on by default in `scpm publish`; dependency verification prefers per-group Sigstore identity policies (e.g., `com.acme` signed by `github.com/acme/*` workflows) or one-line PGP fingerprints without storing full keys in the repo.
