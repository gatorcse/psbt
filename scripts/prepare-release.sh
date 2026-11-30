#!/usr/bin/env bash
# Prepares the release of scpm VERSION (e.g. 0.2.0) in this checkout: sets the version in
# Cargo.toml and Cargo.lock, and rewrites worker/helpers.txt to name the release vVERSION with
# freshly built jars. It commits nothing and pushes nothing; docs/releasing.md has the rest.
set -euo pipefail

version=${1:?usage: scripts/prepare-release.sh VERSION (e.g. 0.2.0)}
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || {
  echo "error: '$version' is not a version like 0.2.0 or 0.2.0-rc.1" >&2
  exit 2
}
cd "$(dirname "$0")/.."
[[ -z $(git status --porcelain) ]] || {
  echo "error: the working tree has changes; commit or set them aside first" >&2
  exit 1
}

# The workspace's version: the first `version = ` line after [workspace.package].
awk -v v="$version" '
  /^\[/ { in_pkg = ($0 == "[workspace.package]") }
  in_pkg && !done && /^version = / { print "version = \"" v "\""; done = 1; next }
  { print }
' Cargo.toml > Cargo.toml.new
mv Cargo.toml.new Cargo.toml
grep -q "^version = \"$version\"$" Cargo.toml || { echo "error: could not set the version in Cargo.toml" >&2; exit 1; }
# Updates only the workspace's own entries in Cargo.lock.
cargo update --workspace --offline --quiet

(cd worker && sbt -batch "helperList v$version")
grep -qx "release v$version" worker/helpers.txt

git --no-pager diff --stat
cat <<EOF

Prepared v$version. Next:
  1. commit this on a branch, open a PR and merge it once CI is green;
  2. tag the merge commit on main and push the tag:
       git tag -a v$version -m "scpm v$version" <commit> && git push origin v$version
  3. the release workflow attaches everything to a draft release; check it, then publish it.
EOF
