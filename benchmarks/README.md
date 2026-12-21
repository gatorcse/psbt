# Comparing scpk, sbt and Bleep on the JVM

This harness measures the time a developer waits for a result. It builds the same
source graph three ways, checks the results and reports each operation separately.
It targets local development on POSIX machines. The first validation machine ran macOS
on Apple Silicon. See [#111](https://github.com/gatorcse/scpk/issues/111) for the scope.

[Archived 20 December 2026 results on Apple M2 Pro](https://github.com/gatorcse/scpk/tree/21ccd2ea0641209aa5475af56e5bd17023c300e4/benchmarks/results/2026-12-20-m2-pro)
include the raw observations, generated tables, environment and limitations.

For the independent offline [lock graph size experiment](lock_graphs/README.md),
see the comparison of graph sharing across variants, classpaths and systems.

## Reproduce a run

Start in a clean checkout with the repository's mise tools installed, Git,
Python 3.11+ (standard library only), and the native Bleep 1.0.0-M15 launcher
on PATH. Use Temurin 25.0.5.1+2 for JAVA_HOME. The runner checks this exact build,
so check the version selected by mise if its Java 25 alias has moved. The mise
sbt launcher is 2.0.11. Each generated sbt build pins **sbt 1.13.0**.
Leave loopback port 18479 free. Allow several GB of free space and use a new
output directory. Avoid other builds, indexing and power-state changes.

```sh
mise exec -- python3 -B benchmarks/bench.py --output benchmarks/.local/first --notes "AC power, idle workstation"
```

This builds a release scpk with embedded helpers, fetches the upstream checkout
and primes a local Maven mirror by running each tool on each fixture once.
Preparation needs network access and is excluded from the results. To use an
existing release build, set `SCPK_BIN` to its absolute path. Keep a copy of the
binary and the `inputs` directory together for later runs. For an offline replay
use the same JDK and launchers and a new output directory.

```sh
SCPK_BIN="$PWD/target/release/scpk" mise exec -- python3 -B benchmarks/bench.py \
  --offline --data benchmarks/.local/first/inputs --output benchmarks/.local/replay
```

Use `--fixtures small --runs 1` for a smoke test. A partial preparation can
only replay fixtures it includes. To run just the harness tests use
`python3 -B -m unittest discover -s benchmarks`.

## Reading a result

- **summary.md** reports wall-clock seconds as median [minimum, maximum].
  Five independent repetitions are the default. Each repetition rotates which
  tool goes first. Fixture and operation order stay fixed. No outliers are dropped.
- **samples.json** contains one row per repetition, tool and fixture. It records
  raw durations, successful mirror request counts and BSP item counts. A null
  count means the driver skipped a request. Rows are checkpointed as they pass.
  An interrupted run has no final table.
- **environment.json** records the host, power and thermal information, versions,
  Git base, hashes of the Python files, executable, locks and mirror inventory.
  Record power and thermal conditions with `--notes` on Linux. For publication,
  start from a clean commit and retain the exact tool binaries or their provenance.
- **equivalence.json** contains the reference for each fixture before and after
  adding Cats Free. Every tool and repetition must match both snapshots.
- **inputs/mirror.json** maps Maven paths to SHA-256 checksums. The runner checks
  it before and after timing. Keep raw command logs, downloaded artifacts and
  temporary IDE projects local. Logs can contain absolute paths.

### What is timed

Each sample uses two independent throwaway workspaces. The timer uses a monotonic
clock. It starts before launching a process or sending a command and ends on exit
or the next sbt prompt, except for first output and the BSP boundaries below.
Fixture creation, edits, verification and cleanup are outside the timer.

| State | Starting point | Operations |
| --- | --- | --- |
| cold-unlocked | Fresh tree and home, no lock, no server | `resolve` runs `scpk install`, sbt `update` or `bleep build evicted`. |
| cold-clone | Second fresh tree and home, checked-in scpk lock, no server | `compile` builds all main and test sources, including dependency materialization and tool startup. |
| warm-cache | Populated disk caches, no persistent server | `compile` repeats the build unchanged. `bsp` starts a fresh server after the warm CLI session ends. `idea` runs `scpk ide idea` in the first workspace after install, keeping downloaded sources out of the BSP timing. |
| warm | Running worker, shell or server, existing outputs | No-op compile, two edits, suite, case, main and repeated BSP requests. |

**Resolution has different deliverables.** scpk writes a universal lock and
installs artifacts. sbt also bootstraps the meta-build. Bleep can answer its
eviction query from POMs alone. Avoid ranking the three resolve timers.
sbt and Bleep have exact direct pins and the same frozen repository contents
in both cold states. Neither consumes the scpk lock. The cold compile captures
the end-to-end cost of reaching the same compiled state from those inputs.

The compile commands are `scpk compile --tests`, sbt `Test/compile` and
`bleep compile --no-tui`. Cold invocations use a one-shot worker, a batch sbt
process and per-invocation Bleep mode. Warm commands use the scpk CLI with
its daemon, an already running interactive sbt shell and the Bleep CLI with
a shared server. Two untimed compiles change and restore a method body to
warm the compiler. Shell timings exclude sbt client startup. Tool defaults
for forking and process reuse are part of the developer experience.

- **compile** with warm caches leaves every source unchanged.
- **body** changes the greeting literal in the leaf application. **abi** then
  adds a public method in the same file. Each must change the compiled class
  hash. An untimed restore follows. This measures a leaf edit with limited
  downstream impact. It does not characterize changes at the root of a graph.
- **suite** runs both MUnit tests in `app.MainSuite`. **case** selects only
  `greets`. The runner checks both test names and pass counts.
- **run** measures through the first application marker on the output pipe,
  checks the greeting and waits for successful completion. Launcher output
  does not count. Output buffering can affect this measurement.

### Fixture and equivalence checks

[fixtures.py](fixtures.py) generates the sources and all three build definitions.
The Scala 3 version is 3.9.0. Common options enable deprecation and feature
warnings and target Java 17. Java uses `--release 17 -parameters -proc:none`.

| Fixture | Scope |
| --- | --- |
| small | Java library, utility built on both Scala 2.13.18 and 3, and application. sbt and Bleep build a second project from an identical copy of the utility sources. |
| medium | 35 modules. Eight layers of four small Scala libraries join the utility to the application, with overlapping upstream dependencies and Cats Core. This stresses scheduling and per-module overhead. |
| real | [typelevel/case-insensitive v1.5.0](https://github.com/typelevel/case-insensitive/tree/5bc7e07c7e9361e7275ffcb823c6404fd7c3aa51). Compiles core, testing and the shared and JVM test sources for Scala 3. The harness adds the same small entry point and test suite to all ports. It does not time the upstream test suite, cross-platform targets or publishing tasks. |

The runner compares per-target class and TASTy filenames, and the sorted
external JARs on each Scala compile and application test classpath by full
Maven path and file digest, preserving duplicates. It checks compiler options,
normalizes an explicit workspace source root and verifies Java 17 classfile
version and parameter metadata. For sbt the Java options come from the shell.
These checks cover output membership and classpath contents. They allow
different classfile bytes, classpath ordering, build-server targets and
tool-internal dependencies.

### Isolation

Each home has its own JVM user home, Coursier, XDG, scpk caches and daemon
directory. The local mirror serves Maven Central artifacts over loopback.
During measurement it has no upstream fallback. Both cold operations must
request Cats Core from it. A changed lock, an unexpected HTTPS Coursier cache
in the compile workspace, mismatched outputs or stale dependency reload fails
the run. Java HTTP proxies reject off-loopback downloads. These controls apply
to the build tools and mirror, with no OS-wide network sandbox. The OS page
cache and installed launchers are shared. JVMs receive
`-XX:ActiveProcessorCount=3` via JAVA_TOOL_OPTIONS. Native programs can still
use the host CPU count. The harness shuts down the servers it starts.

## BSP and IntelliJ

The driver starts the clock before launching the server. It sends
`build/initialize`, `build/initialized`, `workspace/reload` and
`workspace/buildTargets`, then pipelines sources, dependency sources,
resources, output paths, Scala options and Java options. It stops after
the last response. Target languages and advertised capabilities determine
the requests. Check the recorded item counts before interpreting differences.

- **bsp-extra** separately requests supported dependency modules and JVM
  run and test environments. These were absent from the observed IDEA import.
- **bsp-sync** repeats the target list and metadata on the same server.
- **bsp-comment** explicitly reloads after a comment-only change and checks
  that the result is equivalent. It measures handling an explicit request,
  even if an IDE watcher could skip the reload.
- **bsp-dependency** reloads after adding Cats Free 2.13.0 and checks that
  the application classpath actually gains the dependency.

### Cross-checking an IDE release

With JAVA_HOME and SCPK_BIN set, use separate disposable directories and the
prepared inputs. Run one check at a time outside the timed benchmark. Use a
path without whitespace. The check keeps the loopback mirror running while you
open the printed project path in IDEA. Select BSP for scpk and the native sbt
importer for sbt. Wait for sync, verify the modules, close the project, then
press Enter in the terminal. Extract only the entries for that project.

Set `IDEA_LOG` to the current log and `SCALA_PLUGIN_REPO` to the Scala
plugin's local `repo` directory. The native check writes project-local JVM
options and records what sbt actually used in `import-jvm.txt`. Discard
unsuccessful imports and any run where the JDK or isolation checks fail.
IDEA can select its own sbt JVM even with JAVA_HOME set in the terminal.
IDE-level caches and plugin work remain outside the harness's control.

```sh
python3 -B benchmarks/idea_check.py benchmarks/.local/idea --data benchmarks/.local/first/inputs
python3 -B benchmarks/idea_check.py benchmarks/.local/native --tool sbt --data benchmarks/.local/first/inputs --plugin-repo "$SCALA_PLUGIN_REPO"
python3 -B benchmarks/idea_check.py benchmarks/.local/idea --idea-log "$IDEA_LOG"
python3 -B benchmarks/idea_check.py benchmarks/.local/native --idea-log "$IDEA_LOG"
```

The scpk wrapper records request methods, relative times and target counts in
`trace.jsonl`. Compare these to [bsp.py](bsp.py) when upgrading IDEA.
Use the project-specific **sync executed in** entries in `idea.log`. Separate
the initial project setup entry from the actual import. Record IDE build,
importer, JDK and cache conditions. GUI import includes project model creation.
Headless BSP stops at the protocol boundary, and `scpk ide idea` stops at file
generation. Keep these three measurements separate.

## Refreshing fixture locks

Each lock includes boot keys derived from `worker/deps/*.txt`. After an
intentional helper or fixture dependency change, rebuild the release binary
with current embedded helpers. Generate candidates with the same JDK as
the benchmark, then review the changes before replacing any locks.

```sh
SCPK_BIN="$PWD/target/release/scpk" mise exec -- python3 -B benchmarks/refresh_locks.py \
  --output benchmarks/.local/candidates
git diff --no-index benchmarks/locks benchmarks/.local/candidates
```

The generator runs a fresh `scpk install` for each fixture using a temporary
mirror and the pinned upstream checkout. To replay offline, add
`--data benchmarks/.local/first/inputs` if that snapshot already contains
all required artifacts. Use a new destination each time. Check that changed
boot keys, coordinates and checksums follow from the intended update.
Copy the reviewed YAML files into `benchmarks/locks/` and run the full
benchmark with fresh inputs to verify resolution and cross-tool equivalence.
