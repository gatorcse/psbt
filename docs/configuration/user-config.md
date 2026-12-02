# User Config

Machine-local settings (personal credentials, repository mirrors, HTTP proxies, and helper JAR mirrors) live outside your git repository in the user config file:

| OS | Default path |
|---|---|
| Linux | `~/.config/scpm/config.yaml` |
| macOS | `~/Library/Application Support/scpm/config.yaml` |
| Windows | `%APPDATA%\scpm\config.yaml` |

Set `SCPM_CONFIG=/path/to/config.yaml` to override the location. Run `scpm config explain` to verify which file is loaded and how each repository resolves.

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
- Prefer `env:VAR` or `file:PATH` over literal secrets. If the user config contains literal secrets and is readable by group/others on Unix, `scpm` warns and suggests `chmod 600`.
- Setting `proxy:` in user config **replaces** `HTTPS_PROXY`, `HTTP_PROXY`, and `NO_PROXY` environment variables. Only plain `http://host[:port]` proxy URLs (without proxy auth) are supported.
:::

## Top-level keys

<!-- BEGIN:SCHEMA:user-top -->
| Key | Type | Default | Description |
|---|---|---|---|
| `$schema` | string | — | — |
| `credentials` | CredentialEntry[] | — | Credentials, matched against a repository's (or its mirror's) URL by scheme, host and port; a path narrows the match to URLs under it. |
| `helperMirror` | string | — | A base URL to download scpm's own helper jars (the compile worker, the test runner and the resolver sidecar) from instead of the scpm GitHub release; each jar's asset name, `<sha256>.jar`, is appended. Every jar stays pinned by the sha256 built into scpm, and no credentials are sent, so it must allow anonymous access. |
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
| `url` | string | required | — |
<!-- END:SCHEMA:user-mirror -->

## `proxy`

<!-- BEGIN:SCHEMA:user-proxy -->
| Key | Type | Default | Description |
|---|---|---|---|
| `http` | string | — | Proxy for `http://` URLs, `http://host:port`. |
| `https` | string | — | Proxy for `https://` URLs, `http://host:port`. |
| `noProxy` | string[] | — | Hosts reached directly: a name also covers its subdomains (`.example.com` or `example.com`), `*` covers every host. |
<!-- END:SCHEMA:user-proxy -->
