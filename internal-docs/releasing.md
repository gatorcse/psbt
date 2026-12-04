# Releasing scpm

A release is a `v*` tag on main plus a GitHub release with these assets:

| Asset | What it is |
| --- | --- |
| `scpm-vX.Y.Z-<target>.tar.gz` | the `scpm` binary (with the README and both licence files) for `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`, `aarch64-apple-darwin` and `x86_64-apple-darwin`. The Linux binaries are static. Each binary embeds `scpm`'s own 3 JVM helper JARs (`compile-worker`, `test-runner`, `resolver`). |
| `SHA256SUMS` | the sha256 of every tarball asset |

Every asset also has a [build provenance attestation](https://docs.github.com/en/actions/security-for-github-actions/using-artifact-attestations) tying it to the workflow run and commit that built it.

## Steps

1. **Prepare.** In a clean checkout of main:

   ```bash
   scripts/prepare-release.sh 0.2.0
   ```

   This sets the version in `Cargo.toml` and `Cargo.lock` and verifies `worker/helpers.txt` matches `worker/build.sbt` / `worker/deps/resolver.txt`. Commit the result on a branch, open a PR, and merge it once CI is green.

2. **Tag** the merge commit and push the tag:

   ```bash
   git tag -a v0.2.0 -m "scpm v0.2.0" <merge commit>
   git push origin v0.2.0
   ```

3. **The `release` workflow** (`.github/workflows/release.yml`) runs on the tag. It:
   - checks that the tag matches `Cargo.toml`'s version and that the tagged commit is on main;
   - builds `scpm`'s own 3 helper JARs (`sbt "helperList; embedHelpers"`), verifies `worker/helpers.txt` is unchanged, and uploads ONLY those 3 JARs as an internal workflow artifact (`embed-helpers`);
   - builds the binary for each target with `SCPM_EMBED_HELPERS_DIR` set and the Rust version `mise.toml` pins (`cargo build --release --locked`);
   - smoke-tests the binaries for Linux x86_64, Linux arm64 and macOS arm64 (the Intel macOS binary is built on an arm64 runner and isn't run). Each binary, unpacked outside the checkout, extracts its 3 embedded helper JARs into `<cache>/scpm/helpers/` with zero network, fetches the 19 third-party resolver JARs via a local Maven-layout mirror (`mirrors:` in `config.yaml`) into `COURSIER_CACHE`, reuses them from `COURSIER_CACHE` on a subsequent install, and runs `init`, `install`, `ci`, `why`, and `run` with only a JDK installed (no coursier CLI);
   - writes `SHA256SUMS`, attests every asset, and attaches the platform tarballs and `SHA256SUMS` to a **draft** release with generated notes.

   The workflow never publishes. If the draft already exists (a rerun), it replaces that draft's assets. After uploading it checks that the draft holds exactly the assets this run built; don't publish a draft whose run failed or is still going. If the release is already published, the run fails, so release a new version instead.

   Restrict who can push `v*` tags with a tag ruleset. The "on main" check only catches mistakes, since a tag on another commit runs that commit's copy of the workflow.

4. **Publish.** Check the draft on GitHub (assets, notes, whether it's a pre-release), then publish it. Turning on the repository's immutable releases setting keeps a published release's assets from ever changing.

## Dry runs

On a pull request that changes the workflow or the release scripts, or when run by hand from the Actions tab (even on a tag), the workflow does everything except create the release. Only a pushed tag creates one. The archives are named `scpm-dev-<target>.tar.gz` and kept as run artifacts.

## Between releases

Main's `worker/helpers.txt` must always match the resolver's third-party Maven dependencies in `worker/deps/resolver.txt` and `worker/build.sbt`. The CI `test` job runs `sbt helperList` whenever `worker/` changes, and fails if `worker/helpers.txt` differs. After changing resolver dependencies, run `scripts/helper-list.sh` and commit the updated list. Local development builds without `SCPM_EMBED_HELPERS_DIR` find `scpm`'s helper JARs in the checkout's `worker/target/out/jvm` output.

## Verifying a download

```bash
sha256sum -c SHA256SUMS --ignore-missing      # macOS without coreutils: shasum -a 256 -c SHA256SUMS --ignore-missing
gh attestation verify scpm-v0.2.0-x86_64-unknown-linux-musl.tar.gz --repo gatorcse/scpm
```

The macOS binaries aren't signed or notarized. macOS quarantines a file downloaded through a browser, so remove the quarantine attribute (`xattr -d com.apple.quarantine scpm`) or download with `curl`.
