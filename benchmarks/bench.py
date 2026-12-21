"""Run the scpk, sbt and Bleep comparison. See README.md for prerequisites and scope."""

import argparse
import json
import os
import platform
import shutil
import statistics
import subprocess
import tempfile
from pathlib import Path

from fixtures import BLEEP, REAL, SBT, SCALA, upstream
from mirror import digest, manifest, mirror
from tools import TOOLS
from trial import run
from verify import compare

HERE = Path(__file__).resolve().parent
SIZES = ("small", "medium", "real")


def save(path, value):
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n")


def output(*args):
    return subprocess.check_output(
        args, text=True, cwd=HERE, stderr=subprocess.STDOUT
    ).strip()


def require_jdk(jdk):
    release = (jdk / "release").read_text()
    if 'IMPLEMENTOR_VERSION="Temurin-25.0.5.1+2"' not in release:
        raise ValueError("Set JAVA_HOME to Temurin 25.0.5.1+2")


def machine(jdk, binary, args):
    if platform.system() == "Darwin":
        model = output("sysctl", "-n", "hw.model")
        cpu = output("sysctl", "-n", "machdep.cpu.brand_string")
        ram = int(output("sysctl", "-n", "hw.memsize"))
        power = output("pmset", "-g", "batt").splitlines()[0]
        thermal = output("pmset", "-g", "therm")
    else:
        model_path = Path("/sys/class/dmi/id/product_name")
        model = (
            model_path.read_text().strip()
            if model_path.exists()
            else platform.machine()
        )
        cpu = next(
            (
                v.split(":", 1)[-1].strip()
                for v in Path("/proc/cpuinfo").read_text().splitlines()
                if v.startswith("model name")
            ),
            platform.machine(),
        )
        ram = os.sysconf("SC_PHYS_PAGES") * os.sysconf("SC_PAGE_SIZE")
        power = thermal = args.notes or "unknown"
    return {
        "os": platform.platform(),
        "model": model,
        "cpu": cpu,
        "cpus": os.cpu_count(),
        "ram_bytes": ram,
        "power": power,
        "thermal": thermal,
        "notes": args.notes,
        "python": platform.python_version(),
        "jdk": output(jdk / "bin/java", "-version"),
        "scpk": output(binary, "--version"),
        "scpk_sha256": digest(binary),
        "sbt": SBT,
        "bleep": BLEEP,
        "scala": SCALA,
        "real_revision": REAL,
        "commit": output("git", "rev-parse", "HEAD"),
        "harness": {p.name: digest(p) for p in sorted(HERE.glob("*.py"))},
        "dirty": bool(output("git", "status", "--porcelain")),
    }


def release():
    if os.environ.get("SCPK_BIN"):
        return Path(os.environ["SCPK_BIN"]).resolve(strict=True)
    root = HERE.parent
    subprocess.run(
        ["mise", "exec", "--", "sbt", "--server", "-batch", "embedHelpers"],
        cwd=root / "worker",
        check=True,
    )
    subprocess.run(
        ["mise", "exec", "--", "cargo", "build", "--release", "--locked", "-p", "scpk"],
        cwd=root,
        env=dict(
            os.environ, SCPK_EMBED_HELPERS_DIR=str(root / "worker/target/embed-helpers")
        ),
        check=True,
    )
    return root / "target/release/scpk"


def table(rows, count):
    lines = [
        "# Local JVM measurements",
        "",
        f"Seconds, median [minimum, maximum] across {count} repetitions. Lower is faster.",
        "The commands do different work for resolution. See the methodology before comparing.",
        "",
    ]
    for size in dict.fromkeys(row["fixture"] for row in rows):
        lines += [
            "## " + size,
            "",
            "| State / operation | scpk | sbt | Bleep |",
            "|---|---:|---:|---:|",
        ]
        subset = [r for r in rows if r["fixture"] == size]
        for key in sorted({op for row in subset for op in row["seconds"]}):
            cells = []
            for tool in TOOLS:
                values = [
                    row["seconds"][key]
                    for row in subset
                    if row["tool"] == tool and key in row["seconds"]
                ]
                if not values and key == "warm-cache/idea" and tool != "scpk":
                    cells.append("—")
                    continue
                if len(values) != count:
                    raise ValueError(f"Incomplete results for {size} {tool} {key}")
                cells.append(
                    f"{statistics.median(values):.4f} [{min(values):.4f}, {max(values):.4f}]"
                )
            lines.append("| " + key + " | " + " | ".join(cells) + " |")
        lines.append("")
    return "\n".join(lines)


