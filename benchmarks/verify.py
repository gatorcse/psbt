"""Normalize BSP target names, absolute roots and option order across the three builds."""

from pathlib import Path
from urllib.parse import unquote, urlsplit

from fixtures import JAVAC, SCALAC, graph
from mirror import digest
from tools import products


def target(name):
    if name == "util@jvm-2.13":
        return "util213"
    if name == "app@jvm-3:test":
        return "app-test"
    return name.split("@")[0]


def check(build, data, extra=False):
    names = {t["id"]["uri"]: target(t["displayName"]) for t in data["targets"]}
    needed = set(graph(build.size)) | {"app-test"}
    if build.size == "small":
        needed.add("util213")
    classes = sorted(products(build))
    if {p.split("/")[0] for p in classes} != needed:
        raise ValueError(f"Missing compiled outputs: {needed} vs {classes[:10]}")
    paths = {}
    for item in data["scalacOptions"]:
        name = names[item["target"]["uri"]]
        if name not in needed or name == "javalib":
            continue
        options = item["options"]
        expected = (
            ["-deprecation", "-feature", "-release:17"] if name == "util213" else SCALAC
        )
        if "-sourceroot" in options:
            pos = options.index("-sourceroot")
            if Path(options[pos + 1]).resolve() != build.tree:
                raise ValueError("Unexpected source root")
            options = options[:pos] + options[pos + 2 :]
        if options != expected:
            raise ValueError(f"{name} compiler options {options} vs {expected}")
        jars = []
        for uri in item["classpath"]:
            p = Path(unquote(urlsplit(uri).path))
            if p.suffix == ".jar":
                # Make group, artifact, version and filename part of the identity.
                rel = p.relative_to(
                    build.home / "coursier" / "http" / "127.0.0.1%3A18479"
                )
                jars.append((str(rel), digest(p)))
        if not jars:
            raise ValueError(f"No external classpath for {name}")
        paths[name] = sorted(jars)
    if set(paths) != needed - {"javalib"}:
        raise ValueError(f"Incomplete BSP classpaths {paths.keys()}")
    if any("/cats-free_3/" in path for path, _ in paths["app"]) != extra:
        raise ValueError("BSP reload did not reflect the dependency change")
    if "javalib" in needed:
        if data["javacOptions"]:
            (opts,) = [
                x["options"]
                for x in data["javacOptions"]
                if names[x["target"]["uri"]] == "javalib"
            ]
            if sorted(opts) != sorted(JAVAC):
                raise ValueError(f"Unexpected javac flags {opts}")
        java = products(build)["javalib/demo/Words.class"].read_bytes()
        if int.from_bytes(java[6:8], "big") != 61 or b"MethodParameters" not in java:
            raise ValueError("Expected Java 17 output with parameter metadata")
    return {"outputs": classes, "classpaths": paths}


def compare(left, right):
    if left["outputs"] != right["outputs"]:
        raise ValueError(
            f"Class/TASTy differences: {set(left['outputs']) ^ set(right['outputs'])}"
        )
    for name, jars in left["classpaths"].items():
        if jars != right["classpaths"].get(name):
            raise ValueError(
                f"Classpath mismatch in {name}: {jars} vs {right['classpaths'].get(name)}"
            )
