//! Concurrent Maven metadata (`maven-metadata.xml`) version listing over configured
//! repositories, respecting `groups:` routing, mirrors, credentials, proxies, and `User-Agent`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::Semaphore;

use crate::credentials::CoursierCredentials;
use crate::fetch::http_client;
use crate::machine::Machine;
use crate::repo::{self, Auth, Repo};
use crate::semver::MavenVersion;

const CONCURRENCY: usize = 16;

/// Parses all `<version>...</version>` entries from a `maven-metadata.xml` document.
pub fn parse_maven_metadata_versions(xml: &str) -> Vec<String> {
    let cleaned = strip_xml_comments(xml);
    let mut versions = Vec::new();
    let mut rest = cleaned.as_str();
    while let Some(start) = rest.find("<version") {
        let after = &rest[start + "<version".len()..];
        let Some(next) = after.chars().next() else { break };
        if next != '>' && !next.is_ascii_whitespace() {
            rest = after;
            continue;
        }
        let Some(gt) = after.find('>') else { break };
        let body = &after[gt + 1..];
        let Some(end) = body.find("</version>") else { break };
        let v = body[..end].trim();
        if !v.is_empty() && !versions.iter().any(|x| x == v) {
            versions.push(v.to_string());
        }
        rest = &body[end + "</version>".len()..];
    }
    versions.sort_by(|a, b| MavenVersion::parse(a).cmp(&MavenVersion::parse(b)));
    versions
}

