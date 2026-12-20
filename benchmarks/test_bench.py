"""Fast harness checks. No JVM, GitHub, compiler or package repository required."""

import io
import json
import queue
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from bench import require_jdk, table
from bsp import METHODS, Client, read_message
from fixtures import config, graph, sources
from idea_check import native_settings, sync_times, verify_native
from mirror import manifest
from tools import TOOLS, Build, environment, products
from verify import compare, target


class Protocol(unittest.TestCase):
    def test_byte_framing_and_optional_headers(self):
        buf = io.BytesIO()
        for value in ("こんにちは", "A"):
            body = json.dumps({"value": value}, ensure_ascii=False).encode()
            buf.write(
                b"launch message\nContent-Length: %d\r\nContent-Type: application/json\r\n\r\n"
                % len(body)
                + body
            )
        buf.seek(0)
        self.assertEqual(read_message(buf)["value"], "こんにちは")
        self.assertEqual(read_message(buf)["value"], "A")
        with self.assertRaises(EOFError):
            read_message(io.BytesIO(b"Content-Length: 10\r\n\r\n{}"))

    def client(self, replies):
        client = Client.__new__(Client)
        client.pending = queue.Queue()
        client.counter = 0
        client.process = SimpleNamespace(stdin=io.BytesIO())
        for msg in replies:
            client.pending.put(msg)
        return client

    def test_out_of_order_and_notifications(self):
        client = self.client(
            [
                {"method": "build/taskStart"},
                {"id": 2, "result": True},
                {"id": 1, "result": False},
            ]
        )
        self.assertEqual(
            client.group({"first": {}, "second": {}}), {"first": False, "second": True}
        )

    def test_unexpected_and_failed_response(self):
        for msg in [{"id": 4, "result": []}, {"id": 1, "error": {"code": -32601}}]:
            with self.assertRaises(ValueError):
                self.client([msg]).request("build/initialize", {})

    def test_idea_trace(self):
        client = self.client([{"id": i + 1, "result": {"items": []}} for i in range(6)])
        client.capabilities = {k + "Provider": True for k in METHODS}
        targets = [
            {"id": {"uri": str(i)}, "languageIds": ["java", "scala"] if i else ["java"]}
            for i in range(5)
        ]
        client.metadata(targets, METHODS)
        output = client.process.stdin
        output.seek(0)
        calls = [read_message(output) for _ in range(6)]
        self.assertEqual(
            [msg["method"] for msg in calls],
            [
                "buildTarget/" + k
                for k in [
                    "sources",
                    "dependencySources",
                    "resources",
                    "outputPaths",
                    "scalacOptions",
                    "javacOptions",
                ]
            ],
        )
        self.assertEqual(
            [len(x["params"]["targets"]) for x in calls], [5, 5, 5, 5, 4, 1]
        )

    def test_log_selection(self):
        lines = [
            "External project [/tmp/other] sync executed in 77 ms.",
            "External project [/tmp/p] sync executed in 20 ms.",
            "External project [/tmp/p] sync executed in 300 ms.",
        ]
        self.assertEqual(list(sync_times(lines, Path("/tmp/p"))), [20, 300])


