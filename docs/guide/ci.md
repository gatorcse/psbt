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

Every `compile`, `test`, and `ci` run writes an NDJSON event log to `.scpm/runs/<timestamp>-<pid>.ndjson` and copies it to `.scpm/runs/latest.ndjson`.

| Mode | When active | Behavior |
|---|---|---|
| `Text` | Default | Interactive/plain progress summary on stderr |
| `Github` | `GITHUB_ACTIONS=true` (without `--json`) | Emits `::group::`, up to 10 `::error` and 10 `::warning` annotations, and a Markdown summary table to `$GITHUB_STEP_SUMMARY` |
| `Json` | `--json` global flag | Emits exactly one JSON summary document on stdout; errors use a structured JSON envelope |

## Example GitHub Actions workflow

Until `scpm` is packaged in the `mise` / Aqua registry ([`#42`](https://github.com/gatorcse/scpm/issues/42), enabling a single `jdx/mise-action` step for both the JDK and `scpm`), cache `~/.cache/coursier/v1` (or `$COURSIER_CACHE`), `~/.cache/scpm/aot`, and `~/.cache/scpm/helpers`:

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
      - uses: actions/setup-java@v4
        with:
          distribution: temurin
          java-version: '25'
      - uses: actions/cache@v4
        with:
          path: |
            ~/.cache/coursier/v1
            ~/.cache/scpm/aot
            ~/.cache/scpm/helpers
          key: scpm-${{ runner.os }}-${{ runner.arch }}-${{ hashFiles('scpm-lock.yaml') }}
          restore-keys: |
            scpm-${{ runner.os }}-${{ runner.arch }}-
      # scpm is not installed by this workflow yet: no release is published.
      # Build it from a git checkout first, or add an install step once it is packaged.
      - run: scpm ci
```

JUnit XML test reports are written to `.scpm/out/<variant>/test-reports/junit.xml` for every tested variant.
