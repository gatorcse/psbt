---
name: scpm-helper-jars
description: >-
  Use whenever a change touches worker/ (compile-worker, test-runner, resolver sidecar),
  worker/helpers.txt, worker/build.sbt, scripts/helper-list.sh, scripts/prepare-release.sh,
  .github/workflows/release.yml, crates/scpm/build.rs, or helper code (crates/scpm/src/helpers.rs),
  and before pushing any commit that changes resolver dependencies. Covers pin regeneration,
  embedded helper JARs, and the release flow.
---

# Helper Jars and Their Pins

`scpm`'s own 3 helper JARs (`scpm-compile-worker.jar`, `scpm-test-runner.jar`, `scpm-resolver.jar`) are built by `sbt embedHelpers` in `worker/` and embedded into release binaries at build time (`SCPM_EMBED_HELPERS_DIR`). At runtime, release binaries materialize them atomically into `<cache>/scpm/helpers/<sha256>.jar` (zero network).

`worker/helpers.txt` pins ONLY the `resolver` sidecar's third-party Maven dependencies (`<sha256> <size> <group>:<artifact>:<version>[:<classifier>][@<ext>]`). Release binaries fetch missing resolver dependencies into the shared Coursier cache through `scpm`'s configured Maven repositories, `mirrors:`, credentials, and proxy pipeline.

## Re-pinning After `worker/` Changes
- Whenever `worker/deps/resolver.txt` or `worker/build.sbt` changes the resolver's third-party dependency closure, re-pin `worker/helpers.txt` in the **same commit** using `scripts/helper-list.sh`:
  ```bash
  scripts/helper-list.sh
  ```
- **Dereferencing symlinks:** sbt 2 outputs jars in `worker/target/out/jvm` as symlinks into its CAS cache. Always dereference symlinks before caching or copying (CI's `worker-jars-v2` cache step relies on this). `sbt embedHelpers` copies regular files into `worker/target/embed-helpers/`.

## Release Flow (`internal-docs/releasing.md`)
- Run `scripts/prepare-release.sh X.Y.Z` on a clean checkout of `main`, commit on a branch, open a PR, and merge once CI is green.
- Never push a `v*` tag or publish a GitHub release without the user's explicit **yes**.
- Steps running on GitHub runners inherit `CI=true`, which makes installs frozen; use `CI=false scpm install` when a workflow step must generate a lockfile.
