---
name: scpm-helper-jars
description: Use whenever a change touches worker/ (compile worker, test runner, resolver sidecar), worker/helpers.txt, worker/build.sbt, scripts/helper-list.sh, scripts/prepare-release.sh, .github/workflows/release.yml or the helper download code (crates/scpm/src/helpers.rs), and before pushing any commit that changes a helper jar. Covers pin regeneration, reproducibility and the release flow.
---

# Helper jars and their pins

`worker/helpers.txt` pins every helper jar by sha256 and size, and release binaries download
exactly those. CI's "Build the JVM helpers" step rebuilds the jars from scratch whenever
`worker/` changes and fails on any difference.

- Any change to sources or dependencies under `worker/` changes a jar: re-pin in the same
  commit with `scripts/helper-list.sh`, keeping the release the list names:
  `scripts/helper-list.sh "$(sed -n 's/^release //p' worker/helpers.txt)"`.
- Never pin from a local `sbt helperList`, from `package` output or from `target/`. An
  incremental Zinc compile, or sbt 2's disk cache, can write `.tasty` files differently from a
  clean build of the same code. The script builds a fresh copy with an empty cache, and that
  matches CI byte for byte.
- If CI reports that the rebuilt helper jars don't match helpers.txt, re-run helper-list.sh
  first. Only if a clean local build still differs from CI, compare the jars: ci.yml uploads
  nothing, so run the release workflow on your branch (`gh workflow run release.yml --ref <branch>`)
  and download its `mismatched-helper-jars` artifact.
- sbt 2's jars are symlinks into its cache: dereference them before caching or copying.
- Releases follow docs/releasing.md: `scripts/prepare-release.sh X.Y.Z`, a PR, a `vX.Y.Z` tag
  on the merge commit, then a draft release. Never push a `v*` tag or publish a release without
  the user's explicit yes.
- Steps on GitHub runners inherit `CI=true`, which makes installs frozen: use
  `CI=false scpm install` for a step that must create a lock.
