#!/usr/bin/env bash
# Regenerates worker/helpers.txt from a clean build: `sbt "helperList RELEASE"` (default: none)
# in a fresh copy of worker/ with an empty sbt cache. The pins must come from a clean build:
# an incremental compile, or sbt 2's disk cache, can produce class files that differ from the
# from-scratch build CI and the release workflow check against (the same code, pickled
# differently).
set -euo pipefail

release=${1:-none}
root=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# worker/ as it is in this checkout, uncommitted changes included, without build output.
rsync -a --exclude target/ --exclude .bsp/ --exclude .metals/ --exclude .idea/ --exclude .scpm/ \
  "$root/worker/" "$tmp/worker/"
# In the foreground (`--server`), so no sbt server outlives this or misses this environment.
(cd "$tmp/worker" && sbt --server -batch \
  "set Global / localCacheDirectory := file(\"$tmp/sbt-cache\")" "helperList $release")
cp "$tmp/worker/helpers.txt" "$root/worker/helpers.txt"
git -C "$root" --no-pager diff --stat -- worker/helpers.txt
