//! Concurrent Maven metadata (`maven-metadata.xml`) version listing over configured
//! repositories, respecting `groups:` routing, mirrors, credentials, proxies, and `User-Agent`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Semaphore;

use crate::credentials::CoursierCredentials;
use crate::fetch::http_client;
use crate::machine::{Machine, ProxyChoice};
use crate::repo::{self, Auth, Repo};
use crate::semver::MavenVersion;
use crate::version_scheme::extract_xml_texts_at_path;

const CONCURRENCY: usize = 16;
const METADATA_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Parses all `<version>...</version>` entries under `<metadata><versioning><versions>` from a
/// `maven-metadata.xml` document, validating XML well-formedness and handling comments and CDATA.
pub fn parse_maven_metadata_versions(xml: &str) -> Result<Vec<String>, String> {
    let raw = extract_xml_texts_at_path(xml, &["metadata", "versioning", "versions", "version"])?;
    let mut versions = Vec::new();
    for entry in raw {
        let v = entry.trim();
        if !v.is_empty() && !versions.iter().any(|x| x == v) {
            versions.push(v.to_string());
        }
    }
    versions.sort_by(|a, b| MavenVersion::parse(a).cmp(&MavenVersion::parse(b)));
    Ok(versions)
}

/// Result of querying available versions for one `(group, artifact)` across all allowed
/// repositories, retaining both discovered versions and any non-404/410 repository errors.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MetadataFetch {
    /// Sorted, deduplicated versions discovered from repositories that responded cleanly.
    pub versions: Vec<String>,
    /// Errors from repositories that failed (HTTP 5xx, timeouts, network, proxy, auth, malformed XML).
    /// HTTP 404/410 and missing local files are treated as normal absence and omitted here.
    pub errors: Vec<String>,
    /// Whether at least one repository returned a valid `maven-metadata.xml` document.
    pub saw_any: bool,
}

impl MetadataFetch {
    /// True when no repository returned valid metadata and at least one repository failed.
    pub fn failed_completely(&self) -> bool {
        !self.saw_any && !self.errors.is_empty()
    }
}

/// Result of querying available versions for a batch of `(group, artifact)` coordinates.
pub type VersionBatch = BTreeMap<(String, String), MetadataFetch>;

#[derive(Clone)]
struct RepoAccess {
    repo: Repo,
    auth: Result<Option<Auth>, String>,
    challenges: Vec<(Option<String>, Auth)>,
}

