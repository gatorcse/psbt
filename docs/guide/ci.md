# CI & Reporting

`scpm ci` is the single-command entrypoint for continuous integration.

## What `scpm ci` does

```bash
scpm ci
```

1. **Always runs `--frozen`**: fails immediately if `scpm-lock.yaml` is missing or out of date (naming the stale variants).
2. **Never uses the shared daemon**: runs a foreground worker so no background JVM outlives the job.
3. **Never touches IDE files**: leaves `.metals/`, `.idea/`, and `.bsp/` untouched.
4. **Compiles and tests**: builds every selected variant with `--tests` and runs its tests in one consolidated run.
5. **Zero resolver / `cs` needed**: when `scpm-lock.yaml` is up to date, CI only needs a JDK 17+ and the `scpm` binary.

You can narrow a CI run with `-F` (for example `-F '...[origin/main]'`) or adjust the per-variant test timeout with `--timeout <SECS>` (`0` disables the timeout).

## Output modes & reporters

Each build writes an event log to `.scpm/runs/<run-id>.ndjson`. This includes `compile`, `test`, `ci` and the compile phase of `run`, `console` and `--print-command` previews. Once the build finishes, scpm atomically replaces `.scpm/runs/latest.ndjson` with the completed log, including failed builds. For launched programs and REPLs the log records compilation only. The child owns stdout and supplies its own exit status.

| Mode | When active | Behavior |
|---|---|---|
| `Text` | Default | Interactive/plain progress summary on stderr |
| `Github` | `GITHUB_ACTIONS=true` (without `--json`) | Emits `::group::`, up to 10 `::error` and 10 `::warning` annotations, and a Markdown summary table to `$GITHUB_STEP_SUMMARY` |
| `Json` | `--json` global flag | Emits exactly one JSON summary document on stdout; errors use a structured JSON envelope |

## Example GitHub Actions workflow

Pair `scpm` with `mise` (`jdx/mise-action`) so one tool step provisions your JDK (and external linters like `scalafmt`) matching your local `mise.toml`:

```toml
# mise.toml
[tools]
java = "temurin-25"
# Once v0.1.0 is published and added to the mise / Aqua registry (#42, #55):
# scpm = "0.1.0"
```

Then in `.github/workflows/ci.yml`, cache `~/.cache/coursier/v1` (or `$COURSIER_CACHE`), `~/.cache/scpm/aot`, and `~/.cache/scpm/helpers`:

```yaml
name: ci
on: [pull_request, push]

jobs:
  test:
    runs-on: ubuntu-24.04-arm
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0 # needed if using -F '...[origin/main]'
      - uses: jdx/mise-action@v2
      - uses: actions/cache@v4
        with:
          path: |
            ~/.cache/coursier/v1
            ~/.cache/scpm/aot
            ~/.cache/scpm/helpers
          key: scpm-${{ runner.os }}-${{ runner.arch }}-${{ hashFiles('scpm-lock.yaml', 'mise.toml') }}
          restore-keys: |
            scpm-${{ runner.os }}-${{ runner.arch }}-
      # Before v0.1.0 lands in the mise / Aqua registry (#55), install scpm
      # from a release tarball or build from source in an earlier step.
      - run: scpm ci
```

JUnit XML test reports are written to `.scpm/out/<variant>/test-reports/junit.xml` for every tested variant.
