"""Prepare a disposable small project for an IntelliJ cross-check or trace its BSP import."""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import threading
import time
from pathlib import Path

from bench import require_jdk
from bsp import read_message
from mirror import mirror
from tools import PROXY, Build


def trace(root):
    settings = json.loads((root / "server.json").read_text())
    proc = subprocess.Popen(
        [settings["binary"], "bsp"],
        cwd=root / "p",
        env=settings["env"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
    )
    start = time.monotonic()

    def forward(reader, writer, record):
        try:
            while True:
                msg = read_message(reader)
                if record and "method" in msg:
                    event = {
                        "seconds": time.monotonic() - start,
                        "method": msg["method"],
                        "targets": len((msg.get("params") or {}).get("targets", [])),
                    }
                    with (root / "trace.jsonl").open("a") as log:
                        print(json.dumps(event), file=log)
                body = json.dumps(msg).encode()
                writer.write(f"Content-Length: {len(body)}\r\n\r\n".encode() + body)
                writer.flush()
                if record and msg.get("method") == "build/exit":
                    return
        except (EOFError, BrokenPipeError):
            return

    reader = threading.Thread(
        target=forward, args=(proc.stdout, sys.stdout.buffer, False)
    )
    reader.start()
    forward(sys.stdin.buffer, proc.stdin, True)
    proc.stdin.close()
    reader.join()
    return proc.wait()


def sync_times(lines, path):
    pattern = re.compile(r"External project \[(.*?)\] sync executed in (\d+) ms\.")
    for line in lines:
        match = pattern.search(line)
        if match and Path(match[1]).resolve() == path.resolve():
            yield int(match[2])


def native_settings(b, plugin_repo):
    """IDEA starts its own sbt JVM outside the benchmark process environment."""
    repositories = b.home / "repositories"
    if plugin_repo:
        if not plugin_repo.is_dir():
            raise ValueError("Expected the Scala plugin's local repo directory")
        with repositories.open("a") as out:
            print("  jetbrains: " + plugin_repo.resolve().as_uri() + "/", file=out)
    settings = {
        "user.home": str(b.home),
        "coursier.cache": b.env["COURSIER_CACHE"],
        "sbt.override.build.repos": "true",
        "sbt.repository.config": str(repositories),
        "sbt.global.base": str(b.home / ".sbt" / "1.0"),
        "sbt.boot.directory": str(b.home / ".sbt" / "boot"),
        "sbt.ivy.home": str(b.home / ".ivy2"),
    }
    options = [f"-D{k}={v}" for k, v in settings.items()]
    (b.tree / ".jvmopts").write_text(
        "\n".join([*options, *PROXY, "-XX:ActiveProcessorCount=3"]) + "\n"
    )
    # Capture the actual import JVM. IDE versions differ in their handling of
    # project options. Reject any mismatch before accepting a GUI observation.
    keys = ", ".join(json.dumps(k) for k in ["java.home", *settings])
    with (b.tree / "build.sbt").open("a") as out:
        print(
            f'\nval recordImport = IO.writeLines(file("import-jvm.txt"), '
            f'Seq({keys}).map(k => k + "=" + sys.props.getOrElse(k, "")))',
            file=out,
        )
    return settings


def verify_native(tree, settings):
    props = dict(
        line.split("=", 1)
        for line in (tree / "import-jvm.txt").read_text().splitlines()
    )
    mismatches = [k for k, v in settings.items() if props.get(k) != v]
    if mismatches:
        raise ValueError(f"Reject this native import. IDEA ignored {mismatches}")
    try:
        require_jdk(Path(props["java.home"]))
    except (KeyError, OSError, ValueError) as exc:
        raise ValueError(
            f"Reject this native import. IDEA ran sbt with {props.get('java.home')}. "
            "The sbt importer must use Temurin 25.0.5.1+2."
        ) from exc


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("root", type=Path)
    parser.add_argument("--trace", action="store_true")
    parser.add_argument("--idea-log", type=Path)
    parser.add_argument("--data", type=Path)
    parser.add_argument("--tool", choices=["scpk", "sbt"], default="scpk")
    parser.add_argument(
        "--plugin-repo",
        type=Path,
        help="Local Scala plugin repo for native sbt imports",
    )
    args = parser.parse_args()
    root = args.root.resolve()
    if args.trace:
        sys.exit(trace(root))
    if args.idea_log:
        with args.idea_log.open(errors="replace") as log:
            print(list(sync_times(log, root / "p")))
        return
    if args.data is None:
        parser.error("Preparing an IDEA project requires --data")

    jdk = Path(os.environ["JAVA_HOME"]).resolve()
    require_jdk(jdk)

    binary = Path(os.environ["SCPK_BIN"]).resolve()
    if any(c.isspace() for c in str(root)):
        parser.error("Use a private IDEA project path without whitespace")
    root.mkdir(parents=True)
    with (
        (root / "prepare.log").open("wb") as log,
        mirror(args.data.resolve() / "maven") as hits,
    ):
        b = Build(
            root,
            args.tool,
            "small",
            jdk,
            binary,
            None,
            log,
        )
        if args.tool == "scpk":
            shutil.copyfile(args.data / "small.lock", b.tree / "scpk-lock.yaml")
            b.measure("compile")
            b.invoke(b.scpk + ["ide", "bsp"])
            path = b.tree / ".bsp/scpk.json"
            info = json.loads(path.read_text())
            info["argv"] = [
                sys.executable,
                str(Path(__file__).resolve()),
                str(root),
                "--trace",
            ]
            (root / "server.json").write_text(
                json.dumps({"binary": str(binary), "env": b.env})
            )
            path.write_text(json.dumps(info, indent=2))
        else:
            b.measure("compile")
            expected = native_settings(b, args.plugin_repo)
        print(b.tree, flush=True)
        count = len(hits)
        input(
            "Open the printed path in IDEA. After sync, close the project and press Enter here. "
        )
        if args.tool == "sbt":
            verify_native(b.tree, expected)
        print(f"Mirror GETs during import: {len(hits) - count}")


if __name__ == "__main__":
    main()
