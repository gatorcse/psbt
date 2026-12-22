# User Config

Machine-local settings (personal credentials, repository mirrors, and HTTP proxies) live outside your git repository in the user config file:

| OS | Default path |
|---|---|
| Linux | `~/.config/scpk/config.yaml` |
| macOS | `~/Library/Application Support/scpk/config.yaml` |
| Windows | `%APPDATA%\scpk\config.yaml` |

Set `SCPK_CONFIG=/path/to/config.yaml` to override the location. Run `scpk config explain` to verify which file is loaded and how each repository resolves.

```yaml
credentials:
  - url: https://artifacts.example.com/maven2
    user: env:MAVEN_USER
    password: env:MAVEN_PASS

mirrors:
  - url: https://mirror.internal.example/maven2
    mirrorOf: [central]

proxy:
  https: http://proxy.internal.example:8080
  noProxy: [.internal.example, localhost]
```

::: warning Security Tips
- Prefer `env:VAR` or `file:PATH` over literal secrets. If the user config contains literal secrets and is readable by group/others on Unix, `scpk` warns and suggests `chmod 600`.
- Setting `proxy:` in user config **replaces** `HTTPS_PROXY`, `HTTP_PROXY`, and `NO_PROXY` environment variables. Only plain `http://host[:port]` proxy URLs (without proxy auth) are supported.
:::

## Top-level keys

<!-- BEGIN:SCHEMA:user-top -->
| Key | Type | Default | Description |
|---|---|---|---|
| `$schema` | string | — | — |
| `credentials` | CredentialEntry[] | — | Credentials, matched against a repository's (or its mirror's) URL by scheme, host and port; a path narrows the match to URLs under it. |
| `mirrors` | MirrorEntry[] | — | Mirrors, applied at download time and never recorded in the lock. |
| `proxy` | ProxyEntry | — | The proxy for every download. Set, it replaces `HTTPS_PROXY`, `HTTP_PROXY` and `NO_PROXY`. |
<!-- END:SCHEMA:user-top -->

## `credentials[]`

<!-- BEGIN:SCHEMA:user-credential -->
| Key | Type | Default | Description |
|---|---|---|---|
| `password` | string | — | — |
| `token` | string | — | — |
| `url` | string | required | — |
| `user` | string | — | — |
<!-- END:SCHEMA:user-credential -->

## `mirrors[]`

<!-- BEGIN:SCHEMA:user-mirror -->
| Key | Type | Default | Description |
|---|---|---|---|
| `allowInsecureCredentials` | boolean | — | Send credentials to this mirror although it is `http://` and plain HTTP exposes them: to exactly its scheme, host and port, for the repositories reached through it, and nowhere else. Without it, credentials go to a mirror only over HTTPS. |
| `mirrorOf` | string[] | required | Repository ids, URL prefixes, or `*` for every repository. |
| `releaseDatesFrom` | ReleaseDatesFrom | `"mirror"` | Source of versioned POM dates. `mirror` uses the download route. `upstream` allows date checks directly against the original repository. |
| `url` | string | required | — |
<!-- END:SCHEMA:user-mirror -->

### Release dates through a mirror

By default, scpk uses the mirror's POM `Last-Modified` header. A mirror may omit it or replace it with the time it cached the file. Set `releaseDatesFrom: upstream` to check the original repository directly when the [release-age policy](/configuration/workspace#minimum-release-age) or [candidate query](/cli/candidates) needs a date.

For example, to use one Artifactory endpoint for all downloads and ask Central for dates only for public packages, declare the internal groups in `scpk-workspace.yaml` (or the single-module `scpk.yaml`).

```yaml
repositories:
  - central
  - id: internal
    url: https://artifactory.acme.com/maven
    exclusiveGroups: [com.acme]
```

Then add this mirror to your user config.

```yaml
mirrors:
  - url: https://artifactory.acme.com/maven
    mirrorOf: [central]
    releaseDatesFrom: upstream
```

- Version listings, POM downloads and JARs all go to Artifactory. For releases routed to `central`, scpk uses cached upstream evidence or requests the versioned POM headers directly from Central. The HTTP date estimates publication time.
- `com.acme` and its subgroups stay on the internal route, including date checks. List every private namespace under [`exclusiveGroups`](/guide/repositories). scpk uses the logical repository ID after group routing, even when URLs match. It cannot infer which packages are private from a shared URL. Configure Artifactory itself to keep those groups off public remotes too.
- `upstream` applies to every repository matched by that mirror. Use specific IDs to limit direct requests. The original repository's credentials and HTTP policy apply separately. The mirror's credentials and HTTP opt-in stay on the mirror route.
- A missing upstream date stays unknown, even if the mirror has a date. Access and transport errors stop the check. Changing this machine setting does not invalidate an existing lock. Frozen restores make no date requests.

Run `scpk config explain` to inspect the matched mirror, the date source and any upstream credential source.

## `proxy`

<!-- BEGIN:SCHEMA:user-proxy -->
| Key | Type | Default | Description |
|---|---|---|---|
| `http` | string | — | Proxy for `http://` URLs, `http://host:port`. |
| `https` | string | — | Proxy for `https://` URLs, `http://host:port`. |
| `noProxy` | string[] | — | Hosts reached directly: a name also covers its subdomains (`.example.com` or `example.com`), `*` covers every host. |
<!-- END:SCHEMA:user-proxy -->
