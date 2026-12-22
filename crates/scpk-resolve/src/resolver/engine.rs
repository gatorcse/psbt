use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::join_all;
use indexmap::IndexSet;
use rustier::cache::{ArtifactError, CachePolicy, DirectCredentials, HostThrottle, Ttl};
use rustier::core::{
    ActivationOs, BomDependency, Classifier, Configuration, Dependency, MinimizedExclusions, Module, ModuleName,
    Organization, Requester, Resolution, SelectionSource,
};
use rustier::lock::LockedFetch;
use rustier::versions::{Version, VersionCompatibility, VersionConstraint};
use rustier::{
    Artifacts, ChecksumAlgorithm, Error, Extension, Fetch, FileCache, ProxyConfig, RepositoryError, ResolutionError,
    ResolutionParams, Resolve, Resolver, Sibling, TlsConfig, Type,
};
use scpk_model::release_age::ReleaseAge;

use crate::machine::{Machine, ProxyServer};
use crate::repo::{self, Repo};

use super::dates::DateResolver;
use super::merge::{self, Entry};
use super::routing::routed_repos;
use super::{DependencyGraph, EvictionInfo, GraphNode, PathNode, ResolveRequest, ResolverError, SourcesFetch};

#[derive(Debug, Clone)]
pub(crate) struct CacheSpec<'a> {
    pub cache_dir: &'a Path,
    pub repositories: &'a [Repo],
    pub machine: &'a Machine,
    pub ttl: Option<u64>,
    pub refresh: bool,
    pub offline: bool,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Capture {
    Skip,
    Fetch,
}

struct SystemResult {
    entries: Vec<Entry>,
    evictions: Vec<EvictionInfo>,
    evidence: Option<LockedFetch>,
}

#[derive(Debug, Clone)]
struct RequestSpec {
    age: Option<Arc<(ReleaseAge, DateResolver)>>,
    label: String,
    systems: Vec<String>,
    jdk: String,
    natives: Vec<scpk_model::natives::NativeSpec>,
    roots: Vec<super::RootDependency>,
    boms: Vec<String>,
    forced: Vec<String>,
    artifact_types: Vec<String>,
}

pub(super) struct RequestResult {
    classpaths: Result<Vec<Entry>, BTreeMap<String, Vec<Entry>>>,
    evictions: Vec<EvictionInfo>,
    evidence: BTreeMap<String, LockedFetch>,
}

#[derive(Debug, Clone)]
pub(crate) struct ErrorBody {
    pub code: &'static str,
    pub message: String,
    pub tried: Vec<Tried>,
}

#[derive(Debug, Clone)]
pub(crate) struct Tried {
    pub repository: String,
    pub url: String,
    pub status: &'static str,
}

impl ErrorBody {
    fn plain(code: &'static str, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), tried: Vec::new() }
    }

    pub fn describe(&self) -> String {
        let mut out = format!("{} ({})", self.message, self.code);
        for t in &self.tried {
            out.push_str(&format!("\n  tried {} ({}): {}", t.url, t.repository, t.status));
        }
        out
    }
}

impl RequestResult {
    pub(super) fn into_resolution(self) -> Result<super::CapturedResolution, String> {
        use super::Resolution;
        let resolution = match self.classpaths {
            Ok(list) => Resolution::Merged(
                list.into_iter().map(|e| Ok((to_resolved_artifact(&e)?, e.systems))).collect::<Result<_, String>>()?,
            ),
            Err(by) => Resolution::BySystem(
                by.into_iter()
                    .map(|(s, list)| {
                        Ok((s, list.iter().map(to_resolved_artifact).collect::<Result<Vec<_>, String>>()?))
                    })
                    .collect::<Result<_, String>>()?,
            ),
        };
        Ok(super::CapturedResolution { resolution, evictions: self.evictions, evidence: self.evidence })
    }
}

fn to_resolved_artifact(e: &Entry) -> Result<super::ResolvedArtifact, String> {
    // v1 locks use the downloaded filename extension, even when publication
    // metadata names a different type. Keep the pre-migration lock bytes.
    let ext = e.file.extension().and_then(|v| v.to_str()).unwrap_or("jar");
    let key = super::maven::key(&e.group, &e.artifact, &e.version, e.classifier.as_deref(), ext);
    if super::maven::parts(&key).is_none() {
        return Err(format!("invalid coordinate {key}"));
    }
    Ok(super::ResolvedArtifact { key, file: e.file.clone(), url: e.url.clone() })
}

/// JVM system properties matched by Maven profile OS activation (design §5.2.1).
/// `os.version` is left unset so version-specific profiles never activate.
pub(super) fn os_info(system: &str) -> Result<ActivationOs, ErrorBody> {
    let (name, arch, sep) = match system {
        "linux-x86_64" => ("Linux", "amd64", ":"),
        "linux-aarch64" => ("Linux", "aarch64", ":"),
        "macos-aarch64" => ("Mac OS X", "aarch64", ":"),
        "macos-x86_64" => ("Mac OS X", "x86_64", ":"),
        "windows-x86_64" => ("Windows 11", "amd64", ";"),
        "windows-aarch64" => ("Windows 11", "aarch64", ";"),
        _ => return Err(ErrorBody::plain("bad_request", format!("unknown system `{system}`"))),
    };
    let props = BTreeMap::from([
        ("os.name".to_string(), name.to_string()),
        ("os.arch".to_string(), arch.to_string()),
        ("path.separator".to_string(), sep.to_string()),
    ]);
    Ok(ActivationOs::from_properties(&props))
}