fn strip_xml_comments(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut rest = xml;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        match rest[start + 4..].find("-->") {
            Some(end) => rest = &rest[start + 4 + end + 3..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// Result of querying available versions for a batch of `(group, artifact)` coordinates.
pub type VersionBatch = BTreeMap<(String, String), Result<Vec<String>, String>>;

#[derive(Clone)]
struct RepoAccess {
    repo: Repo,
    auth: Result<Option<Auth>, String>,
    challenges: Vec<(Option<String>, Auth)>,
}

/// Fetches available versions for each `(group, artifact)` pair concurrently across allowed
/// repositories. Returns a map `(group, artifact) -> Result<Vec<String>, String>`.
pub fn fetch_versions_batch(
    coords: &[(String, String)],
    repos: &[Repo],
    machine: &Machine,
) -> Result<VersionBatch, String> {
    if coords.is_empty() {
        return Ok(BTreeMap::new());
    }
    let unique: BTreeSet<(String, String)> = coords.iter().cloned().collect();
    let proxy = machine.proxy.as_ref();
    let client = http_client(proxy).map_err(|e| format!("cannot build HTTP client: {e}"))?;
    let creds = CoursierCredentials::load().restricted(&repo::insecure_credential_origins(repos));
    let found = repo::credential_sources(repos, &|var| std::env::var(var).ok(), &mut Vec::new());

    // Precompute per-repo access details (auth + challenge candidates).
    let repo_auth: BTreeMap<String, RepoAccess> = repos
        .iter()
        .zip(found.sources)
        .map(|(r, shared)| {
            let (auth, challenges) = if let Some((_, auth)) = shared {
                (Ok(Some(auth)), Vec::new())
            } else if r.credentials.is_some() {
                (r.auth().map_err(|e| e.to_string()), Vec::new())
            } else {
                let url = r.fetch_url();
                let basic = |c: &crate::credentials::CoursierCredential| Auth::Basic {
                    user: c.user.clone(),
                    password: c.password.clone(),
                };
                let challenges =
                    creds.challenge_candidates(url).into_iter().map(|c| (c.realm.clone(), basic(c))).collect();
                let auth = creds.find(url).map(basic);
                (Ok(auth), challenges)
            };
            (r.id.clone(), RepoAccess { repo: r.clone(), auth, challenges })
        })
        .collect();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start async runtime: {e}"))?;

    let sem = Arc::new(Semaphore::new(CONCURRENCY));
    let results = runtime.block_on(async {
        let mut handles = Vec::with_capacity(unique.len());
        for (group, artifact) in unique {
            let allowed: Vec<RepoAccess> = repo::allowed_repos(repos, &group)
                .into_iter()
                .map(|r| {
                    repo_auth.get(&r.id).cloned().unwrap_or_else(|| RepoAccess {
                        repo: r.clone(),
                        auth: Ok(None),
                        challenges: Vec::new(),
                    })
                })
                .collect();
            let client = client.clone();
            let sem = sem.clone();
            handles.push(tokio::spawn(async move {
                let _permit = sem.acquire_owned().await.expect("semaphore");
                let res = fetch_one_module(&client, &group, &artifact, &allowed).await;
                ((group, artifact), res)
            }));
        }
        let mut out = BTreeMap::new();
        for h in handles {
            if let Ok((k, v)) = h.await {
                out.insert(k, v);
            }
        }
        out
    });
    Ok(results)
}

async fn fetch_one_module(
    client: &reqwest::Client,
    group: &str,
    artifact: &str,
    allowed: &[RepoAccess],
) -> Result<Vec<String>, String> {
    if allowed.is_empty() {
        return Err(repo::no_repository_for(group));
    }
    let rel = format!("{}/{artifact}/maven-metadata.xml", group.replace('.', "/"));
    let mut all_versions: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let mut saw_any = false;
    let mut seen_urls: BTreeSet<String> = BTreeSet::new();

    for access in allowed {
        let r = &access.repo;
        let url = format!("{}{rel}", r.fetch_url());
        if !seen_urls.insert(url.clone()) {
            continue;
        }
        if let Some(file_path) = file_url_to_path(&url) {
            match std::fs::read_to_string(&file_path) {
                Ok(xml) => {
                    saw_any = true;
                    for v in parse_maven_metadata_versions(&xml) {
                        if !all_versions.contains(&v) {
                            all_versions.push(v);
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => errors.push(format!("{}: {e}", file_path.display())),
            }
            continue;
        }
        let auth = match &access.auth {
            Ok(a) => a.as_ref(),
            Err(msg) => {
                errors.push(format!("repository `{}`: {msg}", r.id));
                continue;
            }
        };
        match fetch_metadata_url(client, &url, auth, &access.challenges).await {
            Ok(Some(xml)) => {
                saw_any = true;
                for v in parse_maven_metadata_versions(&xml) {
                    if !all_versions.contains(&v) {
                        all_versions.push(v);
                    }
                }
            }
            Ok(None) => {}
            Err(msg) => errors.push(format!("repository `{}` ({url}): {msg}", r.id)),
        }
    }

    if !saw_any && !errors.is_empty() {
        return Err(errors.join("; "));
    }
    all_versions.sort_by(|a, b| MavenVersion::parse(a).cmp(&MavenVersion::parse(b)));
    Ok(all_versions)
}

async fn fetch_metadata_url(
    client: &reqwest::Client,
    url: &str,
    auth: Option<&Auth>,
    challenges: &[(Option<String>, Auth)],
) -> Result<Option<String>, String> {
    let apply_auth = |req: reqwest::RequestBuilder, a: Option<&Auth>| -> reqwest::RequestBuilder {
        match a {
            Some(Auth::Bearer(tok)) => req.bearer_auth(tok),
            Some(Auth::Basic { user, password }) => req.basic_auth(user, Some(password)),
            None => req,
        }
    };
    let resp = apply_auth(client.get(url), auth).send().await.map_err(|e| e.to_string())?;
    let resp = if resp.status() == reqwest::StatusCode::UNAUTHORIZED && auth.is_none() && !challenges.is_empty() {
        // Retry with first matching realm/wildcard basic credential.
        if let Some((_, cand)) = challenges.first() {
            apply_auth(client.get(url), Some(cand)).send().await.map_err(|e| e.to_string())?
        } else {
            resp
        }
    } else {
        resp
    };
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::GONE {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    let body = resp.text().await.map_err(|e| e.to_string())?;
    Ok(Some(body))
}

/// Converts a `file:///path` URL to a local [`PathBuf`].
fn file_url_to_path(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file://")?;
    let path = rest.strip_prefix("localhost").unwrap_or(rest);
    Some(PathBuf::from(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_sorts_maven_metadata() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<metadata>
  <groupId>org.typelevel</groupId>
  <artifactId>cats-core_3</artifactId>
  <versioning>
    <latest>2.13.0</latest>
    <release>2.13.0</release>
    <!-- <version>9.9.9</version> -->
    <versions>
      <version>2.10.0</version>
      <version>2.9.0</version>
      <version>2.13.0-RC1</version>
      <version>2.13.0</version>
      <version>2.10.0</version>
    </versions>
  </versioning>
</metadata>"#;
        assert_eq!(parse_maven_metadata_versions(xml), ["2.9.0", "2.10.0", "2.13.0-RC1", "2.13.0"]);
    }
}
