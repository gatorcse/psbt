# Repositories, Credentials & Proxies

`scpm` separates **shared workspace configuration** (committed to git) from **machine-local configuration** (never committed).

## Repositories (`repositories:`)

By default, workspaces resolve from Maven Central (`central`, `https://repo1.maven.org/maven2/`). Add custom Maven repositories in `scpm-workspace.yaml` (or single-module `scpm.yaml`):

```yaml
repositories:
  - central
  - id: company-internal
    url: https://artifacts.example.com/maven2
    groups:
      - com.example
    credentials: env:MAVEN_TOKEN
```

### Exclusive `groups:` routing

Listing `groups:` on a repository makes routing **strictly two-way exclusive** (by longest group-id prefix match, where `com.example` covers `com.example` and `com.example.*`):
- Matching coordinates are resolved and restored **only** from repositories that claim that longest prefix.
- Unrelated coordinates are **never** requested from a repository that sets `groups:`.
- Repositories without `groups:` serve everything not claimed by any `groups:` rule.

### Workspace credentials

Workspace files never allow literal secrets. Reference environment variables with:
- Bearer token: `credentials: env:ARTIFACTORY_TOKEN`
- Basic auth: `credentials: { user: env:MAVEN_USER, password: env:MAVEN_PASS }`

Plain `http://` repositories refuse to send credentials unless `allowInsecureCredentials: true` is explicitly set (and every repository sharing that plain-HTTP origin opts in).

## Machine-local user config

Store developer-specific mirrors, personal credentials, proxies, and helper mirrors in your user config file (never committed):

- **Linux**: `~/.config/scpm/config.yaml`
- **macOS**: `~/Library/Application Support/scpm/config.yaml`
- **Windows**: `%APPDATA%\scpm\config.yaml`
- **Override**: `$SCPM_CONFIG`

See [User Config](/configuration/user-config) for the full schema (`credentials`, `mirrors`, `proxy`, `helperMirror`).

### Credential precedence

For each repository download URL, `scpm` checks credentials in order:
1. Workspace `credentials` (skipped if the repository is redirected through a user-config mirror—mirrors use credentials matching the mirror URL, never the upstream repo's workspace credentials)
2. User config `credentials` (longest matching scheme + host + port + path prefix)
3. Coursier credentials (`COURSIER_CREDENTIALS` or Coursier's `credentials.properties` / `credentials/*.properties`)

## Ignored foreign configs & `scpm config explain`

To guarantee reproducible builds across developer machines and CI, `scpm` intentionally isolates resolution from external tool config files:
- `~/.m2/settings.xml` (`MAVEN_HOME`, `CS_MAVEN_HOME`)
- Coursier `mirror.properties` (`COURSIER_MIRRORS`, `COURSIER_EXTRA_MIRRORS`)
- Scala CLI config / secrets (`SCALA_CLI_CONFIG`)
- Unsealed `COURSIER_*` / `CS_*` environment variables

Run `scpm config explain` anytime to inspect exactly where each repository's URL, mirror, proxy, and credentials come from—and which foreign files or variables are being ignored:

```bash
scpm config explain
```