/// A Maven interval such as `[4.1.0,)` or `[1.0,2.0)`; absent bounds are open.
struct Interval {
    from: Option<(Version, bool)>,
    to: Option<(Version, bool)>,
}

impl Interval {
    fn parse(s: &str) -> Result<Self, ErrorBody> {
        let t = s.trim();
        let bytes = t.as_bytes();
        if bytes.len() < 2 || !matches!(bytes[0], b'[' | b'(') || !matches!(bytes[bytes.len() - 1], b']' | b')') {
            return Err(ErrorBody::plain("bad_request", format!("invalid version range `{s}`")));
        }
        let Some((lo, hi)) = t[1..t.len() - 1].split_once(',') else {
            return Err(ErrorBody::plain("bad_request", format!("invalid version range `{s}`")));
        };
        let bound = |v: &str, inclusive: bool| {
            let v = v.trim();
            (!v.is_empty()).then(|| (Version::new(v), inclusive))
        };
        Ok(Self { from: bound(lo, bytes[0] == b'['), to: bound(hi, bytes[bytes.len() - 1] == b']') })
    }

    fn contains(&self, v: &Version) -> bool {
        let lo_ok = self.from.as_ref().is_none_or(|(f, inc)| if *inc { v >= f } else { v > f });
        let hi_ok = self.to.as_ref().is_none_or(|(t, inc)| if *inc { v <= t } else { v < t });
        lo_ok && hi_ok
    }
}

fn url_origin(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    match parsed.port() {
        Some(port) => Some(format!("{scheme}://{host}:{port}")),
        None => Some(format!("{scheme}://{host}")),
    }
}

fn credentials_for(repos: &[Repo]) -> Result<Vec<rustier::cache::Credentials>, ResolverError> {
    let shared = repo::shared_credentials(repos, &|var| std::env::var(var).ok(), &mut Vec::new())
        .map_err(|e| ResolverError::Setup(e.to_string()))?;
    let mut seen: HashSet<String> = HashSet::new();
    let mut creds = Vec::new();
    for (r, auth_opt) in repos.iter().zip(shared) {
        let Some(auth) = auth_opt else { continue };
        let Some(origin) = url_origin(r.fetch_url()) else { continue };
        if !seen.insert(origin.clone()) {
            continue;
        }
        let dc = DirectCredentials::new(origin, auth.user(), auth.password())
            .with_optional(true)
            .with_match_host(true)
            .with_https_only(false)
            .with_pass_on_redirect(false);
        creds.push(dc.into());
    }
    Ok(creds)
}

fn proxy_config(machine: &Machine) -> ProxyConfig {
    let Some(p) = machine.proxy.clone() else {
        return ProxyConfig::Disabled;
    };
    let unusable = ProxyServer { host: crate::machine::UNUSABLE_PROXY_HOST.into(), port: 80 };
    ProxyConfig::custom(move |url| match p.route(url) {
        Ok(server) => server.map(ProxyServer::url),
        Err(_) => Some(unusable.url()),
    })
}

fn pem_bundle() -> Option<PathBuf> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let from_env = std::env::var_os("SSL_CERT_FILE").map(PathBuf::from).filter(|p| p.is_file());
    from_env.or_else(|| {
        [
            "/etc/ssl/certs/ca-certificates.crt",
            "/etc/pki/tls/certs/ca-bundle.crt",
            "/etc/ssl/ca-bundle.pem",
            "/etc/pki/tls/cacert.pem",
            "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
            "/etc/ssl/cert.pem",
        ]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
    })
}

fn tls_config() -> TlsConfig {
    if let Some(path) = pem_bundle()
        && let Ok(bytes) = std::fs::read(&path)
        && !bytes.is_empty()
    {
        return TlsConfig::only_pem(bytes);
    }
    TlsConfig::PlatformDefault
}

