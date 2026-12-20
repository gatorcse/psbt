"""Offline regression checks for the lock graph sizing experiment."""

import json
import unittest
from unittest.mock import patch

from lock_graphs import size


class GraphSizes(unittest.TestCase):
    def test_sample_sizes_and_reconstruction(self):
        # Contexts, then duplicate / whole / shared for compact and full coordinates.
        expected = {
            "cats": (60, [27543, 4064, 3135], [70648, 10657, 8121]),
            "cats-effect": (160, [84853, 9873, 5895], [213348, 25036, 14433]),
            "http4s": (80, [169409, 25324, 9311], [444974, 66832, 24699]),
        }
        for name, (count, short, full) in expected.items():
            fixture = json.loads((size.HERE / f"{name}.json").read_bytes())
            for compact, lengths in [(True, short), (False, full)]:
                with self.subTest(name=name, compact=compact):
                    n, outputs = size.measure(fixture, compact)
                    self.assertEqual(n, count)
                    self.assertEqual(list(map(len, outputs.values())), lengths)
                    fixture["graphs"].reverse()
                    fixture["systems"].reverse()
                    self.assertEqual(size.measure(fixture, compact), (n, outputs))

    def test_system_additions_and_removals(self):
        name = "core@jvm-3:runtime"
        root = ["org:root:1", [[None, "1"]]]
        base = [root, ["org:lib:2", [[0, "1"]]]]
        systems = ["a", "b", "c", "d", "e"]
        groups = [
            {"contexts": [name], "systems": systems[:3], "nodes": base},
            {"contexts": [name], "systems": ["d"], "nodes": [root]},
            {
                "contexts": [name],
                "systems": ["e"],
                "nodes": [*base, ["org:native:1", [[0, "1"]]]],
            },
        ]
        fixture = {"systems": systems, "graphs": groups}
        graphs = size.load_graphs(fixture, False)
        doc = size.encode(graphs, systems, "shared")
        self.assertEqual(doc["edges"]["org:root:1"], ("org:lib:2@1",))
        self.assertEqual(len(doc["contexts"]), 3)
        restored = size.reconstruct(doc, systems)
        self.assertEqual(restored[name, "d"][1], {"org:root:1": ()})
        self.assertEqual(restored[name, "e"][1]["org:root:1"], ("org:lib:2@1", "org:native:1"))
        self.assertEqual(graphs, restored)
        size.measure(fixture, True)

    def test_distinct_paths_through_same_module_and_cycle(self):
        # Left reaches leaf through shared, right excludes it. The leaf points back to left.
        nodes = [
            ["g:left:1", [[None, "1"], [4, "1"]]],
            ["g:right:2", [[None, "1"], [None, "2"]]],
            ["g:shared:1", [[0, "1"]]],
            ["g:shared:1", [[1, "1"]]],
            ["g:leaf:1", [[2, "1"]]],
        ]
        fixture = {"systems": ["a"], "graphs": [{"contexts": ["cp"], "nodes": nodes}]}
        graphs = size.load_graphs(fixture, False)
        doc = size.encode(graphs, ["a"], "shared")
        roots, edges = size.reconstruct(doc, ["a"])["cp", "a"]
        self.assertEqual(roots, ("g:left:1", "g:right:2", "g:right:2@1"))
        self.assertEqual(edges["g:right:2"], ("g:shared:1~2",))
        self.assertEqual(edges["g:shared:1~2"], ())
        self.assertEqual(edges["g:shared:1"], ("g:leaf:1",))
        self.assertEqual(edges["g:leaf:1"], ("g:left:1",))
        size.measure(fixture, True)

    def test_reject_unreachable_nodes_and_collisions(self):
        fixture = {
            "systems": ["a"],
            "graphs": [{"contexts": ["cp"], "nodes": [["g:a:1", [[None, "1"]]], ["g:b:1", []]]}],
        }
        with self.assertRaisesRegex(ValueError, "did not recover"):
            size.measure(fixture, False)
        with patch.object(size.hashlib, "sha256") as digest:
            digest.return_value.hexdigest.return_value = "abcdef01"
            with self.assertRaisesRegex(ValueError, "ambiguous compact"):
                size.measure(fixture, True)
