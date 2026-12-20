"""Measure Git churn on two controlled perturbations of the Cats capture."""

import json
import subprocess
import tempfile
from copy import deepcopy
from pathlib import Path

from size import HERE, STRATEGIES, measure


def perturbations(original):
    # Keep child requests and all transitive selections unchanged, so we only
    # measure the effect of moving one direct pin and its selected coordinate.
    bump = deepcopy(original)
    for graph in bump["graphs"]:
        for node in graph["nodes"]:
            if node[0] == "org.scalameta:munit_3:1.3.6":
                node[0] = "org.scalameta:munit_3:1.3.7"
                for request in node[1]:
                    if request[0] is None:
                        request[1] = "1.3.7"

    variant = deepcopy(original)
    for graph in variant["graphs"]:
        graph["contexts"] += [
            name.replace("kernel@", "extra@") for name in graph["contexts"] if name.startswith("kernel@")
        ]
    return {"bump": bump, "copy": variant}


def main():
    fixture = json.loads((HERE / "cats.json").read_bytes())
    print("change refs strategy added removed")
    with tempfile.TemporaryDirectory() as directory:
        left, right = (Path(directory) / name for name in ("before", "after"))
        for compact in (True, False):
            _, original = measure(fixture, compact)
            for change, modified in perturbations(fixture).items():
                _, outputs = measure(modified, compact)
                for strategy in STRATEGIES:
                    left.write_bytes(original[strategy])
                    right.write_bytes(outputs[strategy])
                    diff = subprocess.run(
                        ["git", "diff", "--no-index", "--numstat", left, right],
                        stdout=subprocess.PIPE,
                        text=True,
                    )
                    if diff.returncode != 1:
                        raise RuntimeError(f"expected changed graph, git returned {diff.returncode}")
                    print(change, "compact" if compact else "full", strategy, *diff.stdout.split()[:2])


if __name__ == "__main__":
    main()
