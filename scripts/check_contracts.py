"""Conservative compatibility check for scpk's generated JSON Schema subset."""

import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCHEMAS = "schema/api"


def git(*args):
    return subprocess.check_output(["git", *args], cwd=ROOT, text=True)


def compare(old, new, path, *, request):
    """Preserve existing fields exactly. Allow extra output and optional input fields."""
    if isinstance(old, list) and isinstance(new, list) and len(old) == len(new):
        for i, (before, after) in enumerate(zip(old, new)):
            compare(before, after, f"{path}/{i}", request=request)
        return
    if not isinstance(old, dict) or not isinstance(new, dict):
        if type(old) is not type(new) or old != new:
            raise ValueError(f"{path} changed from {old!r} to {new!r}")
        return

    fields = old.get("properties", {})
    old_required = set(old.get("required", []))
    new_required = set(new.get("required", []))
    if old_required != (new_required & fields.keys()) or (request and new_required != old_required):
        raise ValueError(f"{path} changed required fields")
    added = new.get("properties", {}).keys() - fields.keys()
    if added and not request and old.get("additionalProperties", True) is not True:
        raise ValueError(f"{path} old clients reject extra fields")
    if added and request and old.get("additionalProperties", True) is not False:
        raise ValueError(f"{path} new input constraints on previously open fields")
    for key in sorted(old.keys() | new.keys()):
        if key in ("title", "description", "required"):
            continue
        if key in ("properties", "$defs"):
            for name, child in old.get(key, {}).items():
                if name not in new.get(key, {}):
                    raise ValueError(f"{path}/{key}/{name} removed")
                compare(child, new[key][name], f"{path}/{key}/{name}", request=request)
        elif key not in old or key not in new:
            raise ValueError(f"{path}/{key} added or removed")
        else:
            compare(old[key], new[key], f"{path}/{key}", request=request)


def check(base):
    # Also check the PR base so new, unreleased contracts are protected.
    tags = git("tag", "--merged", base, "--sort=-version:refname", "--list", "v*")
    release = next((t for t in tags.splitlines() if re.fullmatch(r"v\d+\.\d+\.\d+", t)), None)
    for ref in dict.fromkeys([base, release]):
        if ref is None:
            continue
        print(f"Checking CLI contracts against {ref}")
        for name in git("ls-tree", "-r", "--name-only", ref, "--", SCHEMAS).splitlines():
            if not name.endswith(".json"):
                continue
            path = ROOT / name
            if not path.is_file():
                raise ValueError(f"removed contract {name}")
            compare(
                json.loads(git("show", f"{ref}:{name}")),
                json.loads(path.read_text()),
                name,
                request=path.parent.name == "update-batch",
            )


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit("usage: python3 scripts/check_contracts.py <base-revision>")
    try:
        check(sys.argv[1])
    except ValueError as error:
        sys.exit(f"Incompatible CLI contract: {error}. Preserve the existing version.")
