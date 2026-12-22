//! Configured Maven repositories, group routing, plain-HTTP credential policy, and
//! origin-scoped credential resolution (design §5.4, §5.7, §5.9).

use std::env;
use std::fmt;
use std::fs;
use std::path::PathBuf;

pub use scpk_model::config::CENTRAL_URL;
use scpk_model::config::{Credentials, Repository};

pub(crate) fn user_agent() -> String {
    format!("scpk/{} (+https://github.com/gatorcse/scpk)", env!("CARGO_PKG_VERSION"))
}

#[derive(Debug, thiserror::Error)]
pub enum RepoError {
    #[error("{0}")]
    Config(String),
    /// Repositories on one origin with different credentials, which coursier can't keep apart
    /// (design §5.9). A configuration error (exit code 2).
    #[error("{0}")]
    CredentialClash(scpk_model::diag::Diagnostic),
}

/// A configured repository. Credentials stay references (environment variable or file names)
/// until a request actually needs them (design §5.7), so cached operations work without the
/// secrets.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Repo {
    pub id: String,
    /// Always ends with `/`. What the lock and its inputs hash know the repository by.
    pub url: String,
    /// The user config mirror that replaces `url` for downloads (design §5.9).
    pub mirror: Option<Mirror>,
    /// Credentials sent to [`Self::fetch_url`]: the workspace's (unless mirrored), else the user
    /// config's (design §5.9). Coursier's own credentials are looked up separately.
    pub credentials: Option<RepoCredentials>,
    pub credentials_from: CredentialsFrom,
    /// `allowInsecureCredentials`: credentials may go to this `http://` repository's origin
    /// (its mirror's, when mirrored).
    pub allow_insecure_credentials: bool,
    /// `exclusiveGroups`: group-id prefixes routed exclusively to this repository ([`allowed_repos`]).
    pub exclusive_groups: Vec<String>,
    /// `alsoServes`: non-exclusive group-id prefixes this repository may also serve ([`allowed_repos`]).
    pub also_serves: Vec<String>,
}

/// The group id of a lock key or coordinate (`g:a:v…`).
pub(crate) fn group_of(key: &str) -> &str {
    key.split(':').next().unwrap_or(key)
}

/// Whether the group-id prefix `prefix` covers `group`: equal, or `group` continues it after a
/// dot (`com.acme` covers `com.acme.util`, not `com.acmes`).
fn covers_group(prefix: &str, group: &str) -> bool {
    group.strip_prefix(prefix).is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// The repositories `group`'s artifacts come from, in declared order (design §5.4): those whose
/// `exclusiveGroups` has the longest prefix covering it (several on a tie); else every
/// unrestricted repository (neither `exclusiveGroups` nor `alsoServes`) plus any repository whose
/// `alsoServes` covers `group`. Empty when every repository restricts its groups and none covers
/// it.
pub(crate) fn allowed_repos<'a>(repos: &'a [Repo], group: &str) -> Vec<&'a Repo> {
    let longest_exclusive =
        |r: &Repo| r.exclusive_groups.iter().filter(|p| covers_group(p, group)).map(String::len).max();
    match repos.iter().filter_map(longest_exclusive).max() {
        Some(len) => repos.iter().filter(|r| longest_exclusive(r) == Some(len)).collect(),
        None => {
            repos.iter().filter(|r| !r.is_scoped() || r.also_serves.iter().any(|p| covers_group(p, group))).collect()
        }
    }
}

/// Whether some repository's `exclusiveGroups` covers `group`, restricting it to those repositories.
pub(crate) fn group_is_restricted(repos: &[Repo], group: &str) -> bool {
    repos.iter().any(|r| r.exclusive_groups.iter().any(|p| covers_group(p, group)))
}

/// Why `group` has no repository, for an error.
pub(crate) fn no_repository_for(group: &str) -> String {
    format!(
        "no repository serves group `{group}`: every repository restricts its groups (`exclusiveGroups` or \
         `alsoServes`) and none covers it; add an unrestricted repository (such as `central`), or a prefix that \
         covers it"
    )
}

/// Original workspace settings retained only for an opted-in date route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamDates {
    pub(crate) workspace_credentials: Option<Box<RepoCredentials>>,
}

