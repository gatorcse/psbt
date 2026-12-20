"""Isolated POSIX tool processes and timing boundaries for the JVM benchmarks."""

import contextlib
import json
import os
import re
import select
import subprocess
import time
from pathlib import Path

from bsp import Client
from fixtures import MAIN, SUITE, config, sources, write
from mirror import URL

TOOLS = ("scpm", "sbt", "bleep")
PROMPT = b"sbt:root> "
PROXY = [
    "-Dhttps.proxyHost=127.0.0.1",
    "-Dhttps.proxyPort=1",
    "-Dhttp.proxyHost=127.0.0.1",
    "-Dhttp.proxyPort=1",
    "-Dhttp.nonProxyHosts=127.0.0.1|localhost",
]


def environment(home, jdk):
    home.mkdir(parents=True)
    write(home / "repositories", "[repositories]\n  local\n  mirror: " + URL + "/")
    write(
        home / "mirrors", "local.from=https://repo1.maven.org/maven2\nlocal.to=" + URL
    )
    opts = [f"-Duser.home={home}", "-XX:ActiveProcessorCount=3", *PROXY]
    return {
        "TERM": "dumb",
        "NO_COLOR": "1",
        "HOME": str(home),
        "JAVA_HOME": str(jdk),
        "PATH": str(jdk / "bin") + os.pathsep + os.environ["PATH"],
        "JAVA_TOOL_OPTIONS": " ".join(opts),
        "LANG": "en_US.UTF-8",
        "LC_ALL": "C",
        "COURSIER_CACHE": str(home / "coursier"),
        "COURSIER_REPOSITORIES": URL,
        "COURSIER_MIRRORS": str(home / "mirrors"),
        "XDG_CACHE_HOME": str(home / "cache"),
        "XDG_CONFIG_HOME": str(home / "config"),
        "XDG_DATA_HOME": str(home / "data"),
        "SCPM_CACHE_DIR": str(home / "scpm"),
        "SCPM_DAEMON_DIR": str(home / "d"),
        "SCPM_DAEMON_FALLBACK_DIR": str(home / "d"),
        "SCPM_NO_DAEMON": "1",
    }


def collect(p, start, prompt=False, timeout=300):
    """Drain stdout through completion while capturing the first application line separately."""
    data = bytearray()
    first = None
    end = start + timeout
    while True:
        if not select.select([p.stdout], [], [], max(0, end - time.monotonic()))[0]:
            raise TimeoutError(bytes(data[-800:]))
        chunk = os.read(p.stdout.fileno(), 65536)
        if not chunk:
            if prompt:
                raise RuntimeError(bytes(data[-1500:]))
            break
        data.extend(chunk)
        if first is None and b"BENCH_MAIN=" in data[-len(chunk) - 32 :]:
            first = time.monotonic() - start
        if prompt and data.endswith((PROMPT, b"\x1b[?2004h>....")):
            break
    if not prompt:
        p.wait(timeout=30)
    return bytes(data).decode(errors="replace"), time.monotonic() - start, first