pub(super) fn build_file_cache(spec: &CacheSpec<'_>, throttle: &Arc<HostThrottle>) -> Result<FileCache, ResolverError> {
    let policies = if spec.offline {
        vec![CachePolicy::LocalOnly]
    } else if spec.refresh {
        vec![CachePolicy::UpdateChanging]
    } else {
        vec![CachePolicy::LocalUpdateChanging, CachePolicy::FetchMissing]
    };
    let ttl = if spec.refresh { None } else { Some(Ttl::Finite(Duration::from_secs(spec.ttl.unwrap_or(24 * 3600)))) };
    let creds = credentials_for(spec.repositories)?;
    Ok(FileCache::with_location(spec.cache_dir)
        .with_cache_policies(policies)
        .with_checksums(vec![Some(ChecksumAlgorithm::Sha1), None])
        .with_credentials(creds)
        .with_ttl(ttl)
        .with_local_artifacts_should_be_cached(false)
        .with_follow_http_to_https_redirections(true)
        .with_follow_https_to_http_redirections(false)
        .with_max_redirections(Some(20))
        .with_retry(5)
        .with_retry_backoff_initial_delay(Duration::from_millis(10))
        .with_http_retry_backoff_initial_delay(Duration::from_secs(1))
        .with_connect_timeout(Some(Duration::from_secs(30)))
        .with_read_timeout(Some(Duration::from_secs(60)))
        .with_proxy_config(proxy_config(spec.machine))
        .with_tls_config(tls_config())
        .with_user_agent(repo::user_agent())
        .with_host_throttle(Arc::clone(throttle))
        .with_max_throttle_wait(Some(Duration::from_secs(60)))
        .with_reject_non_authoritative_responses(false)
        .with_concurrent_downloads(48))
}

fn module_parts(s: &str) -> Result<(&str, &str), ErrorBody> {
    match s.split(':').collect::<Vec<_>>()[..] {
        [o, n] if !o.is_empty() && !n.is_empty() => Ok((o, n)),
        _ => Err(ErrorBody::plain("bad_request", format!("expected org:name, got `{s}`"))),
    }
}

pub(super) fn coordinate_parts(s: &str) -> Result<(&str, &str, &str), ErrorBody> {
    match s.split(':').collect::<Vec<_>>()[..] {
        [o, n, v] if !s.contains(',') && !o.is_empty() && !n.is_empty() && !v.is_empty() => Ok((o, n, v)),
        _ => Err(ErrorBody::plain("bad_request", format!("expected org:name:version, got `{s}`"))),
    }
}

fn core_module(org: &str, name: &str) -> Module {
    Module::new(Organization::new(org), ModuleName::new(name))
}

fn to_core_dependency(root: &super::RootDependency) -> Result<Dependency, ErrorBody> {
    let (o, n) = module_parts(&root.module)?;
    let mut dep =
        Dependency::new(core_module(o, n), VersionConstraint::new(&root.version)).with_transitive(root.transitive);
    if let Some(c) = &root.classifier {
        dep.publication.classifier = Classifier::new(c);
    }
    if let Some(t) = &root.artifact_type {
        dep.publication.ty = Type::new(t);
    }
    if !root.exclusions.is_empty() {
        let mut excls = BTreeSet::new();
        for excl in &root.exclusions {
            let (eo, en) = module_parts(excl)?;
            excls.insert((Organization::new(eo), ModuleName::new(en)));
        }
        dep = dep.with_exclusions(MinimizedExclusions::from_exclusions(excls));
    }
    Ok(dep)
}

pub(super) fn resolver_for(spec: &CacheSpec<'_>, throttle: &Arc<HostThrottle>) -> Result<Resolver, ResolverError> {
    Ok(Resolver::with_cache(build_file_cache(spec, throttle)?).with_routing(routed_repos(spec.repositories)?))
}

fn build_resolve(resolver: &Resolver, req: &RequestSpec, system: &str) -> Result<Resolve, ErrorBody> {
    let os = os_info(system)?;
    let mut forced = HashMap::new();
    for f in &req.forced {
        let (o, n, v) = coordinate_parts(f)?;
        forced.insert(core_module(o, n), VersionConstraint::new(v));
    }
    let params =
        ResolutionParams::new().with_os_info(os).with_jdk_version(Version::new(&req.jdk)).with_force_versions(forced);

    let deps = req.roots.iter().map(to_core_dependency).collect::<Result<Vec<_>, _>>()?;
    let mut boms = Vec::with_capacity(req.boms.len());
    for b in &req.boms {
        let (o, n, v) = coordinate_parts(b)?;
        boms.push(
            BomDependency::new(core_module(o, n), VersionConstraint::new(v))
                .with_config(Configuration::empty())
                .with_force_override_versions(false),
        );
    }
    Ok(resolver.resolve(deps).with_resolution_params(params).add_boms(boms))
}

fn parse_version_scheme(s: &str) -> Option<VersionCompatibility> {
    let normalized = s.trim().to_ascii_lowercase();
    VersionCompatibility::parse(&normalized).ok().flatten()
}