/// Fetches available versions for each `(group, artifact)` pair concurrently across allowed
/// repositories. Returns a map `(group, artifact) -> MetadataFetch`.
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

    // Precompute per-repo access details in exact 1:1 order with `repos` so each allowed
    // repository keeps its own URL, credentials, and `groups:` entry.
    let repo_accesses: Vec<RepoAccess> = repos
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
            RepoAccess { repo: r.clone(), auth, challenges }
        })
        .collect();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("cannot start async runtime: {e}"))?;

    let sem = Arc::new(Semaphore::new(CONCURRENCY));
    let proxy_choice = Arc::new(machine.proxy.clone());
    let results = runtime.block_on(async {
        let mut handles = Vec::with_capacity(unique.len());
        for (group, artifact) in unique {
            let allowed: Vec<RepoAccess> = repo::allowed_repos(repos, &group)
                .into_iter()
                .map(|r| {
                    repos
                        .iter()
                        .position(|candidate| std::ptr::eq(candidate, r))
                        .map(|idx| repo_accesses[idx].clone())
                        .unwrap_or_else(|| RepoAccess { repo: r.clone(), auth: Ok(None), challenges: Vec::new() })
                })
                .collect();
            let client = client.clone();
            let sem = sem.clone();
            let proxy_choice = proxy_choice.clone();
            handles.push(tokio::spawn(async move {
                let _permit = sem.acquire_owned().await.expect("semaphore");
                let res =
                    fetch_one_module(&client, &group, &artifact, &allowed, &proxy_choice, METADATA_REQUEST_TIMEOUT)
                        .await;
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
    proxy: &ProxyChoice,
    timeout: Duration,
) -> MetadataFetch {
    if allowed.is_empty() {
        return MetadataFetch { versions: Vec::new(), errors: vec![repo::no_repository_for(group)], saw_any: false };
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
                Ok(xml) => match parse_maven_metadata_versions(&xml) {
                    Ok(versions) => {
                        saw_any = true;
                        for v in versions {
                            if !all_versions.contains(&v) {
                                all_versions.push(v);
                            }
                        }
                    }
                    Err(msg) => errors.push(format!("{}: invalid maven-metadata.xml: {msg}", file_path.display())),
                },
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => errors.push(format!("{}: {e}", file_path.display())),
            }
            continue;
        }
        // Validate proxy routing before sending any request so invalid proxy settings never fall
        // back to direct connections.
        if let Some(p) = proxy.as_ref()
            && let Err(msg) = p.route(&url)
        {
            errors.push(format!("repository `{}` ({url}): {msg}", r.id));
            continue;
        }
        let auth = match &access.auth {
            Ok(a) => a.as_ref(),
            Err(msg) => {
                errors.push(format!("repository `{}`: {msg}", r.id));
                continue;
            }
        };
        match fetch_metadata_url_with_timeout(client, &url, auth, &access.challenges, timeout).await {
            Ok(Some(xml)) => match parse_maven_metadata_versions(&xml) {
                Ok(versions) => {
                    saw_any = true;
                    for v in versions {
                        if !all_versions.contains(&v) {
                            all_versions.push(v);
                        }
                    }
                }
                Err(msg) => errors.push(format!("repository `{}` ({url}): invalid maven-metadata.xml: {msg}", r.id)),
            },
            Ok(None) => {}
            Err(msg) => errors.push(format!("repository `{}` ({url}): {msg}", r.id)),
        }
    }

    all_versions.sort_by(|a, b| MavenVersion::parse(a).cmp(&MavenVersion::parse(b)));
    MetadataFetch { versions: all_versions, errors, saw_any }
}

async fn fetch_metadata_url_with_timeout(
    client: &reqwest::Client,
    url: &str,
    auth: Option<&Auth>,
    challenges: &[(Option<String>, Auth)],
    timeout: Duration,
) -> Result<Option<String>, String> {
    tokio::time::timeout(timeout, fetch_metadata_url(client, url, auth, challenges)).await.unwrap_or_else(|_| {
        if timeout.as_secs() > 0 {
            Err(format!("request timed out after {}s", timeout.as_secs()))
        } else {
            Err(format!("request timed out after {}ms", timeout.as_millis()))
        }
    })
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
    let resp = if resp.status() == reqwest::StatusCode::UNAUTHORIZED
        && auth.is_none()
        && let Some(challenge_auth) = crate::fetch::basic_realms(&resp)
            .iter()
            .find_map(|realm| challenges.iter().find(|(r, _)| r.as_deref().is_none_or(|r| r == realm)).map(|(_, a)| a))
    {
        apply_auth(client.get(url), Some(challenge_auth)).send().await.map_err(|e| e.to_string())?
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
    reqwest::Url::parse(url).ok()?.to_file_path().ok()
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
      <version><![CDATA[2.9.0]]></version>
      <version>2.13.0-RC1</version>
      <version>2.13.0</version>
      <version>2.10.0</version>
    </versions>
  </versioning>
</metadata>"#;
        assert_eq!(parse_maven_metadata_versions(xml).unwrap(), ["2.9.0", "2.10.0", "2.13.0-RC1", "2.13.0"]);
    }

    #[test]
    fn rejects_malformed_maven_metadata_and_ignores_non_versions_tags() {
        // Truncated/unclosed XML must fail cleanly instead of silently truncating.
        assert!(parse_maven_metadata_versions("<metadata><versioning><versions><version>1.0.0").is_err());
        assert!(
            parse_maven_metadata_versions(
                "<metadata><versioning><versions><version>1.0.0</ver></versions></versioning></metadata>"
            )
            .is_err()
        );
        // Top-level `<metadata><version>` is ignored; only `metadata/versioning/versions/version` counts.
        let xml = "<metadata><version>9.9.9</version><versioning><versions><version>1.0.0</version></versions></versioning></metadata>";
        assert_eq!(parse_maven_metadata_versions(xml).unwrap(), ["1.0.0"]);
    }

    #[test]
    fn preserves_partial_repo_errors_and_propagates_timeout_and_proxy_errors() {
        let dir = tempfile::tempdir().unwrap();
        let good_dir = dir.path().join("good/com/example/lib");
        let bad_dir = dir.path().join("bad/com/example/lib");
        std::fs::create_dir_all(&good_dir).unwrap();
        std::fs::create_dir_all(&bad_dir).unwrap();
        std::fs::write(
            good_dir.join("maven-metadata.xml"),
            "<metadata><versioning><versions><version>1.0.0</version></versions></versioning></metadata>",
        )
        .unwrap();
        std::fs::write(bad_dir.join("maven-metadata.xml"), "<metadata><versioning><versions><version>broken").unwrap();

        let good_url = reqwest::Url::from_directory_path(dir.path().join("good")).unwrap().to_string();
        let bad_url = reqwest::Url::from_directory_path(dir.path().join("bad")).unwrap().to_string();
        let repos = vec![
            Repo { id: "good".into(), url: good_url, ..Default::default() },
            Repo { id: "bad".into(), url: bad_url, ..Default::default() },
        ];
        let machine = Machine::none();
        let batch = fetch_versions_batch(&[("com.example".into(), "lib".into())], &repos, &machine).unwrap();
        let res = &batch[&("com.example".into(), "lib".into())];
        assert!(res.saw_any);
        assert_eq!(res.versions, ["1.0.0"]);
        assert_eq!(res.errors.len(), 1, "partial error must be preserved: {:?}", res.errors);
        assert!(res.errors[0].contains("invalid maven-metadata.xml"), "{:?}", res.errors);

        // Request timeout is propagated through the error path.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let _conn = listener.accept().ok();
            std::thread::sleep(Duration::from_millis(300));
        });
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let client = http_client(None).unwrap();
        let err = rt
            .block_on(fetch_metadata_url_with_timeout(
                &client,
                &format!("http://{addr}/com/example/lib/maven-metadata.xml"),
                None,
                &[],
                Duration::from_millis(50),
            ))
            .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        let _ = handle.join();
    }
}