/// A mirror applied to a repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mirror {
    /// Ends with `/`.
    pub url: String,
    /// The `mirrorOf` entry that matched: the repository id, a URL prefix, or `*`.
    pub matched: String,
    pub upstream_dates: Option<UpstreamDates>,
    /// The mirror entry's `allowInsecureCredentials`: credentials may go to its `http://` origin
    /// (exactly its scheme, host and port) for the repositories reached through it.
    pub allow_insecure_credentials: bool,
}

/// Where a repository's credentials are configured.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum CredentialsFrom {
    /// The repository's `credentials` in the workspace file.
    #[default]
    Workspace,
    /// The user config entry for this URL (design §5.9).
    UserConfig { url: String },
}

impl CredentialsFrom {
    pub fn describe(&self) -> &'static str {
        match self {
            CredentialsFrom::Workspace => scpk_model::config::WORKSPACE_FILE,
            CredentialsFrom::UserConfig { .. } => "user config",
        }
    }
}

/// A repository's configured credentials, as references read only when needed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoCredentials {
    Bearer { token: Secret },
    Basic { user: Secret, password: Secret },
}

/// Where one credential value comes from.
#[derive(Clone, PartialEq, Eq)]
pub enum Secret {
    /// An environment variable.
    Env(String),
    /// A file's content, without a trailing newline (user config only).
    File(PathBuf),
    /// The value itself (user config only).
    Literal(String),
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Secret::Env(var) => write!(f, "Env({var})"),
            Secret::File(path) => write!(f, "File({})", path.display()),
            Secret::Literal(_) => f.write_str("Literal(<redacted>)"),
        }
    }
}

impl Secret {
    /// Reads the value; `what` names it in errors (`token`, `user`, `password`).
    fn read(&self, repo: &Repo, what: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Result<String, RepoError> {
        let origin = match &repo.credentials_from {
            CredentialsFrom::Workspace => String::new(),
            CredentialsFrom::UserConfig { url } => format!(", from the user config entry for {url}"),
        };
        match self {
            Secret::Env(var) => match lookup(var) {
                Some(v) if !v.is_empty() => Ok(v),
                Some(_) => Err(RepoError::Config(format!(
                    "repository `{}`: environment variable `{var}` ({what}{origin}) is empty",
                    repo.id
                ))),
                None => Err(RepoError::Config(format!(
                    "repository `{}`: environment variable `{var}` ({what}{origin}) is not set",
                    repo.id
                ))),
            },
            Secret::File(path) => {
                let text = fs::read_to_string(path).map_err(|e| {
                    RepoError::Config(format!(
                        "repository `{}`: cannot read {what} file {} ({e}){origin}",
                        repo.id,
                        path.display()
                    ))
                })?;
                let value = text.strip_suffix('\n').map(|t| t.strip_suffix('\r').unwrap_or(t)).unwrap_or(&text);
                if value.is_empty() {
                    return Err(RepoError::Config(format!(
                        "repository `{}`: {what} file {} is empty{origin}",
                        repo.id,
                        path.display()
                    )));
                }
                Ok(value.to_string())
            }
            Secret::Literal(value) => Ok(value.clone()),
        }
    }
}

#[derive(Clone, PartialEq)]
pub enum Auth {
    Bearer(String),
    Basic { user: String, password: String },
}

impl fmt::Debug for Auth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Auth::Bearer(_) => f.write_str("Bearer(<redacted>)"),
            Auth::Basic { user, .. } => {
                f.debug_struct("Basic").field("user", user).field("password", &"<redacted>").finish()
            }
        }
    }
}

impl Auth {
    /// The user name coursier sends (and puts in cache paths): bearer tokens go as the
    /// password of the user `token` (design §5.7).
    pub fn user(&self) -> &str {
        match self {
            Auth::Bearer(_) => "token",
            Auth::Basic { user, .. } => user,
        }
    }

    pub fn password(&self) -> &str {
        match self {
            Auth::Bearer(token) => token,
            Auth::Basic { password, .. } => password,
        }
    }
}

impl Repo {
    /// Maven Central (`id: "central"`).
    pub fn central() -> Repo {
        Repo { id: "central".into(), url: CENTRAL_URL.into(), ..Default::default() }
    }

    /// Whether this repository restricts which groups it serves (`exclusiveGroups` or `alsoServes`).
    pub fn is_scoped(&self) -> bool {
        !self.exclusive_groups.is_empty() || !self.also_serves.is_empty()
    }