def one(data, args, tool, size, hits, logname):
    with (args.output / "logs" / logname).open("wb") as log:
        return run(
            args.temp,
            tool,
            size,
            args.jdk,
            args.binary,
            data / "upstream",
            data / (size + ".lock"),
            log,
            hits,
        )


def freeze(data, args):
    if "real" in args.fixtures:
        upstream(data / "upstream")
    with mirror(data / "maven", seed=True) as hits:
        for size in args.fixtures:
            shutil.copyfile(HERE / "locks" / (size + ".yaml"), data / (size + ".lock"))
            ref = None
            for tool in TOOLS:
                print("Preparing", size, tool, flush=True)
                _, _, base, changed = one(
                    data, args, tool, size, hits, f"prepare-{size}-{tool}.log"
                )
                if ref is None:
                    ref = (base, changed)
                else:
                    compare(ref[0], base)
                    compare(ref[1], changed)
    save(data / "mirror.json", manifest(data / "maven"))


def measure(data, args):
    files = manifest(data / "maven")
    if not files or json.loads((data / "mirror.json").read_text()) != files:
        raise ValueError("Mirror has changed since preparation")
    for size in args.fixtures:
        if digest(data / (size + ".lock")) != digest(HERE / "locks" / (size + ".yaml")):
            raise ValueError("Unexpected fixture lock")
    if "real" in args.fixtures:
        if not (data / "upstream" / ".git").exists():
            raise ValueError("Missing real fixture checkout")
        upstream(data / "upstream")
    info = machine(args.jdk, args.binary, args)
    info["mirror_sha256"] = digest(data / "mirror.json")
    info["locks"] = {s: digest(data / (s + ".lock")) for s in args.fixtures}
    save(args.output / "environment.json", info)
    rows, references = [], {}
    with mirror(data / "maven") as hits:
        for trial in range(args.runs):
            rotation = trial % len(TOOLS)
            for size in args.fixtures:
                for tool in TOOLS[rotation:] + TOOLS[:rotation]:
                    label = f"{trial + 1}-{size}-{tool}"
                    print(label, flush=True)
                    times, evidence, before, after = one(
                        data, args, tool, size, hits, label + ".log"
                    )
                    if size not in references:
                        references[size] = (before, after)
                    else:
                        compare(references[size][0], before)
                        compare(references[size][1], after)
                    rows.append(
                        {
                            "trial": trial + 1,
                            "fixture": size,
                            "tool": tool,
                            "seconds": times,
                            "evidence": evidence,
                        }
                    )
                    save(args.output / "samples.json", rows)
    if manifest(data / "maven") != files:
        raise ValueError("Mirror changed during measurement")
    save(args.output / "equivalence.json", references)
    (args.output / "summary.md").write_text(table(rows, args.runs))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--output", type=Path, required=True, help="New result directory"
    )
    parser.add_argument(
        "--data",
        type=Path,
        help="Private directory for the mirror, fixture locks and upstream",
    )
    parser.add_argument("--fixtures", nargs="+", choices=SIZES, default=SIZES)
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument(
        "--offline", action="store_true", help="Reuse an already prepared --data"
    )
    parser.add_argument("--notes", default="")
    args = parser.parse_args()
    if args.runs < 1 or len(set(args.fixtures)) != len(args.fixtures):
        parser.error("Use a positive run count and distinct fixtures")
    if args.offline and not args.data:
        parser.error("Offline measurement requires --data")
    if not os.environ.get("JAVA_HOME"):
        parser.error("Set JAVA_HOME to Temurin 25.0.5.1+2")
    args.jdk = Path(os.environ["JAVA_HOME"]).resolve(strict=True)
    require_jdk(args.jdk)
    if args.offline and not os.environ.get("SCPK_BIN"):
        parser.error("Set SCPK_BIN for offline runs to avoid building a binary")
    args.output = args.output.resolve()
    if args.output.exists():
        parser.error("Choose a new output directory")
    args.binary = release()
    args.output.mkdir(parents=True, exist_ok=False)
    (args.output / "logs").mkdir()
    data = args.data.resolve() if args.data else args.output / "inputs"
    data.mkdir(parents=True, exist_ok=args.offline)
    with tempfile.TemporaryDirectory(prefix="jvm-", dir="/tmp") as tmp:
        args.temp = Path(tmp).resolve()
        version = subprocess.run(
            ["bleep", "--help"],
            check=False,
            cwd=tmp,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
        if f"version {BLEEP})" not in version.stdout:
            raise ValueError(f"Expected Bleep {BLEEP}")
        if not args.offline:
            freeze(data, args)
        measure(data, args)
    print(args.output / "summary.md")


if __name__ == "__main__":
    main()
