"""Exercise the Rust graph codec with a local Maven repository and temporary workspaces."""

import argparse
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import os
from pathlib import Path
import subprocess
import tempfile
import threading


class Quiet(SimpleHTTPRequestHandler):
    def log_message(self, *_):
        pass


def publish(repo, name, version="1", *, group="fixture", body="", classifier=""):
    path = repo / group.replace(".", "/") / name / version
    path.mkdir(parents=True, exist_ok=True)
    stem = f"{name}-{version}"
    if not classifier:
        (path / f"{stem}.pom").write_text(
            f"<project><modelVersion>4.0.0</modelVersion><groupId>{group}</groupId>"
            f"<artifactId>{name}</artifactId><version>{version}</version>{body}</project>"
        )
    (path / f"{stem}{classifier}.jar").write_bytes(b"fixture")


def dep(name):
    return (f"<dependency><groupId>fixture</groupId><artifactId>{name}</artifactId>"
            "<version>1</version></dependency>")


def repository(repo):
    for i in range(69):
        publish(repo, f"lib{i}")
    publish(repo, "lib0", "2")
    for i in range(20):
        publish(repo, f"root{i}", body="<dependencies>" +
                "".join(dep(f"lib{n}") for n in range(i, i + 50)) + "</dependencies>")
        for classifier in ("linux", "mac"):
            publish(repo, f"root{i}", classifier=f"-{classifier}")
    publish(repo, "platform", body="<packaging>pom</packaging><dependencyManagement><dependencies>" +
            "".join(dep(f"lib{i}") for i in range(50)) + "</dependencies></dependencyManagement>")
    publish(repo, "scala-library", "2.13.18", group="org.scala-lang")
    publish(repo, "scala3-library_3", "3.3.9", group="org.scala-lang")
    for suffix in ("_3", "_2.13"):
        publish(repo, f"cross{suffix}")


def workspace(path, url, case, count, *, version="1"):
    path.mkdir(exist_ok=True)
    settings = f"repositories: [{{id: local, url: '{url}'}}]\n"
    if case == "bom":
        settings += "boms: {fixture:platform: '1'}\n"
    if case == "native":
        settings += "lock:\n  nativeClassifiers:\n" + "".join(
            f"    - {{module: 'fixture:root{i}', natives: {{linux-x86_64: linux, macos-aarch64: mac}}}}\n"
            for i in range(20))
    names = [f"module{i:02}" for i in range(count)]
    (path / "scpm-workspace.yaml").write_text(settings + f"modules: {names}\n")
    for i, name in enumerate(names):
        module = path / name
        module.mkdir(exist_ok=True)
        scala = "['3.3.9', '2.13.18']" if case == "cross" else "none"
        if case == "bom":
            deps = "".join(f"  fixture:lib{n}: bom\n" for n in range(50))
        elif case == "native":
            deps = "".join(f"  fixture:root{n}: '1'\n" for n in range(20))
        elif case == "cross":
            deps = "  fixture::cross: '1'\n"
        elif case == "large":
            deps = f"  fixture:root{i % 20}: '1'\n"
        else:
            deps = f"  fixture:lib{i}: '{version if i == 0 else '1'}'\n"
        (module / "scpm.yaml").write_text(f"scala: {scala}\ndependencies:\n{deps}")


def compare(before, after):
    diff = subprocess.run(["git", "diff", "--no-index", "--numstat", before, after],
                          text=True, capture_output=True)
    if diff.returncode not in (0, 1):
        diff.check_returncode()
    return diff.stdout.split()[:2]


def run(base, url, target, timing):
    config = base / "config.yaml"
    config.write_text("")
    env = dict(os.environ, SCPM_TEST_SKIP_BOOT="1", SCPM_NO_DAEMON="1", SCPM_DAEMON_DIR=str(base / "daemon"),
               COURSIER_CACHE=str(base / "cache"), SCPM_CONFIG=str(config))
    env.pop("CI", None)
    example = target / "examples" / "lock_graphs"

    def install(path):
        subprocess.run([target / "scpm", "-C", path, "install", "--json"], env=env,
                       check=True, stdout=subprocess.DEVNULL)

    for case, count in (("small", 1), ("large", 20), ("cross", 3), ("bom", 1), ("native", 1)):
        path = base / case
        workspace(path, url, case, count)
        install(path)
        before = (path / "scpm-lock.yaml").read_bytes()
        subprocess.run([*timing, example, path], env=env, check=True)
        if (path / "scpm-lock.yaml").read_bytes() != before:
            raise RuntimeError("benchmark modified the lock")

    path = base / "locality"
    for label, version, count in (("original", "1", 2), ("bump", "2", 2), ("add", "1", 3), ("remove", "1", 2)):
        workspace(path, url, "small", count, version=version)
        install(path)
        with (base / label).open("wb") as output:
            subprocess.run([example, "--print-indexed", path], env=env, check=True, stdout=output)
    if (base / "original").read_bytes() != (base / "remove").read_bytes():
        raise RuntimeError("removing a variant did not reproduce the original bytes")
    for edit in ("bump", "add"):
        print(edit, "added/removed", *compare(base / "original", base / edit))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("target", type=Path, help="directory containing scpm and examples/lock_graphs")
    parser.add_argument("--time", nargs=argparse.REMAINDER, help="e.g. /usr/bin/time -l on macOS")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        base = Path(tmp)
        repo = base / "repo"
        repository(repo)
        handler = partial(Quiet, directory=repo)
        with ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                run(base, f"http://127.0.0.1:{server.server_port}/", args.target.resolve(), args.time or [])
            finally:
                server.shutdown()


if __name__ == "__main__":
    main()
