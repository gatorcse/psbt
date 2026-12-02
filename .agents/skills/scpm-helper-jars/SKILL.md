---
name: scpm-helper-jars
description: >-
  Use whenever a change touches worker/ (compile-worker, test-runner, resolver sidecar),
  worker/helpers.txt, worker/build.sbt, scripts/helper-list.sh, scripts/prepare-release.sh,
  .github/workflows/release.yml, or helper download code (crates/scpm/src/helpers.rs), and before
  pushing any commit that changes a helper jar. Covers pin regeneration, reproducibility, and the
  release flow.
---

# Helper Jars and Their Pins

`worker/helpers.txt` pins every helper jar (`compile-worker`, `test-runner`, `resolver`, and their runtime closures) by `sha256` and byte size. Release binaries download these exact `<sha256>.jar` assets, and CI's "Build the JVM helpers" step rebuilds the jars from scratch whenever `worker/` changes and fails on any mismatch.

## Re-pinning After `worker/` Changes
- Any change to sources or dependencies under `worker/` changes the produced jar(s). Re-pin `worker/helpers.txt` in the **same commit** using `scripts/helper-list.sh`, preserving the release tag named in the file:
  ```bash
  scripts/helper-list.sh "$(sed -n 's/^release //p' worker/helpers.txt)"
  ```
- **Never** pin from a local `sbt helperList`, from `package` output, or from `worker/target/`. Incremental Zinc compiles or sbt 2's disk cache can pickle `.tasty` / class files differently from a clean build of identical source code. `scripts/helper-list.sh` copies `worker/` into a clean temp directory with an isolated, empty sbt cache (`Global / localCacheDirectory`), matching CI byte for byte.
- **Dereferencing symlinks:** sbt 2 outputs jars as symlinks into its CAS cache. Always dereference symlinks before caching or copying (CI's `worker-jars-v2` cache step relies on this).

## Debugging CI Pin Mismatches
1. Re-run `scripts/helper-list.sh` first and commit any updated `worker/helpers.txt`.
2. Only if a clean local build still differs from CI, run the release workflow manually on your branch (`gh workflow run release.yml --ref <branch>`) and download its `mismatched-helper-jars` artifact to inspect the diff (`ci.yml` does not upload mismatched jars).

## Release Flow (`internal-docs/releasing.md`)
- Run `scripts/prepare-release.sh X.Y.Z` on a clean checkout of `main`, commit on a branch, open a PR, and merge once CI is green.
- Never push a `v*` tag or publish a GitHub release without the user's explicit **yes**.
- Steps running on GitHub runners inherit `CI=true`, which makes installs frozen; use `CI=false scpm install` when a workflow step must generate a lockfile.
