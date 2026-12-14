# Filtering & Selectors

Use `-F` / `--filter` (repeatable) to narrow workspace commands—`ls`, `config`, `graph`, `compile`, `test`, `ci`, `run`, `why`, and `classpath`—to specific modules or variants.

## Selector syntax

| Selector | Matches |
|---|---|
| `core` | All variants of `core` |
| `app-*` | All variants of modules matching the glob (`*` does not cross `/`) |
| `core@jvm-3` | Exact variant `core@jvm-3` |
| `core@2.13` | All variants of `core` on Scala `2.13` |
| `*@*-2.13` | Every Scala `2.13` variant across the workspace |
| `core...` | `core` and all its transitive workspace dependencies |
| `core^...` | Only `core`'s transitive workspace dependencies (excluding `core`) |
| `...core` | `core` and all modules/variants that depend on it |
| `...^core` | Only dependents of `core` (excluding `core`) |
| `./modules/**` | Modules whose directory matches the path glob (relative to invocation dir / `-C`) |
| `{modules/core}`, `.` | Explicit directory selector (`{...}` disambiguates relative paths without leading `.`) |
| `[origin/main]` | Modules owning files changed since `git merge-base origin/main HEAD` (plus uncommitted/untracked files) |
| `!core`, `!core@2.13` | Excludes matching variants after positive selectors are unioned |

With `^`, scpm follows the graph from every matching variant, then removes **all initial matches** from that selector's result. For example, if `core-a` depends on `core-b` and `core-b` depends on `lib`, `core*^...` selects only `lib`. The result can be empty even when the selector matched modules.

The same rule applies to changed modules. Use `...[origin/main]` to include changed modules and their dependents in CI. Use `...^[origin/main]` to select only dependents that didn't change.

## Combining selectors

Positive selectors are **unioned**, and `!` exclusions are **subtracted** afterward. If you pass only `!` exclusions, selection starts from all variants in the workspace:

```bash
# Test everything except slow integration modules
scpm test -F '!*-it'

# Compile core, everything it depends on, and everything downstream of it
scpm compile -F '...core...'

# Run CI only for modules touched in this branch and their downstream dependents
scpm ci -F '...[origin/main]'
```

::: info Empty Git Changes vs. Missing Module Names
Name and path selectors error if they match nothing. A git `[ref]` selector that finds zero changed files selects zero variants cleanly without throwing a `no match` error. Note that any change to `scpm-workspace.yaml` selects all variants.
:::

## Target arguments vs. `-F`

Commands that take positional targets (`scpm compile core`, `scpm test core`, `scpm config core`) treat positional targets as additional `-F` selectors.

Commands that require a single resolved target (`scpm run <target>`, `scpm classpath <target>`) **intersect** `-F` with `<target>`:

- If `<target>` is excluded by `-F`, `scpm` exits with code `2` and reports `"<target>" is excluded by --filter`.
- If `<target>` expands to multiple variants (for example a cross-built module without `@<variant>`), narrow it with `@jvm-3` or `-F '*@3'`.
