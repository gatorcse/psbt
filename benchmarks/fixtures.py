"""Build definitions are generated from one source graph for each tool."""

import json
import shutil
import subprocess

from mirror import URL

SCALA = "3.9.0"
SBT = "1.13.0"
BLEEP = "1.0.0-M15"
REAL = "5bc7e07c7e9361e7275ffcb823c6404fd7c3aa51"
CATS = "org.typelevel::cats-core:2.13.0"
MUNIT = "org.scalameta::munit:1.1.0"
EXTRA = "org.typelevel::cats-free:2.13.0"
MAIN = "app.Main"
SUITE = "app.MainSuite"
SCALAC = ["-deprecation", "-feature", "-java-output-version", "17"]
JAVAC = ["--release", "17", "-parameters", "-proc:none"]


def write(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text + "\n")


def upstream(dest):
    if not dest.exists():
        subprocess.run(
            [
                "git",
                "clone",
                "--quiet",
                "--depth=1",
                "--branch",
                "v1.5.0",
                "https://github.com/typelevel/case-insensitive.git",
                dest,
            ],
            check=True,
        )
    sha = subprocess.check_output(
        ["git", "-C", dest, "rev-parse", "HEAD"], text=True
    ).strip()
    dirty = subprocess.check_output(["git", "-C", dest, "status", "--porcelain"])
    if sha != REAL or dirty:
        raise ValueError("Expected clean case-insensitive v1.5.0 checkout")


def graph(size):
    # name -> (upstream modules, external dependencies)
    if size == "real":
        return {
            "core": ([], [CATS]),
            "testing": (["core"], ["org.scalacheck::scalacheck:1.18.1"]),
            "app": (["testing"], []),
        }
    modules = {"javalib": ([], []), "util": ([], [CATS])}
    if size == "medium":
        for n in range(32):
            deps = (
                ["util"]
                if n < 4
                else [f"lib{n - 4}", f"lib{4 * (n // 4 - 1) + (n + 1) % 4}"]
            )
            modules[f"lib{n}"] = (deps, [CATS] if n % 4 == 0 else [])
    modules["app"] = (
        ["javalib", "util"] + [f"lib{i}" for i in range(28, 32) if size == "medium"],
        [],
    )
    return modules


def sources(tree, size, checkout):
    if size == "real":
        for project, dirs in {
            "core": ["core/src/main/scala", "core/src/main/scala-3"],
            "testing": ["testing/src/main/scala"],
            "app-test": ["tests/shared/src/test/scala", "tests/jvm/src/test/scala"],
        }.items():
            for src in dirs:
                shutil.copytree(
                    checkout / src, tree / project / "src/scala", dirs_exist_ok=True
                )
        greeting = 'org.typelevel.ci.CIString("hello").toString'
    else:
        write(
            tree / "javalib/src/java/Words.java",
            """package demo;
public final class Words { public static String upper(String s) { return s.toUpperCase(java.util.Locale.ROOT); } }""",
        )
        write(
            tree / "util/src/scala/Greeting.scala",
            """package demo
object Greeting {
  import cats.syntax.all._
  def greet(s: String): String = List(s).mkString_("", "; ", "!")
}""",
        )
        for name, (deps, _) in graph(size).items():
            if name.startswith("lib"):
                terms = [
                    'Greeting.greet("x").length' if d == "util" else d + ".value"
                    for d in deps
                ]
                write(
                    tree / name / "src/scala/Library.scala",
                    f"package demo\nobject {name} {{ def value: Int = {' + '.join(terms)} }}",
                )
        greeting = 'demo.Words.upper(demo.Greeting.greet("hello"))'
    write(
        tree / "app/src/scala/Main.scala",
        f"""package app
object Main {{
  def greeting: String = {greeting}
  def main(args: Array[String]): Unit = println("BENCH_MAIN=" + greeting)
}}""",
    )
    write(
        tree / "app-test/src/scala/MainSuite.scala",
        """package app
class MainSuite extends munit.FunSuite {
  test("greets") { assert(Main.greeting.nonEmpty); println("BENCH_CASE=greets") }
  test("platform") { assert(System.getProperty("java.version").nonEmpty); println("BENCH_CASE=platform") }
}""",
    )