fn evictions_of(res: &Resolution) -> Vec<EvictionInfo> {
    let graph = res.graph();
    let mut out = Vec::new();
    let mut uniq = HashSet::new();
    for edge in graph.evictions() {
        let selected = &graph.selected_modules()[&edge.requested.module];
        let from_opt = match edge.requester {
            Requester::Root(_) => None,
            Requester::Dependency(id) => graph.node(id).map(|node| {
                let module = &node.dependency.module;
                format!("{}:{}", module.repr(), graph.selected_modules()[module].version)
            }),
        };
        let module = edge.requested.module.repr();
        let requested = edge.requested.version_constraint.as_str().to_owned();
        let selected_str = selected.version.as_str().to_owned();
        if !uniq.insert((module.clone(), from_opt.clone(), requested.clone(), selected_str.clone())) {
            continue;
        }
        let version_scheme = selected
            .version_scheme
            .as_ref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| edge.requested_version_scheme.as_ref().filter(|s| !s.trim().is_empty()))
            .map(|s| s.trim().to_ascii_lowercase());
        let forced = matches!(selected.source, SelectionSource::ConfiguredForce);
        let compatible = version_scheme
            .as_deref()
            .and_then(parse_version_scheme)
            .is_none_or(|compat| compat.is_compatible(&requested, &selected_str));
        out.push(EvictionInfo {
            module,
            from: from_opt,
            requested,
            selected: selected_str,
            version_scheme,
            compatible,
            forced,
        });
    }
    out.sort_by(|a, b| {
        (&a.module, a.from.as_deref().unwrap_or(""), &a.requested, &a.selected).cmp(&(
            &b.module,
            b.from.as_deref().unwrap_or(""),
            &b.requested,
            &b.selected,
        ))
    });
    out
}

fn transfer_status(e: &ArtifactError) -> &'static str {
    match e {
        ArtifactError::Unauthorized { .. } => "401",
        ArtifactError::Forbidden { .. } => "403",
        ArtifactError::WrongChecksum { .. }
        | ArtifactError::UnexpectedChecksum { .. }
        | ArtifactError::ChecksumErrors { .. }
        | ArtifactError::ChecksumNotFound { .. }
        | ArtifactError::ChecksumFormatError { .. } => "checksum",
        _ if e.is_offline_miss() => "offline",
        _ if e.is_not_found() => "404",
        _ => "transport",
    }
}

fn category(status: &str, offline: bool) -> &'static str {
    match status {
        "401" | "403" => "unauthorized",
        "checksum" => "checksum",
        "offline" => "offline_miss",
        "404" if offline => "offline_miss",
        "404" => "not_found",
        _ => "transport",
    }
}

/// A matching explicit root or force must not mask a missing managed version.
/// Inspect the processed requests before reconciliation, once all BOMs loaded.
fn check_managed_roots(res: &Resolution) -> Result<(), ErrorBody> {
    if res.root_dependencies().iter().any(|d| d.version_constraint.as_str().is_empty())
        && res.has_all_boms()
        && let Some(dep) = res.processed_root_dependencies().iter().find(|d| d.version_constraint.as_str().is_empty())
    {
        return Err(ErrorBody::plain(
            "unmanaged_dependency",
            format!(
                "no imported BOM manages {} for this classpath. Check the BOM imports or specify an exact version",
                dep.module.repr()
            ),
        ));
    }
    Ok(())
}

fn map_error(e: &Error, offline: bool) -> ErrorBody {
    let mut tried = Vec::new();
    let mut unrouted = None;
    let mut message = None;
    match e {
        Error::Resolution(res) => {
            if let Err(error) = check_managed_roots(res.resolution()) {
                return error;
            }
            for error in res.flatten() {
                if let ResolutionError::CantDownloadModule {
                    module, version_constraint, per_repository_errors, ..
                } = error
                {
                    for failure in per_repository_errors {
                        let mut pending = vec![&failure.error];
                        while let Some(cause) = pending.pop() {
                            match cause {
                                RepositoryError::Candidates(attempts) => {
                                    pending.extend(attempts.iter().rev().map(|(_, error)| error));
                                    continue;
                                }
                                RepositoryError::NoEligibleSource(_) => {
                                    unrouted = Some(cause.diagnostic());
                                    continue;
                                }
                                _ => {}
                            }
                            let repository =
                                failure.source.as_ref().map(|s| s.id.as_str()).unwrap_or_default().to_owned();
                            let status = match cause {
                                RepositoryError::NotFound(_) => "404",
                                other => other.transfer().map(transfer_status).unwrap_or("transport"),
                            };
                            let url = match cause {
                                RepositoryError::NotFound(location)
                                    if location.starts_with("http://") || location.starts_with("https://") =>
                                {
                                    location.clone()
                                }
                                RepositoryError::Parse { location, .. } => location.clone(),
                                RepositoryError::Transfer { source, .. } => match &**source {
                                    ArtifactError::NotFound { file, .. }
                                    | ArtifactError::Forbidden { file }
                                    | ArtifactError::Unauthorized { file, .. } => file.clone(),
                                    _ => format!("{}:{version_constraint}", module.repr()),
                                },
                                _ => format!("{}:{version_constraint}", module.repr()),
                            };
                            if matches!(status, "401" | "403") {
                                return ErrorBody::plain(
                                    "unauthorized",
                                    format!("repository `{repository}` refused {url} (HTTP {status})"),
                                );
                            }
                            if status == "404" {
                                message = Some(format!(
                                    "Error downloading {}:{version_constraint}\n  {}",
                                    module.repr(),
                                    cause.diagnostic()
                                ));
                            }
                            tried.push(Tried { repository, url, status });
                        }
                    }
                }
            }
        }
        Error::Fetch(err) => {
            for record in err.partial().records().iter().filter(|r| r.is_failure()) {
                let status = record.outcome.error().map(transfer_status).unwrap_or("404");
                if let Some(cause) = record.outcome.error() {
                    if matches!(status, "401" | "403") {
                        return ErrorBody::plain("unauthorized", cause.to_string());
                    }
                    message = Some(match &record.selection {
                        Some(info) => {
                            format!("Error downloading {}:{}: {cause}", info.dependency.module.repr(), info.version)
                        }
                        None => cause.to_string(),
                    });
                }
                let repository = record
                    .selection
                    .as_ref()
                    .and_then(|s| s.source.as_ref())
                    .map(|s| s.id.as_str())
                    .unwrap_or_default()
                    .to_owned();
                let url =
                    record.artifact.as_ref().map(|a| rustier::core::diagnostic_location(&a.url)).unwrap_or_default();
                tried.push(Tried { repository, url, status });
            }
        }
        _ => {}
    }
    if tried.is_empty()
        && let Some(message) = unrouted
    {
        return ErrorBody::plain("not_found", message);
    }
    let code = tried
        .iter()
        .map(|t| category(t.status, offline))
        .min_by_key(|c| match *c {
            "unauthorized" => 0,
            "checksum" => 1,
            "transport" => 2,
            "offline_miss" => 3,
            _ => 4,
        })
        .unwrap_or("internal");
    let message = message.filter(|_| tried.len() == 1).unwrap_or_else(|| e.to_string());
    ErrorBody { code, message, tried }
}