class Fixtures(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.temp = Path(temp.name)

    def test_reject_wrong_jdk_build_before_preparation(self):
        release = self.temp / "release"
        release.write_text('IMPLEMENTOR_VERSION="Temurin-25.0.4+1"')
        with self.assertRaisesRegex(ValueError, "Temurin"):
            require_jdk(self.temp)
        release.write_text('IMPLEMENTOR_VERSION="Temurin-25.0.5.1+2"')
        require_jdk(self.temp)

    def test_private_caches(self):
        with patch.dict(
            "os.environ",
            {"SCPM_DAEMON_DIR": "external", "SBT_OPTS": "bad", "CI": "true"},
        ):
            for i in range(2):
                home = self.temp / str(i)
                env = environment(home, Path("/jdk"))
                self.assertFalse({"CI", "SBT_OPTS"} & env.keys())
                for key in [
                    "HOME",
                    "SCPM_CACHE_DIR",
                    "SCPM_DAEMON_DIR",
                    "SCPM_DAEMON_FALLBACK_DIR",
                    "COURSIER_CACHE",
                ]:
                    self.assertTrue(Path(env[key]).is_relative_to(home))
                self.assertIn(f"-Duser.home={home}", env["JAVA_TOOL_OPTIONS"])

    def test_native_import_rejects_ignored_idea_options(self):
        home = self.temp / "h"
        tree = self.temp / "p"
        tree.mkdir()
        env = environment(home, self.temp)
        build = SimpleNamespace(home=home, tree=tree, env=env)
        expected = native_settings(build, self.temp)
        opts = (tree / ".jvmopts").read_text()
        self.assertIn(f"-Dsbt.repository.config={home / 'repositories'}", opts)
        self.assertIn(f"-Dcoursier.cache={home / 'coursier'}", opts)
        (self.temp / "release").write_text('IMPLEMENTOR_VERSION="Temurin-25.0.5.1+2"')
        props = tree / "import-jvm.txt"
        props.write_text(f"java.home={self.temp}\n")
        with self.assertRaisesRegex(ValueError, "user.home"):
            verify_native(tree, expected)
        with props.open("a") as log:
            for k, v in expected.items():
                print(f"{k}={v}", file=log)
        verify_native(tree, expected)
        (self.temp / "release").write_text('JAVA_VERSION="23.0.2"')
        with self.assertRaisesRegex(ValueError, "IDEA ran sbt"):
            verify_native(tree, expected)

    def test_fixtures_and_reload(self):
        self.assertEqual(len(graph("small")), 3)
        self.assertEqual(len(graph("medium")), 35)
        for tool, path in zip(TOOLS, ["app/scpm.yaml", "build.sbt", "bleep.yaml"]):
            tree = self.temp / tool
            sources(tree, "small", None)
            config(tree, tool, "small")
            before = (tree / path).read_text()
            config(tree, tool, "small", comment=True)
            self.assertEqual(
                (tree / path).read_text().splitlines()[:-1], before.splitlines()
            )
            config(tree, tool, "small", extra=True)
            self.assertNotIn("cats-free", before)
            self.assertIn("cats-free", (tree / path).read_text())
            if tool != "scpm":
                for folder in ["util", "util213"]:
                    self.assertEqual(
                        manifest(tree / folder / "src"), manifest(tree / "util/src")
                    )

    def test_no_missing_output(self):
        with self.assertRaises(ValueError):
            products(SimpleNamespace(tree=self.temp, tool="scpm"))

    def test_cross_build_and_test_names(self):
        self.assertEqual(target("util@jvm-2.13"), "util213")
        self.assertEqual(target("util@jvm-3"), "util")
        self.assertEqual(target("app@jvm-3:test"), "app-test")

    def test_case_hash_and_multiplicity(self):
        def evidence(jars, classes):
            return {"classpaths": {"app": jars}, "outputs": classes}

        baseline = evidence(["a"], ["b"])
        for other in [
            evidence(["a", "a"], ["b"]),
            evidence(["changed"], ["b"]),
            evidence(["a"], []),
        ]:
            with self.assertRaises(ValueError):
                compare(baseline, other)

    def test_selection(self):
        b = Build.__new__(Build)
        b.tool = "sbt"
        with (
            patch.object(
                b, "invoke", return_value=("BENCH_CASE=platform\nPassed 1", 1, 0)
            ),
            self.assertRaises(ValueError),
        ):
            b.measure("case")
        with patch.object(
            b, "invoke", return_value=("BENCH_CASE=greets\nPassed 1", 1, 0)
        ):
            self.assertEqual(b.measure("case"), 1)

    def test_median_spread_and_missing_trials(self):
        rows = [
            {"tool": tool, "fixture": "small", "seconds": {"warm/body": v + i}}
            for i, tool in enumerate(TOOLS)
            for v in [2, 9, 3, 8, 4]
        ]
        text = table(rows[::-1], 5)
        self.assertIn(
            "4.0000 [2.0000, 9.0000] | 5.0000 [3.0000, 10.0000] | 6.0000 [4.0000, 11.0000]",
            text,
        )
        with self.assertRaises(ValueError):
            table(rows[:-1], 5)
