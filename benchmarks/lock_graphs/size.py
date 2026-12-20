"""Compare added YAML bytes for #244. This sketch never reads or writes a workspace."""

import argparse
import hashlib
import json
import re
from collections import Counter, defaultdict
from pathlib import Path

HERE = Path(__file__).parent
STRATEGIES = ("duplicate", "whole", "shared")


def load_graphs(fixture, compact):
    """Turn incoming requests into outgoing edges, retaining distinct path occurrences."""
    graphs = {}
    aliases = {}
    for group in fixture["graphs"]:
        ids = []
        counts = Counter()
        for gav, _ in group["nodes"]:
            # Restrict the scratch format to these plain YAML keys and reserved separators.
            if not re.fullmatch(r"[\w.-]+:[\w.-]+:[\w.+-]+", gav):
                raise ValueError(f"unsupported fixture coordinate: {gav}")
            ref = "x" + hashlib.sha256(gav.encode()).hexdigest()[:8] if compact else gav
            if aliases.setdefault(ref, gav) != gav:
                raise ValueError(f"ambiguous compact reference: {ref}")
            counts[ref] += 1
            ids.append(ref if counts[ref] == 1 else f"{ref}~{counts[ref]}")

        roots = []
        edges = {node: [] for node in ids}
        for node, (gav, parents) in zip(ids, group["nodes"], strict=True):
            version = gav.rsplit(":", 1)[1]
            for parent, request in parents:
                if parent is not None and not 0 <= parent < len(ids):
                    raise ValueError(f"invalid parent index: {parent}")
                dest = roots if parent is None else edges[ids[parent]]
                dest.append(node if version == request else f"{node}@{request}")

        graph = tuple(sorted(roots)), {k: tuple(sorted(v)) for k, v in edges.items()}
        for name in group["contexts"]:
            for system in group.get("systems", fixture["systems"]):
                key = name, system
                if key in graphs:
                    raise ValueError(f"duplicate context: {key}")
                graphs[key] = graph

    expected = {(name, system) for name, _ in graphs for system in fixture["systems"]}
    if graphs.keys() != expected:
        raise ValueError("inconsistent systems")
    return graphs


def shared_edges(graphs):
    # Count only contexts in which the path node occurs. Break ties independently
    # of resolver traversal order. Empty child lists participate in the vote.
    votes = defaultdict(Counter)
    for _, edges in graphs.values():
        for node, children in edges.items():
            votes[node][children] += 1
    return {
        node: min(counts, key=lambda children: (-counts[children], children))
        for node, counts in votes.items()
    }


def encode(graphs, systems, strategy):
    """Group equal graphs, optionally after extracting common child lists."""
    common = shared_edges(graphs) if strategy == "shared" else {}
    groups = defaultdict(lambda: defaultdict(list))
    for (name, system), (roots, edges) in sorted(graphs.items()):
        diff = tuple(sorted((k, v) for k, v in edges.items() if v != common.get(k, ())))
        # With no sharing even identical contexts have separate rows.
        identity = (name, system) if strategy == "duplicate" else None
        groups[roots, diff, identity][name].append(system)

    result = {"edges": {k: v for k, v in sorted(common.items()) if v}, "contexts": []}
    for (roots, diff, _), members in groups.items():
        use = []
        for name, selected in members.items():
            if selected == sorted(systems):
                use.append(name)
            else:
                use.extend([name, system] for system in selected)
        result["contexts"].append({"use": use, "roots": roots, **dict(diff)})
    return result


def reconstruct(doc, systems):
    """Follow only reachable occurrences. An explicit [] removes inherited edges."""
    graphs = {}
    for group in doc["contexts"]:
        roots = tuple(group["roots"])
        pending = list(roots)
        edges = {}
        while pending:
            node = pending.pop().partition("@")[0]
            if node not in edges:
                edges[node] = tuple(group.get(node, doc["edges"].get(node, ())))
                pending.extend(edges[node])
        for member in group["use"]:
            name, selected = (member, systems) if isinstance(member, str) else (member[0], [member[1]])
            for system in selected:
                key = name, system
                if key in graphs:
                    raise ValueError(f"overlapping context: {key}")
                graphs[key] = roots, edges
    return graphs


def render(doc):
    """YAML block maps and flow lists, as in the original sizing experiment."""
    lines = ["edges:" if doc["edges"] else "edges: {}"]
    for key, children in doc["edges"].items():
        lines.append(f"  {key}: {json.dumps(children)}")
    lines.append("contexts:")
    for group in doc["contexts"]:
        lines.append("- use: " + json.dumps(group["use"]))
        for key, values in group.items():
            if key != "use":
                lines.append(f"  {key}: {json.dumps(values)}")
    return ("\n".join(lines) + "\n").encode()


def measure(fixture, compact):
    graphs = load_graphs(fixture, compact)
    outputs = {}
    for strategy in STRATEGIES:
        doc = encode(graphs, fixture["systems"], strategy)
        if reconstruct(doc, fixture["systems"]) != graphs:
            raise ValueError(f"{strategy} did not recover original graphs")
        outputs[strategy] = render(doc)
    return len(graphs), outputs


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, help="new directory for inspecting YAML fragments")
    args = parser.parse_args()
    if args.output:
        args.output.mkdir(parents=True)
    print("sample refs contexts v1 duplicate whole shared total growth")
    for path in sorted(HERE.glob("*.json")):
        fixture = json.loads(path.read_bytes())
        base = fixture["v1Bytes"]
        for compact in (True, False):
            refs = "compact" if compact else "full"
            n, outputs = measure(fixture, compact)
            if args.output:
                for kind, data in outputs.items():
                    (args.output / f"{path.stem}-{refs}-{kind}.yaml").write_bytes(data)
            added = len(outputs["shared"])
            print(path.stem, refs, n, base, *map(len, outputs.values()), base + added, f"{added/base:.1%}")


if __name__ == "__main__":
    main()