def config(tree, tool, size, extra=False, comment=False):
    modules = graph(size)
    tests = [MUNIT]
    if size == "real":
        tests += [
            "org.typelevel::cats-laws:2.13.0",
            "org.typelevel::discipline-munit:2.0.0",
        ]
    if extra:
        modules["app"][1].append(EXTRA)
    if tool == "scpm":
        workspace = {
            "modules": list(modules),
            "toolchain": {"scala": SCALA},
            "repositories": [{"id": "local", "url": URL + "/"}],
        }
        write(tree / "scpm-workspace.yaml", json.dumps(workspace))
        for name, (deps, external) in modules.items():

            def coords(strings):
                return dict(d.rsplit(":", 1) for d in strings)

            doc = {
                "release": 17,
                "sources": ["src/java" if name == "javalib" else "src/scala"],
                "dependencies": {
                    **dict.fromkeys(deps, "workspace:*"),
                    **coords(external),
                },
            }
            if name == "javalib":
                doc.update(scala="none", javacOptions=["-parameters", "-proc:none"])
            else:
                doc.update(scalacOptions=SCALAC[:2])
            if name == "util" and size == "small":
                doc.update(scala=[SCALA, "2.13.18"])
            if name == "app":
                doc.update(
                    mainClass=MAIN,
                    testSources=["../app-test/src/scala"],
                    testDependencies=coords(tests),
                )
            write(
                tree / name / "scpm.yaml",
                json.dumps(doc) + ("\n# comment" if comment and name == "app" else ""),
            )
        return
    if size == "small":
        modules["util213"] = modules["util"]
        if not (tree / "util213").exists():
            shutil.copytree(tree / "util/src", tree / "util213/src")
    if tool == "bleep":
        projects = {}
        modules["app-test"] = (["app"], tests)
        for name, (deps, external) in modules.items():
            p = {"platform": {"name": "jvm"}}
            if name == "javalib":
                p["java"] = {"options": " ".join(JAVAC)}
            else:
                p["scala"] = {
                    "version": "2.13.18" if name == "util213" else SCALA,
                    "options": "-deprecation -feature -release:17"
                    if name == "util213"
                    else " ".join(SCALAC),
                }
            if name == "app-test":
                p["isTestProject"] = True
            if name == "app":
                p["platform"]["mainClass"] = MAIN
            if deps:
                p["dependsOn"] = deps
            if external:
                p["dependencies"] = external
            projects[name] = p
        doc = {
            "$schema": "https://raw.githubusercontent.com/oyvindberg/bleep/master/schema.json",
            "$version": BLEEP,
            "jvm": {"name": "system"},
            "projects": projects,
        }
        write(
            tree / "bleep.yaml",
            json.dumps(doc, indent=2) + ("\n# comment" if comment else ""),
        )
        return

    def sbtdep(d):
        org, pair = d.split("::")
        lib, version = pair.split(":")
        return f'"{org}" %% "{lib}" % "{version}"'

    def seq(items):
        return "Seq(" + ", ".join(map(json.dumps, items)) + ")"

    lines = [
        f'ThisBuild / scalaVersion := "{SCALA}"',
        f"ThisBuild / scalacOptions := {seq(SCALAC)}",
        f"ThisBuild / javacOptions := {seq(JAVAC)}",
    ]
    for name, (deps, external) in modules.items():
        settings = [
            'Compile / unmanagedSourceDirectories := Seq(baseDirectory.value / "src" / "scala", baseDirectory.value / "src" / "java")'
        ]
        if name == "javalib":
            settings.extend(["autoScalaLibrary := false", "crossPaths := false"])
        if name == "util213":
            settings.extend(
                [
                    'scalaVersion := "2.13.18"',
                    'scalacOptions := Seq("-deprecation", "-feature", "-release:17")',
                ]
            )
        elif name != "javalib":
            settings.append(
                'scalacOptions ++= Seq("-sourceroot", (LocalRootProject / baseDirectory).value.getAbsolutePath)'
            )
        settings.extend("libraryDependencies += " + sbtdep(d) for d in external)
        if name == "app":
            settings.append(
                'Test / unmanagedSourceDirectories := Seq(baseDirectory.value.getParentFile / "app-test" / "src" / "scala")'
            )
            settings.extend(
                "libraryDependencies += " + sbtdep(d) + " % Test" for d in tests
            )
        declaration = (
            f'lazy val {name} = project.in(file("{name}")).settings('
            + ",\n  ".join(settings)
            + ")"
        )
        if deps:
            declaration += ".dependsOn(" + ", ".join(deps) + ")"
        lines.append(declaration)
    lines.append(
        'lazy val root = project.in(file(".")).aggregate(' + ", ".join(modules) + ")"
    )
    write(tree / "project/build.properties", "sbt.version=" + SBT)
    write(tree / "build.sbt", "\n\n".join(lines) + ("\n// comment" if comment else ""))
