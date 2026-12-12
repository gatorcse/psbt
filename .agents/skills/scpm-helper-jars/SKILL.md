---
name: scpm-helper-jars
description: >-
  Use whenever a change touches worker/ (compile-worker, test-runner), worker/build.sbt,
  scripts/prepare-release.sh, .github/workflows/release.yml, crates/scpm-jvm/build.rs, or helper code
  (crates/scpm-jvm/src/helpers.rs). Covers embedded helper JARs and the release flow.
---

# Embedded Helper JARs

`scpm`'s own 2 helper JARs (`scpm-compile-worker.jar`, `scpm-test-runner.jar`) are built by `sbt embedHelpers` in `worker/` and embedded into release binaries at build time (`SCPM_EMBED_HELPERS_DIR`). At runtime, release binaries materialize them atomically into `<cache>/scpm/helpers/<sha256>.jar` (zero network).

## Building Helper JARs After `worker/` Changes
- **Dereferencing symlinks:** sbt 2 outputs jars in `worker/target/out/jvm` as symlinks into its CAS cache. Always dereference symlinks before caching or copying (CI's `worker-jars-v2` cache step relies on this). `sbt embedHelpers` copies regular files into `worker/target/embed-helpers/`.

## Release Flow (`internal-docs/releasing.md`)
- Run `scripts/prepare-release.sh X.Y.Z` on a clean checkout of `main`, commit on a branch, open a PR, and merge once CI is green.
- Never push a `v*` tag or publish a GitHub release without the user's explicit **yes**.
- Steps running on GitHub runners inherit `CI=true`, which makes installs frozen; use `CI=false scpm install` when a workflow step must generate a lockfile.
