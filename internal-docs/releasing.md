# Releasing scpm

A release is a `v*` tag on main plus a GitHub release with these assets:

| Asset | What it is |
| --- | --- |
| `scpm-vX.Y.Z-<target>.tar.gz` | the `scpm` binary (with `README.md`, `LICENSE-MIT`, `LICENSE-APACHE`, and `THIRD-PARTY-LICENSES`) for `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`, `aarch64-apple-darwin` and `x86_64-apple-darwin`. The Linux binaries are static. Each binary embeds `scpm`'s own 2 JVM helper JARs (`compile-worker`, `test-runner`). |
| `SHA256SUMS` | the sha256 of every tarball asset |

Every asset also has a [build provenance attestation](https://docs.github.com/en/actions/security-for-github-actions/using-artifact-attestations) tying it to the workflow run and commit that built it.

## Steps

1. **Prepare.** In a clean checkout of main:

   ```bash
   scripts/prepare-release.sh 0.2.0
   ```

   This sets the version in `Cargo.toml` and `Cargo.lock`. Commit the result on a branch, open a PR, and merge it once CI is green.

2. **Tag** the merge commit and push the tag:

   ```bash
   git tag -a v0.2.0 -m "scpm v0.2.0" <merge commit>
   git push origin v0.2.0
   ```

3. **The `release` workflow** (`.github/workflows/release.yml`) runs on the tag. It:
   - checks that the tag matches `Cargo.toml`'s version and that the tagged commit is on main;
   - builds `scpm`'s own 2 helper JARs (`sbt embedHelpers`), and uploads ONLY those 2 JARs as an internal workflow artifact (`embed-helpers`);
   - builds the binary for each target with `SCPM_EMBED_HELPERS_DIR` set and the Rust version `mise.toml` pins (`cargo build --release --locked`), and generates `THIRD-PARTY-LICENSES` for that target via `cargo-about` (`about.toml` / `about.hbs`);
   - smoke-tests the binaries for Linux x86_64, Linux arm64 and macOS arm64 (the Intel macOS binary is built on an arm64 runner and isn't run). Each binary, unpacked outside the checkout alongside `THIRD-PARTY-LICENSES`, extracts its 2 embedded helper JARs into `<cache>/scpm/helpers/` with zero network, fetches project/boot Maven requests through a local mirror (`mirrors:` in `config.yaml`) into `COURSIER_CACHE`, reuses cached entries on a subsequent install, and runs `init`, `install`, `ci`, `why`, and `run` with only a JDK installed (no coursier CLI);
   - writes `SHA256SUMS`, attests every asset, and attaches the platform tarballs and `SHA256SUMS` to a **draft** release with generated notes.

   The workflow never publishes. If the draft already exists (a rerun), it replaces that draft's assets. After uploading it checks that the draft holds exactly the assets this run built; don't publish a draft whose run failed or is still going. If the release is already published, the run fails, so release a new version instead.

   Restrict who can push `v*` tags with a tag ruleset. The "on main" check only catches mistakes, since a tag on another commit runs that commit's copy of the workflow.

4. **Publish.** Check the draft on GitHub (assets, notes, whether it's a pre-release), then publish it. Turning on the repository's immutable releases setting keeps a published release's assets from ever changing.

## Dry runs

On a pull request that changes the workflow or the release scripts, or when run by hand from the Actions tab (even on a tag), the workflow does everything except create the release. Only a pushed tag creates one. The archives are named `scpm-dev-<target>.tar.gz` and kept as run artifacts.

## Between releases

Local development builds without `SCPM_EMBED_HELPERS_DIR` find `scpm`'s helper JARs in the checkout's `worker/target/out/jvm` output.

## Verifying a download

```bash
sha256sum -c SHA256SUMS --ignore-missing      # macOS without coreutils: shasum -a 256 -c SHA256SUMS --ignore-missing
gh attestation verify scpm-v0.2.0-x86_64-unknown-linux-musl.tar.gz --repo gatorcse/scpm
```

The macOS binaries aren't signed or notarized. macOS quarantines a file downloaded through a browser, so remove the quarantine attribute (`xattr -d com.apple.quarantine scpm`) or download with `curl`.
