"""Resolve all benchmark fixture locks into a new directory for review."""

import argparse
import json
import os
import sys
import tempfile
from pathlib import Path

from bench import SIZES, require_jdk
from fixtures import upstream
from mirror import manifest, mirror
from tools import Build


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", required=True, type=Path, help="New directory")
    parser.add_argument("--data", type=Path, help="Reuse prepared inputs offline")
    args = parser.parse_args()
    if args.output.exists():
        parser.error("Choose a new output directory")
    if not os.getenv("SCPK_BIN") or not os.getenv("JAVA_HOME"):
        parser.error("Set SCPK_BIN and JAVA_HOME")
    binary = Path(os.environ["SCPK_BIN"]).resolve(strict=True)
    jdk = Path(os.environ["JAVA_HOME"]).resolve(strict=True)
    require_jdk(jdk)
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
        base = Path(tmp).resolve()
        data = args.data or base
        checkout = data / "upstream"
        repo = data / "maven"
        if args.data:
            if not (checkout / ".git").exists() or not repo.is_dir():
                parser.error("Offline refresh requires the real checkout and mirror")
            if manifest(repo) != json.loads((data / "mirror.json").read_text()):
                parser.error("Mirror has changed since preparation")
        upstream(checkout)
        locks = {}
        with mirror(repo, seed=args.data is None):
            for size in SIZES:
                build = Build(
                    base / size, "scpk", size, jdk, binary, checkout, sys.stderr.buffer
                )
                build.measure("resolve")
                locks[size] = (build.tree / "scpk-lock.yaml").read_bytes()
        args.output.mkdir(parents=True)
        for size, content in locks.items():
            (args.output / f"{size}.yaml").write_bytes(content)


if __name__ == "__main__":
    main()
