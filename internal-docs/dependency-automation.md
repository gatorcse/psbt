# Dependency automation

[Workstream #257](https://github.com/gatorcse/scpk/issues/257) tracks delivery. The [project roadmap](roadmap.md) sets priorities across scpk. Rustier has its own release cycle.

Downstream tools should be able to inspect dependencies, check for updates and change a version without a JDK, compilation, project code execution or a second manifest parser. Inspection works offline. Release discovery and refreshing the lock may contact repositories.

## The contract between tools

| Owner | Responsibility |
| --- | --- |
| Rustier | Maven resolution, path-specific evidence, repository routing and release discovery |
| scpk | Workspace inputs, declaration ownership, cross-build eligibility, compatibility and project policy, guarded YAML edits and lockfile writes |
| [scpk-actions](https://github.com/gatorcse/scpk-actions) | Shared TypeScript CLI client, GitHub snapshot and PR logic, thin Actions |
| [Dependabot](dependabot.md) | Ruby adapter in dependabot-core, ignore rules, groups, cooldowns and hosted updater integration |

First-party Actions run the project's scpk on PATH, including through mise, or an explicitly configured executable. Provisioning belongs in a separate setup step. An Action update must never silently replace the project's toolchain. Keep scpk-api inside scpk. Dependabot runs a trusted pinned helper from its updater image and must check support for older manifests and locks.

## What already works

[#250](https://github.com/gatorcse/scpk/pull/250) delivered [inventory #243](https://github.com/gatorcse/scpk/issues/243) and [guarded edits #245](https://github.com/gatorcse/scpk/issues/245). The [Renovate preset](../docs/guide/dependencies.md#renovate-automation) remains available.

Consider a catalog pin used by both `cats-core_2.13` and `cats-core_3`, plus a different test pin for the same coordinate.

1. [`deps --json`](../docs/cli/deps.md) reports two editable IDs. The catalog ID identifies the owner file, YAML path and coordinate. It survives formatting and version changes. Its consumers identify both concrete Maven modules. A move to another owner can change the ID.
2. [`outdated --json`](../docs/cli/outdated.md) checks eligibility across consumers. Group repeated suggestions by ID and check that their current and compatible versions agree. Skip an owner if compatibility is unknown. Keep the independent test pin separate.
3. Pass a strict array of `{id, from, to}` objects to [`update --batch`](../docs/cli/update.md#targeted-updates). Preview with `--dry-run --json`, then apply the same batch. Explicit targets bypass automatic compatibility selection. Reload and replan if the expected version changed. Include the regenerated lock and check `deps --locked --json` before opening the PR.

A BOM import owns an editable pin. Its managed member has null ID and current version. A local `bom` marker, a managed request for 1.0 and a test runtime selection of 2.0 describe different stages. The v1 inventory exposes the marker and selection. Inferring the winning BOM or a parent edge from classpath order would give misleading results.

## Delivery order

### 1. Publish the shared contracts

The [six v1 contracts](../docs/cli/index.md#versioned-json-contracts) in [#254](https://github.com/gatorcse/scpk/issues/254) cover inventory, errors, candidates, outdated, update and strict batch input. Run `mise run schemas` to regenerate them and `python3 scripts/check_contracts.py origin/main` to compare with the base and its most recent stable release tag. CI runs the same check with full history. Until a stable release exists, the base protects existing contracts. Integration tests independently verify schema drift, CLI documents, error kinds, exit codes and guarded edits.

Version contracts independently. Existing readers must understand new output, and newer writers must continue to accept existing inputs. Ignore additive output fields. Define which values can expand. A breaking change requires a new contract version and, from scpk 1.0, a major release to change the default incompatibly. Add negotiation when a second version needs it.

Pin schemas in the TypeScript client, generate types and validate at runtime. Determine support before any write. Test the oldest supported, stable and development scpk binaries. Refresh pinned schemas through reviewed PRs. Release the Actions independently.

### 2. Ship the two Actions

Start [dependency submission #246](https://github.com/gatorcse/scpk/issues/246) while the first schemas stabilize. Require a current lock. The v1 inventory schema accepts optional `resolution.graphs` for v2 locks. Preserve occurrence indices and omit edges without two confirmed publications. Convert selected artifacts to concrete Maven package URLs, retaining distinct selections and accounting for systems and classifiers. Exclude workspace references. Label scope and directness only with evidence. Compiler plugins need separate treatment, and the inventory omits boot closures. Add commit, ref and a stable workflow correlator in the GitHub wrapper. Test against a local endpoint. [Submission](https://docs.github.com/en/rest/dependency-graph/dependency-submission) supports review and alerts where advisory coverage exists.

Build [grouped updates #247](https://github.com/gatorcse/scpk/issues/247) on the same client once the write contracts stabilize. Default to one PR per owner. Refresh matching PRs on reruns, skip no-ops and test retries without live writes. This can ship independently of submission. Use scpk’s age-filtered suggestions and enforce [#53](https://github.com/gatorcse/scpk/issues/53) again at lock time. Once audit support ships, run `scpk audit --fix` and include any exact-version exemption, advisory ID and expiry in the PR for review. Keep optional migrations and binary compatibility analysis outside the JVM-free path.

### In parallel

- [Lockfile graphs #244](https://github.com/gatorcse/scpk/issues/244). `scpk install --lock-graphs` stores shared graphs in [version 2 locks](../benchmarks/lock_graphs/evidence.md#version-2-lockfiles) for `scpk why --offline`. scpk owns sharing across variants, classpaths and systems, serialization and migration. See [design §5.4](design.md#shared-dependency-graphs-244) for sizing and constraints. Use the optional topology in #246 while retaining v1 lock support.
- [Native Dependabot #248](https://github.com/gatorcse/scpk/issues/248). Resolve the [upstream questions](dependabot.md#questions-for-upstream) before substantial adapter work. Hosted availability and security-fix PRs are separate milestones.
- [Version candidates #256](https://github.com/gatorcse/scpk/issues/256). If 1.5 is cooling down and 1.4 is ignored, the bot may need 1.3. Use [`scpk candidates`](../docs/cli/candidates.md) for compatible releases across all consumers. Use `--release-dates --limit 5` to inspect a bounded set without enabling a workspace policy. [Rustier](https://github.com/gatorcse/rustier/issues/92) supplies POM Last-Modified dates through normal routing or an explicit [mirror date override](../docs/configuration/user-config.md#release-dates-through-a-mirror). scpk reports the newest across consumers or null for incomplete evidence. See [design §5.6](design.md#release-age-evidence-and-ownership). Other consumers could include Renovate and Scala Steward.