// Preserve actionable status without printing transport URLs or credentials.
fn pom_date_failure(coordinate: &str, error: &rustier::PomLastModifiedError) -> String {
    let detail = match error {
        rustier::PomLastModifiedError::Transfer { repository, source } => {
            let status = source.http_status().map(|s| format!(" (HTTP {s})")).unwrap_or_default();
            format!(" in repository `{}`{status}", repository.as_str())
        }
        _ => String::new(),
    };
    format!("could not check POM Last-Modified for {coordinate}{detail}")
}

/// Check the reconciled graph while Rustier still knows which repository
/// supplied each POM. The artifact URL can point to a different repository.
async fn check_ages(
    resolver: &DateResolver,
    resolution: &Resolution,
    boms: &[String],
    age: &ReleaseAge,
) -> Result<(), ErrorBody> {
    use futures_util::{StreamExt, TryStreamExt, stream};
    let graph = resolution.graph();
    let mut selected: Vec<_> = graph
        .selected_modules()
        .iter()
        .filter(|(m, v)| !age.exempt(&m.repr(), v.version.as_str()))
        .map(|(m, v)| (m.clone(), v.version.clone()))
        .collect();
    selected.sort_by_key(|(m, _)| m.repr());
    stream::iter(selected)
        .map(|(module, selection)| async move {
            let name = module.repr();
            let version = selection.as_str();
            let date = resolver.selected(resolution, &module).await.map_err(|error| {
                ErrorBody::plain("release_age", pom_date_failure(&format!("{name}:{version}"), &error))
            })?;
            age.check(&name, version, date).map_err(|reason| {
                let path = dependency_graph(resolution)
                    .chains_to(&name)
                    .chains
                    .into_iter()
                    .next()
                    .map(|c| format!("\n  path: {}", c.join(" -> ")))
                    .unwrap_or_default();
                ErrorBody::plain("release_age", format!("{reason}{path}"))
            })
        })
        .buffered(8)
        .try_collect::<Vec<_>>()
        .await?;

    // Explicit imports can supply management without selecting a file or graph node.
    for bom in boms {
        let (org, artifact, version) = coordinate_parts(bom)?;
        let name = format!("{org}:{artifact}");
        if age.exempt(&name, version) {
            continue;
        }
        let date = resolver
            .bom(resolution, core_module(org, artifact), Version::new(version))
            .await
            .map_err(|e| ErrorBody::plain("release_age", pom_date_failure(bom, &e)))?;
        age.check(&name, version, date)
            .map_err(|reason| ErrorBody::plain("release_age", format!("BOM import {reason}")))?;
    }
    Ok(())
}