    /// Where artifacts are downloaded from: the mirror's URL, else the repository's. Ends with `/`.
    pub fn fetch_url(&self) -> &str {
        self.mirror.as_ref().map_or(&self.url, |m| &m.url)
    }

    /// `scheme://host[:port]` of [`Self::fetch_url`]: where credentials are sent.
    pub fn origin(&self) -> Option<&str> {
        let url = self.fetch_url();
        let (scheme, rest) = url.split_once("://")?;
        let authority = rest.split('/').next().unwrap_or(rest);
        Some(&url[..scheme.len() + 3 + authority.len()])
    }

    /// Whether credentials may go over plain HTTP to [`Self::fetch_url`]'s origin: the
    /// repository's own `allowInsecureCredentials`, or, when it is reached through a mirror, the
    /// mirror entry's (which covers only the mirror's origin, and only for repositories reached
    /// through it). Coursier scopes credentials by origin, so the origin also needs every other
    /// repository there to opt in ([`closed_http_peer`]).
    pub fn opted_in(&self) -> bool {
        self.allow_insecure_credentials || self.mirror.as_ref().is_some_and(|m| m.allow_insecure_credentials)
    }

    /// Where [`Self::opted_in`] comes from, for `scpk config explain`.
    pub fn opt_in_source(&self) -> Option<String> {
        if self.allow_insecure_credentials {
            return Some("repository".to_string());
        }
        let mirror = self.mirror.as_ref().filter(|m| m.allow_insecure_credentials)?;
        Some(format!("user config, mirror {}", mirror.url))
    }

    /// The configured credentials, read from the environment. A missing or empty variable is
    /// an error, which callers raise only when the repository is actually contacted.
    pub fn auth(&self) -> Result<Option<Auth>, RepoError> {
        self.auth_with(&|var| env::var(var).ok())
    }

    /// [`Self::auth`] with the variables read through `lookup`.
    pub fn auth_with(&self, lookup: &dyn Fn(&str) -> Option<String>) -> Result<Option<Auth>, RepoError> {
        Ok(match &self.credentials {
            None => None,
            Some(RepoCredentials::Bearer { token }) => Some(Auth::Bearer(token.read(self, "token", lookup)?)),
            Some(RepoCredentials::Basic { user, password }) => Some(Auth::Basic {
                user: user.read(self, "user", lookup)?,
                password: password.read(self, "password", lookup)?,
            }),
        })
    }

    /// The user in coursier's cache path for configured credentials, if known without the
    /// password (`token` for bearer tokens; the user for basic auth).
    pub fn configured_user(&self) -> Option<String> {
        match &self.credentials {
            None => None,
            Some(RepoCredentials::Bearer { .. }) => Some("token".to_string()),
            Some(RepoCredentials::Basic { user, .. }) => user.read(self, "user", &|var| env::var(var).ok()).ok(),
        }
    }
}

