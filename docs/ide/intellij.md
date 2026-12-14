# IntelliJ IDEA

`scpm` can populate native IntelliJ IDEA project files directly into `.idea/`—or integrate over [BSP](/ide/bsp).

## Native `.idea/` generation (`scpm ide idea`)

```bash
scpm ide idea
```

This writes:
- `.idea/modules.xml` (preserving any non-scpm modules already listed)
- `.idea/modules/<module>.iml` (one IntelliJ module per scpm module)
- `.idea/libraries/scpm__*.xml` (dependencies and Scala SDKs)
- `.idea/scala_compiler.xml` (compiler profiles, stripping scpm's SemanticDB flags)
- `.idea/compiler.xml` (per-module `javacOptions` and bytecode target level when configured, removing obsolete `.idea/compiler.xml` if none remain)
- `.idea/misc.xml` (project JDK, only when missing, marked as scpm-owned, or `--force` is passed)

IntelliJ compiles into `.scpm/idea-out/<variant>/`, isolated from CLI builds in `.scpm/out/`.

## Cross-built modules (`ide.primary`)

IntelliJ IDEA modules cannot share the same content root across multiple Scala versions at once. By default, `scpm ide idea` picks each module's **first variant** (the first Scala version listed). Override this per module with `ide.primary`:

```yaml
# modules/core/scpm.yaml
scala: ['3.9.0', '2.13.18']

ide:
  primary: '2.13'
```

## Ownership & auto-refresh

`scpm` marks every file it creates with an XML marker and records the generated file list in `.scpm/idea-out/generated`:
- Existing `.idea/` files not created by `scpm` are left untouched with a warning unless you pass `--force`.
- Obsolete `.iml` and `libraries/scpm__*.xml` files from removed modules or dependencies are cleaned up automatically.
- Setting `ide.idea: true` in `scpm-workspace.yaml` refreshes `.idea/` on every non-frozen `scpm install` using cached sources JARs.

::: info Current Limitations
- Native IntelliJ modules share a dependency list between main and test sources. If the locked classpaths select different versions of a library, IntelliJ tests can see both and load the main version first. Use `scpm test` or run tests through [BSP](/ide/bsp) to use the locked test classpath.
- Non-primary upstream variants fall back to module libraries pointing at `.scpm/out/<id>/classes`.
- Interactive verification inside a live IntelliJ IDEA GUI session remains manual (`#49`).
:::