async fn resolve_system(
    resolver: &Resolver,
    req: &RequestSpec,
    system: &str,
    offline: bool,
    capture: Capture,
) -> Result<SystemResult, ErrorBody> {
    struct NativeRule {
        org: String,
        name: String,
        range: Option<Interval>,
        classifier: Option<String>,
    }

    let mut native_rules: Vec<NativeRule> = Vec::new();
    for n in &req.natives {
        let (o, a) = module_parts(&n.module)?;
        let interval = n.versions.as_deref().map(Interval::parse).transpose()?;
        native_rules.push(NativeRule {
            org: o.to_string(),
            name: a.to_string(),
            range: interval,
            classifier: n.natives.get(system).cloned(),
        });
    }
    let native = move |selected: &rustier::SelectedPublication| {
        let info = &selected.info;
        let module = &info.dependency.module;
        if !info.publication.classifier.is_empty() || info.publication.ext.as_str() != "jar" {
            return vec![];
        }
        native_rules
            .iter()
            .find_map(|rule| {
                (rule.org == module.organization.as_str()
                    && rule.name == module.name.as_str()
                    && rule.range.as_ref().is_none_or(|range| range.contains(&info.version)))
                .then_some(rule.classifier.as_deref())
                .flatten()
            })
            .map(|c| vec![Sibling::new(Classifier::new(c), Type::jar(), Extension::new("jar")).optional()])
            .unwrap_or_default()
    };
    let resolve = build_resolve(resolver, req, system)?;
    let types_opt =
        (!req.artifact_types.is_empty()).then(|| req.artifact_types.iter().map(Type::new).collect::<BTreeSet<_>>());
    let artifacts = Artifacts::with_cache(resolve.cache().clone())
        .with_artifact_types(types_opt)
        .with_classpath_order(true)
        .add_siblings(native);
    let result = Fetch::from_parts(resolve, artifacts).run().await.map_err(|e| map_error(&e, offline))?;
    check_managed_roots(result.resolution())?;
    if let Some((age, dates)) = req.age.as_deref() {
        check_ages(dates, result.resolution(), &req.boms, age)
            .await
            .map_err(|e| ErrorBody::plain(e.code, format!("{system}: {}", e.message)))?;
    }
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    for record in result.artifacts().records() {
        let (Some(file), Some(info), Some(art)) =
            (record.outcome.path(), record.selection.as_ref(), record.artifact.as_ref())
        else {
            continue;
        };
        let dep = &info.dependency;
        let cls = info.publication.classifier.as_str();
        if !seen.insert((&dep.module, &info.version, cls, &info.publication.ext, file)) {
            continue;
        }
        entries.push(Entry {
            group: dep.module.organization.as_str().into(),
            artifact: dep.module.name.as_str().into(),
            version: info.version.as_str().into(),
            classifier: (!cls.is_empty()).then(|| cls.to_owned()),
            extension: info.publication.ext.as_str().into(),
            url: art.url.clone(),
            file: std::path::absolute(file).unwrap_or_else(|_| file.to_owned()),
            repository: info.source.as_ref().map(|s| s.id.as_str()).unwrap_or_default().to_owned(),
            systems: None,
        });
    }
    for root in &req.roots {
        let (o, n) = module_parts(&root.module)?;
        let kind = root.artifact_type.as_deref().filter(|k| !matches!(*k, "jar" | "bundle" | "pom"));
        if root.classifier.is_some() || kind.is_some() {
            let want = root.classifier.as_deref().unwrap_or(if root.artifact_type.as_deref() == Some("test-jar") {
                "tests"
            } else {
                ""
            });
            let found = entries
                .iter()
                .any(|e| e.group == o && e.artifact == n && e.classifier.as_deref().unwrap_or("") == want);
            if !found {
                return Err(ErrorBody::plain(
                    "no_artifact",
                    format!("{}:{} resolved to no file for classifier `{want}`", root.module, root.version),
                ));
            }
        }
    }

    let evidence = match capture {
        Capture::Skip => None,
        Capture::Fetch => Some(
            LockedFetch::capture(&result)
                .map_err(|err| ErrorBody::plain("graph_capture", format!("{} on {system}: {err}", req.label)))?,
        ),
    };
    Ok(SystemResult { entries, evictions: evictions_of(result.resolution()), evidence })
}

async fn resolve_request(
    resolver: Resolver,
    req: Arc<RequestSpec>,
    offline: bool,
    capture: Capture,
) -> Result<RequestResult, ErrorBody> {
    let mut systems = req.systems.clone();
    systems.sort();
    systems.dedup();
    if systems.is_empty() {
        return Err(ErrorBody::plain("bad_request", format!("{}: no systems", req.label)));
    }

    let handles = systems.into_iter().map(|s| {
        let resolver = resolver.clone();
        let req = Arc::clone(&req);
        let sys_name = s.clone();
        async move {
            match tokio::spawn(async move {
                let outcome = resolve_system(&resolver, &req, &s, offline, capture).await;
                (s, outcome)
            })
            .await
            {
                Ok(pair) => pair,
                Err(e) => (sys_name, Err(ErrorBody::plain("internal", format!("resolver task failed: {e}")))),
            }
        }
    });
    let results = join_all(handles).await;

    let mut classpaths = BTreeMap::new();
    let mut evictions: Vec<EvictionInfo> = Vec::new();
    let mut seen_evictions = HashSet::new();
    let mut evidence = BTreeMap::new();
    for (system, res) in results {
        let resolved = res?;
        if let Some(fetch) = resolved.evidence {
            evidence.insert(system.clone(), fetch);
        }
        classpaths.insert(system, resolved.entries);
        for ev in resolved.evictions {
            if seen_evictions.insert((ev.module.clone(), ev.from.clone(), ev.requested.clone(), ev.selected.clone())) {
                evictions.push(ev);
            }
        }
    }
    evictions.sort_by(|a, b| {
        (&a.module, a.from.as_deref().unwrap_or(""), &a.requested, &a.selected).cmp(&(
            &b.module,
            b.from.as_deref().unwrap_or(""),
            &b.requested,
            &b.selected,
        ))
    });

    Ok(RequestResult { classpaths: merge::merge(classpaths), evictions, evidence })
}