/// Resolves repository config (`central` or full definitions). Credentials must be
/// `env:VARIABLE`; the variables are read later, when needed.
pub fn repositories(config: &[Repository]) -> Result<Vec<Repo>, RepoError> {
    let env_name = |id: &str, value: &str, what: &str| -> Result<String, RepoError> {
        let Some(var) = value.strip_prefix("env:") else {
            return Err(RepoError::Config(format!(
                "repository `{id}`: {what} must be `env:VARIABLE` so secrets stay out of the workspace file"
            )));
        };
        let var = var.trim();
        if var.is_empty() {
            return Err(RepoError::Config(format!("repository `{id}`: {what} is `env:` without a variable name")));
        }
        Ok(var.to_string())
    };
    config
        .iter()
        .map(|r| match r {
            Repository::Named(name) if name == "central" => Ok(Repo::central()),
            Repository::Named(name) => Err(RepoError::Config(format!(
                "unknown repository `{name}`; the only built-in name is `central`, others need `{{id, url}}`"
            ))),
            Repository::Full(def) => {
                let credentials = match &def.credentials {
                    None => None,
                    Some(Credentials::Bearer(token)) => {
                        Some(RepoCredentials::Bearer { token: Secret::Env(env_name(&def.id, token, "token")?) })
                    }
                    Some(Credentials::Basic { user, password }) => Some(RepoCredentials::Basic {
                        user: Secret::Env(env_name(&def.id, user, "user")?),
                        password: Secret::Env(env_name(&def.id, password, "password")?),
                    }),
                };
                if def.url.split_once("://").is_some_and(|(_, rest)| {
                    rest.split(['/', '?', '#']).next().is_some_and(|authority| authority.contains('@'))
                }) {
                    return Err(RepoError::Config(format!(
                        "repository `{}`: the URL must not contain credentials (`user@`); use `credentials: {{user: env:U, password: env:P}}`",
                        def.id
                    )));
                }
                if credentials.is_some() && is_plain_http(&def.url) && !def.allow_insecure_credentials {
                    // Only the origin: a path or query may carry a token.
                    let (scheme, rest) = def.url.split_once("://").unwrap_or(("http", ""));
                    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
                    return Err(RepoError::Config(format!(
                        "repository `{}`: credentials would be sent over plain HTTP to {scheme}://{authority}; use an https:// URL, or set `allowInsecureCredentials: true` to send them to exactly this scheme, host and port",
                        def.id
                    )));
                }
                let url = if def.url.ends_with('/') { def.url.clone() } else { format!("{}/", def.url) };
                // `com.acme`: dot-separated segments of what a Maven group id may hold.
                let segment = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_".contains(c));
                let check_prefixes = |key: &str, example: &str, opt: &Option<Vec<String>>| -> Result<Vec<String>, RepoError> {
                    if opt.as_ref().is_some_and(Vec::is_empty) {
                        return Err(RepoError::Config(format!(
                            "repository `{}`: `{key}` is empty; list group-id prefixes such as `{example}`, or leave it out",
                            def.id
                        )));
                    }
                    let list = opt.clone().unwrap_or_default();
                    if let Some(bad) = list.iter().find(|g| !g.split('.').all(segment)) {
                        return Err(RepoError::Config(format!(
                            "repository `{}`: `{key}` entry `{bad}` is not a group-id prefix; write dot-separated names such as `{example}`",
                            def.id
                        )));
                    }
                    Ok(list)
                };
                let exclusive_groups = check_prefixes("exclusiveGroups", "com.acme", &def.exclusive_groups)?;
                let also_serves = check_prefixes("alsoServes", "org.apache.kafka", &def.also_serves)?;
                Ok(Repo {
                    id: def.id.clone(),
                    url,
                    credentials,
                    allow_insecure_credentials: def.allow_insecure_credentials,
                    exclusive_groups,
                    also_serves,
                    ..Default::default()
                })
            }
        })
        .collect()
}

pub fn is_plain_http(url: &str) -> bool {
    url.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("http://"))
}

/// The origins (`http://host[:port]`) of plain-HTTP repositories that opted in to receiving
/// credentials (`allowInsecureCredentials`); credentials go over plain HTTP nowhere else. A
/// mirrored repository is reached at its mirror's origin, so that is the one opted in.
/// The opt-in is per repository, but coursier scopes credentials by origin only, so an origin
/// counts only when every repository reached there opts in ([`closed_http_peer`]).
pub(crate) fn insecure_credential_origins(repos: &[Repo]) -> Vec<String> {
    repos
        .iter()
        .filter(|r| r.opted_in() && is_plain_http(r.fetch_url()))
        .filter(|r| closed_http_peer(r, repos).is_none())
        .filter_map(|r| r.origin().map(str::to_string))
        .collect()
}

/// A repository reached at `repo`'s plain-HTTP origin without `allowInsecureCredentials`: it
/// would get any credentials coursier has for that origin.
pub(crate) fn closed_http_peer<'a>(repo: &Repo, repos: &'a [Repo]) -> Option<&'a Repo> {
    let origin = repo.origin().filter(|_| is_plain_http(repo.fetch_url())).map(comparable_url)?;
    repos.iter().find(|r| !r.opted_in() && r.origin().map(comparable_url).as_ref() == Some(&origin))
}

/// `url` with its scheme and host lower-cased and without a default port (`:443` for `https`,
/// `:80` for `http`), so `mirrorOf` URL prefixes match however the origin is written. The path
/// keeps its case: `/Releases/` and `/releases/` may be different repositories.
pub(crate) fn comparable_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else { return url.to_string() };
    let scheme = scheme.to_ascii_lowercase();
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let authority = authority.to_ascii_lowercase();
    let default = match scheme.as_str() {
        "https" => ":443",
        "http" => ":80",
        _ => "",
    };
    let authority = authority.strip_suffix(default).filter(|_| !default.is_empty()).unwrap_or(&authority);
    format!("{scheme}://{authority}{tail}")
}

