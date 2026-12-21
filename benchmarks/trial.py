"""One independent build per tool and trial. Side effects stay in private directories."""

import shutil
import tempfile
import time
from pathlib import Path

from bsp import EXTRA
from fixtures import JAVAC, config
from mirror import digest
from tools import Build, products
from verify import check, compare


def run(base, tool, size, jdk, binary, upstream, lock, log, requests):
    times, evidence = {}, {}

    def start(folder):
        b = Build(Path(folder), tool, size, jdk, binary, upstream, log)
        if (b.home / "coursier").exists() or (b.tree / "scpk-lock.yaml").exists():
            raise ValueError("Cold run was already populated")
        return b

    def cold(b, operation):
        n = len(requests)
        elapsed = b.measure(operation)
        fetched = requests[n:]
        if not any("cats-core_3" in k for k in fetched):
            raise ValueError(
                f"{tool} {operation} did not consult the local mirror for Cats"
            )
        evidence[operation + "_requests"] = len(fetched)
        return elapsed

    with tempfile.TemporaryDirectory(dir=base) as tmp:
        b = start(tmp)
        times["cold-unlocked/resolve"] = cold(b, "resolve")
        if tool == "scpk":
            current = b.tree / "scpk-lock.yaml"
            if digest(current) != digest(lock):
                raise ValueError("Resolution changed from the fixture lock")
            # IDEA downloads source JARs. Keep those out of the separate BSP home.
            times["warm-cache/idea"] = b.measure("idea")

    with tempfile.TemporaryDirectory(dir=base) as tmp:
        b = start(tmp)
        current = b.tree / "scpk-lock.yaml"
        if tool == "scpk":
            shutil.copyfile(lock, current)
        times["cold-clone/compile"] = cold(b, "compile")
        original = sorted(products(b))
        if tool == "scpk" and digest(current) != digest(lock):
            raise ValueError("Cold clone rewrote lock")
        times["warm-cache/compile"] = b.measure("compile")
        source = b.tree / "app/src/scala/Main.scala"
        initial = source.read_text()
        body = initial.replace('"hello"', '"hello!"')
        abi = body.replace("object Main {", "object Main {\n  def apiVersion: Int = 1")
        output = products(b)["app/app/Main$.class"]

        def edit(text):
            before = digest(output)
            source.write_text(text)
            elapsed = b.measure("compile")
            if digest(output) == before:
                raise ValueError("Edited application was not recompiled")
            return elapsed

        with b.warm():
            # A no-op alone would never start the scpk worker.
            edit(body)
            edit(initial)
            if tool == "sbt" and size != "real":
                args = b.invoke("show javalib/Compile/javacOptions")[0]
                if not all(opt in args for opt in JAVAC):
                    raise ValueError("sbt javac settings do not match")
            if tool == "scpk" and not list((b.home / "d").rglob("*.sock")):
                evidence["daemon"] = b.invoke(b.scpk + ["daemon", "ls", "--json"])[
                    0
                ].strip()
                if evidence["daemon"] in ("", "[]"):
                    raise ValueError("No warm scpk daemon")
            times["warm/compile"] = b.measure("compile")
            times["warm/body"] = edit(body)
            times["warm/abi"] = edit(abi)
            edit(initial)
            for op in ("suite", "case", "run"):
                times["warm/" + op] = b.measure(op)
        if original != sorted(products(b)):
            raise ValueError("Restoring the edit changed the output set")

        # Measure startup through the last response, excluding shutdown and validation.
        start_time = time.monotonic()
        with b.bsp() as client:
            client.request("workspace/reload", {})
            data = client.sync()
            times["warm-cache/bsp"] = time.monotonic() - start_time
            t = time.monotonic()
            data.update(client.metadata(data["targets"], EXTRA))
            times["warm/bsp-extra"] = time.monotonic() - t
            baseline = check(b, data)
            evidence["bsp"] = {
                k: len(v) if v is not None else None for k, v in data.items()
            }
            for action in ("sync", "comment", "dependency"):
                if action != "sync":
                    config(
                        b.tree,
                        tool,
                        size,
                        extra=action == "dependency",
                        comment=action == "comment",
                    )
                t = time.monotonic()
                if action != "sync":
                    client.request("workspace/reload", {})
                data = client.sync()
                times["warm/bsp-" + action] = time.monotonic() - t
                actual = check(b, data, action == "dependency")
                if action != "dependency":
                    compare(baseline, actual)
        if (b.home / "coursier/https").exists():
            raise ValueError("External Coursier cache path found")
        return times, evidence, baseline, actual