pub(super) async fn resolve_raw(
    spec: &CacheSpec<'_>,
    throttle: &Arc<HostThrottle>,
    requests: &[&ResolveRequest],
    systems: &[String],
    jdk: &str,
    capture: Capture,
    age: Option<ReleaseAge>,
) -> Result<Vec<Result<RequestResult, ErrorBody>>, ResolverError> {
    let resolver = resolver_for(spec, throttle)?;
    let age = match age {
        Some(age) => Some(Arc::new((age, DateResolver::new(resolver.clone(), spec, throttle)?))),
        None => None,
    };
    let req_specs: Vec<Arc<RequestSpec>> = requests
        .iter()
        .enumerate()
        .map(|(i, r)| {
            Arc::new(RequestSpec {
                age: age.clone(),
                label: format!("request {i}"),
                systems: systems.to_vec(),
                jdk: r.jdk_version.as_deref().unwrap_or(jdk).to_string(),
                natives: r.natives.clone(),
                roots: r.roots.clone(),
                boms: r.boms.clone(),
                forced: r.forced.clone(),
                artifact_types: super::artifact_types(r),
            })
        })
        .collect();

    let handles = req_specs.into_iter().map(|r| {
        let resolver = resolver.clone();
        async move {
            tokio::spawn(resolve_request(resolver, r, spec.offline, capture))
                .await
                .map_err(|e| ErrorBody::plain("internal", format!("resolver request task failed: {e}")))?
        }
    });
    Ok(join_all(handles).await)
}

pub(super) async fn pom_date(
    resolver: &DateResolver,
    module: &str,
    version: &str,
    source: rustier::routing::SourceId,
) -> Result<Option<std::time::SystemTime>, ResolverError> {
    let (org, name) = module_parts(module).map_err(|e| ResolverError::Setup(e.message))?;
    resolver
        .candidate(core_module(org, name), Version::new(version), source)
        .await
        .map_err(|e| ResolverError::Failed(pom_date_failure(&format!("{module}:{version}"), &e)))
}

pub(crate) async fn list_versions(
    spec: &CacheSpec<'_>,
    throttle: &Arc<HostThrottle>,
    module: &str,
) -> Result<super::VersionListing, ResolverError> {
    let (org, name) = module_parts(module).map_err(|e| ResolverError::Setup(e.message))?;
    let mod_ = core_module(org, name);
    let query =
        resolver_for(spec, throttle)?.versions(mod_).run().await.map_err(|e| ResolverError::Failed(e.to_string()))?;
    let mut sources = HashMap::new();
    for lookup in query.results() {
        let cause = match &lookup.result {
            Ok(listing) => {
                for version in &listing.available {
                    sources.entry(version.as_str().to_owned()).or_insert_with(|| lookup.source.id.clone());
                }
                continue;
            }
            Err(cause) => cause,
        };
        let id = lookup.source.id.as_str();
        let message = match cause {
            RepositoryError::NotFound(_) => continue,
            RepositoryError::Transfer { source, .. } if source.is_not_found() => continue,
            RepositoryError::Transfer { source, .. } => match transfer_status(source) {
                code @ ("401" | "403") => format!("repository `{id}` refused {module} (HTTP {code}): {source}"),
                "checksum" => format!("repository `{id}` checksum mismatch on {module}: {source}"),
                "offline" => format!("repository `{id}` has no cached metadata for {module} in offline mode"),
                _ => format!("repository `{id}` cannot reach {module}: {source}"),
            },
            _ => format!(
                "repository `{id}` served metadata for {module}, which gave no versions: {}",
                cause.diagnostic()
            ),
        };
        return Err(ResolverError::Failed(message));
    }
    // A single repository may return raw metadata order and duplicate versions.
    let mut versions: Vec<_> = query.versions().into_iter().flat_map(|v| v.available).collect();
    versions.sort();
    let mut seen = HashSet::new();
    let versions = versions.iter().filter(|v| seen.insert(v.as_str())).map(|v| v.as_str().to_owned()).collect();
    Ok(super::VersionListing { module: module.to_owned(), versions, sources })
}

pub(crate) async fn graph(
    spec: &CacheSpec<'_>,
    throttle: &Arc<HostThrottle>,
    req: &ResolveRequest,
    system: &str,
    jdk: &str,
) -> Result<DependencyGraph, ResolverError> {
    let resolver = resolver_for(spec, throttle)?;
    let req_spec = RequestSpec {
        age: None,
        label: "why".to_string(),
        systems: vec![system.to_string()],
        jdk: req.jdk_version.as_deref().unwrap_or(jdk).to_string(),
        natives: Vec::new(),
        roots: req.roots.clone(),
        boms: req.boms.clone(),
        forced: req.forced.clone(),
        artifact_types: Vec::new(),
    };
    let resolve = build_resolve(&resolver, &req_spec, system).map_err(|e| ResolverError::Setup(e.message))?;
    let result =
        resolve.run().await.map_err(|e| ResolverError::Failed(map_error(&e.into(), spec.offline).describe()))?;
    check_managed_roots(result.resolution()).map_err(|error| ResolverError::Failed(error.describe()))?;
    Ok(dependency_graph(result.resolution()))
}