/// How to give `peer` an opt-in. Reached through a user config mirror, the mirror's own opt-in
/// comes first (it is that machine's choice, and covers only the mirror's origin). Otherwise the
/// repository's: a built-in name like `central` has no place for the key, so the help shows the
/// full form, with the repository's own URL (not its mirror's).
pub(crate) fn opt_in_help(peer: &Repo) -> String {
    let own = format!(
        "`- {{id: {id}, url: '{url}', allowInsecureCredentials: true}}` in `repositories`",
        id = peer.id,
        url = peer.url
    );
    match &peer.mirror {
        Some(m) => format!(
            "add `allowInsecureCredentials: true` to the user config mirror {} that `{}` is reached through (it covers \
             only that mirror's scheme, host and port); or give `{}` its own opt-in, {own}; or use https:// URLs",
            m.url, peer.id, peer.id
        ),
        None => format!("give `{}` its own opt-in, written out in full: {own}; or use https:// URLs", peer.id),
    }
}

/// The credentials both download paths send to each repository (design §5.9), in `repos`'
/// order: those of its origin (scheme, host and port, default ports ignored), which are any
/// repository's there that can be read. Coursier scopes credentials by origin only, so a
/// repository or mirror without credentials of its own gets its origin's from the resolver, and
/// the Rust fetcher sends the same. Credentials that can't be read (an unset variable) count as
/// none and are noted in `missing`, for when a download then fails.
///
/// Two repositories on one origin with different readable credentials can't be kept apart by
/// coursier: that is an error naming both, never a guess about which to send.
pub(crate) fn shared_credentials(
    repos: &[Repo],
    lookup: &dyn Fn(&str) -> Option<String>,
    missing: &mut Vec<String>,
) -> Result<Vec<Option<Auth>>, RepoError> {
    let found = credential_sources(repos, lookup, missing);
    if let Some(clash) = found.clashes.into_iter().next() {
        return Err(RepoError::CredentialClash(clash));
    }
    Ok(found.sources.into_iter().map(|s| s.map(|(_, auth)| auth)).collect())
}

/// What [`credential_sources`] found.
#[derive(Debug, Default)]
pub struct CredentialSources {
    /// Per repository, its origin's credentials and the index of the first repository on the
    /// origin whose readable credentials they are. On an origin in `clashes`, each repository
    /// has only its own.
    pub sources: Vec<Option<(usize, Auth)>>,
    /// One per origin whose repositories have different readable credentials, naming two of
    /// them. Coursier can't keep those apart; the Rust fetcher sends each repository its own.
    pub clashes: Vec<scpk_model::diag::Diagnostic>,
}

