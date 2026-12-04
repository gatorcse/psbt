#!/usr/bin/env bash
# Regenerates worker/helpers.txt (the resolver sidecar's pinned third-party Maven dependencies).
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
# In the foreground (`--server`), so no sbt server outlives this or misses this environment.
(cd "$root/worker" && sbt --server -batch helperList)
git -C "$root" --no-pager diff --stat -- worker/helpers.txt