fn dependency_graph(resolution: &Resolution) -> DependencyGraph {
    let graph = resolution.graph();
    let nodes = graph
        .selected_modules()
        .iter()
        .map(|(m, v)| GraphNode {
            module: m.repr(),
            version: v.version.as_str().to_string(),
            version_scheme: v.version_scheme.as_ref().filter(|s| !s.trim().is_empty()).cloned(),
        })
        .collect();
    // Intern graph-local IDs, not module names. Distinct effective requests
    // for the same module need not have the same children.
    let ids: IndexSet<_> = graph.edges().map(|edge| edge.target).collect();
    let mut contexts: Vec<_> = ids
        .iter()
        .map(|id| PathNode {
            module: graph.node(*id).expect("edge target").dependency.module.repr(),
            ..Default::default()
        })
        .collect();
    for edge in graph.edges() {
        let node = &mut contexts[ids.get_index_of(&edge.target).expect("edge target")];
        match edge.requester {
            Requester::Root(_) => node.root = true,
            Requester::Dependency(parent) => {
                let parent = ids.get_index_of(&parent).expect("edge parent");
                let entry = (parent, edge.requested.version_constraint.as_str().to_string());
                if !node.parents.contains(&entry) {
                    node.parents.push(entry);
                }
            }
        }
    }
    let mut managed = Vec::new();
    if resolution.root_dependencies().iter().any(|dep| dep.version_constraint.as_str().is_empty()) {
        let overrides = resolution.bom_dep_mgmt_overrides();
        for root in resolution.root_dependencies().iter().filter(|d| d.version_constraint.as_str().is_empty()) {
            let key = root.dep_management_key();
            if let Some(entry) = overrides.get(&key) {
                managed.push(super::ManagedRequest {
                    module: root.module.repr(),
                    classifier: key.classifier.as_str().to_owned(),
                    kind: key.ty.as_str().to_owned(),
                    version: entry.version_constraint.as_str().to_owned(),
                });
            }
        }
    }
    DependencyGraph::ordered(nodes, contexts, managed)
}

pub(crate) async fn sources(
    spec: &CacheSpec<'_>,
    throttle: &Arc<HostThrottle>,
    modules: &[String],
    system: &str,
    jdk: &str,
) -> Result<SourcesFetch, ResolverError> {
    let requests: Vec<ResolveRequest> = modules
        .iter()
        .map(|m| {
            let (org, name, version) = coordinate_parts(m).map_err(|e| ResolverError::Setup(e.describe()))?;
            Ok(ResolveRequest {
                roots: vec![super::RootDependency {
                    classifier: Some("sources".into()),
                    transitive: false,
                    ..super::RootDependency::new(format!("{org}:{name}"), version)
                }],
                ..Default::default()
            })
        })
        .collect::<Result<_, ResolverError>>()?;
    let refs: Vec<&ResolveRequest> = requests.iter().collect();
    let results = resolve_raw(spec, throttle, &refs, &[system.to_string()], jdk, Capture::Skip, None).await?;
    let mut out = SourcesFetch::default();
    for (module, result) in modules.iter().zip(results) {
        let result = match result {
            Ok(result) => result,
            Err(e) => {
                if !matches!(e.code, "not_found" | "no_artifact") {
                    out.failed.insert(module.clone(), e.describe());
                }
                continue;
            }
        };
        let want = format!("{module}:sources");
        match result.into_resolution() {
            Ok(resolved) => match resolved.resolution.artifacts().into_iter().find(|a| a.key == want) {
                Some(a) => {
                    out.found.insert(module.clone(), a.file.clone());
                }
                None => {
                    out.failed.insert(module.clone(), format!("the resolver's answer had no {want}"));
                }
            },
            Err(e) => {
                out.failed.insert(module.clone(), e);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maven_intervals_parse_and_match() {
        let r = Interval::parse("[4.1.0,4.2.0)").unwrap();
        assert!(r.contains(&Version::new("4.1.115.Final")));
        assert!(!r.contains(&Version::new("4.2.0.Final")) || Version::new("4.2.0.Final") < Version::new("4.2.0"));
        assert!(Interval::parse("[3.3.0,)").unwrap().contains(&Version::new("3.3.6")));
        assert!(!Interval::parse("[3.3.0,)").unwrap().contains(&Version::new("3.2.3")));
        assert!(Interval::parse("not-a-range").is_err());
        assert!(Interval::parse("[1.0]").is_err());
    }

    #[test]
    fn typed_transfer_status_distinguishes_local_misses() {
        assert_eq!(transfer_status(&ArtifactError::OfflineMiss { file: "/cache/a".into() }), "offline");
        assert_eq!(
            transfer_status(&ArtifactError::NotFound {
                file: "https://repo/a".into(),
                permanent: None,
                http_status: Some(404)
            }),
            "404"
        );
        assert_eq!(transfer_status(&ArtifactError::Forbidden { file: "https://repo/a".into() }), "403");
    }
}