/// [`shared_credentials`], each with the index of the first repository on the origin whose
/// readable credentials they are; a clash affects only its own origin.
pub fn credential_sources(
    repos: &[Repo],
    lookup: &dyn Fn(&str) -> Option<String>,
    missing: &mut Vec<String>,
) -> CredentialSources {
    let own: Vec<Option<Auth>> = repos
        .iter()
        .map(|repo| {
            repo.auth_with(lookup).unwrap_or_else(|e| {
                missing.push(e.to_string());
                None
            })
        })
        .collect();
    let origin_of = |r: &Repo| r.origin().map(comparable_url);
    // Each origin with credentials, and the first repository that has them.
    let mut origins: Vec<(String, usize)> = Vec::new();
    let mut clashed: Vec<String> = Vec::new();
    let mut clashes = Vec::new();
    for (i, repo) in repos.iter().enumerate() {
        let (Some(origin), Some(auth)) = (origin_of(repo), &own[i]) else { continue };
        match origins.iter().find(|(o, _)| *o == origin) {
            Some((_, first)) if own[*first].as_ref() != Some(auth) && !clashed.contains(&origin) => {
                let other = &repos[*first];
                clashes.push(
                    scpk_model::diag::Diagnostic::new(format!(
                        "repositories `{}` ({}) and `{}` ({}) have different credentials but share the origin {origin}; \
                         coursier scopes credentials by scheme, host and port only, so scpk won't guess which to send",
                        other.id,
                        other.fetch_url(),
                        repo.id,
                        repo.fetch_url(),
                    ))
                    .with_help("give both the same credentials, or reach one of them through another host or port"),
                );
                clashed.push(origin);
            }
            Some(_) => {}
            None => origins.push((origin, i)),
        }
    }
    // Over plain HTTP, credentials go only to repositories that opt in; coursier would send an
    // origin's to every repository there.
    for (origin, first) in &origins {
        let Some(peer) = closed_http_peer(&repos[*first], repos) else { continue };
        if clashed.contains(origin) {
            continue;
        }
        let repo = &repos[*first];
        clashes.push(
            scpk_model::diag::Diagnostic::new(format!(
                "repository `{}` ({}) sends credentials over plain HTTP to {origin}, and `{}` ({}) there doesn't set \
                 `allowInsecureCredentials`; coursier scopes credentials by scheme, host and port only, so `{}` would get them too",
                repo.id,
                repo.fetch_url(),
                peer.id,
                peer.fetch_url(),
                peer.id,
            ))
            .with_help(opt_in_help(peer)),
        );
        clashed.push(origin.clone());
    }
    let sources = repos
        .iter()
        .enumerate()
        .map(|(i, repo)| {
            let origin = origin_of(repo)?;
            if clashed.contains(&origin) {
                return own[i].clone().map(|auth| (i, auth));
            }
            let first = origins.iter().find(|(o, _)| *o == origin)?.1;
            own[first].clone().map(|auth| (first, auth))
        })
        .collect();
    CredentialSources { sources, clashes }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusive_groups_and_also_serves_are_group_id_prefixes() {
        let def = |exclusive_groups: Option<Vec<&str>>, also_serves: Option<Vec<&str>>| {
            repositories(&[Repository::Full(scpk_model::config::RepositoryDef {
                id: "acme".into(),
                url: "https://acme.example/maven".into(),
                credentials: None,
                allow_insecure_credentials: false,
                exclusive_groups: exclusive_groups.map(|g| g.into_iter().map(String::from).collect()),
                also_serves: also_serves.map(|g| g.into_iter().map(String::from).collect()),
            })])
        };
        let ok = def(Some(vec!["com.acme", "org.acme-x.internal_2"]), Some(vec!["org.apache.kafka"])).unwrap();
        assert_eq!(ok[0].exclusive_groups.len(), 2);
        assert_eq!(ok[0].also_serves, ["org.apache.kafka"]);
        let empty = def(None, None).unwrap();
        assert!(empty[0].exclusive_groups.is_empty() && empty[0].also_serves.is_empty());
        assert!(def(Some(vec![]), None).unwrap_err().to_string().contains("`exclusiveGroups` is empty"));
        assert!(def(None, Some(vec![])).unwrap_err().to_string().contains("`alsoServes` is empty"));
        for bad in ["com.", ".com", "com..acme", "com.*", "com acme", ""] {
            let err = def(Some(vec![bad]), None).unwrap_err().to_string();
            assert!(err.contains("is not a group-id prefix"), "{bad}: {err}");
            let err = def(None, Some(vec![bad])).unwrap_err().to_string();
            assert!(err.contains("`alsoServes`") && err.contains("is not a group-id prefix"), "{bad}: {err}");
        }
    }

    #[test]
    fn repository_urls_must_not_carry_credentials() {
        let repo = |url: &str| {
            repositories(&[Repository::Full(scpk_model::config::RepositoryDef {
                id: "acme".into(),
                url: url.into(),
                credentials: None,
                allow_insecure_credentials: false,
                exclusive_groups: None,
                also_serves: None,
            })])
        };
        let err = repo("https://alice:hunter2@acme.example/maven").unwrap_err().to_string();
        assert!(err.contains("must not contain credentials") && !err.contains("hunter2"), "{err}");
        assert!(repo("https://acme.example/maven/@scope/").is_ok(), "an `@` in the path is fine");
    }

    #[test]
    fn one_origin_shares_one_set_of_credentials() {
        let token = |var: &str| Some(RepoCredentials::Bearer { token: Secret::Env(var.into()) });
        let repo = |id: &str, url: &str, credentials: Option<RepoCredentials>| Repo {
            id: id.into(),
            url: url.into(),
            credentials,
            ..Default::default()
        };
        let lookup = |var: &str| match var {
            "TOKEN_A" => Some("secret-a".to_string()),
            "TOKEN_B" => Some("secret-b".to_string()),
            "SAME_AS_A" => Some("secret-a".to_string()),
            _ => None,
        };

        // GitHub Packages: two path-scoped tokens on one origin; also with the port written out.
        for b in ["https://maven.pkg.github.com/orgB/", "https://maven.pkg.github.com:443/orgB/"] {
            let err = shared_credentials(
                &[
                    repo("orgA", "https://maven.pkg.github.com/orgA/", token("TOKEN_A")),
                    repo("orgB", b, token("TOKEN_B")),
                ],
                &lookup,
                &mut Vec::new(),
            )
            .unwrap_err();
            assert!(matches!(err, RepoError::CredentialClash(_)), "{err}");
            let err = err.to_string();
            assert!(err.contains("https://maven.pkg.github.com/orgA/") && err.contains(b), "{err}");
            assert!(err.contains("share the origin https://maven.pkg.github.com;"), "{err}");
            assert!(!err.contains("secret-"), "{err}");
        }
        // For the fetcher, a clash affects only its origin: each repository there keeps its own,
        // and another origin's credentials are still shared.
        let found = credential_sources(
            &[
                repo("orgA", "https://maven.pkg.github.com/orgA/", token("TOKEN_A")),
                repo("orgB", "https://maven.pkg.github.com/orgB/", token("TOKEN_B")),
                repo("orgC", "https://maven.pkg.github.com/orgC/", None),
                repo("acme", "https://acme.example/libs/", token("TOKEN_A")),
                repo("acme-snapshots", "https://acme.example/snapshots/", None),
            ],
            &lookup,
            &mut Vec::new(),
        );
        assert_eq!(found.clashes.len(), 1);
        assert!(found.clashes[0].message.contains("`orgA`") && found.clashes[0].message.contains("`orgB`"));
        let a = Some(Auth::Bearer("secret-a".into()));
        let auths: Vec<Option<Auth>> = found.sources.into_iter().map(|s| s.map(|(_, auth)| auth)).collect();
        assert_eq!(auths, [a.clone(), Some(Auth::Bearer("secret-b".into())), None, a.clone(), a.clone()]);

        // Over plain HTTP, a repository's opt-in covers only itself: a closed peer on its origin
        // gets nothing from the fetcher, and the resolver, which can't tell them apart, is refused.
        let repos = [
            Repo { allow_insecure_credentials: true, ..repo("open", "http://nexus.local:8081/a/", token("TOKEN_A")) },
            repo("closed", "http://nexus.local:8081/b/", None),
        ];
        let found = credential_sources(&repos, &lookup, &mut Vec::new());
        let auths: Vec<Option<Auth>> = found.sources.into_iter().map(|s| s.map(|(_, auth)| auth)).collect();
        assert_eq!(auths, [a, None]);
        assert!(found.clashes[0].message.contains("`closed` would get them too"), "{:?}", found.clashes);
        assert!(matches!(
            shared_credentials(&repos, &lookup, &mut Vec::new()).unwrap_err(),
            RepoError::CredentialClash(_)
        ));

        // A mirror without credentials on a private repository's origin gets the origin's.
        let mirrored = Repo {
            mirror: Some(Mirror {
                url: "https://acme.jfrog.io/artifactory/maven-remote/".into(),
                matched: "*".into(),
                upstream_dates: None,
                allow_insecure_credentials: false,
            }),
            ..repo("central", CENTRAL_URL, None)
        };
        let repos = [repo("acme", "https://acme.jfrog.io/artifactory/libs-release/", token("TOKEN_A")), mirrored];
        let shared = shared_credentials(&repos, &lookup, &mut Vec::new()).unwrap();
        assert_eq!(shared, [Some(Auth::Bearer("secret-a".into())), Some(Auth::Bearer("secret-a".into()))]);

        // Unreadable credentials (an unset variable) count as none: noted, never an early error.
        let mut missing = Vec::new();
        let repos = [
            repo("a", "https://h.example/a/", token("UNSET")),
            repo("b", "https://h.example:443/b/", token("TOKEN_B")),
        ];
        let shared = shared_credentials(&repos, &lookup, &mut missing).unwrap();
        assert_eq!(shared, [Some(Auth::Bearer("secret-b".into())), Some(Auth::Bearer("secret-b".into()))]);
        assert!(missing[0].contains("UNSET"), "{missing:?}");
        assert_eq!(
            shared_credentials(&[repo("a", "https://h.example/a/", token("UNSET"))], &lookup, &mut Vec::new()).unwrap(),
            [None]
        );

        // The same credentials on one origin are shared; other ports are other origins.
        let shared = shared_credentials(
            &[
                repo("orgA", "https://maven.pkg.github.com/orgA/", token("TOKEN_A")),
                repo("orgB", "https://maven.pkg.github.com/orgB/", token("SAME_AS_A")),
                repo("other", "https://maven.pkg.github.com:8443/m/", token("TOKEN_B")),
                repo("plain", "https://elsewhere.example/m/", None),
            ],
            &lookup,
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(
            shared,
            [
                Some(Auth::Bearer("secret-a".into())),
                Some(Auth::Bearer("secret-a".into())),
                Some(Auth::Bearer("secret-b".into())),
                None,
            ]
        );
    }

    fn repo_with(credentials: Credentials) -> Result<Vec<Repo>, RepoError> {
        repositories(&[Repository::Full(scpk_model::config::RepositoryDef {
            id: "acme".into(),
            url: "https://acme.example/maven".into(),
            credentials: Some(credentials),
            allow_insecure_credentials: false,
            exclusive_groups: None,
            also_serves: None,
        })])
    }

    #[test]
    fn plain_http_credentials_need_an_opt_in() {
        let def = |url: &str, allow: bool| {
            repositories(&[Repository::Full(scpk_model::config::RepositoryDef {
                id: "nexus".into(),
                url: url.into(),
                credentials: Some(Credentials::Bearer("env:NEXUS_TOKEN".into())),
                allow_insecure_credentials: allow,
                exclusive_groups: None,
                also_serves: None,
            })])
        };
        let err = def("http://nexus.local:8081/repo?token=s3cret", false).unwrap_err().to_string();
        assert!(err.contains("repository `nexus`") && err.contains("plain HTTP"), "{err}");
        assert!(err.contains("http://nexus.local:8081;") && !err.contains("s3cret"), "only the origin: {err}");
        assert!(err.contains("https://") && err.contains("allowInsecureCredentials: true"), "{err}");
        assert!(def("HTTP://nexus.local:8081/repo", false).is_err());
        assert!(def("https://nexus.local/repo", false).is_ok());
        let repos = def("http://nexus.local:8081/repo", true).unwrap();
        assert_eq!(insecure_credential_origins(&repos), ["http://nexus.local:8081"]);
    }

    #[test]
    fn literal_credentials_are_rejected() {
        let err = repo_with(Credentials::Bearer("hunter2".into())).unwrap_err().to_string();
        assert!(err.contains("env:VARIABLE") && !err.contains("hunter2"), "{err}");
        let err = repo_with(Credentials::Bearer("env:".into())).unwrap_err().to_string();
        assert!(err.contains("without a variable name"), "{err}");
    }

    #[test]
    fn credentials_are_read_only_when_needed() {
        // Unset variables are fine until a request needs them.
        let var = "SCPK_TEST_SURELY_UNSET_TOKEN";
        let repos = repo_with(Credentials::Bearer(format!("env:{var}"))).unwrap();
        assert_eq!(repos[0].configured_user().as_deref(), Some("token"));
        let err = repos[0].auth().unwrap_err().to_string();
        assert!(err.contains(var) && err.contains("not set"), "{err}");
        let repos =
            repo_with(Credentials::Basic { user: format!("env:{var}_U"), password: format!("env:{var}_P") }).unwrap();
        assert_eq!(repos[0].configured_user(), None);
    }

    #[test]
    fn auth_debug_redacts_secrets() {
        let basic = Auth::Basic { user: "alice".into(), password: "hunter2".into() };
        let bearer = Auth::Bearer("tok3n".into());
        let shown = format!("{basic:?} {bearer:?}");
        assert!(shown.contains("alice") && !shown.contains("hunter2") && !shown.contains("tok3n"), "{shown}");
    }

    #[test]
    fn comparable_url_normalizes_scheme_host_and_default_ports() {
        assert_eq!(comparable_url("HTTPS://H.example:443"), "https://h.example");
        assert_eq!(comparable_url("HTTPS://H.example:443/Releases/"), "https://h.example/Releases/");
        assert_eq!(comparable_url("HTTP://H.example:80/m/"), "http://h.example/m/");
    }
}
