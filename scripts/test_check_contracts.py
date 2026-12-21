import json
import unittest
from copy import deepcopy

from check_contracts import ROOT, SCHEMAS, compare


class Contracts(unittest.TestCase):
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
