# Full Rustier evidence

[Issue #244](https://github.com/gatorcse/psbt/issues/244) asks how much it costs to preserve
the requests behind each ordered classpath. On the [three Scala 3 subsets](README.md#what-the-inputs-represent),
the most compact lossless prototype added **9–22 kB (49–61%)**. The earlier 21–24%
figure covered sorted roots and a subset of edge data. [Complete v2 locks](#version-2-lockfiles) include the cost of nesting this data in YAML.

## Reproduce

From the repository root, build the CLI and measurement example.

```sh
mise exec -- cargo nextest run -p scpm-resolve
mise exec -- cargo build --release -p scpm --bin scpm --example lock_graphs
python3 -B benchmarks/lock_graphs/measure.py target/release
```

The Python script generates five temporary workspaces and a loopback Maven
repository, uses an empty user config and cache, and skips JVM boot dependencies
with the test harness switch. Add `--time /usr/bin/time -l` on macOS or
`--time /usr/bin/time -v` on Linux for process memory. Expect a small variation
in v1 lengths when the local server gets a different port.

To measure your own current workspace with all boot closures included, run
`target/release/examples/lock_graphs /path/to/workspace`. The tool resolves again
and can access configured repositories and populate the cache. It checks the
variant inputs, boot entry names and ordered external artifact keys against every
system projection. Pass `--print-indexed` before the path to inspect one YAML
fragment on stdout. Keep that fragment separate from the workspace lock.
The JSON samples from the earlier experiment lack the evidence needed for this run.

## Measurements

One optimized run on Apple silicon, 2026-12-20. Each layout records the same
fetches. The four layout columns are **additional uncompressed YAML bytes**.
Growth and total use the indexed layout.

| Workspace | Contexts | v1 | Duplicate | Whole | Shared | Indexed | Total | Growth |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Cats | 60 | 14,811 | 121,349 | 20,047 | 12,521 | 9,027 | 23,838 | 61% |
| Cats Effect | 160 | 28,494 | 344,579 | 45,261 | 18,352 | 13,907 | 42,401 | 49% |
| http4s | 80 | 38,328 | 692,575 | 105,394 | 28,094 | 22,169 | 60,497 | 58% |
| One dependency | 20 | 643 | 5,887 | 1,342 | 1,334 | 1,369 | 2,012 | 213% |
| 20 modules with overlapping closures | 400 | 104,852 | 1,387,161 | 71,882 | 35,352 | 32,744 | 137,596 | 31% |
| Three modules × two Scala versions | 120 | 3,659 | 93,637 | 3,301 | 3,126 | 3,130 | 6,789 | 86% |
| 50 members from one BOM | 20 | 10,986 | 86,947 | 5,395 | 5,191 | 3,765 | 14,751 | 34% |
| 20 modules with Linux and macOS classifiers | 20 | 36,324 | 481,907 | 74,039 | 24,763 | 22,155 | 58,479 | 61% |

Indexed write includes factoring and YAML serialization. Read includes parsing,
reconstruction of all contexts and Rustier validation. Both include computing the
v1 fingerprint. Timings exclude resolution. Peak RSS covers the **whole example
process**, including resolution and checking all four layouts, so it cannot
isolate the memory cost of one layout. Timings are indicative.

| Workspace | Write (ms) | Read (ms) | Peak RSS (MiB) |
| --- | ---: | ---: | ---: |
| Cats | 2.55 | 3.06 | 49 |
| Cats Effect | 5.91 | 6.37 | 104 |
| http4s | 10.42 | 12.21 | 175 |
| One dependency | 0.11 | 0.09 | 15 |
| Overlapping closures | 51.06 | 19.73 | 353 |
| Cross-build | 0.81 | 0.32 | 25 |
| BOM | 3.12 | 1.74 | 41 |
| Native | 7.72 | 6.07 | 150 |

In a two-module fixture, bumping one independent pin changed **+2/−2 lines**
in the indexed fragment, including the base fingerprint. Adding a third module
changed **+16/−1**. Removing it reproduced the original bytes. All edits were
relative to the initial two-module workspace. Larger edits can change the
most frequent child list and move exceptions between groups.

## What the layouts preserve

The [example](../../crates/scpm/examples/lock_graphs.rs) reads each fetch from the
same resolver call as its classpath. Each run checks equality with Rustier's full
`LockedFetch` after decoding, then checks byte stability after encoding again.

1. **Duplicate** stores the graph for every context. All layouts share environment
   data per system and use the same short forms for common Rustier records.
2. **Whole** groups identical graphs. Each group names the participating classpaths
   and systems. An empty system list covers every environment in the fragment.
3. **Shared** also stores each path definition once. The most common ordered child
   list wins, with a lexical tie break. Only contexts reaching that occurrence vote.
   A replacement list overrides all its children, including an explicit empty list.
   The decoder walks from ordered roots, assigning IDs in breadth-first discovery
   order. Cycles and repeated roots reuse IDs. Distinct occurrences of an identical
   definition keep separate IDs. No variant serves as a base.
4. **Indexed** omits ordinary definitions reproducible from v1 artifact keys. A
   ten-hex-digit abbreviation addresses the serialized definition including its
   scheme. A fixed dictionary tries each supported scheme and no scheme for each
   plain JAR. The encoder checks full equality. Colliding dictionary entries stay
   explicit, and local collisions get suffixes. The canonical v1 fingerprint
   rejects mismatched base locks. Artifact verification still uses the v1 digests.

Repeated ordinary managed roots reference a graph-local BOM entry. More complex
requests retain explicit management, declared and effective versions, satisfaction
and selection source. Publication exceptions preserve optional files, concrete
versions, source aliases, native sibling positions and omissions. A normal JAR
sequence is a compression baseline only. The decoder never fetches metadata.

## Version 2 lockfiles

Run `scpm install --lock-graphs` on a copy of a current v1 workspace. Compare
`wc -c scpm-lock.yaml` before and after migration. The complete v2 files include
the `graphs` key and two spaces of indentation on each line of the fragment.

| Scala 3 subset | v1 bytes | v2 bytes | Growth |
|---|---:|---:|---:|
| Cats | 14,811 | 24,864 | 67.9% |
| Cats Effect | 28,494 | 44,017 | 54.5% |
| http4s | 38,328 | 63,009 | 64.4% |

The synthetic cases ranged from 104,852 to 142,360 bytes (+36%) for the large
workspace and 643 to 2,164 bytes (+237%) for the small one. Fixed costs matter
most on small locks. These measurements include no compression.

The [codec](../../crates/scpm-resolve/src/lock_graph/mod.rs) uses fragment
format 1 within lockfile version 2. Readers check the base fingerprint, systems,
contexts, references and ordered publications. Workspace freshness is checked
separately. Partial updates reuse unchanged contexts and repack the surviving
set. See [design §5.4](../../internal-docs/design.md#shared-dependency-graphs-244).
