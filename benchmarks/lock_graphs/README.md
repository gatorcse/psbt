# Lock graph size experiment

For the newer lossless measurements, see [Full Rustier evidence](evidence.md). The Python comparison below measures the earlier simplified graph.

[#244](https://github.com/gatorcse/psbt/issues/244) explores how to keep request
paths alongside the ordered classpaths in a universal lock. This experiment
compares layouts on fixed resolver captures. It leaves scpm and lock v1 unchanged.

Run offline with Python 3.11+ and Git from the repository root.

```sh
python3 -B benchmarks/lock_graphs/size.py
python3 -B benchmarks/lock_graphs/locality.py
python3 -B -m unittest discover -s benchmarks -p test_lock_graphs.py
```

To inspect all 18 YAML fragments, pass `--output benchmarks/.local/fragments`
to `size.py` with a fresh output directory.

## Added bytes

Each row compares three ways to serialize the same roots and reachable edges.
The three middle columns give **additional uncompressed UTF-8 YAML bytes**.
Total and growth use the shared-edge column. Each layout keeps the original
v1 artifact table and ordered classpaths.

| Subset | References | v1 | Duplicate | Whole graph | Shared edges | Total | Growth |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Cats | Compact | 14,811 | 27,543 | 4,064 | 3,135 | 17,946 | 21.2% |
| Cats Effect | Compact | 28,494 | 84,853 | 9,873 | 5,895 | 34,389 | 20.7% |
| http4s | Compact | 38,328 | 169,409 | 25,324 | 9,311 | 47,639 | 24.3% |
| Cats | Full | 14,811 | 70,648 | 10,657 | 8,121 | 22,932 | 54.8% |
| Cats Effect | Full | 28,494 | 213,348 | 25,036 | 14,433 | 42,927 | 50.7% |
| http4s | Full | 38,328 | 444,974 | 66,832 | 24,699 | 63,027 | 64.4% |

- **Duplicate** repeats a graph per variant, classpath and system, including
  separate boot contexts.
- **Whole graph** groups contexts with identical roots and outgoing requests.
  A bare context name covers all systems. A pair identifies a specific system.
- **Shared edges** stores the most frequent child list per path occurrence,
  breaking ties lexically. Each group records roots and only the lists that
  differ. An empty list removes all children. The decoder walks from those roots
  with the group's replacements, so unrelated branches stay unreachable.

For each layout the program checks the in-memory reconstruction against the
normalized input before measuring the emitted YAML. Tests cover shuffled context
and system order, synthetic system additions and removals, two paths through the
same module with different children, cycles, repeated roots, unreachable nodes
and hash collisions.

## Diff locality

`locality.py` uses `git diff --no-index --numstat` on just the graph fragments.
One synthetic edit bumps the direct MUnit pin and selection from 1.3.6 to
1.3.7 while holding all transitive requests and selections constant. The other
adds an `extra` variant with the same four classpaths as Cats kernel. Both
reference styles produced these line counts.

| Cats edit | Duplicate | Whole graph | Shared edges |
| --- | ---: | ---: | ---: |
| Bump one pin | +80 / −80 | +8 / −8 | +5 / −5 |
| Add a variant | +165 / −0 | +16 / −16 | +6 / −6 |

Adding an earlier-sorting variant can move membership groups even when their
edges are identical. A change to the most frequent child list could also move
exceptions between groups. Check both effects on larger edits before choosing
the format.

## What the inputs represent

The JSON files contain normalized graph captures from local Scala 3 JVM
validation subsets at scpm `2847ecb`. They let a fresh checkout repeat the
encoding experiment without repository access or the original validation
workspaces. The upstream revisions identify the sources used for those local
conversions.

| Input | Upstream revision | Variants | Contexts across all five systems |
| --- | --- | ---: | ---: |
| `cats.json` | `f5b36d2` | 2 | 60 |
| `cats-effect.json` | `afba151` | 7 | 160 |
| `http4s.json` | `34e50a1` | 3 | 80 |

Each context pairs one variant classpath or workspace boot closure with one
system. For Cats, the probe replayed Rustier metadata requests for
(2 variants × 4 classpaths + 4 boot closures) × 5 systems = 60 contexts.
The selected module/version sets matched the existing locks. All five systems
agreed in these examples. Each input records the original lock byte length,
system names and graph groups. A node is a selected Maven coordinate paired
with incoming `[parentIndex, requestedVersion]` values. Indices are zero-based
within a group. A null parent denotes a root. These samples have no managed
roots and only one root occurrence per module, so the probe could join root
requests by module. Duplicate requests retain their multiplicity.

## Limits

Compact references use eight SHA-256 hex digits derived from an existing
artifact key. The prototype refuses collisions. A local occurrence suffix
distinguishes repeated nodes. A requested version differing from the selection
gets an `@version` suffix. Child lists and roots are sorted for comparison.
The lookup assumes every selected coordinate is already in the artifact table.
A production format needs stable occurrence identity under resolver reordering,
collision handling, and support for classifiers, types and POM-only nodes.

The captures contain no BOM attribution, explicit policy decisions or plugin
closures. Real cross-builds, many managed members, divergent native systems,
incremental resolution, parse/write time and peak memory still need measurement.
A production reader also needs validation of missing references and tests of
legacy, partial and frozen lock behavior.
