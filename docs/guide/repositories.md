# Repositories, Credentials & Proxies

`scpk` separates **shared workspace configuration** (committed to git) from **machine-local configuration** (never committed).

## Repositories (`repositories:`)

By default, workspaces resolve from Maven Central (`central`, `https://repo1.maven.org/maven2/`). Add custom Maven repositories in `scpk-workspace.yaml` (or single-module `scpk.yaml`):

```yaml
repositories:
  - central
  - id: company-internal
    url: https://artifacts.example.com/maven2
    exclusiveGroups:
      - com.example
    credentials: env:MAVEN_TOKEN
  - id: confluent
    url: https://packages.confluent.io/maven/
    exclusiveGroups:
      - io.confluent
    alsoServes:
      - org.apache.kafka
```

Each repository needs a unique, nonblank ID. The built-in `central` entry uses the ID `central`.

### Exclusive `exclusiveGroups:` and non-exclusive `alsoServes:` routing

Both keys match group-id prefixes at dot boundaries (`com.example` covers `com.example` and `com.example.*`, not `com.examples`):

- **`exclusiveGroups:`** is **strictly two-way exclusive** (longest matching prefix wins; ties stay in declared order):
  - Matching coordinates are resolved and restored **only** from repositories that claim that longest prefix.
  - Unrelated coordinates are **never** requested from a repository that sets `exclusiveGroups:` (unless also matched by `alsoServes:`).
- **`alsoServes:`** is **non-exclusive**:
  - Adds the repository as a candidate for matching groups in declared order without taking them away from unrestricted repositories such as `central` (unless another repository claims the group with `exclusiveGroups:`).
  - Unrelated coordinates are **never** requested from a repository that sets `alsoServes:` (unless matched by `exclusiveGroups:`).
- Repositories with neither `exclusiveGroups:` nor `alsoServes:` serve every group not claimed by any `exclusiveGroups:` rule.

### Workspace credentials

Workspace files never allow literal secrets. Reference environment variables with:
- Bearer token: `credentials: env:ARTIFACTORY_TOKEN`
- Basic auth: `credentials: { user: env:MAVEN_USER, password: env:MAVEN_PASS }`

Plain `http://` repositories refuse to send credentials unless `allowInsecureCredentials: true` is explicitly set (and every repository sharing that plain-HTTP origin opts in).

## Machine-local user config

Store developer-specific mirrors, personal credentials, and proxies in your user config file (never committed):

- **Linux**: `~/.config/scpk/config.yaml`
- **macOS**: `~/Library/Application Support/scpk/config.yaml`
- **Windows**: `%APPDATA%\scpk\config.yaml`
- **Override**: `$SCPK_CONFIG`

See [User Config](/configuration/user-config) for the full schema (`credentials`, `mirrors`, `proxy`).

### Credential precedence

For each repository download URL, `scpk` checks credentials in order:
1. Workspace `credentials` (skipped if the repository is redirected through a user-config mirror—mirrors use credentials matching the mirror URL, never the upstream repo's workspace credentials)
2. User config `credentials` (longest matching scheme + host + port + path prefix)

## Ignored foreign configs & `scpk config explain`

To guarantee reproducible builds across developer machines and CI, `scpk` intentionally isolates resolution and restores from external tool config files:
- `~/.m2/settings.xml` (`MAVEN_HOME`, `CS_MAVEN_HOME`)
- Coursier credentials (`COURSIER_CREDENTIALS`, `credentials.properties`, `credentials/*.properties`)
- Coursier `mirror.properties` (`COURSIER_MIRRORS`, `COURSIER_EXTRA_MIRRORS`)
- Scala CLI config / secrets (`SCALA_CLI_CONFIG`)
- Unsealed `COURSIER_*` / `CS_*` environment variables

Run `scpk config explain` anytime to inspect exactly where each repository's URL, mirror, proxy, and credentials come from—and which foreign files or variables are being ignored:

```bash
scpk config explain
```
