"""Private server cleanup checks. All tool invocations are mocked."""

import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, call

from tools import Build


class BleepCleanup(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        b = self.build = Build.__new__(Build)
        b.home = Path(tmp.name) / "h"
        b.tool = "bleep"
        b.bleep = ["bleep", f"-Duser.home={b.home}"]
        b.shell = None
        b.invoke = Mock()

    def record(self, location, workdir=None):
        folder = self.build.home / location / "socket" / "2bedbf8f5eae0093"
        folder.mkdir(parents=True)
        path = folder / "server.json"
        path.write_text(json.dumps({"workingDir": str(workdir or folder)}))
        return path

    def test_kill_only_the_private_server(self):
        b = self.build
        self.record("cache/other")
        for location in ("Library/Caches/build.bleep", "cache/bleep"):
            with self.subTest(location=location):
                b.invoke.reset_mock()
                with b.warm():
                    server = self.record(location)
                self.assertEqual(
                    b.invoke.call_args_list,
                    [
                        call(b.bleep + ["server", "config", "mode", "shared"]),
                        call(b.bleep + ["server", "kill", server.parent.name]),
                        call(b.bleep + ["server", "config", "mode", "per-invocation"]),
                    ],
                )
                server.unlink()

    def test_no_record_invalidates_a_successful_run(self):
        with (
            self.assertRaisesRegex(RuntimeError, "No Bleep server record"),
            self.build.warm(),
        ):
            pass

    def test_preserve_build_error_if_cleanup_also_fails(self):
        with (
            self.assertRaisesRegex(ValueError, "compile failed") as error,
            self.build.warm(),
        ):
            raise ValueError("compile failed")
        self.assertIn("No Bleep server record", error.exception.__notes__[0])

    def test_reject_mismatched_directory(self):
        self.record("cache/bleep", self.build.home.parent)
        with self.assertRaisesRegex(ValueError, "Unexpected Bleep"):
            self.build.stop_bleep()
        self.build.invoke.assert_not_called()

    def test_reject_record_outside_trial(self):
        outside = self.record("../other/bleep")
        server = self.record("cache/bleep")
        server.unlink()
        server.symlink_to(outside)
        with self.assertRaisesRegex(ValueError, "outside trial home"):
            self.build.stop_bleep()
        self.build.invoke.assert_not_called()