class Build:
    def __init__(self, base, tool, size, jdk, binary, upstream, log):
        self.tree = base / "p"
        self.home = base / "h"
        self.tool, self.size, self.log = tool, size, log
        self.env = environment(self.home, jdk)
        self.tree.mkdir()
        sources(self.tree, size, upstream)
        config(self.tree, tool, size)
        self.sbt = [
            "sbt",
            "--server",
            "-Dsbt.color=never",
            "-Dsbt.supershell=false",
            "-Dsbt.override.build.repos=true",
            f"-Dsbt.repository.config={self.home}/repositories",
        ]
        self.bleep = ["bleep", f"-Duser.home={self.home}", *PROXY]
        self.scpm = [str(binary)]
        self.shell = None
        if tool == "bleep":
            self.invoke(self.bleep + ["server", "config", "mode", "per-invocation"])

    def start(self, argv, interactive=False):
        return subprocess.Popen(
            argv,
            cwd=self.tree,
            env=self.env,
            stdout=subprocess.PIPE,
            stdin=subprocess.PIPE if interactive else subprocess.DEVNULL,
            stderr=subprocess.STDOUT,
        )

    def invoke(self, argv):
        start = time.monotonic()
        if self.shell is not None and isinstance(argv, str):
            self.shell.stdin.write((argv + "\n").encode())
            self.shell.stdin.flush()
            result = collect(self.shell, start, prompt=True)
            code = 0
        else:
            if isinstance(argv, str):
                argv = self.sbt + ["-batch", argv]
            with self.start(argv) as p:
                try:
                    result = collect(p, start)
                except BaseException:
                    p.kill()
                    raise
                code = p.returncode
        out = result[0]
        self.log.write(("$ " + str(argv) + "\n" + out + "\n").encode())
        self.log.flush()
        if code or "[error]" in out:
            raise RuntimeError(f"{argv} failed ({code})\n{out[-1700:]}")
        return result

    def commands(self, op):
        if self.tool == "sbt":
            return {
                "resolve": "update",
                "compile": "Test/compile",
                "run": f"app/runMain {MAIN}",
                "suite": f"app/testOnly {SUITE}",
                "case": f"app/testOnly {SUITE} -- --tests=greets",
            }[op]
        if self.tool == "scpm":
            return (
                self.scpm
                + {
                    "resolve": ["install"],
                    "compile": ["compile", "--tests"],
                    "run": ["run", "app"],
                    "idea": ["ide", "idea"],
                    "suite": ["test", "app", "--suite", SUITE],
                    "case": ["test", "app", "--suite", SUITE, "-t", "greets"],
                }[op]
            )
        test = ["test", "app-test", "--no-tui", "--only", SUITE, "--show-output"]
        return (
            self.bleep
            + {
                "resolve": ["build", "evicted"],
                "compile": ["compile", "--no-tui"],
                "run": ["run", "--no-tui", "app"],
                "suite": test,
                "case": test + ["--test-arg=--tests=greets"],
            }[op]
        )

    def measure(self, op):
        out, seconds, first = self.invoke(self.commands(op))
        if op == "run":
            if (
                first is None
                or ("BENCH_MAIN=hello" if self.size == "real" else "BENCH_MAIN=HELLO!")
                not in out
            ):
                raise ValueError("Expected main output missing\n" + out[-700:])
            return first
        if op in ("suite", "case"):
            names = ["greets", "platform"] if op == "suite" else ["greets"]
            if sorted(re.findall(r"BENCH_CASE=(\w+)", out)) != names:
                raise ValueError(f"Unexpected test selection: {out[-800:]}")
            expected = len(names)
            if not re.search(rf"(?:\b{expected} passed\b|Passed {expected}\b)", out):
                raise ValueError(f"{op}: expected {expected} passes\n" + out[-850:])
        if op == "idea" and not (self.tree / ".idea/modules.xml").is_file():
            raise ValueError("Missing IDEA project")
        return seconds

    @contextlib.contextmanager
    def warm(self):
        if self.tool == "scpm":
            self.env.pop("SCPM_NO_DAEMON")
        elif self.tool == "bleep":
            self.invoke(self.bleep + ["server", "config", "mode", "shared"])
        else:
            self.shell = self.start(
                self.sbt + ["-Dsbt.server.autostart=false", "shell"], True
            )
        failure = None
        try:
            if self.shell:
                collect(self.shell, time.monotonic(), prompt=True)
            yield
        except BaseException as exc:
            failure = exc
            raise
        finally:
            if self.shell:
                p, self.shell = self.shell, None
                if p.poll() is None:
                    try:
                        p.communicate(b"exit\n", timeout=30)
                    except subprocess.TimeoutExpired:
                        p.terminate()
                        p.wait(timeout=10)
            elif self.tool == "bleep":
                try:
                    self.stop_bleep()
                    self.invoke(
                        self.bleep + ["server", "config", "mode", "per-invocation"]
                    )
                except Exception as exc:
                    if failure is None:
                        raise
                    failure.add_note(f"Bleep cleanup failed: {exc}")
            else:
                self.invoke(self.scpm + ["daemon", "stop"])
                self.env["SCPM_NO_DAEMON"] = "1"

    def stop_bleep(self):
        # Bleep uses platform-specific cache directories under the trial home.
        servers = [
            p
            for p in self.home.glob("**/socket/*/server.json")
            if p.parents[2].name in ("build.bleep", "bleep")
        ]
        if not servers:
            raise RuntimeError(f"No Bleep server record under {self.home}")
        for server in servers:
            if not server.resolve().is_relative_to(self.home.resolve()):
                raise ValueError("Bleep server record outside trial home")
            record = json.loads(server.read_text())
            if Path(record["workingDir"]).resolve() != server.parent.resolve():
                raise ValueError("Unexpected Bleep server directory")
            self.invoke(self.bleep + ["server", "kill", server.parent.name])

    @contextlib.contextmanager
    def bsp(self):
        args = {
            "scpm": self.scpm + ["bsp"],
            "bleep": self.bleep + ["bsp"],
            "sbt": self.sbt + ["-bsp"],
        }[self.tool]
        client = Client(args, self.tree, self.env, self.log)
        try:
            client.initialize(self.tree)
            yield client
        finally:
            try:
                client.close()
            finally:
                if (
                    self.tool == "sbt"
                    and (self.tree / "project/target/active.json").exists()
                ):
                    self.invoke(["sbt", "--client", "shutdown"])


def products(build):
    tree = build.tree
    roots = {
        "scpm": [tree / ".scpm/out"],
        "bleep": [tree / ".bleep/projects"],
        "sbt": [
            p / "target" for p in tree.iterdir() if p.is_dir() and p.name != "project"
        ],
    }[build.tool]
    outputs = {}
    for root in roots:
        for p in root.rglob("*"):
            if p.suffix not in (".class", ".tasty"):
                continue
            paths = p.relative_to(root).parts
            name = root.parent.name if build.tool == "sbt" else paths[0].split("@")[0]
            if paths[0].endswith("@jvm-2.13"):
                name = "util213"
            if "test-classes" in paths:
                name = "app-test"
            index = next(
                (i for i, v in enumerate(paths) if v in ("classes", "test-classes")),
                None,
            )
            if index is not None:
                outputs["/".join([name, *paths[index + 1 :]])] = p
    if not {"app/app/Main.class", "app-test/app/MainSuite.class"}.issubset(outputs):
        raise ValueError(f"Missing products: {list(outputs)[:10]}")
    return outputs
