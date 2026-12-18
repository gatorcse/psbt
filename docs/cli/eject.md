# `scpm eject`

Use `eject` when a module should stop tracking a catalog version. For example, if `core` declares `org.typelevel::cats-core: catalog` and the catalog specifies `2.13.0`, the following command replaces that reference with `2.13.0` in the module manifest. The catalog and other consumers keep their existing values.

```bash
scpm eject -F core org.typelevel::cats-core
```

Supply an exact version to change the requested version at the same time. Preview a pin or apply a batch offline with these commands.

```bash
scpm eject -F core org.typelevel::cats-core@2.13.0 --dry-run
scpm eject -F core -F app org.typelevel::cats-core io.circe::circe-core --no-install
scpm eject -F core org.scalameta::munit --test
```

## Selection and ownership

- Name each coordinate exactly as declared, including the number of colons. Select modules with `-F` in a multi-module workspace. Each selected module must declare every requested dependency.
- If one coordinate appears in multiple scopes, choose `--compile`, `--test`, `--provided`, `--runtime` or `--plugin`. A variant filter can target a variant-specific declaration. The edit fails if the same declaration also supplies an excluded variant.
- Only direct module references to `catalog` or `catalog:<name>` can transfer ownership. Inherited versions, BOMs and workspace overrides cannot be ejected. Resolution and overrides still apply to the new local pin.
- Existing local pins stay unchanged. Use [`scpm update`](/cli/update) to change one.

With no version argument, the new pin equals the current catalog value. An explicit equal version warns that tracking stops. A lower version also warns about the downgrade. The warnings appear in previews and do not block the edit.

## Results

`--dry-run` validates the planned manifests without writing them. `--json` returns `ok`, `dryRun` and a `changes` array. Each entry identifies the coordinate (`coord`), catalog name (`catalog`), previous version (`from`), new pin (`to`), `module`, `file`, YAML mapping `path` and affected `variants`. The top-level report includes `warnings` when present and an `install` summary when installation runs. The [MCP](/ide/mcp) `eject` tool accepts the same dependency syntax and returns the same report.

By default, scpm applies the changes together and installs dependencies. If installation fails, [rollback](/guide/dependencies#rollback) covers the batch. With `--no-install`, scpm validates and writes only the manifests. Run `scpm install` later to update the lock.

## Reference

<!-- BEGIN:CLI:eject -->
```text
Replace direct catalog references with exact module-local pins

Usage: scpm eject [OPTIONS] <DEP>...

Arguments:
  <DEP>...  Catalog-backed coordinates as declared, optionally followed by @VERSION

Options:
  -C, --dir <DIR>          Run as if started in this directory
      --compile            Target `dependencies` when a coordinate occurs in multiple scopes
      --json               Machine-readable JSON output (including errors)
      --test               Target `testDependencies`
      --no-daemon          Don't use the shared compile daemon; run a worker for this command only (also `SCPM_NO_DAEMON=1`; always the case in CI)
      --provided           Target `providedDependencies`
  -F, --filter <SELECTOR>  Select modules/variants with pnpm-style selectors (repeatable): `core`, `core...`, `...core`, `core@jvm-3`, `./modules/**`, `[origin/main]`, `!core`
      --runtime            Target `runtimeDependencies`
      --plugin             Target `compilerPlugins`
      --no-install         Validate and edit manifests without re-locking or downloading artifacts
      --dry-run            Show the transfer of ownership without writing any files
  -h, --help               Print help
```
<!-- END:CLI:eject -->
