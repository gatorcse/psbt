import json
import unittest
from copy import deepcopy
from unittest.mock import patch

from check_contracts import ROOT, SCHEMAS, check, compare


class Contracts(unittest.TestCase):
    def test_release_is_checked_even_when_the_base_matches(self):
        name = "schema/api/update-batch/v1.json"
        current = (ROOT / name).read_text()
        released = json.loads(current)
        released["$defs"]["TargetedPin"]["required"].remove("from")

        def history(command, *args):
            if command == "tag":
                self.assertIn("main", args)
                return "v2.0.0-rc1\nv1.10.0\nv1.9.0\n"
            if command == "ls-tree":
                return name
            self.assertEqual(command, "show")
            return {"main:" + name: current, "v1.10.0:" + name: json.dumps(released)}[args[0]]

        with patch("check_contracts.git", side_effect=history), self.assertRaisesRegex(ValueError, "required"):
            check("main")

    def test_output(self):
        old = json.loads((ROOT / SCHEMAS / "deps/v1.json").read_text())
        new = deepcopy(old)
        declaration = new["$defs"]["Declaration"]
        declaration["properties"]["future"] = {"type": "string"}
        declaration["required"].append("future")
        compare(old, new, "deps", request=False)
        declaration["properties"]["coord"]["type"] = "number"
        with self.assertRaisesRegex(ValueError, "coord/type"):
            compare(old, new, "deps", request=False)
        del declaration["properties"]["coord"]
        with self.assertRaisesRegex(ValueError, "coord removed"):
            compare(old, new, "deps", request=False)

    def test_input(self):
        old = json.loads((ROOT / SCHEMAS / "update-batch/v1.json").read_text())
        new = deepcopy(old)
        pin = new["$defs"]["TargetedPin"]
        pin["properties"]["future"] = {"type": "string"}
        compare(old, new, "batch", request=True)
        pin["required"].append("future")
        with self.assertRaisesRegex(ValueError, "required"):
            compare(old, new, "batch", request=True)

    def test_unchanged_omission_and_version_guarantees(self):
        old = json.loads((ROOT / SCHEMAS / "outdated/v1.json").read_text())
        new = deepcopy(old)
        new["required"].remove("outdated")
        with self.assertRaisesRegex(ValueError, "required"):
            compare(old, new, "outdated", request=False)
        new = deepcopy(old)
        new["properties"]["schemaVersion"]["const"] = 2
        with self.assertRaisesRegex(ValueError, "schemaVersion/const"):
            compare(old, new, "outdated", request=False)
