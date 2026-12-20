# JVM benchmark results · 20 December 2026

[All timings and ranges](summary.md) · [Raw samples](samples.json) · [Methodology](../../README.md) · [Environment](environment.json) · [Equivalence checks](equivalence.json) · [Mirror inventory](mirror.json)

We ran [scpm at 2c49f36](https://github.com/gatorcse/psbt/commit/2c49f3668bc98d41dec30077fa62090c62f9e0cf),
sbt 1.13.0 and Bleep 1.0.0-M15 on one Apple M2 Pro with 16 GiB of RAM,
macOS 27.0.1 and Temurin 25.0.5.1+2. The machine was on AC power with no
dedicated CPU reservation. These are medians from five repetitions per tool
and fixture. The [generated tables](summary.md) include every minimum and
maximum. The ranges describe the observed runs on this machine.

## What changed the wait for feedback?

| Operation | scpm | sbt | Bleep |
| --- | ---: | ---: | ---: |
| Clean compile including test sources, case-insensitive | 5.35 s | 13.16 s | 7.54 s |
| Method body edit, case-insensitive application | 196 ms | 254 ms | 244 ms |
| Method body edit, 35-module workspace | 234 ms | 873 ms | 371 ms |
| One test case, case-insensitive application | 274 ms | 109 ms | 300 ms |
| Fresh BSP server with warm caches, 35 modules | 302 ms | 10,629 ms | 827 ms |
| Explicit BSP reload after a comment, 35 modules | 175 ms | 2,209 ms | 28 ms |
| Explicit BSP reload after adding Cats Free, 35 modules | 225 ms | 4,096 ms | 109 ms |

- **Compiling.** scpm had the shortest median clean compile and body-edit
  times on each fixture. The edits change a leaf application. The real fixture
  compiles the Scala 3 JVM sources and tests from typelevel/case-insensitive
  v1.5.0. Its edited file is in the harness application that imports the library.
  These timings do not measure recompilation after a widely used library changes.
- **Testing.** The running sbt shell finished a single case fastest on the
  small and real fixtures. On the real fixture, scpm took nearly as long for
  one case as for the two-case suite (274 vs 278 ms). The suite always ran
  first. Process reuse and test isolation differ across tools. [#252](https://github.com/gatorcse/psbt/issues/252)
  tracks separating startup costs from test selection.
- **BSP.** scpm had the shortest median initial headless sync. Bleep handled
  both explicit reloads fastest on all fixtures. On the medium fixture sbt
  reported 73 targets, scpm and Bleep each reported 36. The driver requests
  metadata for the targets each server exposes. [#253](https://github.com/gatorcse/psbt/issues/253)
  tracks the cost of an explicit reload separately from subsequent requests.

Cold compile includes fetching artifacts from a read-only loopback mirror.
scpm uses a checked-in lock. sbt and Bleep use pinned direct dependencies
against the same repository contents. The resolve commands have different
deliverables, so their times should be interpreted separately. Warm CLI
measurements use the scpm daemon, an interactive sbt shell and Bleep's shared
server. The sbt timings exclude starting a client.

## Coverage and exclusions

The 45 trials produced 645 timings. An independent check recomputed all 129
medians and ranges from the raw samples. It also checked the trial order,
cold mirror requests, test markers and main output. No samples were dropped.

All three tools agreed on class and TASTy filenames and external Scala
classpath entries, including the Maven paths and SHA-256 digests. The small,
medium and real fixtures had 11, 105 and 27 output filenames and 4, 35 and
4 Scala classpaths respectively. The dependency edit added Cats Free to the
application classpath in every trial. See [equivalence.json](equivalence.json)
for the before and after snapshots.

The driver follows the request sequence observed in an IntelliJ IDEA 2026.3.2
BSP import of the small fixture. The separate native sbt GUI import selected
GraalVM 23.0.2, so we excluded that observation. All sbt BSP measurements in
the tables used the pinned Temurin JDK. The scpm-only `warm-cache/idea` row
measures project file generation. It excludes GUI import and indexing.

## Reproduction

Use the [prerequisites and preparation command](../../README.md#reproduce-a-run)
at the linked commit. This run used a clean checkout, a release binary with
embedded helpers, and the frozen inputs prepared for all three fixtures.
To compare inputs, check the hashes in [environment.json](environment.json).
The mirror inventory lists paths and digests of the 2,132 files available
during timing. The number of files each tool fetched can differ.

With `SCPM_BIN` set to the release binary, `INPUTS` to the prepared directory
and `OUTPUT` to a new directory outside the checkout, replay with

```sh
mise exec -- python3 -B benchmarks/bench.py --offline --data "$INPUTS" --output "$OUTPUT" --runs 5
```

Keep the command logs and downloaded artifacts local.
