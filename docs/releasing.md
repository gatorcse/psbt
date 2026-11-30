# Releasing scpm

A release is a `v*` tag on main plus a GitHub release with these assets:

| Asset | What it is |
| --- | --- |
| `scpm-vX.Y.Z-<target>.tar.gz` | the `scpm` binary (with the README and both licence files) for `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`, `aarch64-apple-darwin` and `x86_64-apple-darwin`. The Linux binaries are static. |
| `<sha256>.jar` | each of scpm's JVM helper jars pinned in `worker/helpers.txt`, named by content. Release binaries download these (design §5.2.1). |
| `helpers.txt` | the list those binaries embed |
| `SHA256SUMS` | the sha256 of every other asset |

Every asset also has a [build provenance attestation](https://docs.github.com/en/actions/security-for-github-actions/using-artifact-attestations) tying it to the workflow run and commit that built it.

## Steps

1. **Prepare.** In a clean checkout of main:

   ```bash
   scripts/prepare-release.sh 0.2.0
   ```

   This sets the version in `Cargo.toml` and `Cargo.lock`, and rewrites `worker/helpers.txt` to name the release `v0.2.0`, with jars from a clean build (`scripts/helper-list.sh v0.2.0`). Commit the result on a branch, open a PR, and merge it once CI is green. CI rebuilds the helper jars and checks that they match the list byte for byte.

2. **Tag** the merge commit and push the tag:

   ```bash
   git tag -a v0.2.0 -m "scpm v0.2.0" <merge commit>
   git push origin v0.2.0
   ```

3. **The `release` workflow** (`.github/workflows/release.yml`) runs on the tag. It:
   - checks that the tag matches `Cargo.toml`'s version and the release named in `worker/helpers.txt`, and that the tagged commit is on main;
   - rebuilds the helper jars on Linux and checks them against the pins (`sbt "helperList v0.2.0; helperAssets"` must leave `helpers.txt` unchanged). This is the reproducibility check: the jars it uploads are the ones the binaries pin;
   - builds the binary for each target with the Rust version `mise.toml` pins (`cargo build --release --locked`);
   - smoke-tests the binaries for Linux x86_64, Linux arm64 and macOS arm64 (the Intel macOS binary is built on an arm64 runner and isn't run). Each binary, unpacked outside the checkout, runs `init` on a new project, `install` with the resolver sidecar, then `ci`, `why` and `run`, with only a JDK installed (no coursier CLI). Every jar in `helpers.txt` (compile worker, test runner, and the resolver's whole closure) must be downloaded from a local server laid out like a `helperMirror` (`<sha256>.jar`);
   - writes `SHA256SUMS`, attests every asset, and attaches everything to a **draft** release with generated notes.

   The workflow never publishes. If the draft already exists (a rerun), it replaces that draft's assets. After uploading it checks that the draft holds exactly the assets this run built; don't publish a draft whose run failed or is still going. If the release is already published, the run fails, so release a new version instead.

   Restrict who can push `v*` tags with a tag ruleset. The "on main" check only catches mistakes, since a tag on another commit runs that commit's copy of the workflow.

4. **Publish.** Check the draft on GitHub (assets, notes, whether it's a pre-release), then publish it. Only then do the helper jars download for anyone (a draft's assets answer 404), and the binaries and the jars they pin become public together. Turning on the repository's immutable releases setting keeps a published release's assets from ever changing.

## Dry runs

On a pull request that changes the workflow or the release scripts, or when run by hand from the Actions tab (even on a tag), the workflow does everything except create the release. Only a pushed tag creates one. The archives are named `scpm-dev-<target>.tar.gz` and kept as run artifacts.

## Between releases

Main's `worker/helpers.txt` must always match a clean build of its worker sources. The CI `test` job rebuilds the helper jars from scratch whenever `worker/` changes, and fails if the list doesn't match. After changing a helper, run `scripts/helper-list.sh` and commit the list. It builds a fresh copy of `worker/` with an empty sbt cache, because a jar from an incremental compile (or from sbt 2's disk cache) can differ from a clean one with the same code. Without an argument the list says `release none`: those jars aren't on any release yet. A release build of such a list runs a checkout's own helper jars, or downloads the pinned ones through `helperMirror`.

## Verifying a download

```bash
sha256sum -c SHA256SUMS --ignore-missing      # macOS without coreutils: shasum -a 256 -c SHA256SUMS --ignore-missing
gh attestation verify scpm-v0.2.0-x86_64-unknown-linux-musl.tar.gz --repo gatorcse/scpm
```

The macOS binaries aren't signed or notarized. macOS quarantines a file downloaded through a browser, so remove the quarantine attribute (`xattr -d com.apple.quarantine scpm`) or download with `curl`.
